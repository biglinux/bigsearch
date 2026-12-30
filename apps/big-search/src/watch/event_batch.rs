//! What the inotify thread heard and the watcher loop has not taken yet: the
//! paths to reconcile, the downloads worth an origin lookup, and the events the
//! versions worker follows documents by. It is held in memory only; a stop
//! drains it before the daemon ends.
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
use std::time::{Duration, Instant};

/// Paths a batch holds before they collapse into their folders: a recursive copy
/// must not hold its whole tree in memory.
pub(super) const MAX_PATHS: usize = 16_384;
/// Folders a batch walks whole before it gives them up for a walk of the sources.
pub(super) const MAX_FOLDERS: usize = 256;
/// Events a batch keeps for the versions worker; past it a renamed document's
/// versions stay under its old path.
const MAX_HISTORY_EVENTS: usize = 16_384;
/// Changed files one batch looks up the origin of; past it, none is.
const MAX_ORIGIN_PATHS: usize = 256;
const MAX_DEPARTURES: usize = 16_384;
/// How long the writes to a file still open wait for its close or another event: a log
/// or a download in progress would have its row written at every [`super::DEBOUNCE`].
const OPEN_FILE_WAIT: Duration = Duration::from_secs(10);

/// Filled by the inotify thread and taken whole by the watcher loop.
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
    /// When `batch` is due, while all it heard is writes to files still open.
    open_files_due: Option<Instant>,
    /// The cookie of the last rename whose source name was heard, until the pair
    /// is. A batch may be taken in between.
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

    pub(super) fn hear(&self, watcher_result: notify::Result<notify::Event>) {
        let still_open = watcher_result
            .as_ref()
            .is_ok_and(|event| matches!(event.kind, EventKind::Modify(ModifyKind::Data(_))));
        self.add(still_open, |batch, renaming| match watcher_result {
            Ok(event) => batch.ingest(event, &self.roots, renaming),
            // A failed read of the kernel's queue loses what it held.
            Err(error) => {
                log::warn!("inotify read failed: {error}");
                batch.give_up_paths(Rescan::Overflowed);
            }
        });
    }

    /// The versions worker had no place for a file: have the catalogue offered again.
    pub(super) fn offer_history_again(&self) {
        self.add(false, |batch, _| batch.history_overflow = true);
    }

    fn add(&self, still_open: bool, change: impl FnOnce(&mut WatchBatch, &mut Option<usize>)) {
        let wakes = {
            let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
            let Waiting {
                batch,
                open_files_due,
                renaming,
            } = &mut *waiting;
            let first = batch.is_none();
            change(batch.get_or_insert_with(WatchBatch::new), renaming);
            if still_open {
                if first {
                    *open_files_due = Some(Instant::now() + OPEN_FILE_WAIT);
                }
                first
            } else {
                first | open_files_due.take().is_some()
            }
        };
        if wakes {
            // Fails only once the loop is gone, and the process with it.
            let _ = self.wake.send(WatchMessage::Heard);
        }
    }

    /// How long the batch may wait: `None` when it is empty or due at once.
    pub(super) fn open_files_wait(&self) -> Option<Duration> {
        let waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        waiting
            .open_files_due
            .map(|due| due.saturating_duration_since(Instant::now()))
    }

    pub(super) fn take(&self) -> Option<WatchBatch> {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.open_files_due = None;
        waiting.batch.take()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rescan {
    /// The kernel's queue overflowed, or reading it failed: events were lost.
    Overflowed,
    Collapsed,
}

pub(super) struct WatchBatch {
    pub(super) paths: HashSet<PathBuf>,
    /// Walked whole in place of the paths that passed [`MAX_PATHS`]; none lies
    /// below another.
    pub(super) folders: BTreeSet<PathBuf>,
    /// The sources are walked instead, and `paths` and `folders` stay empty.
    pub(super) rescan: Option<Rescan>,
    /// What had its tags or permissions changed, which shows in neither its size nor its
    /// time. At most [`MAX_PATHS`]: past it a file keeps the text it was read with.
    pub(super) attributes: HashSet<PathBuf>,
    /// What a rename took from its path, at most [`MAX_PATHS`]: past it the folder it left
    /// is walked whole. It may be back by the time the batch is applied.
    pub(super) moved: HashSet<PathBuf>,
    origin_paths: Vec<PathBuf>,
    origin_overflow: bool,
    /// What left its path, in the order heard, at most [`MAX_DEPARTURES`]: past it a
    /// record outlives its file.
    pub(super) origin_departures: Vec<origin::Departure>,
    /// Saves, renames and deletions in the order heard, which decides the document a
    /// name belongs to.
    pub(super) history_events: Vec<HistoryEvent>,
    /// The saves in `history_events` that no later move or deletion made stale, so
    /// each is told once. At most [`Self::HISTORY_LIMIT`].
    history_saves: HashSet<PathBuf>,
    /// A save was left out of `history_events`, so the catalogue is offered.
    pub(super) history_overflow: bool,
    /// A rename or a deletion went unheard or was left out of `history_events`.
    pub(super) history_missed: bool,
}

impl WatchBatch {
    pub(super) fn new() -> Self {
        Self {
            paths: HashSet::new(),
            folders: BTreeSet::new(),
            rescan: None,
            attributes: HashSet::new(),
            moved: HashSet::new(),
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
        if self.origin_overflow || !origin::settings().enabled {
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
        if !origin::settings().enabled {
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

    /// Most saves one batch tells; past it the catalogue is offered.
    pub(super) const HISTORY_LIMIT: usize = 512;

    /// Note what may have been saved, what left its path, and renames as pairs: the
    /// save that usually follows a rename replaces the inode, and only the source
    /// name then leads to the document's versions.
    fn add_history(&mut self, kind: EventKind, paths: &[PathBuf]) {
        if let EventKind::Modify(ModifyKind::Name(RenameMode::Both)) = kind
            && let (Some(from), Some(to)) = (paths.first(), paths.get(1))
        {
            // The pair repeats its source name. Another event may stand between the two,
            // which `History::note_rename` allows for.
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
        // A close after writing ends a save. Create and rename-to cover a file that
        // arrives already written, which is never closed here.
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
        // Most changes are not documents, and each would cost a clone and a send.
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
        if matches!(event.kind, EventKind::Modify(ModifyKind::Metadata(_)))
            && self.attributes.len() < MAX_PATHS
        {
            self.attributes.extend(event.paths.iter().cloned());
        }
        if matches!(
            event.kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::From))
        ) {
            for path in &event.paths {
                if self.moved.len() < MAX_PATHS {
                    self.moved.insert(path.clone());
                } else {
                    self.add_folder(folder_to_walk(path, roots));
                }
            }
        }
        for path in event.paths {
            self.add_path(path, roots);
        }
    }

    fn add_path(&mut self, path: PathBuf, roots: &[PathBuf]) {
        // Most batches hold no folder, so most events skip the walk up their path.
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
            self.add_folder(folder_to_walk(&path, roots));
        }
    }

    fn add_folder(&mut self, folder: PathBuf) {
        if self.rescan.is_some() || folder.ancestors().any(|above| self.folders.contains(above)) {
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
        if self.folders.len() > MAX_FOLDERS {
            self.give_up_paths(Rescan::Collapsed);
        }
    }

    fn give_up_paths(&mut self, cause: Rescan) {
        self.rescan = Some(cause);
        self.history_missed |= cause == Rescan::Overflowed;
        self.paths = HashSet::new();
        self.folders = BTreeSet::new();
    }
}

/// The folder whose walk reads what changed at `path`: the one that holds it, or a source
/// itself, which no other folder stands for.
fn folder_to_walk(path: &Path, roots: &[PathBuf]) -> PathBuf {
    match path.parent() {
        Some(parent)
            if !roots.iter().any(|root| root == path)
                && roots.iter().any(|root| parent.starts_with(root)) =>
        {
            parent.to_path_buf()
        }
        _ => path.to_path_buf(),
    }
}

/// Whether the event tells no more of a rename than its pair, which carries both
/// names.
fn repeats_rename(event: &notify::Event, roots: &[PathBuf], renaming: &mut Option<usize>) -> bool {
    let EventKind::Modify(ModifyKind::Name(mode)) = event.kind else {
        return false;
    };
    match (mode, event.tracker()) {
        // A watched folder that moved, told after the pair under the name it left,
        // where it may be back by then. A source has no parent watched to tell it.
        (RenameMode::From, None) => !event.paths.iter().any(|path| roots.contains(path)),
        (RenameMode::From, cookie) => {
            *renaming = cookie;
            false
        }
        // The pair follows at once: heard first as a save, a deleted document's row
        // at this name would pass to the one that arrived.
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
    origin_writer.observe_recent_paths(&batch.origin_paths);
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
