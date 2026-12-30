//! Keeps the indexes and the catalogue current after the start: one inotify watch per
//! visible folder, the events of a short window handled as one batch, and the commands
//! the socket sends on the same channel, so an idle watcher sleeps.
//!
//! `event_batch` holds what was heard, `reconcile` compares it with the
//! catalogue, `watches` records the folders watched, `start` is the catch-up of a
//! start, and `content_backfill` schedules the reading of file contents and the
//! merging of segments.
mod content_backfill;
mod event_batch;
mod reconcile;
mod start;
#[cfg(test)]
mod tests;
mod watches;

use crate::catalogue::State;
use crate::content;
use crate::daemon_status::{Activity, DaemonStatus};
use crate::index::{ContentFields, Fields, content_fields, fields};
use crate::origin;
use crate::scan;
use anyhow::{Context, Result};
use content_backfill::{ContentBackfill, compact_when_worth_it, run_content_backfill_batch};
use event_batch::{Heard, MAX_FOLDERS, Rescan, WatchBatch, observe_origin_batch};
use notify::{Config, EventKindMask, RecommendedWatcher, Watcher};
use reconcile::{evict, reconcile_batch, reconcile_forced};
use start::{catch_up_at_start, watch_initial_dirs};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};
use tantivy::{Index, IndexWriter};
use watches::Watches;
pub(crate) use watches::run_is_recorded;
pub use watches::{fingerprint, forget_saved_run, saved_run_started};

const DEBOUNCE: Duration = Duration::from_millis(250);
/// Slow enough for the versions pass of an idle watcher to go unnoticed.
const HISTORY_PASS_TICK: Duration = Duration::from_millis(750);

/// How long the daemon goes on answering searches after a failure before it
/// exits for a new start. That start walks every source, so a lasting failure,
/// such as a full disk, must not bring one every few seconds.
pub fn failure_wait() -> Duration {
    crate::settings::test_seam("BIG_SEARCH_FAILURE_WAIT_MS")
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(Duration::from_secs(5 * 60), Duration::from_millis)
}

pub struct WatchScope<'a> {
    pub roots: &'a [PathBuf],
    pub dirs: StartDirs,
    /// The folders watched, as the last run saved them, or cleared after a walk.
    pub watch_list: State,
    /// When this start began, recorded for the next one.
    pub started: SystemTime,
    /// [`fingerprint`] of the sources and ignore rules; `None` when the rules
    /// could not be written, and then this run records nothing.
    pub fingerprint: Option<i64>,
}

pub enum StartDirs {
    /// What the startup walk found, and whether it failed to read a folder for a
    /// reason other than permission.
    Walked(Vec<PathBuf>, bool),
    /// The list the last run saved, each folder with its inode, in path order,
    /// and when that run started.
    Saved(Vec<(PathBuf, u64)>, SystemTime),
}

pub enum WatchControlCommand {
    Pause,
    /// Unpause and walk the sources against the catalogue.
    Resume,
    /// Walk the sources against the catalogue; refused while paused.
    Rescan,
    /// Clear the indexes and read every source again; refused while paused.
    Rebuild,
    /// Read one path again although its size and time, all the watcher compares, did
    /// not change: a tag write asks for it.
    ReindexPath(std::path::PathBuf),
    /// A content search happened: read every pending file now, whatever its
    /// cooldown, so the next search finds the latest text.
    WarmContent,
}

pub enum WatchMessage {
    /// The inotify thread heard the first event since the loop last took a batch.
    Heard,
    ControlCommand(WatchControlCommand),
    /// A disk was mounted or unmounted inside a source or above one: walk the
    /// sources. The sender sets the flag and sends nothing more while it is set;
    /// the walk clears it as it begins.
    MountsChanged(Arc<AtomicBool>),
    /// End [`run`] with this exit status, once the events heard before the stop are
    /// applied and the versions worker has noted them.
    Stop(i32),
}

/// Keep `index` and `state` in sync with `scope.roots` until a
/// [`WatchMessage::Stop`], and return its exit status. Blocks.
///
/// # Errors
///
/// Returns an error when an index lacks a field; the caller ends the daemon. Any
/// other failure is logged and waited out, and gives the exit status.
pub fn run(
    index: Index,
    content_index: Index,
    scope: WatchScope<'_>,
    mut state: State,
    status: Arc<DaemonStatus>,
    inotify: Inotify,
    rx: Receiver<WatchMessage>,
    history: crate::history::SharedHistory,
) -> Result<i32> {
    let f = fields(&index)?;
    let content_fields = content_fields(&content_index)?;
    let path_scope = scan::Scope::compile();

    let history_has_room = Arc::new(AtomicBool::new(true));
    let (history_tx, history_worker) = spawn_history_worker(
        &history,
        Arc::clone(&history_has_room),
        Arc::clone(&inotify.heard),
    );
    let mut watches = Watches::new(
        inotify.watcher,
        &status,
        scope.watch_list,
        scope.fingerprint,
    );
    // A walking start found what changed without hearing it, so the versions pass
    // covers its saves.
    let walked = matches!(scope.dirs, StartDirs::Walked(..));
    let catch_up = watch_initial_dirs(&mut watches, scope.roots, scope.dirs, scope.started);
    let mut names = NameIndex::from(index);
    let caught_up = catch_up_at_start(
        &mut names,
        &f,
        &mut watches,
        &mut state,
        &path_scope,
        catch_up,
    )
    .and_then(|()| watches.record_run(scope.started));
    // The first content pass compares the whole catalogue: only the versions
    // worker needs the catch-up's list.
    let changes = state.take_changes();
    let origin_writer = open_origin_writer();

    let mut content_backfill = ContentBackfill::new(Arc::clone(&status));
    content_backfill.request();
    status.set_activity(Activity::Idle);

    let mut watch_loop = WatchLoop {
        content_backfill,
        stop_status: None,
        rebuild_on_resume: false,
        history_pass_done: !walked,
        history_cursor: None,
        history_has_room,
        history_tx,
        origin_writer,
        origin_departures: origin::Departures::default(),
        watches,
        heard: inotify.heard,
        path_scope,
        content_writer: None,
        names,
        content_fields,
        f,
        rx,
        status,
        state,
        roots: scope.roots,
        content_index,
    };
    let status = match caught_up {
        Ok(()) => {
            watch_loop.send_unheard_saves(&changes, &HashSet::new());
            watch_loop.run_until_stopped()
        }
        // The folders are watched, so their saves are heard until the end.
        Err(error) => {
            log::error!("indexing failed: {error:#}");
            watch_loop.outlast_failure()
        }
    };
    // The loop dropped the worker's queue: the worker notes each change still
    // queued, then returns.
    if let Some(worker) = history_worker
        && worker.join().is_err()
    {
        log::error!("the versions worker panicked while stopping");
    }
    Ok(status)
}

/// The file watcher, with no watch yet, and what its thread hears for [`run`].
pub struct Inotify {
    watcher: RecommendedWatcher,
    heard: Arc<Heard>,
}

/// Start inotify for the sources `roots`; the first event heard after the watcher
/// loop takes a batch wakes it through `wake`.
///
/// notify's reader thread inherits its caller's policy, nice value and cgroup, so
/// the daemon calls this through [`crate::throttle::spawn_lowered`].
pub fn start_inotify(wake: Sender<WatchMessage>, roots: Vec<PathBuf>) -> Result<Inotify> {
    let heard = Arc::new(Heard::new(roots, wake));
    let hearing = Arc::clone(&heard);
    // Without `IN_OPEN`, which notify asks for by default: every read under a
    // source, the indexer's own included, would be an event. A save ends with a
    // close after writing.
    let config =
        Config::default().with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE);
    let watcher =
        RecommendedWatcher::new(move |watcher_result| hearing.hear(watcher_result), config)
            .context("inotify init")?;
    Ok(Inotify { watcher, heard })
}

fn open_origin_writer() -> origin::OriginWriter {
    let origin_writer = match origin::OriginWriter::open(crate::paths::origin_db_path()) {
        Ok(writer) => writer,
        Err(e) => {
            log::warn!("origin watcher disabled: {e:#}");
            origin::OriginWriter::disabled()
        }
    };
    crate::browser_downloads::import(&origin_writer);
    origin_writer
}

/// Start the versions worker, which returns once the sender is dropped and its queue
/// drained. Called before any watch, so the rows of documents changed while the
/// service was stopped are settled before a change is heard.
fn spawn_history_worker(
    history: &crate::history::SharedHistory,
    has_room: Arc<AtomicBool>,
    heard: Arc<Heard>,
) -> (
    Option<Sender<crate::history::HistoryEvent>>,
    Option<std::thread::JoinHandle<()>>,
) {
    let unavailable = history.lock().unavailable();
    if let Some(reason) = unavailable {
        if reason != crate::history::Unavailable::Disabled {
            // allow-noisy-log: once per start, why versions are not kept
            log::info!("earlier versions are not kept here: {}", reason.as_str());
        }
        return (None, None);
    }
    if let Err(error) = crate::history::check_kept_paths(history) {
        log::warn!("could not check the kept documents: {error:#}");
    }
    let (history_tx, history_rx) = std::sync::mpsc::channel::<crate::history::HistoryEvent>();
    let history_store = history.clone();
    let spawned = std::thread::Builder::new()
        .name("history".into())
        .spawn(move || {
            crate::history::run_worker(&history_store, history_rx, &has_room, || {
                heard.offer_history_again();
            });
        });
    let worker = match spawned {
        Ok(worker) => Some(worker),
        Err(e) => {
            log::error!("no versions are kept: the history thread did not start: {e}");
            None
        }
    };
    (Some(history_tx), worker)
}

struct WatchLoop<'a> {
    content_backfill: ContentBackfill,
    /// The exit status of the [`WatchMessage::Stop`] taken, which ends the loop.
    stop_status: Option<i32>,
    /// A rebuild was accepted, then a pause came before it ran.
    rebuild_on_resume: bool,
    history_pass_done: bool,
    /// Where the versions pass stands (see [`send_history_page`]).
    history_cursor: Option<String>,
    /// Lowered with each page sent to the versions worker, which raises it again.
    history_has_room: Arc<AtomicBool>,
    history_tx: Option<Sender<crate::history::HistoryEvent>>,
    origin_writer: origin::OriginWriter,
    origin_departures: origin::Departures,
    watches: Watches,
    heard: Arc<Heard>,
    path_scope: scan::Scope,
    content_writer: Option<IndexWriter>,
    names: NameIndex,
    content_fields: ContentFields,
    f: Fields,
    rx: Receiver<WatchMessage>,
    status: Arc<DaemonStatus>,
    state: State,
    roots: &'a [PathBuf],
    content_index: Index,
}

impl WatchLoop<'_> {
    /// The exit status of the stop that ended the loop, or 1 after a failure.
    fn run_until_stopped(mut self) -> i32 {
        loop {
            let handled = self.next_message().and_then(|message| self.handle(message));
            if let Err(error) = handled {
                log::error!("indexing failed: {error:#}");
                return match self.stop_status {
                    Some(status) => {
                        self.pass_on_saves();
                        self.forget_failed_run();
                        status
                    }
                    None => self.outlast_failure(),
                };
            }
            if let Some(status) = self.stop_status {
                return status;
            }
        }
    }

    /// Wait out [`failure_wait`] without indexing, or less when a stop or a rescan
    /// asks for the new start. Saves still reach the versions worker, since the
    /// next start parks the rows of documents replaced while nothing listened.
    fn outlast_failure(mut self) -> i32 {
        self.forget_failed_run();
        self.names.open = None;
        self.content_writer = None;
        self.status.set_activity(Activity::Failed);
        let deadline = Instant::now() + failure_wait();
        let mut status = 1;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            self.pass_on_saves();
            self.settle_origins();
            let wait = self
                .origin_departures
                .wait()
                .map_or(remaining, |settles| settles.min(remaining));
            match self.rx.recv_timeout(wait) {
                Ok(WatchMessage::Stop(asked)) => {
                    status = asked;
                    let last_burst = Instant::now() + DEBOUNCE;
                    while self.wait_out_burst(last_burst).is_some() {}
                    break;
                }
                // Accepted before the failure: the next start's first pass reads it.
                Ok(WatchMessage::ControlCommand(WatchControlCommand::ReindexPath(path))) => {
                    if let Err(error) = content::mark_content_stale([&path]) {
                        log::error!("mark a file to read again: {error:#}");
                    }
                }
                Ok(WatchMessage::ControlCommand(WatchControlCommand::Rescan))
                | Err(RecvTimeoutError::Disconnected) => break,
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            }
        }
        self.pass_on_saves();
        // Again: a disk full at the failure may have refused it.
        self.forget_failed_run();
        // The versions worker is still to be joined: a second stop waits for it.
        self.status.set_activity(Activity::Idle);
        status
    }

    fn forget_failed_run(&mut self) {
        if let Err(error) = self.watches.forget_run() {
            log::error!("forget the saved folders: {error:#}");
        }
    }

    fn pass_on_saves(&mut self) {
        if let Some(mut batch) = self.heard.take() {
            self.pass_on_origins(&mut batch);
            self.send_history(batch.history_events, batch.history_missed);
        }
    }

    fn settle_origins(&mut self) {
        if let Err(error) = self.origin_departures.settle(&self.origin_writer) {
            log::warn!("could not update the origin of a file that left: {error:#}");
        }
    }

    fn pass_on_origins(&mut self, batch: &mut WatchBatch) {
        for departure in batch.origin_departures.drain(..) {
            if let Err(error) = self.origin_departures.note(&self.origin_writer, departure) {
                log::warn!("could not look up the origin of a file that left: {error:#}");
            }
        }
        observe_origin_batch(&self.origin_writer, batch);
    }

    /// Wait for the next message, doing idle work each time the wait runs out.
    fn next_message(&mut self) -> Result<WatchMessage> {
        loop {
            self.settle_origins();
            let open_files_wait = self.heard.open_files_wait();
            if open_files_wait == Some(Duration::ZERO) {
                return Ok(WatchMessage::Heard);
            }
            // The versions pass also runs with no indexing left, or none before a
            // cooldown ends: a document must not wait for that to get its first version.
            let history_page = !self.history_pass_done && !self.status.is_paused();
            let backfill = self
                .content_backfill
                .should_run_when_idle(self.status.is_paused())
                && !(history_page && self.content_backfill.sleeps_past(HISTORY_PASS_TICK));
            let idle_wait = if backfill {
                Some(self.content_backfill.wait_before_batch())
            } else if history_page {
                Some(HISTORY_PASS_TICK)
            } else {
                None
            };
            let settle_wait = self
                .origin_departures
                .wait()
                .into_iter()
                .chain(open_files_wait)
                .min()
                .filter(|wait| idle_wait.is_none_or(|idle_wait| *wait < idle_wait));
            let received = match settle_wait.or(idle_wait) {
                Some(wait) => self.rx.recv_timeout(wait),
                None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match received {
                Ok(WatchMessage::Heard) if self.heard.open_files_wait().is_some() => {}
                Ok(message) => return Ok(message),
                Err(RecvTimeoutError::Disconnected) => {
                    anyhow::bail!("every sender of the watcher's messages is gone")
                }
                Err(RecvTimeoutError::Timeout) if settle_wait.is_some() => {}
                Err(RecvTimeoutError::Timeout) if backfill => self.idle_backfill_turn()?,
                Err(RecvTimeoutError::Timeout) if history_page => {
                    self.offer_history_page();
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn begin_versions_pass(&mut self) {
        self.history_pass_done = false;
        self.history_cursor = None;
    }

    /// Only a damaged state database is an error: the next start replaces it.
    fn idle_backfill_turn(&mut self) -> Result<()> {
        self.content_backfill.snooze_until = None;
        self.content_backfill.next_batch_at = None;
        if !self.history_pass_done {
            self.offer_history_page();
        }
        self.status.set_activity(Activity::Backfilling);
        match run_content_backfill_batch(
            &self.content_index,
            &mut self.content_writer,
            &self.content_fields,
            &mut self.content_backfill,
        ) {
            // Nothing left to read: time to merge segments, unless on battery.
            Ok(true) if !crate::throttle::on_battery() => {
                self.content_backfill.failures = 0;
                if let Err(e) = self.names.compact() {
                    log::warn!("name index not compacted: {e:#}");
                }
                let content_writer = &mut self.content_writer;
                if let Err(e) =
                    compact_when_worth_it(&self.content_index, content_writer, "content")
                {
                    log::warn!("content index not compacted: {e:#}");
                }
            }
            Ok(_) => self.content_backfill.failures = 0,
            Err(e) if crate::catalogue::is_damage(&e) => return Err(e),
            Err(e) => {
                log::error!("content backfill failed: {e:#}");
                // A writer that failed mid-batch is not trusted for the next one.
                let _ = close_index_writer(&mut self.content_writer);
                self.content_backfill.retry_after_failure();
            }
        }
        self.status.set_activity(Activity::Idle);
        Ok(())
    }

    fn handle(&mut self, message: WatchMessage) -> Result<()> {
        match message {
            WatchMessage::ControlCommand(WatchControlCommand::WarmContent) => {
                self.content_backfill.warm();
                return Ok(());
            }
            WatchMessage::ControlCommand(WatchControlCommand::ReindexPath(path)) => {
                return self.reindex_path(path);
            }
            WatchMessage::ControlCommand(WatchControlCommand::Pause) => return self.pause(),
            WatchMessage::ControlCommand(WatchControlCommand::Resume) => {
                // Set again by a later pause, which waits in the queue.
                if self.status.is_paused() {
                    return Ok(());
                }
                if std::mem::take(&mut self.rebuild_on_resume) {
                    return self.rebuild();
                }
                log::info!("indexing resumed: reconciling the sources with the catalogue");
                // While paused, the saves a batch had no room for were not told.
                self.begin_versions_pass();
                return self.walk_sources();
            }
            // The socket refuses both while paused, but one may already be queued. A
            // paused watcher drops events and reads no text, so a walk would record a
            // run it did not cover and nothing would fill a cleared content index.
            WatchMessage::ControlCommand(
                command @ (WatchControlCommand::Rescan | WatchControlCommand::Rebuild),
            ) if self.status.is_paused() => {
                self.rebuild_on_resume |= matches!(command, WatchControlCommand::Rebuild);
                log::info!("walk of the sources put off: indexing is paused");
                return Ok(());
            }
            WatchMessage::ControlCommand(WatchControlCommand::Rescan) => {
                log::info!("rescan requested: reconciling the sources with the catalogue");
                // The recovery a person asks for checks every document and every content.
                self.begin_versions_pass();
                self.walk_sources()?;
                self.content_backfill.request_full();
                return Ok(());
            }
            WatchMessage::ControlCommand(WatchControlCommand::Rebuild) => return self.rebuild(),
            WatchMessage::MountsChanged(pending) => {
                pending.store(false, Ordering::Relaxed);
                // Resume walks the sources, mounts included.
                if self.status.is_paused() {
                    return Ok(());
                }
                return self.walk_sources();
            }
            WatchMessage::Stop(status) => {
                self.stop_status = Some(status);
                return self.apply_last_burst();
            }
            WatchMessage::Heard => {}
        }
        if self.status.is_paused() {
            // Resume reconciles what the index missed, but not what the versions
            // worker and the origins learn from events alone.
            self.pass_on_saves();
            return Ok(());
        }
        self.index_burst()
    }

    /// Apply what the inotify thread hears within one more [`DEBOUNCE`] after a
    /// stop, so a save made just before it still reaches the versions worker. A
    /// request or another stop that arrives meanwhile is dropped.
    fn apply_last_burst(&mut self) -> Result<()> {
        let deadline = Instant::now() + DEBOUNCE;
        while self.wait_out_burst(deadline).is_some() {}
        if self.status.is_paused() {
            self.pass_on_saves();
            return Ok(());
        }
        match self.heard.take() {
            Some(batch) => self.apply_batch(batch),
            None => Ok(()),
        }
    }

    fn reindex_path(&mut self, path: PathBuf) -> Result<()> {
        // Checked again after the socket: the sources, or a folder on the way, may
        // have changed since.
        let key = crate::sources::configured()
            .resolved_client_path(&path)
            .filter(|key| self.roots.iter().any(|root| key.starts_with(root)));
        if self.status.is_paused() {
            log::warn!("reindex of {} refused: indexing is paused", path.display());
            return Ok(());
        }
        let Some(path) = key else {
            log::warn!("reindex of {} refused: outside the roots", path.display());
            return Ok(());
        };
        self.status.set_activity(Activity::Indexing);
        // The change does not show in the file's size and time, so its content
        // row would have the content pass skip it.
        content::mark_content_stale([&path]).context("mark content stale")?;
        let outcome = reconcile_forced(
            &mut self.names,
            &self.f,
            &mut self.watches,
            &mut self.state,
            &self.path_scope,
            &path,
        )?;
        self.content_backfill.touch(&path);
        self.finish_batch(outcome, &HashSet::from([path]), None)?;
        self.status.set_activity(Activity::Idle);
        Ok(())
    }

    fn pause(&mut self) -> Result<()> {
        // Events are dropped while paused, so the next start must walk, also when a
        // stop comes before the walk of a queued resume.
        self.watches.forget_run()?;
        // Cleared again by a later resume, which waits in the queue.
        if self.status.is_paused() {
            self.status.set_activity(Activity::Idle);
            log::info!("indexing paused");
        }
        Ok(())
    }

    /// Clear both indexes and both catalogues, and read every source again. An
    /// unplugged source keeps its rows: no walk can read it now.
    fn rebuild(&mut self) -> Result<()> {
        // It may run in place of the walk of a resume, whose versions pass it owes.
        self.begin_versions_pass();
        self.status.set_activity(Activity::Indexing);
        log::info!("rebuild requested: clearing index and re-indexing");
        // Before anything is cleared: a start that trusted the run would not walk.
        self.watches.walk_begins()?;
        let offline = scan::retained_offline_roots();
        let name_writer = self.names.writer()?;
        crate::index::delete_except(name_writer, self.f.path, None, &offline)
            .context("rebuild clear index")?;
        let content_writer = open_index_writer(&self.content_index, &mut self.content_writer)?;
        crate::index::delete_except(content_writer, self.content_fields.path, None, &offline)
            .context("rebuild clear content index")?;
        // Before the commit: a stop between the two leaves documents to read again,
        // where rows without documents would say there is nothing to read.
        content::clear_content_state(&offline).context("clear content state for rebuild")?;
        content_writer
            .commit()
            .context("commit content index rebuild clear")?;
        close_index_writer(&mut self.content_writer)
            .context("close content writer after rebuild clear")?;
        self.state.clear_except(&offline);
        // The clear reaches the disk even when the walk finds nothing.
        let mut outcome = scan::ReconcileOutcome::default();
        outcome.removed();
        let started = self.rescan_sources(scan::Unrecorded::Absent, &mut outcome)?;
        self.finish_batch(outcome, &HashSet::new(), Some(started))?;
        self.content_backfill.request_full();
        self.status.set_activity(Activity::Idle);
        Ok(())
    }

    /// Index what the inotify thread hears within one [`DEBOUNCE`], then run the
    /// command that ended the burst early, if one did.
    fn index_burst(&mut self) -> Result<()> {
        self.status.set_activity(Activity::Indexing);
        let deferred = self.wait_out_burst(Instant::now() + DEBOUNCE);
        if let Some(WatchMessage::Stop(status)) = deferred {
            // Known before the batch: its failure must not outlast the stop.
            self.stop_status = Some(status);
        }
        if let Some(batch) = self.heard.take() {
            self.apply_batch(batch)?;
        }
        self.status.set_activity(Activity::Idle);
        if let Some(message) = deferred {
            self.handle(message)?;
        }
        Ok(())
    }

    /// Let a burst gather until `deadline`. A command or a stop ends it early and
    /// is returned, for the caller to run after the batch commits.
    fn wait_out_burst(&self, deadline: Instant) -> Option<WatchMessage> {
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match self.rx.recv_timeout(remaining) {
                Ok(WatchMessage::Heard) => {}
                Ok(message) => return Some(message),
                Err(_) => break,
            }
        }
        None
    }

    fn apply_batch(&mut self, mut batch: WatchBatch) -> Result<()> {
        self.pass_on_origins(&mut batch);
        // Before the index, which may take long or fail: a save falls due for the
        // worker meanwhile, and the document may have left its path.
        self.send_history(batch.history_events, batch.history_missed);
        for path in &batch.moved {
            self.watches.note_moved(path)?;
        }
        let mut outcome = self.reconcile_heard(&batch.paths, &batch.folders)?;
        if !batch.attributes.is_empty() {
            content::mark_content_stale(&batch.attributes)
                .context("mark files whose attributes changed")?;
            for path in &batch.attributes {
                // One never read may have been out of reach until this change.
                if self.state.contains(path)? {
                    self.content_backfill.touch(path);
                }
            }
        }
        if batch.history_overflow {
            self.begin_versions_pass();
        }
        let walk_started = if let Some(cause) = batch.rescan {
            match cause {
                Rescan::Overflowed => log::warn!("inotify overflow: full rescan"),
                Rescan::Collapsed => {
                    log::info!("changes in over {MAX_FOLDERS} folders at once: full rescan");
                }
            }
            // The saves in what was given up went unheard.
            self.begin_versions_pass();
            Some(self.rescan_sources(scan::Unrecorded::MayExist, &mut outcome)?)
        } else {
            None
        };
        self.finish_batch(outcome, &batch.paths, walk_started)
    }

    fn reconcile_heard(
        &mut self,
        paths: &HashSet<PathBuf>,
        folders: &std::collections::BTreeSet<PathBuf>,
    ) -> Result<scan::ReconcileOutcome> {
        let mut outcome = reconcile_batch(
            &mut self.names,
            &self.f,
            &mut self.watches,
            &mut self.state,
            &self.path_scope,
            paths,
            None,
        )?;
        for folder in folders {
            outcome.absorb(reconcile_forced(
                &mut self.names,
                &self.f,
                &mut self.watches,
                &mut self.state,
                &self.path_scope,
                folder,
            )?);
        }
        Ok(outcome)
    }

    fn send_history(&self, events: Vec<crate::history::HistoryEvent>, missed: bool) {
        let Some(history_tx) = &self.history_tx else {
            return;
        };
        for event in events {
            let _ = history_tx.send(event);
        }
        // Last: a document whose rename was heard is found at its new path.
        if missed {
            let _ = history_tx.send(crate::history::HistoryEvent::Missed);
        }
    }

    /// Tell the versions worker of the documents in `changes` whose save no event
    /// in `heard` named.
    fn send_unheard_saves(
        &mut self,
        changes: &crate::catalogue::Changes,
        heard: &HashSet<PathBuf>,
    ) {
        let unheard: Vec<_> = changes
            .set
            .iter()
            .filter(|path| !heard.contains(*path) && crate::history::may_be_a_document(path))
            .cloned()
            .map(crate::history::HistoryEvent::Changed)
            .collect();
        if changes.overflow || unheard.len() > WatchBatch::HISTORY_LIMIT {
            self.begin_versions_pass();
        } else {
            self.send_history(unheard, false);
        }
    }

    fn walk_sources(&mut self) -> Result<()> {
        self.status.set_activity(Activity::Indexing);
        let mut outcome = scan::ReconcileOutcome::default();
        let started = self.rescan_sources(scan::Unrecorded::MayExist, &mut outcome)?;
        self.finish_batch(outcome, &HashSet::new(), Some(started))?;
        self.status.set_activity(Activity::Idle);
        Ok(())
    }

    /// Without a worker the pass is over.
    fn offer_history_page(&mut self) {
        let Some(history_tx) = &self.history_tx else {
            self.history_pass_done = true;
            return;
        };
        if self.history_has_room.load(Ordering::Relaxed) {
            self.history_pass_done = send_history_page(
                &self.state,
                history_tx,
                &self.history_has_room,
                &mut self.history_cursor,
            );
        }
    }

    /// Walk every source, and return when the walk began.
    fn rescan_sources(
        &mut self,
        unrecorded: scan::Unrecorded,
        outcome: &mut scan::ReconcileOutcome,
    ) -> Result<SystemTime> {
        let started = SystemTime::now();
        self.watches.walk_begins()?;
        let mut roots = self.roots.to_vec();
        for root in self.roots {
            // One inside a folder moved in was not there at the start.
            for source in crate::sources::configured().below(root) {
                if !roots.contains(&source.path) && source.is_available() {
                    roots.push(source.path.clone());
                }
            }
        }
        let name_writer = self.names.writer()?;
        let walked = self
            .watches
            .relist(roots.iter().map(PathBuf::as_path), |watches| {
                scan::reconcile_inline(
                    name_writer,
                    &self.f,
                    &mut self.state,
                    &roots,
                    unrecorded,
                    &mut |dir| {
                        watches.watch(dir);
                    },
                )
            })?;
        // A folder the walk could not read leaves this run unable to vouch for it.
        self.watches.missed |= walked.unread;
        outcome.absorb(walked);
        Ok(started)
    }

    /// Save what `outcome` changed, the index first. After a walk that began at
    /// `walk_started`, record the run for the next start. `heard` holds the paths the
    /// batch's events named.
    fn finish_batch(
        &mut self,
        outcome: scan::ReconcileOutcome,
        heard: &HashSet<PathBuf>,
        walk_started: Option<SystemTime>,
    ) -> Result<()> {
        if outcome.index_changed {
            self.names
                .writer()?
                .commit()
                .context("commit incremental")?;
        }
        // Closing the writer waits for its merge: a batch without name changes leaves it open.
        if outcome.index_changed || !self.names.merging {
            close_index_writer(&mut self.names.open)?;
            self.names.merging = false;
        }
        self.watches.persist()?;
        if outcome.any() {
            self.state.persist()?;
            let changes = self.state.take_changes();
            // The versions pass that goes with a walk covers its saves.
            if walk_started.is_none() {
                self.send_unheard_saves(&changes, heard);
            }
            self.content_backfill.note_changes(changes);
            crate::throttle::release_idle_memory();
        }
        if let Some(started) = walk_started {
            self.watches.record_run(started)?;
        }
        Ok(())
    }
}

/// The name index and its writer, which is open from the first change to its commit because
/// an open one holds three threads and a queue of 2.4 MB. One opened for a merge stays until
/// the index changes or a later pass finds the merge done.
struct NameIndex {
    index: Index,
    open: Option<IndexWriter>,
    /// `open` has started a merge that may still run.
    merging: bool,
}

impl From<Index> for NameIndex {
    fn from(index: Index) -> Self {
        Self {
            index,
            open: None,
            merging: false,
        }
    }
}

impl NameIndex {
    fn compact(&mut self) -> Result<()> {
        if compact_when_worth_it(&self.index, &mut self.open, "name")? {
            self.merging = true;
        } else if std::mem::take(&mut self.merging) {
            close_index_writer(&mut self.open)?;
        }
        Ok(())
    }

    fn writer(&mut self) -> Result<&mut IndexWriter> {
        open_index_writer(&self.index, &mut self.open)
    }
}

fn close_index_writer(writer: &mut Option<IndexWriter>) -> Result<()> {
    writer
        .take()
        .map(IndexWriter::wait_merging_threads)
        .unwrap_or(Ok(()))
        .context("wait previous index writer")
}

fn open_index_writer<'a>(
    index: &Index,
    writer: &'a mut Option<IndexWriter>,
) -> Result<&'a mut IndexWriter> {
    match writer {
        Some(open) => Ok(open),
        None => Ok(writer.insert(crate::index::background_writer(index).context("index writer")?)),
    }
}

/// Offer the versions worker one page of the catalogue, and return whether the pass
/// is finished. It covers the saves the worker was not told of: the kernel's queue
/// overflowed, a batch had no room for them, or only a walk found them.
fn send_history_page(
    state: &State,
    history: &Sender<crate::history::HistoryEvent>,
    has_room: &AtomicBool,
    cursor: &mut Option<String>,
) -> bool {
    const PAGE: usize = 256;
    let entries = match state.entries_after(cursor.as_deref(), PAGE) {
        Ok(entries) => entries,
        Err(error) => {
            log::warn!("the versions pass stopped: cannot read the catalogue: {error:#}");
            return true;
        }
    };
    if entries.is_empty() {
        return true;
    }
    *cursor = entries
        .last()
        .map(|(path, _, _)| path.to_string_lossy().into_owned());
    let done = entries.len() < PAGE;
    crate::throttle::release_page_cache(&crate::paths::state_db_path());
    // The worker would learn it one path at a time, after a clone and a queue insert.
    let documents: Vec<(PathBuf, i64, u64)> = entries
        .into_iter()
        .filter(|(path, _, _)| crate::history::may_be_a_document(path))
        .collect();
    if !documents.is_empty() {
        // Before the page: the worker raises it once it has taken this one.
        has_room.store(false, Ordering::Relaxed);
        let page = crate::history::HistoryEvent::Catalogued(documents);
        if history.send(page).is_err() {
            has_room.store(true, Ordering::Relaxed);
            return true;
        }
    }
    done
}
