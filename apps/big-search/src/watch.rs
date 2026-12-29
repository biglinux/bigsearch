//! Incremental index updates via inotify (notify crate), scoped to visible dirs.
//!
//! One non-recursive watch per visible directory (tens of thousands on a
//! typical home, well under the kernel `max_user_watches`): unprivileged, and
//! the hidden/gitignored churn (most changes) is never watched, so it never
//! wakes us. New visible dirs get a watch + a scoped rescan. Events are
//! coalesced over a short window, then reconciled by existence: present →
//! upsert, gone → delete it and everything under it.
mod content_backfill;
mod event_batch;
mod reconcile;
mod start;
#[cfg(test)]
mod tests;
mod watches;

use crate::catalogue::State;
use crate::content;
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
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};
use tantivy::{Index, IndexWriter};
use watches::Watches;
pub use watches::{fingerprint, forget_saved_run, run_is_recorded, saved_run_started};

const DEBOUNCE: Duration = Duration::from_millis(250);
/// How often an idle watcher offers the versions worker another catalogue page.
/// Slow on purpose: the first-version pass must be an unnoticed trickle.
const HISTORY_PASS_TICK: Duration = Duration::from_millis(750);
pub const ACTIVITY_IDLE: u8 = 0;
pub const ACTIVITY_INDEXING: u8 = 1;
pub const ACTIVITY_BACKFILLING: u8 = 2;
/// Indexing failed; the daemon answers searches until [`failure_wait`] ends.
pub const ACTIVITY_FAILED: u8 = 3;

/// How long after a failure the daemon goes on answering searches before it
/// exits for a new start, which walks every source: a failure that lasts, such
/// as a full disk, must not cost a walk every few seconds.
pub fn failure_wait() -> Duration {
    crate::settings::test_seam("BIG_SEARCH_FAILURE_WAIT_MS")
        .and_then(|value| value.parse::<u64>().ok())
        .map_or(Duration::from_secs(5 * 60), Duration::from_millis)
}

pub fn activity_label(paused: bool, activity: u8) -> &'static str {
    match activity {
        ACTIVITY_FAILED => "failed",
        _ if paused => "paused",
        ACTIVITY_INDEXING => "indexing",
        ACTIVITY_BACKFILLING => "backfilling",
        _ => "idle",
    }
}

#[derive(Clone)]
pub struct WatchRuntime {
    paused: Arc<AtomicBool>,
    activity: Arc<AtomicU8>,
    pending_content: Arc<AtomicU64>,
    /// Folders a watch could not be placed on, for `status`.
    unwatched_dirs: Arc<AtomicU64>,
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

/// The folders a start watches first.
pub enum StartDirs {
    /// What the startup walk found, and whether it could not read a folder
    /// for a reason other than permission.
    Walked(Vec<PathBuf>, bool),
    /// The list the last run saved, each folder with its inode then, in path
    /// order, and when that run started.
    Saved(Vec<(PathBuf, u64)>, SystemTime),
}

impl WatchRuntime {
    pub fn new(
        paused: Arc<AtomicBool>,
        activity: Arc<AtomicU8>,
        pending_content: Arc<AtomicU64>,
        unwatched_dirs: Arc<AtomicU64>,
    ) -> Self {
        Self {
            paused,
            activity,
            pending_content,
            unwatched_dirs,
        }
    }
}

/// Index lifecycle command from the IPC thread (the `big-indexd` pause/resume/
/// rescan/rebuild verbs). Carried on the same channel as filesystem events so the watcher
/// reacts immediately and still never wakes when there is nothing to do.
pub enum WatchControlCommand {
    Pause,
    /// Unpause and walk the sources against the catalogue.
    Resume,
    /// Walk the sources against the catalogue; refused while paused.
    Rescan,
    /// Clear the indexes and read every source again; refused while paused.
    Rebuild,
    /// Reindex one path whose size and mtime did not change, e.g. after a tag
    /// (extended attribute) write. Requested explicitly by the tagging program,
    /// which is cheaper than reindexing on every `ATTRIB`.
    ReindexPath(std::path::PathBuf),
    /// A content search happened: extract every pending body now, bypassing the
    /// edit cooldown, so the next search sees the freshest content.
    WarmContent,
}

/// What the watcher loop consumes: a wake for what the inotify thread heard,
/// a control command or a stop.
pub enum WatchMessage {
    /// The inotify thread heard the first event since the loop last took
    /// what it heard.
    Heard,
    ControlCommand(WatchControlCommand),
    /// A disk was mounted or unmounted inside a source or above one: walk the
    /// sources. The sender sets the flag when it sends and sends nothing more
    /// while it is set; the walk clears it as it begins.
    MountsChanged(Arc<AtomicBool>),
    /// End [`run`], which returns this exit status, once the events heard
    /// before the stop are applied and the versions worker has noted them.
    Stop(i32),
}

struct ContentIndexWrite<'a> {
    index: &'a Index,
    writer: &'a mut Option<IndexWriter>,
}

/// Watch `roots` and keep `index` (and the `state` cache) in sync until a
/// [`WatchMessage::Stop`], and return its exit status. `paused` mirrors the runtime
/// state for the IPC `status` reply. `rx` receives what `inotify` hears and what
/// the IPC thread sends. Blocking.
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
    runtime: WatchRuntime,
    inotify: Inotify,
    rx: Receiver<WatchMessage>,
    history: crate::history::SharedHistory,
) -> Result<i32> {
    let f = fields(&index)?;
    let content_fields = content_fields(&content_index)?;
    // Compiled once: every event is tested against the same rules the scan walk
    // uses, so the two cannot disagree about what belongs in the index.
    let path_scope = scan::Scope::compile();

    let history_has_room = Arc::new(AtomicBool::new(true));
    let (history_tx, history_worker) = spawn_history_worker(
        &history,
        Arc::clone(&history_has_room),
        Arc::clone(&inotify.heard),
    );
    let mut watches = Watches::new(
        inotify.watcher,
        &runtime,
        scope.watch_list,
        scope.fingerprint,
    );
    // A walking start found what changed without hearing it: a first index,
    // or a run that was not recorded. The versions pass covers its saves.
    let walked = matches!(scope.dirs, StartDirs::Walked(..));
    let catch_up = watch_initial_dirs(&mut watches, scope.roots, scope.dirs, scope.started);
    // Resident for the daemon's whole life, so size it at tantivy's minimum arena
    // (15 MB) rather than the 64 MB bulk-reindex budget: incremental batches are
    // tiny (debounced fs events), and this is the dominant term in steady-state RSS.
    let mut writer = None;
    let caught_up = crate::index::background_writer(&index)
        .context("index writer")
        .and_then(|opened| {
            writer = Some(opened);
            catch_up_at_start(
                &mut writer,
                &f,
                &mut watches,
                &mut state,
                &path_scope,
                catch_up,
            )?;
            watches.record_run(scope.started)
        });
    // The first content pass compares the whole catalogue: only the versions
    // worker needs the catch-up's list.
    let changes = state.take_changes();
    let origin_writer = open_origin_writer();

    let mut content_backfill = ContentBackfill::new(runtime.pending_content.clone());
    content_backfill.request();
    runtime.activity.store(ACTIVITY_IDLE, Ordering::Relaxed);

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
        writer,
        content_fields,
        f,
        rx,
        runtime,
        state,
        roots: scope.roots,
        content_index,
        index,
    };
    let status = match caught_up {
        Ok(()) => {
            watch_loop.send_unheard_saves(&changes, &HashSet::new());
            watch_loop.run_until_stopped()
        }
        // The folders are watched: their saves are heard until the end, as after
        // a batch that failed.
        Err(error) => {
            log::error!("indexing failed: {error:#}");
            watch_loop.outlast_failure()
        }
    };
    // The loop took the worker's queue with it: the worker notes each change
    // still queued, then returns.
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

/// Start inotify for the sources `roots`; the first event heard after the
/// watcher loop takes a batch wakes it through `wake`. notify's reader thread
/// takes its caller's policy, nice value and cgroup: the daemon calls this
/// through [`crate::throttle::spawn_lowered`].
///
/// # Errors
///
/// Returns an error when inotify cannot be initialized.
pub fn start_inotify(wake: Sender<WatchMessage>, roots: Vec<PathBuf>) -> Result<Inotify> {
    let heard = Arc::new(Heard::new(roots, wake));
    let hearing = Arc::clone(&heard);
    // Without IN_OPEN, which notify asks for by default: every read under a
    // source, the indexer's own included, would cost the reader an event.
    // A close after writing is how a save ends.
    let config =
        Config::default().with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE);
    let watcher =
        RecommendedWatcher::new(move |watcher_result| hearing.hear(watcher_result), config)
            .context("inotify init")?;
    Ok(Inotify { watcher, heard })
}

/// The origin database, with what the browsers already know imported into it.
fn open_origin_writer() -> origin::OriginWriter {
    let origin_writer = match origin::OriginWriter::open(crate::config::origin_db_path()) {
        Ok(writer) => writer,
        Err(e) => {
            log::warn!("origin watcher disabled: {e:#}");
            origin::OriginWriter::disabled()
        }
    };
    // What the browsers already know about where files came from, read once at
    // start. Off unless the person turned it on; see `browser_downloads`.
    crate::browser_downloads::import(&origin_writer);
    origin_writer
}

/// Earlier versions of documents live in their own thread, fed by this one.
/// Separate on purpose: a version that cannot be written must never delay the
/// search, and the store it writes to is the person's data rather than a
/// cache this service can rebuild.
///
/// Called before any watch: what changed while the service was stopped is
/// settled here before a change is heard, and the versions pass of a walking
/// start or a rescan offers the rest. The worker returns once the sender is
/// dropped and the queue drained.
fn spawn_history_worker(
    history: &crate::history::SharedHistory,
    has_room: Arc<AtomicBool>,
    heard: Arc<Heard>,
) -> (
    Option<Sender<crate::history::HistoryEvent>>,
    Option<std::thread::JoinHandle<()>>,
) {
    // Turned off, a live session or a disk that cannot keep versions: no
    // thread, no channel, and nothing for the watcher to send.
    let support = history.lock().support();
    if let crate::history::Support::Unavailable(reason) = support {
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

/// What the watcher loop owns between messages.
struct WatchLoop<'a> {
    content_backfill: ContentBackfill,
    /// The exit status of the [`WatchMessage::Stop`] taken, which ends the loop.
    stop_status: Option<i32>,
    /// A rebuild was accepted, then a pause came before it ran.
    rebuild_on_resume: bool,
    history_pass_done: bool,
    /// Where the pass over the catalogue has got to. It covers what no event
    /// could: the bursts that overflowed the kernel's queue, the saves a pause
    /// dropped, and those made while the service was not running, which a
    /// walking start or a rescan offers.
    history_cursor: Option<String>,
    /// Lowered with each page sent to the versions worker, raised by it once it
    /// can take another.
    history_has_room: Arc<AtomicBool>,
    history_tx: Option<Sender<crate::history::HistoryEvent>>,
    origin_writer: origin::OriginWriter,
    origin_departures: origin::Departures,
    watches: Watches,
    heard: Arc<Heard>,
    path_scope: scan::Scope,
    content_writer: Option<IndexWriter>,
    writer: Option<IndexWriter>,
    content_fields: ContentFields,
    f: Fields,
    rx: Receiver<WatchMessage>,
    runtime: WatchRuntime,
    state: State,
    roots: &'a [PathBuf],
    content_index: Index,
    index: Index,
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

    /// Wait out [`failure_wait`] without indexing, or less when a stop or a
    /// rescan asks for the new start. Saves still reach the versions worker:
    /// the next start parks the rows of documents replaced while nothing
    /// listened. Origins still follow their files.
    fn outlast_failure(mut self) -> i32 {
        self.forget_failed_run();
        self.writer = None;
        self.content_writer = None;
        self.runtime
            .activity
            .store(ACTIVITY_FAILED, Ordering::Relaxed);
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
                // Accepted before the failure: the next start's first pass
                // reads it.
                Ok(WatchMessage::ControlCommand(WatchControlCommand::ReindexPath(path))) => {
                    if let Err(error) = content::mark_content_stale(&path) {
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
        self.runtime
            .activity
            .store(ACTIVITY_IDLE, Ordering::Relaxed);
        status
    }

    fn forget_failed_run(&mut self) {
        if let Err(error) = self.watches.forget_run() {
            log::error!("forget the saved folders: {error:#}");
        }
    }

    /// Hand what was heard to the versions worker and the origin store without
    /// indexing it.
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

    /// Wait for the next message, doing idle work (a content backfill batch,
    /// a page of the versions pass) each time the wait runs out.
    fn next_message(&mut self) -> Result<WatchMessage> {
        loop {
            self.settle_origins();
            // The pass over the catalogue also runs when there is no indexing
            // left to do, which is most of the time, or none before a cooldown
            // ends: a document must not wait for that to get its first version.
            // Paused stops it too; Resume picks it up.
            let history_page =
                !self.history_pass_done && !self.runtime.paused.load(Ordering::Relaxed);
            let backfill = self
                .content_backfill
                .should_run_when_idle(&self.runtime.paused)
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
                .filter(|wait| idle_wait.is_none_or(|idle_wait| *wait < idle_wait));
            let received = match settle_wait.or(idle_wait) {
                Some(wait) => self.rx.recv_timeout(wait),
                None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match received {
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

    /// Offer every document of the catalogue to the versions worker again, one
    /// page per idle turn.
    fn begin_versions_pass(&mut self) {
        self.history_pass_done = false;
        self.history_cursor = None;
    }

    /// Nothing arrived before the next backfill batch was due: one page of the
    /// versions pass, one content batch, and compaction once a pass is done.
    /// Only a damaged state database is an error: the next start replaces it.
    fn idle_backfill_turn(&mut self) -> Result<()> {
        self.content_backfill.snooze_until = None; // slept through the cooldown
        self.content_backfill.next_batch_at = None;
        // One page of the catalogue per idle turn, and only while
        // the machine has nothing better to do.
        if !self.history_pass_done {
            self.offer_history_page();
        }
        self.runtime
            .activity
            .store(ACTIVITY_BACKFILLING, Ordering::Relaxed);
        match run_content_backfill_batch(
            &self.content_index,
            &mut self.content_writer,
            &self.content_fields,
            &mut self.content_backfill,
        ) {
            // Nothing left to read: the time to tidy the indexes, unless
            // the charge is someone else's.
            Ok(true) if !crate::throttle::on_battery() => {
                self.content_backfill.failures = 0;
                compact_when_worth_it(&self.index, active_index_writer(&mut self.writer), "name");
                match open_content_writer(&self.content_index, &mut self.content_writer) {
                    Ok(content) => compact_when_worth_it(&self.content_index, content, "content"),
                    Err(e) => log::warn!("content index not compacted: {e:#}"),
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
        self.runtime
            .activity
            .store(ACTIVITY_IDLE, Ordering::Relaxed);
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
            WatchMessage::ControlCommand(WatchControlCommand::Resume) => {
                // The flag was cleared when the command was accepted; set
                // again, a pause sent after this resume is waiting in the queue.
                if self.runtime.paused.load(Ordering::Relaxed) {
                    return Ok(());
                }
                if std::mem::take(&mut self.rebuild_on_resume) {
                    return self.apply_control(WatchControlCommand::Rebuild);
                }
                log::info!("indexing resumed: reconciling the sources with the catalogue");
                // A pause dropped the saves it heard.
                self.begin_versions_pass();
                return self.walk_sources();
            }
            // The socket refuses both while paused; this guards the queue. A
            // paused watcher drops events, so no walk may record its run as
            // covered, and reads no text, so nothing would fill the content index
            // a rebuild clears: `resume` runs either.
            WatchMessage::ControlCommand(
                command @ (WatchControlCommand::Rescan | WatchControlCommand::Rebuild),
            ) if self.runtime.paused.load(Ordering::Relaxed) => {
                self.rebuild_on_resume |= matches!(command, WatchControlCommand::Rebuild);
                log::info!("walk of the sources put off: indexing is paused");
                return Ok(());
            }
            WatchMessage::ControlCommand(WatchControlCommand::Rescan) => {
                log::info!("rescan requested: reconciling the sources with the catalogue");
                // The recovery a person asks for: every document is offered to
                // the versions worker, and every file's content is checked.
                self.begin_versions_pass();
                self.walk_sources()?;
                self.content_backfill.request_full();
                return Ok(());
            }
            WatchMessage::MountsChanged(pending) => {
                pending.store(false, Ordering::Relaxed);
                // Resume walks the sources, mounts included.
                if self.runtime.paused.load(Ordering::Relaxed) {
                    return Ok(());
                }
                return self.walk_sources();
            }
            WatchMessage::ControlCommand(command) => return self.apply_control(command),
            WatchMessage::Stop(status) => {
                self.stop_status = Some(status);
                return self.apply_last_burst();
            }
            WatchMessage::Heard => {}
        }
        if self.runtime.paused.load(Ordering::Relaxed) {
            // Resume reconciles what the index missed; saves and renames still
            // reach the versions worker, or the next start parks the rows of
            // documents saved while paused. Origins too, which no walk reads.
            self.pass_on_saves();
            return Ok(());
        }
        self.index_burst()
    }

    /// Apply what the inotify thread hears within one more [`DEBOUNCE`]
    /// after a stop, so a save made just before it still reaches the versions
    /// worker. A request or another stop that arrives meanwhile is dropped.
    fn apply_last_burst(&mut self) -> Result<()> {
        let deadline = Instant::now() + DEBOUNCE;
        while self.wait_out_burst(deadline).is_some() {}
        if self.runtime.paused.load(Ordering::Relaxed) {
            self.pass_on_saves();
            return Ok(());
        }
        match self.heard.take() {
            Some(batch) => self.apply_batch(batch),
            None => Ok(()),
        }
    }

    fn reindex_path(&mut self, path: PathBuf) -> Result<()> {
        // The socket refuses these; this guards against the sources, or a
        // folder on the way, having changed since.
        let key = crate::settings::sources()
            .resolved_client_path(&path)
            .filter(|key| self.roots.iter().any(|root| key.starts_with(root)));
        if self.runtime.paused.load(Ordering::Relaxed) {
            log::warn!("reindex of {} refused: indexing is paused", path.display());
            return Ok(());
        }
        let Some(path) = key else {
            log::warn!("reindex of {} refused: outside the roots", path.display());
            return Ok(());
        };
        self.runtime
            .activity
            .store(ACTIVITY_INDEXING, Ordering::Relaxed);
        // The content index keeps its own record of the same path, and
        // the only reason to ask for a forced reindex is a change the
        // file's size and modification time do not show, such as a tag. Left
        // as it is, that record makes the content pass skip the file and
        // the tag never becomes searchable.
        content::mark_content_stale(&path).context("mark content stale")?;
        let outcome = reconcile_forced(
            active_index_writer(&mut self.writer),
            &self.f,
            &mut self.watches,
            &mut self.state,
            &self.path_scope,
            &path,
        )?;
        if outcome.index_changed {
            active_index_writer(&mut self.writer)
                .commit()
                .context("commit forced reindex")?;
            recycle_background_writer(&self.index, &mut self.writer)
                .context("recycle index writer")?;
        }
        self.watches.persist()?;
        if outcome.state_changed {
            self.state.persist()?;
        }
        // Its content row was marked stale above, so the listed pass reads it.
        self.content_backfill.touch(&path);
        self.content_backfill
            .note_changes(self.state.take_changes());
        self.runtime
            .activity
            .store(ACTIVITY_IDLE, Ordering::Relaxed);
        Ok(())
    }

    fn apply_control(&mut self, command: WatchControlCommand) -> Result<()> {
        if matches!(command, WatchControlCommand::Rebuild) {
            // It may run in place of the walk of a resume, which finds the saves
            // dropped during the pause through this pass.
            self.begin_versions_pass();
        }
        if apply_control_command(
            command,
            active_index_writer(&mut self.writer),
            ContentIndexWrite {
                index: &self.content_index,
                writer: &mut self.content_writer,
            },
            &self.f,
            &mut self.state,
            self.roots,
            &self.runtime,
            &mut self.watches,
        )? {
            recycle_background_writer(&self.index, &mut self.writer)
                .context("recycle index writer")?;
            // The full pass below covers what the rebuild listed.
            let _ = self.state.take_changes();
            self.content_backfill.request_full();
            crate::throttle::release_idle_memory();
        }
        Ok(())
    }

    /// Index what the inotify thread hears within one [`DEBOUNCE`], then run
    /// the control command that ended the burst early, if one did.
    fn index_burst(&mut self) -> Result<()> {
        self.runtime
            .activity
            .store(ACTIVITY_INDEXING, Ordering::Relaxed);
        let deferred = self.wait_out_burst(Instant::now() + DEBOUNCE);
        if let Some(WatchMessage::Stop(status)) = deferred {
            // Known before the batch: its failure must not outlast the stop.
            self.stop_status = Some(status);
        }
        if let Some(batch) = self.heard.take() {
            self.apply_batch(batch)?;
        }
        self.runtime
            .activity
            .store(ACTIVITY_IDLE, Ordering::Relaxed);
        if let Some(message) = deferred {
            self.handle(message)?;
        }
        Ok(())
    }

    /// Let a burst gather until `deadline`. A control command or a stop ends
    /// it early and is returned, for the caller to run after the batch commits.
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

    /// Hand the saves one batch saw to the versions worker, reconcile it, and
    /// commit the name index and persist the catalogue when they changed.
    fn apply_batch(&mut self, mut batch: WatchBatch) -> Result<()> {
        self.pass_on_origins(&mut batch);
        // Before the index, which may take long or fail: a save falls due for
        // the worker meanwhile, and the document may have left its path.
        self.send_history(batch.history_events, batch.history_missed);
        let mut outcome = self.reconcile_heard(&batch.paths, &batch.folders)?;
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
            Some(self.rescan_sources(&mut outcome)?)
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
            active_index_writer(&mut self.writer),
            &self.f,
            &mut self.watches,
            &mut self.state,
            &self.path_scope,
            paths,
            None,
        )?;
        for folder in folders {
            outcome.absorb(reconcile_forced(
                active_index_writer(&mut self.writer),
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

    /// Tell the versions worker of the documents in `changes` that no event
    /// told, not being in `heard`: saved before the service started, or before
    /// their folder was watched.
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

    /// Walk every source against the catalogue on request, as one batch.
    fn walk_sources(&mut self) -> Result<()> {
        self.runtime
            .activity
            .store(ACTIVITY_INDEXING, Ordering::Relaxed);
        let mut outcome = scan::ReconcileOutcome::default();
        let started = self.rescan_sources(&mut outcome)?;
        self.finish_batch(outcome, &HashSet::new(), Some(started))?;
        self.runtime
            .activity
            .store(ACTIVITY_IDLE, Ordering::Relaxed);
        Ok(())
    }

    /// Send the versions worker one page of the catalogue, if it can take it.
    /// With no worker the pass is over.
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

    /// Walk every source against the catalogue into `outcome`: after events
    /// were dropped, or on request. Returns when the walk began.
    fn rescan_sources(&mut self, outcome: &mut scan::ReconcileOutcome) -> Result<SystemTime> {
        let started = SystemTime::now();
        self.watches.walk_begins()?;
        let roots = self.roots;
        let walked = self
            .watches
            .relist(roots.iter().map(PathBuf::as_path), |watches| {
                scan::reconcile_inline(
                    active_index_writer(&mut self.writer),
                    &self.f,
                    &mut self.state,
                    roots,
                    scan::Unrecorded::MayExist,
                    &mut |dir| {
                        watches.watch(dir);
                    },
                )
            })?;
        // A folder the walk could not read leaves this run unable to vouch
        // for it.
        self.watches.missed |= walked.unread;
        outcome.absorb(walked);
        Ok(started)
    }

    /// Commit the name index and persist the catalogue when `outcome` changed
    /// them, and after a walk of the sources that began at `walk_started`,
    /// record the run for the next start. `heard` holds the paths the events
    /// of the batch named.
    fn finish_batch(
        &mut self,
        outcome: scan::ReconcileOutcome,
        heard: &HashSet<PathBuf>,
        walk_started: Option<SystemTime>,
    ) -> Result<()> {
        if outcome.index_changed {
            active_index_writer(&mut self.writer)
                .commit()
                .context("commit incremental")?;
            recycle_background_writer(&self.index, &mut self.writer)
                .context("recycle index writer")?;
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

fn active_index_writer(writer: &mut Option<IndexWriter>) -> &mut IndexWriter {
    writer.as_mut().expect("watcher index writer is available")
}

fn recycle_background_writer(index: &Index, writer: &mut Option<IndexWriter>) -> Result<()> {
    let wait_result = close_index_writer(writer);
    let next_writer =
        crate::index::background_writer(index).context("open recycled index writer")?;
    *writer = Some(next_writer);
    wait_result
}

fn close_index_writer(writer: &mut Option<IndexWriter>) -> Result<()> {
    writer
        .take()
        .map(IndexWriter::wait_merging_threads)
        .unwrap_or(Ok(()))
        .context("wait previous index writer")
}

fn open_content_writer<'a>(
    index: &Index,
    writer: &'a mut Option<IndexWriter>,
) -> Result<&'a mut IndexWriter> {
    if writer.is_none() {
        *writer = Some(crate::index::background_writer(index).context("content index writer")?);
    }
    Ok(active_index_writer(writer))
}

/// Apply a lifecycle command the run loop leaves to this function: Pause
/// forgets the run record; Rebuild wipes the index/cache and re-indexes names
/// from scratch, then schedules content backfill. Whether the index changed.
fn apply_control_command(
    command: WatchControlCommand,
    writer: &mut IndexWriter,
    content: ContentIndexWrite<'_>,
    f: &Fields,
    state: &mut State,
    roots: &[PathBuf],
    runtime: &WatchRuntime,
    watches: &mut Watches,
) -> Result<bool> {
    match command {
        WatchControlCommand::Pause => {
            // Events are dropped while paused, so the next start must walk,
            // also when a stop comes before the walk of a queued resume.
            watches.forget_run()?;
            // The flag was set when the command was accepted; cleared again,
            // a resume accepted after this pause is waiting in the queue.
            if !runtime.paused.load(Ordering::Relaxed) {
                return Ok(false);
            }
            runtime.activity.store(ACTIVITY_IDLE, Ordering::Relaxed);
            log::info!("indexing paused");
            Ok(false)
        }
        // Handled in the loop, where the reconcile and backfill state live; they
        // never reach this fallback.
        WatchControlCommand::WarmContent
        | WatchControlCommand::Resume
        | WatchControlCommand::Rescan
        | WatchControlCommand::ReindexPath(_) => Ok(false),
        WatchControlCommand::Rebuild => rebuild(writer, content, f, state, roots, runtime, watches),
    }
}

/// Wipe the name index, the content index and both catalogues, re-index names
/// from scratch and commit, even when the walk found nothing. An unplugged
/// source keeps what is recorded of it: no walk can read it again now.
fn rebuild(
    writer: &mut IndexWriter,
    content: ContentIndexWrite<'_>,
    f: &Fields,
    state: &mut State,
    roots: &[PathBuf],
    runtime: &WatchRuntime,
    watches: &mut Watches,
) -> Result<bool> {
    let started = SystemTime::now();
    watches.walk_begins()?;
    runtime.activity.store(ACTIVITY_INDEXING, Ordering::Relaxed);
    log::info!("rebuild requested: clearing index and re-indexing");
    let offline = scan::retained_offline_roots();
    crate::index::delete_all_except(writer, f.path, &offline).context("rebuild clear index")?;
    let content_path = content_fields(content.index)?.path;
    crate::index::delete_all_except(
        open_content_writer(content.index, content.writer)?,
        content_path,
        &offline,
    )
    .context("rebuild clear content index")?;
    // Before the commit: a stop between the two leaves documents to read again,
    // where rows without documents would say there is nothing to read.
    content::clear_content_state(&offline).context("clear content state for rebuild")?;
    active_index_writer(content.writer)
        .commit()
        .context("commit content index rebuild clear")?;
    close_index_writer(content.writer).context("close content writer after rebuild clear")?;
    state.clear_except(&offline);
    let walked = watches.relist(roots.iter().map(PathBuf::as_path), |watches| {
        scan::reconcile_inline(
            writer,
            f,
            state,
            roots,
            scan::Unrecorded::Absent,
            &mut |dir| {
                watches.watch(dir);
            },
        )
    })?;
    watches.missed |= walked.unread;
    // The clear above must reach disk even when the walk found nothing.
    writer.commit().context("commit rebuild")?;
    watches.persist()?;
    state.persist()?;
    watches.record_run(started)?;
    runtime.activity.store(ACTIVITY_IDLE, Ordering::Relaxed);
    Ok(true)
}

/// Offer the versions worker one page of the catalogue.
///
/// Returns whether the pass is finished. This is what covers the saves the
/// watcher could not hear: the kernel's queue overflowed, a pause dropped
/// them, or the service was not running and a walking start or a rescan asked
/// for the pass. The worker compares each catalogue entry against the newest
/// version, so a document that has not changed costs one lookup.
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
    crate::throttle::release_page_cache(&crate::config::state_db_path());
    // The catalogue is mostly not documents, and the worker would learn that one
    // path at a time, after a clone and a queue insert each.
    let documents: Vec<(PathBuf, i64, u64)> = entries
        .into_iter()
        .filter(|(path, _, _)| crate::history::may_be_a_document(path))
        .collect();
    if !documents.is_empty() {
        // Before the page: the worker raises it once it has taken this one.
        has_room.store(false, Ordering::Relaxed);
        let page = crate::history::HistoryEvent::Catalogued(documents);
        if history.send(page).is_err() {
            // No worker, so nobody to wait for.
            has_room.store(true, Ordering::Relaxed);
            return true;
        }
    }
    done
}
