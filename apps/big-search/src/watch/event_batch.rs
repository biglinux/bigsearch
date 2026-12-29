//! What the inotify thread heard and the watcher loop in `watch.rs` has not
//! taken yet: the paths to reconcile, the downloads worth an origin lookup,
//! and what the versions worker follows documents by. Held in memory only: of what a
//! stop loses, the next start's catch-up finds what moved a folder, and a file
//! saved in place waits for `big-search rescan` or its next save.
use super::WatchMessage;
use crate::history::HistoryEvent;
use crate::origin;
use notify::event::{
    AccessKind, AccessMode, CreateKind, EventKind, ModifyKind, RemoveKind, RenameMode,
};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

/// Paths a batch holds before they collapse into their folders: a backup or a
/// recursive copy must not hold its whole tree in memory.
pub(super) const MAX_PATHS: usize = 16_384;
/// Folders a batch holds before it gives them up for a walk of the sources:
/// each one is walked whole.
pub(super) const MAX_FOLDERS: usize = 256;
/// Events a batch keeps for the versions worker; past it a renamed document's
/// versions stay under its old path.
const MAX_HISTORY_EVENTS: usize = 16_384;
/// Changed files one batch looks up the origin of; past it, none is.
const MAX_ORIGIN_PATHS: usize = 256;
const MAX_DEPARTURES: usize = 16_384;

/// Filled by the inotify thread, one entry per path however often it
/// changes, and taken whole by the watcher loop.
pub(super) struct Heard {
    waiting: Mutex<Waiting>,
    /// The sources, which no path collapses above.
    roots: Vec<PathBuf>,
    wake: Sender<WatchMessage>,
}

#[derive(Default)]
struct Waiting {
    /// `None` once taken: the next event wakes the loop again.
    batch: Option<WatchBatch>,
    /// The cookie of the last rename whose source name was heard, until the
    /// pair is. A batch may be taken in between.
    renaming: Option<usize>,
}

impl Heard {
    pub(super) fn new(roots: Vec<PathBuf>, wake: Sender<WatchMessage>) -> Self {
        Self {
            waiting: Mutex::default(),
            roots,
            wake,
        }
    }

    /// Add one event, and wake the loop when it is the first since the loop
    /// last took the batch.
    pub(super) fn hear(&self, watcher_result: notify::Result<notify::Event>) {
        self.add(|batch, renaming| match watcher_result {
            Ok(event) => batch.ingest(event, &self.roots, renaming),
            // A failed read of the kernel's queue loses what it held.
            Err(error) => {
                log::warn!("inotify read failed: {error}");
                batch.give_up_paths(Rescan::Overflowed);
            }
        });
    }

    /// Have the versions worker offered the catalogue again: it had no place
    /// for a file.
    pub(super) fn offer_history_again(&self) {
        self.add(|batch, _| batch.history_overflow = true);
    }

    fn add(&self, change: impl FnOnce(&mut WatchBatch, &mut Option<usize>)) {
        let first = {
            let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
            let Waiting { batch, renaming } = &mut *waiting;
            let first = batch.is_none();
            change(batch.get_or_insert_with(WatchBatch::new), renaming);
            first
        };
        if first {
            // Fails only once the loop is gone, and the process with it.
            let _ = self.wake.send(WatchMessage::Heard);
        }
    }

    /// What was heard since the last take, if anything.
    pub(super) fn take(&self) -> Option<WatchBatch> {
        self.waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .batch
            .take()
    }
}

/// Why a batch walks the sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rescan {
    /// The kernel's queue overflowed, or reading it failed: events were lost.
    Overflowed,
    /// The folders passed [`MAX_FOLDERS`].
    Collapsed,
}

pub(super) struct WatchBatch {
    pub(super) paths: HashSet<PathBuf>,
    /// Folders walked whole in place of the paths that passed [`MAX_PATHS`],
    /// none below another.
    pub(super) folders: BTreeSet<PathBuf>,
    /// Set when the sources are walked instead of `paths` and `folders`,
    /// which stay empty.
    pub(super) rescan: Option<Rescan>,
    origin_paths: Vec<PathBuf>,
    origin_overflow: bool,
    /// What left its path, for the origin store, in the order heard. Bounded by
    /// [`MAX_DEPARTURES`]; past it a record outlives its file.
    pub(super) origin_departures: Vec<origin::Departure>,
    /// Saves, renames and deletions for the versions worker, in the order
    /// heard: which document a name belongs to depends on it.
    pub(super) history_events: Vec<HistoryEvent>,
    /// The saves in `history_events` that no later move or deletion made
    /// stale: each is told once. Bounded by [`Self::HISTORY_LIMIT`].
    history_saves: HashSet<PathBuf>,
    /// Set when a save was left out of `history_events`: the versions worker is
    /// then offered the catalogue again.
    pub(super) history_overflow: bool,
    /// Set when a rename or a deletion went unheard or was left out of
    /// `history_events`.
    pub(super) history_missed: bool,
}

impl WatchBatch {
    pub(super) fn new() -> Self {
        Self {
            paths: HashSet::new(),
            folders: BTreeSet::new(),
            rescan: None,
            origin_paths: Vec::new(),
            origin_overflow: false,
            origin_departures: Vec::new(),
            history_events: Vec::new(),
            history_saves: HashSet::new(),
            history_overflow: false,
            history_missed: false,
        }
    }

    fn add_origin_paths(&mut self, paths: &[PathBuf]) {
        if self.origin_overflow || !origin::settings().watch_enabled {
            return;
        }
        for path in paths {
            if self.origin_paths.len() >= MAX_ORIGIN_PATHS {
                self.origin_paths.clear();
                self.origin_overflow = true;
                return;
            }
            self.origin_paths.push(path.clone());
        }
    }

    fn add_departures(&mut self, kind: EventKind, paths: &[PathBuf]) {
        if !origin::settings().watch_enabled {
            return;
        }
        let (left, to) = match (kind, paths) {
            (EventKind::Modify(ModifyKind::Name(RenameMode::Both)), [from, to]) => {
                (std::slice::from_ref(from), Some(to))
            }
            (
                EventKind::Modify(ModifyKind::Name(RenameMode::From))
                | EventKind::Remove(RemoveKind::File | RemoveKind::Folder),
                paths,
            ) => (paths, None),
            _ => return,
        };
        for from in left {
            if self.origin_departures.len() < MAX_DEPARTURES {
                self.origin_departures
                    .push(origin::Departure::new(from.clone(), to.cloned()));
            }
        }
    }

    /// Most files one batch offers the versions worker; the catalogue pass
    /// covers the rest of a large burst (e.g. an unpacked archive).
    pub(super) const HISTORY_LIMIT: usize = 512;

    /// Note what may have been saved, what left its path, and the renames as
    /// pairs: the save that usually follows a rename replaces the inode, so
    /// the destination alone would lose the document's past.
    fn add_history(&mut self, kind: EventKind, paths: &[PathBuf]) {
        if let EventKind::Modify(ModifyKind::Name(RenameMode::Both)) = kind
            && let (Some(from), Some(to)) = (paths.first(), paths.get(1))
        {
            // The pair repeats its source name. Another event may stand between
            // the two: `History::note_rename` allows for that.
            self.history_events
                .pop_if(|last| matches!(last, HistoryEvent::Gone(path, _) if path == from));
            self.history_saves.clear();
            let exchanged = matches!(
                self.history_events.last(),
                Some(HistoryEvent::Renamed(earlier_from, earlier_to))
                    if earlier_from == to && earlier_to == from
            );
            self.remember_move(HistoryEvent::Renamed(from.clone(), to.clone()));
            // An atomic exchange is heard as two renames, and leaves a file at both names.
            if exchanged {
                self.remember_save(from);
            }
            return;
        }
        match kind {
            EventKind::Modify(ModifyKind::Name(RenameMode::From))
            | EventKind::Remove(RemoveKind::Folder) => {
                self.history_saves.clear();
                for path in paths {
                    self.remember_move(HistoryEvent::Gone(path.clone(), Instant::now()));
                }
                return;
            }
            EventKind::Remove(RemoveKind::File) => {
                for path in paths {
                    if crate::history::may_be_a_document(path) {
                        self.history_saves.remove(path);
                        self.remember_move(HistoryEvent::Gone(path.clone(), Instant::now()));
                    }
                }
                return;
            }
            _ => {}
        }
        // A close after writing is the strongest signal a save finished. Create
        // and rename-to cover the file that arrives already written (from a
        // download, from another folder) and never sees a close at all.
        let worth_a_version = matches!(
            kind,
            EventKind::Access(AccessKind::Close(AccessMode::Write))
                | EventKind::Create(_)
                | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Any))
        );
        if !worth_a_version {
            return;
        }
        for path in paths {
            self.remember_save(path);
        }
    }

    fn remember_move(&mut self, event: HistoryEvent) {
        if self.history_events.len() < MAX_HISTORY_EVENTS {
            self.history_events.push(event);
        } else {
            self.history_missed = true;
        }
    }

    fn remember_save(&mut self, path: &Path) {
        // Filtered here: most changes are not documents, and each would cost a
        // clone and a channel send to reject in the worker.
        if !crate::history::may_be_a_document(path) || self.history_saves.contains(path) {
            return;
        }
        if self.history_saves.len() < Self::HISTORY_LIMIT
            && self.history_events.len() < MAX_HISTORY_EVENTS
        {
            self.history_saves.insert(path.to_path_buf());
            self.history_events
                .push(HistoryEvent::Changed(path.to_path_buf()));
        } else {
            self.history_overflow = true;
        }
    }

    fn ingest(&mut self, event: notify::Event, roots: &[PathBuf], renaming: &mut Option<usize>) {
        if event.need_rescan() {
            self.give_up_paths(Rescan::Overflowed);
        }
        self.add_origin_paths(origin_paths_for_event(event.kind, &event.paths));
        self.add_departures(event.kind, &event.paths);
        if !repeats_rename(&event, roots, renaming) {
            self.add_history(event.kind, &event.paths);
        }
        for path in event.paths {
            self.add_path(path, roots);
        }
    }

    fn add_path(&mut self, path: PathBuf, roots: &[PathBuf]) {
        // Most batches hold no folder: no event pays the walk up its path.
        let in_folder = !self.folders.is_empty()
            && path.ancestors().any(|folder| self.folders.contains(folder));
        if self.rescan.is_some() || in_folder {
            return;
        }
        self.paths.insert(path);
        if self.paths.len() <= MAX_PATHS {
            return;
        }
        for path in std::mem::take(&mut self.paths) {
            // The walk of a folder reads what changed in it; a source itself
            // has no folder to stand for it.
            let folder = match path.parent() {
                Some(parent)
                    if !roots.contains(&path)
                        && roots.iter().any(|root| parent.starts_with(root)) =>
                {
                    parent.to_path_buf()
                }
                _ => path,
            };
            self.add_folder(folder);
            if self.folders.len() > MAX_FOLDERS {
                self.give_up_paths(Rescan::Collapsed);
                return;
            }
        }
    }

    fn add_folder(&mut self, folder: PathBuf) {
        if folder.ancestors().any(|above| self.folders.contains(above)) {
            return;
        }
        // The folders below one sort right after it.
        if self
            .folders
            .range(folder.clone()..)
            .next()
            .is_some_and(|next| next.starts_with(&folder))
        {
            self.folders.retain(|below| !below.starts_with(&folder));
        }
        self.folders.insert(folder);
    }

    fn give_up_paths(&mut self, cause: Rescan) {
        self.rescan = Some(cause);
        self.history_missed |= cause == Rescan::Overflowed;
        self.paths = HashSet::new();
        self.folders = BTreeSet::new();
    }
}

/// Whether the event tells no more of a rename than its pair, which carries
/// both names. `renaming` follows the renames from event to event.
fn repeats_rename(event: &notify::Event, roots: &[PathBuf], renaming: &mut Option<usize>) -> bool {
    let EventKind::Modify(ModifyKind::Name(mode)) = event.kind else {
        return false;
    };
    match (mode, event.tracker()) {
        // A watched folder that moved, told after the pair and under the name
        // it left, where it may be back by then. A source has no parent
        // watched to tell its move.
        (RenameMode::From, None) => !event.paths.iter().any(|path| roots.contains(path)),
        (RenameMode::From, cookie) => {
            *renaming = cookie;
            false
        }
        // The pair follows at once: heard first as a save, a deleted document's
        // row at this name would pass to the one that arrived.
        (RenameMode::To, cookie) => cookie.is_some() && cookie == *renaming,
        (RenameMode::Both, _) => {
            *renaming = None;
            false
        }
        _ => false,
    }
}

pub(super) fn observe_origin_batch(origin_writer: &origin::OriginWriter, batch: &WatchBatch) {
    if batch.origin_overflow {
        log::debug!("origin watcher batch exceeded limit; skipping origin heuristics");
        return;
    }
    for path in &batch.origin_paths {
        origin_writer.observe_recent_path(path);
    }
}

fn origin_paths_for_event(kind: EventKind, paths: &[PathBuf]) -> &[PathBuf] {
    match kind {
        EventKind::Create(CreateKind::Any | CreateKind::File | CreateKind::Other) => paths,
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => paths.get(1..2).unwrap_or(&[]),
        EventKind::Modify(ModifyKind::Name(
            RenameMode::Any | RenameMode::To | RenameMode::Other,
        )) => paths,
        _ => &[],
    }
}
