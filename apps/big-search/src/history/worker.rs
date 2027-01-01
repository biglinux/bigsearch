//! The versions worker: an idle-priority thread fed by the watcher, so a search
//! never waits for a version and a failure here never stops the watcher.
//!
//! [`run_worker`] holds each changed document in [`Pending`] until it has been
//! quiet, saves its version, and between saves keeps the store inside its budget
//! and gives space back. It copies documents without the store's lock, so a
//! request over the socket never waits for a copy.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

use super::disk::{disk_capacity, low_disk_threshold, recovered_disk_target, shortfall};
use super::missing::check_kept_paths;
use super::pending::{Due, Pending, QUIET_PERIOD};
use super::{SaveOutcome, SharedHistory, VersionBatch};

pub enum HistoryEvent {
    Changed(PathBuf),
    /// The old name, then the new one.
    Renamed(PathBuf, PathBuf),
    /// What was at this path, a document or a folder of them, was heard at this
    /// time to be deleted or moved out of the watched folders.
    Gone(PathBuf, std::time::Instant),
    Missed,
    /// A page of the catalogue's documents with the `(mtime, size)` it holds, for
    /// the changes no event reported.
    Catalogued(Vec<(PathBuf, i64, u64)>),
}

/// How often, at most, the worker looks at the disk's space and the budget. With
/// nothing saved or changed since, it sleeps until an event instead.
const HOUSEKEEPING: std::time::Duration = std::time::Duration::from_secs(60);
/// Each sweep asks the filesystem about every document of the store.
const MISSING_SWEEP: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// Rest between bursts while files are still due: twice [`WORK_BUDGET`], so the
/// worker is busy about a third of the time.
const BACKLOG_PAUSE: std::time::Duration = std::time::Duration::from_millis(400);

/// How long the worker saves versions before yielding. A count would not bound
/// it: one fragmented document can cost more to clone than ten small ones.
const WORK_BUDGET: std::time::Duration = std::time::Duration::from_millis(200);

/// Documents recorded, or versions dropped for room, per hold of the store's lock: a
/// request over the socket waits for one batch of this idle-priority thread at most.
const STORE_BATCH: usize = 16;

fn drop_in_batches(history: &SharedHistory, versions: &[(i64, String)]) -> Result<()> {
    for batch in versions.chunks(STORE_BATCH) {
        history.lock().drop_versions(batch)?;
    }
    Ok(())
}

fn enforce_budget(history: &SharedHistory) -> Result<()> {
    let hogs = history.lock().budget_hogs()?;
    drop_in_batches(history, &hogs)?;
    let oldest = history.lock().over_budget()?;
    drop_in_batches(history, &oldest)
}

/// Drops old versions once the disk is nearly full: the blocks they hold would not
/// come back when a person deletes files to make room.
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
    if !paused {
        log::info!("little disk space left: giving kept versions back");
    }
    if give_space_back(history, capacity.available_bytes, cost)? {
        history.lock().paused_for_space = false;
    }
    Ok(())
}

/// Returns whether free space is back at the recovered target.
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
/// outlives it ([`SharedHistory::lock`]), and the documents of its batch have
/// left [`Pending`], so those not recorded yet are not tried again.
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
        // The saves it was not told of (see `watch::send_history_page`).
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
        let mut batch = VersionBatch::new(history);
        let mut copied = Vec::new();
        while copied.len() < STORE_BATCH && std::time::Instant::now() < until {
            let Some(document) = documents.next() else {
                break;
            };
            if document.has_left() {
                again.push(document);
                continue;
            }
            match batch.copy(&document.path) {
                Ok(None) => copied.push(document),
                Ok(Some(SaveOutcome::Busy)) => again.push(document),
                Ok(Some(_)) => {}
                Err(error) => log::warn!("no version of {}: {error:#}", document.path.display()),
            }
        }
        if copied.is_empty() {
            break;
        }
        for (document, outcome) in copied.into_iter().zip(batch.record()) {
            match outcome {
                Ok(SaveOutcome::Kept) => kept_any = true,
                Ok(SaveOutcome::NotKept) => {}
                Ok(SaveOutcome::Busy) => again.push(document),
                Err(error) => log::warn!("no version of {}: {error:#}", document.path.display()),
            }
        }
    }
    (kept_any, again)
}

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
    use super::*;
    use crate::history::Reason;
    use crate::history::pending::tests::{due_paths, end_wait};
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
            end_wait(&mut pending, &at("a.odt"));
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
}
