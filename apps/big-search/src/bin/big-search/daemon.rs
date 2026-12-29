//! The `daemon` subcommand: the threads it starts, what stops them, and the
//! socket it answers on.
mod startup;

use crate::index_lock::{acquire_index_lock, daemon_listens};
use anyhow::{Context, Result};
use big_search::daemon_status::{Activity, DaemonStatus};
use big_search::history::{History, SharedHistory};
use big_search::watch::{self, WatchMessage};
use big_search::{catalogue, config, index, ipc, mounts, recovery, scan, settings, throttle};
use startup::startup_sync;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;
use tantivy::{Index, IndexReader};

/// Have the kernel refuse this process, and every extractor it starts, writes
/// outside the folders the daemon keeps its own files in: a disk mounted after
/// the start is writable in the unit's sandbox. Called before any thread
/// starts, since only the calling one is restricted.
fn restrict_writes(socket: &Path) -> Result<()> {
    use landlock::{
        ABI, AccessFs, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus, path_beneath_rules,
    };
    let socket_dir = socket.parent().context("the socket has no folder")?;
    // A rule names an open folder: one missing now could not be written later.
    ipc::ensure_private_socket_dir(socket_dir)?;
    let writable = [
        config::data_dir(),
        socket_dir.to_path_buf(),
        std::env::temp_dir(),
        // Where the extractors' error output goes.
        PathBuf::from("/dev/null"),
        PathBuf::from(throttle::CGROUP_ROOT),
    ];
    let write = AccessFs::from_write(ABI::V3);
    let restricted = Ruleset::default()
        .handle_access(write)?
        .create()?
        .add_rules(path_beneath_rules(writable, write))?
        .restrict_self()
        .context("restrict writes with Landlock")?;
    if restricted.ruleset != RulesetStatus::FullyEnforced {
        log::warn!("this kernel does not enforce every Landlock write restriction");
    }
    Ok(())
}

pub(super) fn cmd_daemon() -> Result<()> {
    // Before anything is written: the data directory must not be readable by
    // other local accounts (it maps the user's whole home).
    config::ensure_private_data_dir().context("secure data directory")?;
    // No runtime directory means no private place for the socket.
    // Serving from `/tmp` instead would put the index behind a socket any local
    // account can replace, so the service refuses to start at all.
    let socket_path = config::socket_path()
        .context("this session has no XDG_RUNTIME_DIR; refusing to serve from /tmp")?;
    settings::log_faults();
    restrict_writes(&socket_path)?;
    // A second daemon must refuse, not steal the socket and deadlock the watcher
    // on the Tantivy writer lock. Held for the whole run.
    let index_lock = acquire_index_lock()?;
    if daemon_listens() {
        log::info!("another big-search daemon is already running; exiting");
        return Ok(());
    }
    // An error, so the unit starts again until the reindex is done.
    let _index_lock =
        index_lock.context("a reindex holds the indexes, or another daemon is starting")?;
    let mut index = index::open_or_create(&config::index_dir())?;
    let content_index = index::open_content_or_create(&config::content_index_dir())?;
    match recovery::open_sound_name_state(false) {
        Ok((cached_paths, mut state)) => {
            recovery::match_name_index(&mut index, cached_paths, &mut state)?;
        }
        // The watcher meets the same failure; searches are answered until it exits.
        Err(error) => {
            log::warn!("name index left as it is, its catalogue cannot be read: {error:#}");
        }
    }

    // Carries what the watcher hears and what the socket asks for, so it wakes for
    // either without a timer.
    let (commands, rx) = std::sync::mpsc::channel::<WatchMessage>();
    let status = Arc::new(DaemonStatus::starting());
    stop_on_signal(commands.clone(), Arc::clone(&status))?;
    // One versions store shared by the watcher (writes) and IPC (answers).
    let history = SharedHistory::new(History::open(&settings::read_config().history));

    // All indexing runs in the watcher thread at background priority; the main
    // thread stays at normal priority so queries are never slowed.
    match throttle::prepare_idle_cgroup() {
        Some(how) => log::info!("indexing runs in its own cgroup ({how})"),
        None => log::info!("indexing shares the service's cgroup (no cgroup delegated)"),
    }
    // One reading of the sources present, for the walk and the mount watch
    // alike: a source that comes between two readings would be in neither.
    let available = settings::available_sources();
    let started: Vec<PathBuf> = available.iter().map(|s| s.path.clone()).collect();
    // The mount baseline is read before the walk starts: a disk mounted during
    // the walk differs from it and starts a rescan.
    let mounts = mounts::MountTable::open().and_then(|mut table| {
        let points = table.points()?;
        Ok((table, points))
    });
    spawn_watcher(
        &index,
        &content_index,
        (commands.clone(), rx),
        Arc::clone(&status),
        &history,
        available,
    )?;
    match mounts {
        Ok((table, points)) => spawn_mount_watch(
            commands.clone(),
            Arc::clone(&status),
            started,
            table,
            points,
        ),
        Err(e) => log::warn!("mounts are not followed: {e}"),
    }

    let (names, contents) = open_query_readers()?;
    let server = ipc::Server {
        names,
        contents,
        commands,
        status,
        origin_db: config::origin_db_path(),
        state_db: config::state_db_path(),
        history,
    };
    server.serve(&socket_path)
}

/// Exit status asking systemd for a restart (`RestartForceExitStatus=`).
const EXIT_RESTART: i32 = 75;

/// How long a stop waits for the watcher, which may be held by a walk or the
/// start's sync for far longer.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// Stop on SIGTERM, which the service manager sends, or SIGINT. Without it a
/// save heard in the last moments before a stop would never reach the
/// versions worker, and the next start would take the file for one that
/// arrived while nothing watched.
fn stop_on_signal(commands: Sender<WatchMessage>, status: Arc<DaemonStatus>) -> Result<()> {
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
    ])
    .context("handle SIGTERM and SIGINT")?;
    std::thread::Builder::new()
        .name("stop".into())
        .spawn(move || {
            if let Some(signal) = signals.forever().next() {
                log::info!("stopping on signal {signal}");
                stop(&commands, &status, 0);
            }
        })
        .context("start the stop thread")?;
    Ok(())
}

/// Ask the watcher to apply what it heard and end the process with `status`;
/// end it here after [`STOP_WAIT`] if the watcher has not.
fn stop(commands: &Sender<WatchMessage>, status: &DaemonStatus, exit_status: i32) -> ! {
    let taken = commands.send(WatchMessage::Stop(exit_status)).is_ok();
    // A watcher that took an earlier stop may still be saving versions.
    if taken || status.activity() != Activity::Failed {
        std::thread::sleep(STOP_WAIT);
        log::warn!("the watcher did not stop within {STOP_WAIT:?}; exiting without it");
    } else {
        // It ended after a failure: a disk full then may have refused this.
        forget_saved_run();
    }
    #[expect(
        clippy::exit,
        reason = "the service manager stops or restarts the unit with this status"
    )]
    std::process::exit(exit_status)
}

/// Follow the mount table. A disk mounted or unmounted inside a source asks the
/// watcher for a rescan, since inotify reports neither; while one waits in the
/// queue, a further change asks for none, as that walk covers it. A source
/// that comes or goes (a removable disk plugged in) changes the roots the
/// daemon started with, so it exits for systemd to start it again with the
/// new set.
fn spawn_mount_watch(
    commands: Sender<WatchMessage>,
    status: Arc<DaemonStatus>,
    started: Vec<PathBuf>,
    mut table: mounts::MountTable,
    mut before: Vec<(PathBuf, u64)>,
) {
    let available = || -> Vec<PathBuf> {
        settings::available_sources()
            .iter()
            .map(|s| s.path.clone())
            .collect()
    };
    let spawned = std::thread::Builder::new()
        .name("mounts".into())
        .spawn(move || {
            let pending = Arc::new(AtomicBool::new(false));
            let mut now = before.clone();
            // Checked before the first wait too: a source that came after the
            // sources were read raises no later event.
            loop {
                if available() != started {
                    log::info!(
                        "a source came or went; stopping with status {EXIT_RESTART} for the service manager to start it again"
                    );
                    stop(&commands, &status, EXIT_RESTART);
                }
                // The rules are compiled at a change inside a source: the
                // watcher writes them at its start, after this thread began.
                let scope = std::cell::LazyCell::new(scan::Scope::compile);
                if mounts::source_mounts_changed(&before, &now, &started, scope)
                    && !queue_mount_walk(&commands, &pending)
                {
                    return;
                }
                before = now;
                now = match table.wait().and_then(|()| table.points()) {
                    Ok(now) => now,
                    Err(e) => {
                        log::warn!("mounts are no longer followed: {e}");
                        return;
                    }
                };
            }
        });
    if let Err(e) = spawned {
        log::warn!("mounts are not followed: {e}");
    }
}

/// Ask the watcher for one walk after a mount change. While an earlier request
/// waits, `pending` is set and nothing is sent: that walk covers this change.
/// False when the watcher is gone.
fn queue_mount_walk(commands: &Sender<WatchMessage>, pending: &Arc<AtomicBool>) -> bool {
    if pending.swap(true, Ordering::Relaxed) {
        return true;
    }
    // allow-noisy-log: one line per queued walk, at most one waiting at a time
    log::info!("a disk was mounted or unmounted in or above a source; rescanning");
    commands
        .send(WatchMessage::MountsChanged(Arc::clone(pending)))
        .is_ok()
}

/// Start the watcher thread: the startup sync, then incremental indexing for
/// the daemon's life. It ends the process if it ever returns.
fn spawn_watcher(
    index: &Index,
    content_index: &Index,
    (commands, rx): (Sender<WatchMessage>, Receiver<WatchMessage>),
    status: Arc<DaemonStatus>,
    history: &SharedHistory,
    available: Vec<&'static settings::Source>,
) -> Result<()> {
    // notify's reader thread takes its creator's class: started on a lowered
    // thread, it reads the kernel's queue in the indexer's idle class.
    let roots = available.iter().map(|source| source.path.clone()).collect();
    let inotify = throttle::spawn_lowered(|| watch::start_inotify(commands, roots))
        .context("start the file watch")??;
    let watch_history = history.clone();
    let watch_index = index.clone();
    let watch_content_index = content_index.clone();
    std::thread::Builder::new()
        .name("watcher".into())
        .spawn(move || {
            let _watcher_exit_guard = WatcherExitGuard(Arc::clone(&status));
            throttle::lower_priority();
            let watched =
                startup_sync(&available, &watch_index, &watch_content_index).and_then(|start| {
                    // The walk's bulk writer leaves its arenas freed and resident.
                    throttle::release_idle_memory();
                    watch::run(
                        watch_index,
                        watch_content_index,
                        watch::WatchScope {
                            roots: &start.roots,
                            dirs: start.dirs,
                            watch_list: start.watch_list,
                            started: start.started,
                            fingerprint: start.fingerprint,
                        },
                        start.state,
                        status,
                        inotify,
                        rx,
                        watch_history,
                    )
                });
            match watched {
                Ok(status) => {
                    log::info!("stopped; exiting with status {status}");
                    #[expect(
                        clippy::exit,
                        reason = "the stop the watcher took ends the daemon, without the exit guard"
                    )]
                    std::process::exit(status);
                }
                Err(e) => log::error!("watcher stopped: {e:#}"),
            }
        })?;
    Ok(())
}

fn open_query_readers() -> Result<(IndexReader, IndexReader)> {
    // Main thread serves queries and lifecycle commands. The readers live for the
    // daemon's life; tantivy's default `OnCommitWithDelay` reloads them on commit.
    // Their own instances of the indexes, mapped for random reads: the watcher's
    // keep read-ahead for merges and scans (see `index::open_for_queries`).
    let name_reader = index::open_for_queries(&config::index_dir())
        .and_then(|index| index::query_reader(&index))
        .context("open name index reader")?;
    let content_reader = index::open_for_queries(&config::content_index_dir())
        .and_then(|index| index::query_reader(&index))
        .context("open content index reader")?;
    Ok((name_reader, content_reader))
}

/// Ends the daemon when its watcher thread does, a start or a panic that
/// failed included, once searches were answered for [`watch::failure_wait`].
struct WatcherExitGuard(Arc<DaemonStatus>);

impl Drop for WatcherExitGuard {
    fn drop(&mut self) {
        let wait = watch::failure_wait();
        log::error!("watcher thread exited; the daemon exits for restart in {wait:?}");
        self.0.set_activity(Activity::Failed);
        // The batch it failed on may be lost: the next start walks.
        forget_saved_run();
        std::thread::sleep(wait);
        // Again: a disk full at the failure may have refused it.
        forget_saved_run();
        std::process::exit(1);
    }
}

/// Have the next start walk every source, whatever this run recorded.
fn forget_saved_run() {
    let forgotten = catalogue::State::open(&config::state_db_path(), catalogue::WATCH_NAMESPACE)
        .and_then(|watch_list| watch::forget_saved_run(&watch_list));
    if let Err(e) = forgotten {
        log::error!("forget the saved folders: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::queue_mount_walk;
    use big_search::watch::WatchMessage;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Guards: performance: a burst of mount changes queues one walk, and the
    /// watcher taking it lets the next change queue another.
    #[test]
    fn mount_burst_queues_one_walk() {
        let (commands, received) = std::sync::mpsc::channel();
        let pending = Arc::new(AtomicBool::new(false));
        for _ in 0..3 {
            assert!(queue_mount_walk(&commands, &pending));
        }
        let queued: Vec<_> = received.try_iter().collect();
        assert_eq!(queued.len(), 1, "a burst queued more than one walk");
        let Some(WatchMessage::MountsChanged(taken)) = queued.into_iter().next() else {
            panic!("the queued message is not a mount walk");
        };
        taken.store(false, Ordering::Relaxed);
        assert!(queue_mount_walk(&commands, &pending));
        assert_eq!(
            received.try_iter().count(),
            1,
            "a later change queued no walk"
        );
    }
}
