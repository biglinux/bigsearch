//! The versions worker: an idle-priority thread fed by the watcher, so a search
//! never waits for a version and a failure here never stops the watcher.
//!
//! [`run_worker`] holds each changed document in [`Pending`] until it has been
//! quiet, saves its version, and between saves keeps the store inside its budget
//! and gives space back. It takes the store's lock per step, so a request over
//! the socket never waits behind a batch.

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use super::disk::{
    FileIdentity, disk_capacity, low_disk_threshold, recovered_disk_target, shortfall,
};
use super::shared_history::identity_at;
use super::store::{BEHIND_LINK, Kept, all_rows, kept_at, park, path_after_rename};
use super::{Reason, SaveOutcome, SharedHistory};
use crate::epoch::now_secs;

/// How long versions outlive the document they were kept of.
const MISSING_GRACE_SECONDS: i64 = 7 * 24 * 60 * 60;

#[derive(Clone, Copy)]
enum AtKey {
    /// Its document, or a file the watcher heard arrive.
    Document,
    /// Another file, which arrived while nothing watched, or where the document
    /// was found gone or behind a link.
    Other,
    Nothing,
    /// Below a folder without permission or on a failing disk: the row stays as
    /// it was.
    Unreadable,
    /// A link on the way: the person moved the document, and the disk it is on
    /// may be unplugged.
    Link,
}

/// Check every row against the file at its key, as DESIGN.md, section 11,
/// describes: park one that another file took over unheard, count one whose file
/// is gone missing, and forget those missing past the grace period. The watcher
/// runs it before its first watch, so changes made while the service was stopped
/// are settled before any is heard; the worker runs it once an hour.
///
/// The store is not locked while the filesystem is asked about every document.
/// A row renamed or saved meanwhile no longer matches what was checked and
/// waits for the next sweep.
pub fn check_kept_paths(history: &SharedHistory) -> Result<()> {
    let (rows, started_at) = {
        let store = history.lock();
        let Some(conn) = &store.conn else {
            return Ok(());
        };
        (all_rows(conn)?, store.started_at)
    };
    let mut linked_folders: HashMap<PathBuf, bool> = HashMap::new();
    let checked: Vec<_> = rows
        .into_iter()
        .map(|(path, kept)| {
            let found = path.as_deref().map_or(AtKey::Nothing, |path| {
                at_key(Path::new(path), &kept, started_at, &mut linked_folders)
            });
            (path, kept, found)
        })
        .collect();

    let now = now_secs();
    let store = history.lock();
    let Some(conn) = &store.conn else {
        return Ok(());
    };
    let mut expired = Vec::new();
    for (path, kept, found) in checked {
        match found {
            AtKey::Other => park_if_unchanged(conn, &kept, path.as_deref())?,
            AtKey::Link => set_missing(conn, &kept, path.as_deref(), BEHIND_LINK)?,
            AtKey::Unreadable => {}
            AtKey::Document | AtKey::Nothing => {
                let exists = matches!(found, AtKey::Document);
                if note_presence(conn, &kept, path.as_deref(), exists, now)? {
                    expired.push(kept.id);
                }
            }
        }
    }
    store.erase_rows(conn, &expired)
}

fn at_key(
    path: &Path,
    kept: &Kept,
    started_at: i64,
    linked_folders: &mut HashMap<PathBuf, bool>,
) -> AtKey {
    let metadata = std::fs::symlink_metadata(path);
    if metadata.as_ref().is_ok_and(std::fs::Metadata::is_symlink)
        || is_below_link(path, linked_folders)
    {
        return AtKey::Link;
    }
    let Ok(metadata) = metadata else {
        return if is_gone(path) {
            AtKey::Nothing
        } else {
            AtKey::Unreadable
        };
    };
    let unheard = super::born(&metadata).is_some_and(|born| born < started_at);
    if (unheard || kept.missing_since.is_some()) && !kept.records(&metadata) {
        AtKey::Other
    } else {
        AtKey::Document
    }
}

/// Whether nothing is at `path`. A file that cannot be asked about is not gone.
fn is_gone(path: &Path) -> bool {
    match path.try_exists() {
        Ok(exists) => !exists,
        Err(error) => error.kind() == std::io::ErrorKind::NotADirectory,
    }
}

/// Whether a folder on the way to `path` is a link, one leading nowhere
/// included. A key was a real path when kept, so the link came later.
pub(super) fn is_below_link(path: &Path, linked_folders: &mut HashMap<PathBuf, bool>) -> bool {
    let Some(folder) = path.parent() else {
        return false;
    };
    *linked_folders
        .entry(folder.to_path_buf())
        .or_insert_with(|| folder.ancestors().any(Path::is_symlink))
}

fn park_if_unchanged(conn: &rusqlite::Connection, kept: &Kept, path: Option<&str>) -> Result<()> {
    if let Some(path) = path
        && is_unchanged(conn, kept, path)?
    {
        park(conn, kept.id)?;
    }
    Ok(())
}

fn is_unchanged(conn: &rusqlite::Connection, kept: &Kept, path: &str) -> Result<bool> {
    Ok(kept_at(conn, Path::new(path))?.is_some_and(|now_kept| now_kept == *kept))
}

fn set_missing(
    conn: &rusqlite::Connection,
    kept: &Kept,
    path: Option<&str>,
    since: i64,
) -> Result<()> {
    if let Some(path) = path
        && !is_unchanged(conn, kept, path)?
    {
        return Ok(());
    }
    if kept.missing_since != Some(since) {
        conn.execute(
            "UPDATE files SET missing_since = ?3
              WHERE id = ?1 AND current_path IS ?2 AND missing_since IS ?4",
            params![kept.id, path, since, kept.missing_since],
        )?;
    }
    Ok(())
}

/// Record whether the row's document exists: one back in place stops counting as
/// missing, one just gone starts its grace period. True when the grace period
/// has run out and the row is unchanged.
fn note_presence(
    conn: &rusqlite::Connection,
    kept: &Kept,
    path: Option<&str>,
    exists: bool,
    now: i64,
) -> Result<bool> {
    let id = kept.id;
    match (exists, kept.missing_since) {
        (true, Some(_)) => {
            conn.execute(
                "UPDATE files SET missing_since = NULL WHERE id = ?1 AND current_path IS ?2",
                params![id, path],
            )?;
        }
        (false, None | Some(BEHIND_LINK)) => set_missing(conn, kept, path, now)?,
        (false, Some(since)) if now - since > MISSING_GRACE_SECONDS => {
            let unchanged: Option<i64> = conn
                .query_row(
                    "SELECT id FROM files
                      WHERE id = ?1 AND current_path IS ?2 AND missing_since = ?3",
                    params![id, path, since],
                    |row| row.get(0),
                )
                .optional()?;
            return Ok(unchanged.is_some());
        }
        _ => {}
    }
    Ok(false)
}

pub(crate) struct Due {
    path: PathBuf,
    /// Further tries if found busy, or gone unheard.
    retries: u32,
    /// The file that was at the path when the wait began, if any.
    file: Option<FileIdentity>,
}

impl Due {
    /// Whether the file saved is not at the path any more, though nothing was
    /// heard: its rename, its deletion or the save that replaced it is heard next.
    fn has_left(&self) -> bool {
        self.file.is_some() && file_at(&self.path) != self.file
    }
}

struct Wait {
    until: std::time::Instant,
    retries: u32,
    file: Option<FileIdentity>,
    /// What was heard leaving since: the document or a folder above it.
    left: Option<PathBuf>,
}

impl Wait {
    /// The document waited for at `path`, none once it was heard leaving,
    /// unless its file is back.
    fn into_due(self, path: PathBuf) -> Option<Due> {
        let is_back = || self.file.is_some() && file_at(&path) == self.file;
        (self.left.is_none() || is_back()).then_some(Due {
            path,
            retries: self.retries,
            file: self.file,
        })
    }
}

fn file_at(path: &Path) -> Option<FileIdentity> {
    identity_at(path).ok().flatten()
}

/// The documents waiting for their version, and until when.
pub(crate) struct Pending {
    /// In path order, so that a folder's documents are found together.
    deadlines: BTreeMap<PathBuf, Wait>,
    /// A file was turned away since `run_worker` last asked for them again.
    refused: bool,
    limit: usize,
}

impl Pending {
    /// Most files waiting at once, or unpacking an archive would grow the map
    /// with it.
    const LIMIT: usize = 4096;

    pub fn new() -> Self {
        Self {
            deadlines: BTreeMap::new(),
            refused: false,
            limit: Self::LIMIT,
        }
    }

    /// Note a change, pushing the file's deadline forward: the autosaves of an
    /// editor make one version, written once the file has been quiet.
    pub fn note(&mut self, path: PathBuf, wait: std::time::Duration) {
        self.wait_until(path, std::time::Instant::now() + wait);
    }

    fn wait_until(&mut self, path: PathBuf, until: std::time::Instant) {
        if self.deadlines.len() >= self.limit && !self.deadlines.contains_key(&path) {
            self.refused = true;
            return;
        }
        let wait = Wait {
            until,
            retries: BUSY_RETRIES,
            file: file_at(&path),
            left: None,
        };
        self.deadlines.insert(path, wait);
    }

    fn retry(&mut self, document: Due) {
        let Some(retries) = document.retries.checked_sub(1) else {
            log::warn!(
                "no version of {}: it stayed busy or away",
                document.path.display()
            );
            return;
        };
        let wait = Wait {
            until: std::time::Instant::now() + QUIET_PERIOD,
            retries,
            file: document.file,
            left: None,
        };
        self.deadlines.insert(document.path, wait);
    }

    /// Give up what waits at `left` or below it, unless its rename is heard before
    /// the deadline: a file there by then would be another one that arrived since.
    fn note_gone(&mut self, left: &Path) {
        for (_, wait) in self
            .deadlines
            .range_mut::<Path, _>((Bound::Included(left), Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(left))
        {
            wait.left.get_or_insert_with(|| left.to_path_buf());
        }
    }

    /// Move what waits at `from` or below it to its path after the rename, with
    /// its deadline. Returns the deadline of the document renamed itself.
    fn follow_rename(&mut self, from: &Path, to: &Path) -> Option<std::time::Instant> {
        let below: Vec<PathBuf> = self
            .deadlines
            .range::<Path, _>((Bound::Included(from), Bound::Unbounded))
            .map(|(path, _)| path)
            .take_while(|path| path.starts_with(from))
            .cloned()
            .collect();
        let mut renamed = None;
        for path in below {
            let (Some(mut wait), Some(moved)) = (
                self.deadlines.remove(&path),
                path_after_rename(&path, from, to),
            ) else {
                continue;
            };
            // A document deleted before its folder moved did not arrive with it.
            if wait.left.take().is_none_or(|left| left == from) && super::may_be_a_document(&moved)
            {
                if path == from {
                    renamed = Some(wait.until);
                }
                // Another file may have had the old name when the save was heard.
                wait.file = file_at(&moved).or(wait.file);
                self.deadlines.insert(moved, wait);
            }
        }
        renamed
    }

    /// Whether a page of the catalogue fits beside the saves heard meanwhile.
    fn has_room(&self) -> bool {
        self.deadlines.len() < self.limit / 2
    }

    fn next_due(&self) -> Option<std::time::Instant> {
        self.deadlines.values().map(|wait| wait.until).min()
    }

    /// Documents due, oldest first. Each is removed as the iterator yields it, so
    /// a batch that runs out of time leaves the rest queued.
    pub fn due(&mut self) -> impl Iterator<Item = Due> + '_ {
        let now = std::time::Instant::now();
        let mut due: Vec<_> = self
            .deadlines
            .iter()
            .filter(|(_, wait)| wait.until <= now)
            .map(|(path, wait)| (path.clone(), wait.until))
            .collect();
        due.sort_unstable_by(|(left_path, left_deadline), (right_path, right_deadline)| {
            left_deadline
                .cmp(right_deadline)
                .then_with(|| left_path.cmp(right_path))
        });
        due.into_iter()
            .filter_map(|(path, _)| self.deadlines.remove(&path)?.into_due(path))
    }

    /// Everything still waiting, latest deadline first: the saves just heard come
    /// before what the pass over the catalogue queued. No event follows, so
    /// another file at a path counts as its document saved again.
    fn into_latest_first(self) -> impl Iterator<Item = Due> {
        let mut waiting: Vec<_> = self.deadlines.into_iter().collect();
        waiting.sort_unstable_by_key(|(_, wait)| std::cmp::Reverse(wait.until));
        waiting
            .into_iter()
            .filter_map(|(path, wait)| wait.into_due(path))
            .map(|document| Due {
                file: None,
                ..document
            })
    }
}

impl Default for Pending {
    fn default() -> Self {
        Self::new()
    }
}

pub enum HistoryEvent {
    Changed(PathBuf),
    /// Both names of a rename, which the kernel reports in one event.
    Renamed(PathBuf, PathBuf),
    /// What was at this path, a document or a folder of them, was heard at this
    /// time to be deleted or moved out of the watched folders.
    Gone(PathBuf, std::time::Instant),
    Missed,
    /// A page of the catalogue's documents with the `(mtime, size)` it holds, for
    /// the changes no event reported.
    Catalogued(Vec<(PathBuf, i64, u64)>),
}

/// How long a document has to be quiet before its version is written: long
/// enough for the repeated writes of an autosave to make one version, short
/// enough that a person who saves and looks at once finds it.
const QUIET_PERIOD: std::time::Duration = std::time::Duration::from_secs(3);
/// Further tries for a document found busy or gone unheard, a quiet period
/// apart. Together they last a minute, past the 45 seconds a program may keep a
/// lease the kernel asks back (`/proc/sys/fs/lease-break-time`).
const BUSY_RETRIES: u32 = 20;
/// How often, at most, the worker looks at the disk's space and the budget. With
/// nothing saved or changed since, it sleeps until an event instead.
const HOUSEKEEPING: std::time::Duration = std::time::Duration::from_secs(60);
/// How often the store checks that its documents are still there, which asks the
/// filesystem about every one of them.
const MISSING_SWEEP: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// Rest between bursts while files are still due: twice [`WORK_BUDGET`], so the
/// worker is busy about a third of the time.
const BACKLOG_PAUSE: std::time::Duration = std::time::Duration::from_millis(400);

/// How long the worker saves versions before yielding. A count would not bound
/// it: a clone costs by extent, and one fragmented document can cost more than
/// ten small ones.
const WORK_BUDGET: std::time::Duration = std::time::Duration::from_millis(200);

/// Versions dropped per hold of the store's lock: a request over the socket
/// waits for one batch of this idle-priority thread at most.
const DROP_BATCH: usize = 16;

fn drop_in_batches(history: &SharedHistory, versions: &[(i64, String)]) -> Result<()> {
    for batch in versions.chunks(DROP_BATCH) {
        history.lock().drop_versions(batch)?;
    }
    Ok(())
}

/// Keep the store inside its budget: first no document may hold more than its
/// share, then the oldest versions go.
fn enforce_budget(history: &SharedHistory) -> Result<()> {
    let hogs = history.lock().budget_hogs()?;
    drop_in_batches(history, &hogs)?;
    let oldest = history.lock().over_budget()?;
    drop_in_batches(history, &oldest)
}

/// Stop keeping versions when the disk is nearly full, and drop old ones until
/// it is not: the blocks they hold would not come back when a person deletes
/// files to make room.
fn watch_free_space(history: &SharedHistory) -> Result<()> {
    if history.lock().conn.is_none() {
        return Ok(());
    }
    let Ok(capacity) = disk_capacity(&crate::paths::data_dir()) else {
        return Ok(());
    };
    let (paused, cost) = {
        let store = history.lock();
        (store.paused_for_space, store.total_bytes()?)
    };
    // Once paused, the store waits for the recovered target.
    let resume_at = if paused {
        recovered_disk_target(cost)
    } else {
        low_disk_threshold(cost)
    };
    if capacity.available_bytes >= resume_at {
        history.lock().paused_for_space = false;
        return Ok(());
    }
    history.lock().paused_for_space = true;
    log::info!("little disk space left: giving kept versions back");
    if give_space_back(history, capacity.available_bytes, cost)? {
        history.lock().paused_for_space = false;
    }
    Ok(())
}

/// Drop the oldest versions until free space is back at the recovered target.
/// Returns whether it got there.
fn give_space_back(history: &SharedHistory, mut available: u64, cost: u64) -> Result<bool> {
    let mut missing = shortfall(available, cost);
    while missing > 0 {
        // A version frees only the blocks it does not share with the live file,
        // so the disk is measured again after each round.
        let dropped = history.lock().oldest_versions_totaling(missing)?;
        if dropped.is_empty() {
            break;
        }
        drop_in_batches(history, &dropped)?;
        let Ok(now) = disk_capacity(&crate::paths::data_dir()) else {
            break;
        };
        if now.available_bytes <= available {
            break; // nothing came back; stop rather than spin
        }
        available = now.available_bytes;
        missing = shortfall(available, history.lock().total_bytes()?);
    }
    Ok(missing == 0)
}

/// Run the versions worker until the sender goes away, then save what still
/// waits, for at most `WORK_BUDGET`: no later start would find a document
/// saved within `QUIET_PERIOD` of a stop.
///
/// `has_room` is raised while the worker can take a page of the catalogue.
/// `offer_again` is called once there is room after a file was turned away.
pub fn run_worker(
    history: &SharedHistory,
    events: std::sync::mpsc::Receiver<HistoryEvent>,
    has_room: &AtomicBool,
    offer_again: impl Fn(),
) {
    crate::throttle::lower_priority();
    run_step(|| tidy_store(history));
    let mut pending = Pending::new();
    let mut next_housekeeping = std::time::Instant::now() + HOUSEKEEPING;
    let mut next_missing_sweep = std::time::Instant::now() + MISSING_SWEEP;
    // The first housekeeping needs no event: the disk may have filled while the
    // service was stopped.
    let mut housekeeping_owed = true;

    loop {
        let received = next_event(&events, &pending, housekeeping_owed, next_housekeeping);
        if received.is_ok() {
            housekeeping_owed = true;
        }
        let event = match received {
            Ok(event) => Some(event),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        run_step(|| {
            if let Some(event) = event {
                queue_event(history, &mut pending, event);
            }
            let (kept_any, again) = save_versions(history, pending.due());
            housekeeping_owed |= kept_any;
            for document in again {
                pending.retry(document);
            }
            if housekeeping_owed && std::time::Instant::now() >= next_housekeeping {
                housekeeping_owed = false;
                next_housekeeping = std::time::Instant::now() + HOUSEKEEPING;
                keep_house(history, &mut next_missing_sweep);
            }
        });
        if pending.has_room() {
            has_room.store(true, Ordering::Relaxed);
            if std::mem::take(&mut pending.refused) {
                offer_again();
            }
        }
    }
    run_step(|| {
        save_versions(history, pending.into_latest_first());
    });
}

/// Run one step of the worker. A panic costs that step alone: the store's lock
/// outlives it ([`SharedHistory::lock`]), and a document leaves [`Pending`]
/// before its save begins, so it is not tried again.
fn run_step(step: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(step)).is_err() {
        log::error!("a step of the versions worker panicked; the worker carries on");
    }
}

fn tidy_store(history: &SharedHistory) {
    let swept = history.lock().sweep_orphans();
    if let Err(error) = swept {
        log::warn!("could not tidy the versions store: {error:#}");
    }
}

/// Wait for the next event, or until a document or the housekeeping is due.
/// Documents already due wait [`BACKLOG_PAUSE`].
fn next_event(
    events: &std::sync::mpsc::Receiver<HistoryEvent>,
    pending: &Pending,
    housekeeping_owed: bool,
    next_housekeeping: std::time::Instant,
) -> Result<HistoryEvent, std::sync::mpsc::RecvTimeoutError> {
    if let Some(due) = pending.next_due() {
        let until_due = due.saturating_duration_since(std::time::Instant::now());
        events.recv_timeout(until_due.max(BACKLOG_PAUSE))
    } else if housekeeping_owed {
        events.recv_timeout(next_housekeeping.saturating_duration_since(std::time::Instant::now()))
    } else {
        events
            .recv()
            .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)
    }
}

fn queue_event(history: &SharedHistory, pending: &mut Pending, event: HistoryEvent) {
    match event {
        HistoryEvent::Changed(path) => {
            note_change(history, &path);
            pending.note(path, QUIET_PERIOD);
        }
        HistoryEvent::Renamed(from, to) => {
            let due = pending.follow_rename(&from, &to);
            let noted = history.note_rename(&from, &to);
            if let Err(error) = noted {
                log::debug!("could not follow a rename: {error:#}");
            }
            if super::may_be_a_document(&to) {
                note_change(history, &to);
                match due {
                    Some(due) => pending.wait_until(to, due),
                    None => pending.note(to, QUIET_PERIOD),
                }
            }
        }
        HistoryEvent::Gone(path, heard) => {
            pending.note_gone(&path);
            let noted = history.lock().note_gone(&path, heard);
            if let Err(error) = noted {
                log::warn!(
                    "could not note the deletion of {}: {error:#}",
                    path.display()
                );
            }
        }
        HistoryEvent::Missed => sweep_missing(history),
        // What no event reported: the queue overflowed, the service was paused,
        // or the save came while it was stopped.
        HistoryEvent::Catalogued(entries) => {
            let unkept = history.lock().unkept(entries);
            for path in unkept {
                pending.note(path, std::time::Duration::ZERO);
            }
        }
    }
}

/// [`SharedHistory::note_change`] at once instead of when the version is due: a
/// stop before then would leave the row recording a file the next start takes
/// for one that arrived while nothing watched.
fn note_change(history: &SharedHistory, path: &Path) {
    let noted = history.note_change(path);
    if let Err(error) = noted {
        log::warn!("could not note a change of {}: {error:#}", path.display());
    }
}

/// Save a version of each document, for at most [`WORK_BUDGET`]. Returns whether
/// one was kept, and the documents to try again.
fn save_versions(
    history: &SharedHistory,
    mut documents: impl Iterator<Item = Due>,
) -> (bool, Vec<Due>) {
    let mut kept_any = false;
    let mut again = Vec::new();
    let until = std::time::Instant::now() + WORK_BUDGET;
    while std::time::Instant::now() < until {
        let Some(document) = documents.next() else {
            break;
        };
        if document.has_left() {
            again.push(document);
            continue;
        }
        let path = &document.path;
        match history.save_version(path, Reason::Saved) {
            Ok(SaveOutcome::Kept) => {
                log::debug!("kept a version of {}", path.display());
                kept_any = true;
            }
            Ok(SaveOutcome::NotKept) => {}
            Ok(SaveOutcome::Busy) => again.push(document),
            Err(error) => log::warn!("no version of {}: {error:#}", path.display()),
        }
    }
    (kept_any, again)
}

/// One housekeeping turn: free space, the budget and, once per
/// [`MISSING_SWEEP`], documents gone missing.
fn keep_house(history: &SharedHistory, next_missing_sweep: &mut std::time::Instant) {
    if let Err(error) = watch_free_space(history) {
        log::warn!("could not check the free space: {error:#}");
    }
    let unchecked = std::mem::take(&mut history.lock().budget_unchecked);
    if unchecked && let Err(error) = enforce_budget(history) {
        history.lock().budget_unchecked = true;
        log::warn!("could not keep versions inside the budget: {error:#}");
    }
    if std::time::Instant::now() >= *next_missing_sweep {
        *next_missing_sweep = std::time::Instant::now() + MISSING_SWEEP;
        sweep_missing(history);
    }
}

fn sweep_missing(history: &SharedHistory) {
    if let Err(error) = check_kept_paths(history) {
        log::warn!("could not check the kept documents: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;
    use crate::history::store::open_store;
    use crate::history::tests::store_with;

    fn turned_off() -> SharedHistory {
        SharedHistory::new(crate::history::History::open(
            &big_search_config::FileHistory {
                enabled: false,
                ..Default::default()
            },
        ))
    }

    fn due_paths(pending: &mut Pending) -> Vec<PathBuf> {
        pending.due().map(|document| document.path).collect()
    }

    /// A file that took the name since is another document.
    #[test]
    fn departure_drops_due_saves() {
        let history = turned_off();
        let mut pending = Pending::new();
        // A folder's own name is due too when it reads as a document's.
        for path in [
            "/d/a.odt",
            "/d/folder/b.odt",
            "/d/c.odt",
            "/d/notes.md",
            "/d/notes.md/e.odt",
            "/d/old.md/sub/f.odt",
            "/d/old.md-kept.odt",
            "/d/kept.odt",
        ] {
            pending.note(PathBuf::from(path), std::time::Duration::ZERO);
        }
        for left in ["/d/a.odt", "/d/folder", "/d/notes.md", "/d/old.md"] {
            let event = HistoryEvent::Gone(PathBuf::from(left), std::time::Instant::now());
            queue_event(&history, &mut pending, event);
        }
        let renamed = HistoryEvent::Renamed("/d/c.odt".into(), "/d/.c.odt-delete-1".into());
        queue_event(&history, &mut pending, renamed);
        let mut due = due_paths(&mut pending);
        due.sort();
        assert_eq!(
            due,
            [
                PathBuf::from("/d/kept.odt"),
                PathBuf::from("/d/old.md-kept.odt")
            ]
        );
    }

    #[test]
    fn rename_carries_due_saves() {
        let history = turned_off();
        let renamed = |from: &str, to: &str| HistoryEvent::Renamed(from.into(), to.into());
        let gone = |path: &str| HistoryEvent::Gone(path.into(), std::time::Instant::now());
        for (saved, heard, expected) in [
            ("/d/a.odt", vec![renamed("/d", "/e")], Some("/e/a.odt")),
            ("/d/s/a.odt", vec![renamed("/d", "/e")], Some("/e/s/a.odt")),
            (
                "/d/a.odt",
                vec![gone("/d"), renamed("/d", "/e")],
                Some("/e/a.odt"),
            ),
            (
                "/d/a.odt",
                vec![renamed("/d", "/e"), renamed("/e", "/d")],
                Some("/d/a.odt"),
            ),
            (
                "/d/a.odt",
                vec![renamed("/d/a.odt", "/d/b.odt")],
                Some("/d/b.odt"),
            ),
            ("/d/a.odt", vec![renamed("/d/a.odt", "/d/a.pdf")], None),
            (
                "/d/a.odt",
                vec![gone("/d/a.odt"), renamed("/d", "/e")],
                None,
            ),
        ] {
            let mut pending = Pending::new();
            pending.note(saved.into(), std::time::Duration::from_millis(1));
            let due = pending.next_due();
            for event in heard {
                queue_event(&history, &mut pending, event);
            }
            assert_eq!(pending.next_due(), expected.and(due), "{saved}");
            std::thread::sleep(std::time::Duration::from_millis(1));
            let expected: Vec<PathBuf> = expected.map(PathBuf::from).into_iter().collect();
            assert_eq!(due_paths(&mut pending), expected, "{saved}");
        }
    }

    /// At a stop, after which nothing is heard, what is at the path is kept.
    #[test]
    fn unheard_rename_holds_due_save() {
        let dir = crate::test_env::scratch_dir("bs-history-unheard-rename");
        let at = |name: &str| dir.join(name);
        let write = |name: &str| std::fs::write(at(name), name).unwrap();
        let history = turned_off();
        let mut pending = Pending::new();
        write("a.odt");
        write("other.odt");
        pending.note(at("a.odt"), std::time::Duration::ZERO);
        std::fs::rename(at("a.odt"), at("b.odt")).unwrap();
        for name_taken in [false, true] {
            if name_taken {
                std::fs::rename(at("other.odt"), at("a.odt")).unwrap();
            }
            let (_, held) = save_versions(&history, pending.due());
            assert_eq!(held.len(), 1, "name taken: {name_taken}");
            for document in held {
                pending.retry(document);
            }
            let wait = pending.deadlines.get_mut(&at("a.odt")).unwrap();
            wait.until = std::time::Instant::now();
        }
        let renamed = HistoryEvent::Renamed(at("a.odt"), at("b.odt"));
        queue_event(&history, &mut pending, renamed);
        let due: Vec<Due> = pending.due().collect();
        assert_eq!(due.len(), 1);
        assert!(due[0].path == at("b.odt") && !due[0].has_left());

        pending.note(at("a.odt"), std::time::Duration::ZERO);
        std::fs::rename(at("b.odt"), at("a.odt")).unwrap();
        let (_, held) = save_versions(&history, pending.into_latest_first());
        assert!(held.is_empty());
    }

    /// The save is heard once another folder already has the name.
    #[test]
    fn late_save_follows_its_folder() {
        let dir = crate::test_env::scratch_dir("bs-history-late-save");
        let at = |name: &str| dir.join(name);
        for folder in ["d", "other"] {
            std::fs::create_dir(at(folder)).unwrap();
            std::fs::write(at(folder).join("a.odt"), folder).unwrap();
        }
        std::fs::rename(at("d"), at("e")).unwrap();
        std::fs::rename(at("other"), at("d")).unwrap();
        let mut pending = Pending::new();
        pending.note(at("d/a.odt"), std::time::Duration::ZERO);
        pending.follow_rename(&at("d"), &at("e"));
        let due: Vec<Due> = pending.due().collect();
        assert_eq!(due.len(), 1);
        assert!(due[0].path == at("e/a.odt") && !due[0].has_left());
    }

    /// A document moved out of the watched folders and in again before its save is
    /// due still gets that version.
    #[test]
    fn returned_document_keeps_due_save() {
        let dir = crate::test_env::scratch_dir("bs-history-returned");
        let document = dir.join("a.odt");
        for (replaced, due) in [(false, 1), (true, 0)] {
            std::fs::write(&document, "a").unwrap();
            let mut pending = Pending::new();
            pending.note(document.clone(), std::time::Duration::ZERO);
            pending.note_gone(&dir);
            if replaced {
                std::fs::write(dir.join("b.odt"), "b").unwrap();
                std::fs::rename(dir.join("b.odt"), &document).unwrap();
            }
            assert_eq!(pending.due().count(), due, "replaced: {replaced}");
        }
    }

    #[test]
    fn missing_documents_expire_after_the_grace() {
        let dir = crate::test_env::scratch_dir("bs-history-missing");
        let present = dir.join("present.md");
        std::fs::write(&present, b"x").unwrap();
        let ino = std::fs::metadata(&present).unwrap().ino().cast_signed();
        let conn = open_store(&dir.join("history.sqlite")).unwrap();
        let long_ago = now_secs() - MISSING_GRACE_SECONDS - 1;
        for (id, path, missing_since) in [
            (
                1,
                Some(present.to_string_lossy().into_owned()),
                Some(long_ago),
            ),
            (2, Some("/gone/old.md".to_string()), Some(long_ago)),
            (3, Some("/gone/new.md".to_string()), None),
            (4, None, Some(long_ago)),
            (5, None, Some(now_secs())),
        ] {
            conn.execute(
                "INSERT INTO files(id, current_path, ino, created_at, missing_since)
                 VALUES (?1, ?2, ?3, 0, ?4)",
                params![id, path, ino, missing_since],
            )
            .unwrap();
        }
        let history = SharedHistory::new(store_with(conn, &dir));
        check_kept_paths(&history).unwrap();

        let store = history.lock();
        let rows: Vec<(i64, Option<i64>)> = store
            .conn
            .as_ref()
            .unwrap()
            .prepare("SELECT id, missing_since FROM files ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0], (1, None));
        assert!(rows[1].0 == 3 && rows[1].1.is_some(), "{rows:?}");
        assert_eq!(rows[2].0, 5, "{rows:?}");
    }

    /// Rows recording `real/own.odt`: at its key, at `real/other.odt`, at
    /// `alias/own.odt` through a link to `real`, and at a key with no file.
    fn rows_of_own(name: &str) -> (crate::test_env::ScratchDir, SharedHistory) {
        let dir = crate::test_env::scratch_dir(name);
        std::fs::create_dir(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("alias")).unwrap();
        let (own, other) = (dir.join("real/own.odt"), dir.join("real/other.odt"));
        std::fs::write(&own, b"own").unwrap();
        std::fs::write(&other, b"other").unwrap();
        let metadata = std::fs::metadata(&own).unwrap();
        let conn = open_store(&dir.join("history.sqlite")).unwrap();
        for (id, key) in [
            (1, own),
            (2, other),
            (3, dir.join("alias/own.odt")),
            (4, dir.join("real/gone.odt")),
        ] {
            conn.execute(
                "INSERT INTO files(id, current_path, ino, born, created_at)
                 VALUES (?1, ?2, ?3, ?4, 0)",
                params![
                    id,
                    key.to_str().unwrap(),
                    metadata.ino().cast_signed(),
                    crate::history::born(&metadata)
                ],
            )
            .unwrap();
        }
        let history = SharedHistory::new(store_with(conn, &dir));
        (dir, history)
    }

    fn row_states(history: &SharedHistory) -> Vec<(i64, bool, bool)> {
        history
            .lock()
            .conn
            .as_ref()
            .unwrap()
            .prepare(
                "SELECT id, parked_from IS NOT NULL, missing_since IS NOT NULL
                   FROM files ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn kept_paths_checked_after_start() {
        let (_dir, history) = rows_of_own("bs-history-kept-after-start");
        history.lock().started_at = i64::MAX;
        check_kept_paths(&history).unwrap();
        assert_eq!(
            row_states(&history),
            [
                (1, false, false),
                (2, true, true),
                (3, false, true),
                (4, false, true)
            ]
        );
    }

    /// The disk of a folder moved behind a link may be unplugged, so its versions
    /// expire only a grace period after the link is removed or the row is parked.
    #[test]
    fn versions_behind_link_kept() {
        let (dir, history) = rows_of_own("bs-history-behind-link");
        history.lock().started_at = i64::MAX;
        let execute = |sql: &str| {
            let store = history.lock();
            store.conn.as_ref().unwrap().execute(sql, []).unwrap();
        };
        let missing_since = || -> i64 {
            check_kept_paths(&history).unwrap();
            let store = history.lock();
            let sql = "SELECT missing_since FROM files WHERE id = 3";
            let conn = store.conn.as_ref().unwrap();
            conn.query_row(sql, [], |row| row.get(0)).unwrap()
        };
        let started = now_secs();
        execute("UPDATE files SET missing_since = 1 WHERE id = 3");
        assert_eq!(missing_since(), BEHIND_LINK);
        std::fs::rename(dir.join("real"), dir.join("unplugged")).unwrap();
        assert_eq!(missing_since(), BEHIND_LINK);
        std::fs::remove_file(dir.join("alias")).unwrap();
        assert!((started..=now_secs()).contains(&missing_since()));

        execute(&format!(
            "UPDATE files SET missing_since = {BEHIND_LINK} WHERE id = 3"
        ));
        park(history.lock().conn.as_ref().unwrap(), 3).unwrap();
        assert!((started..=now_secs()).contains(&missing_since()));
    }

    /// A document taken for a deleted one would lose its versions.
    #[test]
    fn unreadable_document_kept() {
        let dir = crate::test_env::scratch_dir("bs-history-unreadable");
        let file = dir.join("a.odt");
        std::fs::write(&file, "a").unwrap();
        assert!(!is_gone(&file));
        assert!(is_gone(&dir.join("b.odt")));
        assert!(is_gone(&file.join("below")));
        let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(&dir, mode(0o000)).unwrap();
        let gone = is_gone(&file);
        std::fs::set_permissions(&dir, mode(0o700)).unwrap();
        assert!(!gone);
    }

    #[test]
    fn unreadable_folder_keeps_mark() {
        if crate::test_env::runs_as_root() {
            return;
        }
        let (dir, history) = rows_of_own("bs-history-unreadable-mark");
        let conn = open_store(&dir.join("history.sqlite")).unwrap();
        let mark = "UPDATE files SET missing_since = ?1";
        conn.execute(mark, params![now_secs()]).unwrap();
        let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(dir.join("real"), mode(0o000)).unwrap();
        let checked = check_kept_paths(&history);
        std::fs::set_permissions(dir.join("real"), mode(0o700)).unwrap();
        checked.unwrap();
        assert_eq!(row_states(&history)[0], (1, false, true));
    }

    /// A file born during the run is left to the change the watcher hears.
    #[test]
    fn kept_paths_born_during_run() {
        let (_dir, history) = rows_of_own("bs-history-kept-during-run");
        check_kept_paths(&history).unwrap();
        assert_eq!(
            row_states(&history),
            [
                (1, false, false),
                (2, false, false),
                (3, false, true),
                (4, false, true)
            ]
        );
    }

    /// The file that arrived gets none of the gone document's versions, and a
    /// document back in place takes up its own.
    #[test]
    fn sweep_before_arrival_is_heard() {
        let (dir, history) = rows_of_own("bs-history-sweep-before-heard");
        let conn = open_store(&dir.join("history.sqlite")).unwrap();
        let mark = "UPDATE files SET missing_since = ?1";
        conn.execute(mark, params![now_secs()]).unwrap();
        check_kept_paths(&history).unwrap();
        for name in ["own.odt", "other.odt"] {
            history.note_change(&dir.join("real").join(name)).unwrap();
        }
        assert_eq!(
            row_states(&history),
            [
                (1, false, false),
                (2, true, true),
                (3, false, true),
                (4, false, true)
            ]
        );
    }

    #[test]
    fn store_outlives_panic_under_lock() {
        let dir = crate::test_env::scratch_dir("bs-history-poisoned");
        let conn = open_store(&dir.join("history.sqlite")).unwrap();
        let history = SharedHistory::new(store_with(conn, &dir));
        let held = history.clone();
        let panicked = std::thread::spawn(move || {
            let _store = held.lock();
            panic!("a step panicked holding the store");
        })
        .join();
        assert!(panicked.is_err());
        check_kept_paths(&history).unwrap();
        assert!(history.versions(&[dir.join("a.odt")]).unwrap().is_empty());
    }

    #[test]
    fn worker_outlives_panicking_step() {
        let dir = crate::test_env::scratch_dir("bs-history-step-panic");
        let conn = open_store(&dir.join("history.sqlite")).unwrap();
        let history = SharedHistory::new(store_with(conn, &dir));
        run_step(|| {
            let _store = history.lock();
            panic!("a step panicked holding the store");
        });
        let mut swept = false;
        run_step(|| {
            check_kept_paths(&history).unwrap();
            swept = true;
        });
        assert!(swept);
    }

    #[test]
    fn refused_file_offered_again() {
        let _lock = crate::test_env::env_lock();
        // At idle priority the test would wait for every other process of a busy host.
        let _priority = crate::test_env::EnvVarGuard::set("BIG_SEARCH_KEEP_PRIORITY", "1");
        let dir = crate::test_env::scratch_dir("bs-history-full-queue");
        let conn = open_store(&dir.join("history.sqlite")).unwrap();
        let history = SharedHistory::new(store_with(conn, &dir));
        for (files, offers) in [(Pending::LIMIT, 0), (Pending::LIMIT + 1, 1)] {
            let (tx, rx) = std::sync::mpsc::channel();
            let page = (0..files).map(|n| (dir.join(format!("{n}.odt")), 1, 1));
            tx.send(HistoryEvent::Catalogued(page.collect())).unwrap();
            let has_room = AtomicBool::new(false);
            let offered = std::cell::Cell::new(0);
            // The worker ends with its sender, dropped once a turn has run.
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !has_room.load(Ordering::Relaxed) {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    std::thread::sleep(BACKLOG_PAUSE);
                    drop(tx);
                });
                run_worker(&history, rx, &has_room, || offered.set(offered.get() + 1));
            });
            assert_eq!(offered.get(), offers, "{files} files");
        }
    }

    #[test]
    fn busy_document_given_up() {
        let mut pending = Pending::new();
        pending.note("a".into(), std::time::Duration::ZERO);
        for _ in 0..BUSY_RETRIES {
            let document = pending.due().next().unwrap();
            pending.retry(document);
            assert_eq!(pending.due().count(), 0, "tried again at once");
            let wait = pending.deadlines.get_mut(Path::new("a")).unwrap();
            wait.until = std::time::Instant::now();
        }
        let document = pending.due().next().unwrap();
        pending.retry(document);
        assert!(pending.deadlines.is_empty());
    }

    /// The lease holds up the worker's read of the ignore file.
    #[test]
    fn leased_gitignore_leaves_store_free() {
        let dir = crate::test_env::scratch_dir("bs-history-leased-gitignore");
        std::fs::create_dir(dir.join(".git")).unwrap();
        let (rules, note) = (dir.join(".gitignore"), dir.join("a.odt"));
        std::fs::write(&rules, "*.odt\n").unwrap();
        std::fs::write(&note, "draft").unwrap();
        let mut store = store_with(open_store(&dir.join("history.sqlite")).unwrap(), &dir);
        store.git.respect_gitignore = true;
        let history = SharedHistory::new(store);
        let mut holder = crate::test_env::hold_write_lease(&rules);
        std::thread::scope(|scope| {
            let saving = scope.spawn(|| history.save_version(&note, Reason::Saved));
            std::thread::sleep(std::time::Duration::from_millis(500));
            let store_free = history.0.try_lock().is_ok();
            let waiting = !saving.is_finished();
            holder.kill().unwrap();
            holder.wait().unwrap();
            let outcome = saving.join().unwrap().unwrap();
            assert_eq!(outcome, SaveOutcome::NotKept, "git looks after it");
            assert!(store_free && waiting);
        });
    }

    #[test]
    fn partial_batch_keeps_unvisited_paths() {
        let mut pending = Pending::new();
        for name in ["a", "b", "c"] {
            pending.note(name.into(), std::time::Duration::ZERO);
        }
        let first = pending.due().next().unwrap().path;
        let rest = due_paths(&mut pending);
        assert_eq!(rest.len(), 2);
        assert!(!rest.contains(&first));
        assert!(pending.deadlines.is_empty());
    }

    #[test]
    fn zero_budget_keeps_ready_paths() {
        let mut pending = Pending::new();
        pending.note("a".into(), std::time::Duration::ZERO);
        pending.note("b".into(), std::time::Duration::ZERO);
        drop(pending.due());
        assert_eq!(pending.due().count(), 2);
    }

    #[test]
    fn due_paths_run_oldest_first() {
        let mut pending = Pending::new();
        let now = std::time::Instant::now();
        let oldest = now.checked_sub(std::time::Duration::from_secs(2)).unwrap();
        let future = now + std::time::Duration::from_secs(60);
        for (path, until) in [("newest", now), ("oldest", oldest), ("future", future)] {
            pending.wait_until(path.into(), until);
        }
        assert_eq!(pending.next_due(), Some(oldest));
        assert_eq!(pending.due().next().unwrap().path, PathBuf::from("oldest"));
        assert_eq!(due_paths(&mut pending), [PathBuf::from("newest")]);
        assert!(pending.deadlines.contains_key(Path::new("future")));
    }

    #[test]
    fn later_save_keeps_its_debounce() {
        let mut pending = Pending::new();
        pending.note("a".into(), std::time::Duration::ZERO);
        pending.note("b".into(), std::time::Duration::ZERO);
        assert_eq!(pending.due().next().unwrap().path, PathBuf::from("a"));
        pending.note("b".into(), std::time::Duration::from_secs(60));
        assert_eq!(pending.due().count(), 0);
        assert_eq!(pending.deadlines.len(), 1);
    }

    #[test]
    fn unvisited_paths_keep_queue_capacity() {
        let mut pending = Pending::new();
        pending.limit = 2;
        pending.note("a".into(), std::time::Duration::ZERO);
        pending.note("b".into(), std::time::Duration::ZERO);
        drop(pending.due());
        pending.note("c".into(), std::time::Duration::ZERO);
        assert_eq!(
            due_paths(&mut pending),
            [PathBuf::from("a"), PathBuf::from("b")]
        );
        assert!(pending.deadlines.is_empty());
    }
}
