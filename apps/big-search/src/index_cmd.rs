//! The `reindex` and `daemon` subcommands: the two that hold the index
//! writers and the daemon lock.

use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8};

pub(super) fn cmd_reindex(tokens: &[String]) -> Result<()> {
    let roots = arguments::operands(tokens)?;
    // A running daemon holds the index writers and the state database, and the
    // recovery below deletes index files from under them.
    let index_lock = acquire_index_lock()?;
    anyhow::ensure!(
        !daemon_listens(),
        "the big-search service is running; use `big-search rebuild` instead, \
         or stop the service first"
    );
    let _index_lock = index_lock.context(
        "another reindex is running, or the service is starting; try again when it is done",
    )?;
    // Resolved before anything is deleted: a mistyped or unreadable root must
    // not empty the index, and a relative one would store paths only this folder can read.
    let explicit_roots = roots
        .into_iter()
        .map(|root| {
            let folder = std::fs::canonicalize(root).with_context(|| format!("reindex {root}"))?;
            std::fs::read_dir(&folder).with_context(|| format!("reindex {root}"))?;
            Ok(folder)
        })
        .collect::<Result<Vec<PathBuf>>>()?;
    throttle::lower_priority();
    settings::seed_config_template();
    scan::seed_user_ignore();
    // The daemon's folder list does not follow this walk; its next start walks.
    // The first state write, so a database that will not open refuses the
    // reindex before any index is touched.
    let (cached_paths, mut state) = open_sound_name_state(true)?;
    watch::forget_saved_run(&state)?;
    let mut index = index::open_or_create(&config::index_dir())?;
    let mut content_index = index::open_content_or_create(&config::content_index_dir())?;
    scan::write_effective_ignore()?;

    let (scan_roots, rebuild_content_from_state) = if explicit_roots.is_empty() {
        reconcile_plan(&mut index, &mut content_index, cached_paths, &mut state)?
    } else {
        explicit_rebuild_plan(explicit_roots, &index, &mut content_index, &mut state)?
    };
    content::mark_older_readings_stale()?;

    let t0 = Instant::now();
    let mut name_writer = index::bulk_writer(&index)?;
    name_writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let synced = scan::sync(&mut name_writer, &scan_roots, &mut state);
    let merged = index::merge_into_one_segment(name_writer).context("merge the name index");
    let sync_outcome = synced?;
    merged?;
    let names = index::document_count(&index.reader()?);
    println!(
        "indexed {names} names in {:.2}s",
        t0.elapsed().as_secs_f64()
    );
    log::info!(
        "sync touched {} files that may need content/metadata",
        sync_outcome.content_candidates
    );
    let c = if settings::content_index_enabled() {
        if rebuild_content_from_state {
            content::clear_content_state(&[])?;
        }
        let indexed = content::index_pending_catalog(&content_index)?;
        index::mark_content_state_synced(&config::content_index_dir())?;
        indexed
    } else {
        clear_content_sidecar(&content_index)?;
        0
    };
    state.persist()?;
    print_reindex_summary(t0, names, c);
    Ok(())
}

fn print_reindex_summary(t0: Instant, names: u64, c: u64) {
    if settings::content_index_enabled() {
        println!(
            "{} content for {c} files ({:.2}s total)",
            green("extracted"),
            t0.elapsed().as_secs_f64()
        );
    } else {
        println!(
            "{} ({:.2}s total)",
            yellow("content disabled; indexed filenames only"),
            t0.elapsed().as_secs_f64()
        );
    }
    // Machine-readable line for the metadata on/off benchmark. RUSAGE_SELF
    // aggregates the worker threads; VmHWM is the whole-process peak.
    if std::env::var_os("BIG_SEARCH_BENCH").is_some() {
        println!(
            "BENCH names={names} content={c} wall_ms={:.1} cpu_ms={:.1} peak_rss_kb={}",
            t0.elapsed().as_secs_f64() * 1000.0,
            self_cpu_ms(),
            peak_rss_kb()
        );
    }
}

/// A reindex of the configured sources: reconcile what changed, rebuilding
/// only what an empty or divergent index forces.
fn reconcile_plan(
    index: &mut tantivy::Index,
    content_index: &mut tantivy::Index,
    cached_paths: u64,
    state: &mut catalogue::State,
) -> Result<(Vec<PathBuf>, bool)> {
    recover_inflated_index(index, cached_paths, state)?;
    // Config-driven: reconcile the available sources, keeping offline
    // removable/network sources catalogued (a reindex while a device is
    // unplugged must not drop it). A fresh/recreated index starts empty.
    let sources = settings::sources();
    let available: Vec<PathBuf> = settings::available_sources()
        .iter()
        .map(|s| s.path.clone())
        .collect();
    log::info!(
        "scan sources: {:?} (of {} configured)",
        available,
        sources.all().len()
    );
    if index::document_count(&index.reader()?) == 0 {
        state.clear();
        *content_index = index::recreate_content_on_disk(&config::content_index_dir())?;
        content::clear_content_state(&[])?;
    } else {
        ensure_content_state_matches_index(content_index)?;
    }
    Ok((
        available,
        !index::is_content_state_synced(&config::content_index_dir()),
    ))
}

/// A reindex of explicit roots: a clean full rebuild of exactly those paths.
fn explicit_rebuild_plan(
    explicit: Vec<PathBuf>,
    index: &tantivy::Index,
    content_index: &mut tantivy::Index,
    state: &mut catalogue::State,
) -> Result<(Vec<PathBuf>, bool)> {
    log::info!("scan roots (explicit): {explicit:?}");
    state.clear();
    let mut writer = index::bulk_writer(index)?;
    writer.delete_all_documents()?;
    writer.commit()?;
    *content_index = index::recreate_content_on_disk(&config::content_index_dir())?;
    content::clear_content_state(&[])?;
    Ok((explicit, false))
}

fn clear_content_sidecar(content_index: &tantivy::Index) -> Result<()> {
    content::clear_content_state(&[])?;
    let mut writer = index::content_writer(content_index).context("content writer")?;
    writer.delete_all_documents()?;
    writer.commit().context("clear content index")?;
    index::mark_content_state_synced(&config::content_index_dir())
}

fn ensure_content_state_matches_index(content_index: &tantivy::Index) -> Result<()> {
    if index::is_content_state_synced(&config::content_index_dir()) {
        return Ok(());
    }
    let cached_content_paths = catalogue::State::open(
        &crate::config::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    )?
    .count()?;
    if cached_content_paths == 0 {
        return Ok(());
    }
    // Only an empty index proves the rows lie: policy-skipped files and files
    // with no extractable body keep a row without a document, so fewer documents
    // than rows is normal and must not wipe the extraction done so far.
    let indexed_content_documents = index::document_count(&content_index.reader()?);
    if indexed_content_documents == 0 {
        log::warn!(
            "content index/state divergence detected: {indexed_content_documents} content docs for {cached_content_paths} cached paths; rebuilding content cache"
        );
        content::clear_content_state(&[])?;
    }
    Ok(())
}

/// Peak resident set of this process (KB), from `/proc/self/status` `VmHWM`.
fn peak_rss_kb() -> i64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("VmHWM:")
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|kb| kb.parse().ok())
            })
        })
        .unwrap_or(0)
}

/// Total CPU time of this process (all threads), milliseconds, via `getrusage`.
fn self_cpu_ms() -> f64 {
    // SAFETY: an all-zero `rusage` is a valid value of the C struct.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is valid for writes of a whole rusage.
    unsafe {
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
    }
    let ms = |tv: libc::timeval| tv.tv_sec as f64 * 1000.0 + tv.tv_usec as f64 / 1000.0;
    ms(usage.ru_utime) + ms(usage.ru_stime)
}

/// Take the lock at [`config::lock_path`] without waiting: `None` when another
/// process holds it. Keep the file open for as long as the indexes are used; the
/// kernel releases the lock with it, also after a crash.
fn acquire_index_lock() -> Result<Option<std::fs::File>> {
    let path = config::lock_path();
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false) // never written
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("lock {}", path.display()))
        }
    }
}

/// Whether a daemon of this session accepts connections, as the kernel lists
/// its socket: the unit lets the daemon connect to none. Asked beside the lock,
/// which a daemon of an earlier version, still running after an upgrade, holds
/// elsewhere.
fn daemon_listens() -> bool {
    /// `__SO_ACCEPTCON`, the flags of a socket that listens.
    const LISTENS: &str = "00010000";
    let Some(socket) = config::socket_path() else {
        return false;
    };
    std::fs::read_to_string("/proc/net/unix").is_ok_and(|sockets| {
        // Num: RefCount Protocol Flags Type St Inode Path
        sockets.lines().any(|line| {
            line.split_whitespace().nth(3) == Some(LISTENS)
                && socket
                    .to_str()
                    .is_some_and(|path| line.ends_with(&format!(" {path}")))
        })
    })
}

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
    match open_sound_name_state(false) {
        Ok((cached_paths, mut state)) => {
            recover_inflated_index(&mut index, cached_paths, &mut state)?;
        }
        // The watcher meets the same failure; searches are answered until it exits.
        Err(error) => {
            log::warn!("name index left as it is, its catalogue cannot be read: {error:#}");
        }
    }

    // `paused` and `activity` mirror indexing state for `status`; the channel
    // carries both fs events and lifecycle commands so the watcher reacts without
    // a polling timer. `pending_content` counts deferred extractions.
    let (commands, rx) = std::sync::mpsc::channel::<watch::WatchMessage>();
    let control = ipc::Control {
        commands,
        paused: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        activity: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(watch::ACTIVITY_INDEXING)),
        pending_content: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        unwatched_dirs: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    stop_on_signal(control.commands.clone(), control.activity.clone())?;
    // One versions store shared by the watcher (writes) and IPC (answers).
    let history = big_search::history::SharedHistory::new(big_search::history::History::open(
        &big_search_config::read().history,
    ));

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
    spawn_watcher(&index, &content_index, &control, rx, &history, available)?;
    match mounts {
        Ok((table, points)) => spawn_mount_watch(
            control.commands.clone(),
            control.activity.clone(),
            started,
            table,
            points,
        ),
        Err(e) => log::warn!("mounts are not followed: {e}"),
    }

    let (name_reader, content_reader) = open_query_readers()?;
    ipc::serve(
        name_reader,
        content_reader,
        &socket_path,
        control,
        config::origin_db_path(),
        config::state_db_path(),
        history,
    )
}

/// Exit status asking systemd for a restart (`RestartForceExitStatus=`).
const EXIT_RESTART: i32 = 75;

/// How long a stop waits for the watcher, which may be held by a walk or the
/// start's sync for far longer.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Stop on SIGTERM, which the service manager sends, or SIGINT. Without it a
/// save heard in the last moments before a stop would never reach the
/// versions worker, and the next start would take the file for one that
/// arrived while nothing watched.
fn stop_on_signal(
    commands: std::sync::mpsc::Sender<watch::WatchMessage>,
    activity: Arc<AtomicU8>,
) -> Result<()> {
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
                stop(&commands, &activity, 0);
            }
        })
        .context("start the stop thread")?;
    Ok(())
}

/// Ask the watcher to apply what it heard and end the process with `status`;
/// end it here after [`STOP_WAIT`] if the watcher has not.
fn stop(
    commands: &std::sync::mpsc::Sender<watch::WatchMessage>,
    activity: &AtomicU8,
    status: i32,
) -> ! {
    let taken = commands.send(watch::WatchMessage::Stop(status)).is_ok();
    // A watcher that took an earlier stop may still be saving versions; after a
    // failure there is nothing to wait for.
    if taken || activity.load(Ordering::Relaxed) != watch::ACTIVITY_FAILED {
        std::thread::sleep(STOP_WAIT);
        log::warn!("the watcher did not stop within {STOP_WAIT:?}; exiting without it");
    }
    #[expect(
        clippy::exit,
        reason = "the service manager stops or restarts the unit with this status"
    )]
    std::process::exit(status)
}

/// Follow the mount table. A disk mounted or unmounted inside a source asks the
/// watcher for a rescan, since inotify reports neither; while one waits in the
/// queue, a further change asks for none, as that walk covers it. A source
/// that comes or goes (a removable disk plugged in) changes the roots the
/// daemon started with, so it exits for systemd to start it again with the
/// new set.
fn spawn_mount_watch(
    commands: std::sync::mpsc::Sender<watch::WatchMessage>,
    activity: Arc<AtomicU8>,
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
                    stop(&commands, &activity, EXIT_RESTART);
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
fn queue_mount_walk(
    commands: &std::sync::mpsc::Sender<watch::WatchMessage>,
    pending: &Arc<AtomicBool>,
) -> bool {
    if pending.swap(true, Ordering::Relaxed) {
        return true;
    }
    // allow-noisy-log: one line per queued walk, at most one waiting at a time
    log::info!("a disk was mounted or unmounted in or above a source; rescanning");
    commands
        .send(watch::WatchMessage::MountsChanged(Arc::clone(pending)))
        .is_ok()
}

/// Start the watcher thread: the startup sync, then incremental indexing for
/// the daemon's life. It ends the process if it ever returns.
fn spawn_watcher(
    index: &tantivy::Index,
    content_index: &tantivy::Index,
    control: &ipc::Control,
    rx: std::sync::mpsc::Receiver<watch::WatchMessage>,
    history: &big_search::history::SharedHistory,
    available: Vec<&'static settings::Source>,
) -> Result<()> {
    // notify's reader thread takes its creator's class: started on a lowered
    // thread, it reads the kernel's queue in the indexer's idle class.
    let roots = available.iter().map(|source| source.path.clone()).collect();
    let commands = control.commands.clone();
    let inotify = throttle::spawn_lowered(|| watch::start_inotify(commands, roots))
        .context("start the file watch")??;
    let watch_history = history.clone();
    let watch_paused = control.paused.clone();
    let watch_activity = control.activity.clone();
    let watch_pending_content = control.pending_content.clone();
    let watch_unwatched_dirs = control.unwatched_dirs.clone();
    let watch_index = index.clone();
    let watch_content_index = content_index.clone();
    std::thread::Builder::new()
        .name("watcher".into())
        .spawn(move || {
            let _watcher_exit_guard = WatcherExitGuard {
                activity: watch_activity.clone(),
            };
            throttle::lower_priority();
            let watched = startup_sync(
                &available,
                &watch_index,
                &watch_content_index,
                &watch_pending_content,
                &watch_activity,
            )
            .and_then(|start| {
                // Startup sync + first backfill batch allocate bulk writer arenas;
                // return the freed pages before settling into the resident loop.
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
                    watch::WatchRuntime::new(
                        watch_paused,
                        watch_activity,
                        watch_pending_content,
                        watch_unwatched_dirs,
                    ),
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

/// What the startup sync hands to the incremental watcher.
struct StartupSync {
    roots: Vec<PathBuf>,
    state: catalogue::State,
    dirs: watch::StartDirs,
    watch_list: catalogue::State,
    started: std::time::SystemTime,
    fingerprint: Option<i64>,
}

/// Find the folders to watch: the list the last run saved when it still
/// applies, else a walk that reconciles the catalogue with the disk, prunes
/// stale content and extracts the first content batch.
fn startup_sync(
    available: &[&settings::Source],
    index: &tantivy::Index,
    content_index: &tantivy::Index,
    pending_content: &std::sync::atomic::AtomicU64,
    activity: &std::sync::atomic::AtomicU8,
) -> Result<StartupSync> {
    let started = std::time::SystemTime::now();
    if !settings::content_index_enabled() {
        clear_content_sidecar(content_index)?;
    }
    let roots: Vec<PathBuf> = available.iter().map(|s| s.path.clone()).collect();
    log::debug!("scan sources: {roots:?}");
    let fingerprint = run_fingerprint(&roots)?;
    // A removable disk or a network folder changes on other machines, where
    // folder times need not move (FAT and exFAT written by Windows). The scope
    // is compiled after run_fingerprint writes the rules it reads.
    let scope = scan::Scope::compile();
    let detachable = available.iter().any(|s| settings::is_detachable(s, &scope));
    let empty = index::document_count(&index.reader()?) == 0;
    let mut state = startup_name_state(empty, content_index)?;
    let mut watch_list =
        catalogue::State::open(&config::state_db_path(), catalogue::WATCH_NAMESPACE)?;
    // The walk reads the metadata of every entry of the sources. An index
    // whose last run watched every folder, under the same available sources
    // and ignore rules, watches that list again instead; `big-search rescan`
    // walks on request. A clock set back since that run makes folder times
    // useless for the catch-up.
    if !empty
        && !detachable
        && let Some((dirs, last_started)) = trusted_saved_list(&watch_list, fingerprint, started)
    {
        log::info!("watching {} saved folders; no startup walk", dirs.len());
        return Ok(StartupSync {
            roots,
            state,
            dirs: watch::StartDirs::Saved(dirs, last_started),
            watch_list,
            started,
            fingerprint,
        });
    }
    // A start cut short during the walk must walk again, so a record that
    // cannot be dropped must not outlive this start.
    watch::forget_saved_run(&watch_list).context("forget the saved folders")?;
    watch_list.clear();
    let (initial_watch_dirs, unread) = walk_at_start(
        index,
        content_index,
        &roots,
        &mut state,
        pending_content,
        activity,
    )?;
    Ok(StartupSync {
        roots,
        state,
        dirs: watch::StartDirs::Walked(initial_watch_dirs, unread),
        watch_list,
        started,
        fingerprint,
    })
}

/// The fingerprint a run is recorded under: the sources, the effective ignore
/// rules and the global git ignore file the walker honors too. `None` when the
/// rules could not be written, and then the run records nothing.
fn run_fingerprint(roots: &[PathBuf]) -> Result<Option<i64>> {
    let rules = match scan::write_effective_ignore() {
        Ok(rules) => rules,
        // With no rules written before, a walk would index what they exclude.
        Err(e) if !config::effective_ignore().exists() => return Err(e.context("ignore rules")),
        Err(e) => {
            log::warn!("ignore file: {e:#}");
            return Ok(None);
        }
    };
    let git_excludes = match ignore::gitignore::gitconfig_excludes_path() {
        Some(path) => match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                log::warn!("{}: {e}", path.display());
                return Ok(None);
            }
        },
        None => Vec::new(),
    };
    Ok(Some(watch::fingerprint(roots, &rules, &git_excludes)))
}

/// The startup walk: reconcile the catalogue with the disk, prune stale
/// content and extract the first content batch. The folders it saw, and
/// whether one could not be read for a reason other than permission.
fn walk_at_start(
    index: &tantivy::Index,
    content_index: &tantivy::Index,
    roots: &[PathBuf],
    state: &mut catalogue::State,
    pending_content: &std::sync::atomic::AtomicU64,
    activity: &std::sync::atomic::AtomicU8,
) -> Result<(Vec<PathBuf>, bool)> {
    // The index may be missing most of the catalogue: going on from it silently
    // is worse than a visible failure and a fresh attempt.
    let sync_outcome = sync_with_retry(index, roots, state).context("sync failed after retries")?;
    log::debug!(
        "sync: {} changed files may need content",
        sync_outcome.content_candidates
    );
    // What a failed save leaves stays in memory, and the next save writes it.
    if let Err(e) = state.persist() {
        log::warn!("save the catalogue after the walk: {e:#}");
    }
    prune_content_at_start(content_index);
    backfill_first_batch(content_index, pending_content, activity);
    if let Err(e) = state.persist() {
        log::warn!("save the catalogue after the first content batch: {e:#}");
    }
    Ok((sync_outcome.visible_dirs, sync_outcome.unread))
}

/// The saved folders and when their run started, when the record matches
/// `fingerprint` and the clock has not gone back past that start.
fn trusted_saved_list(
    watch_list: &catalogue::State,
    fingerprint: Option<i64>,
    started: std::time::SystemTime,
) -> Option<(Vec<(PathBuf, u64)>, std::time::SystemTime)> {
    let last_started = watch::saved_run_started(watch_list, fingerprint?)?;
    if last_started > started {
        return None;
    }
    Some((saved_watch_dirs(watch_list)?, last_started))
}

/// Every folder of the saved list with its inode, in path order, or None when
/// the list is empty or unreadable.
fn saved_watch_dirs(watch_list: &catalogue::State) -> Option<Vec<(PathBuf, u64)>> {
    const PAGE: usize = 4096;
    let mut dirs = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = match watch_list.entries_after(after.as_deref(), PAGE) {
            Ok(page) => page,
            Err(e) => {
                log::warn!("read the saved folders: {e:#}");
                return None;
            }
        };
        let full = page.len() == PAGE;
        after = page
            .last()
            .map(|(path, _, _)| path.to_string_lossy().into_owned());
        dirs.extend(page.into_iter().map(|(path, _, inode)| (path, inode)));
        if !full {
            break;
        }
    }
    (!dirs.is_empty()).then_some(dirs)
}

/// The name state the startup walk reconciles against.
fn startup_name_state(empty: bool, content_index: &tantivy::Index) -> Result<catalogue::State> {
    // An empty name index is rebuilt from the walk below. The content
    // index is another matter: its rows are kept unless it is empty too,
    // the same rule as for a full one: a new name schema (which
    // recreates the name index) must not re-extract every document,
    // hours on a slow disk. Rows of files gone by then are pruned after
    // the walk.
    if let Err(e) = ensure_content_state_matches_index(content_index) {
        log::warn!("check content index state: {e:#}");
    }
    if let Err(e) = content::mark_older_readings_stale() {
        log::warn!("mark documents to read again: {e:#}");
    }
    let mut state = catalogue::State::open(&config::state_db_path(), catalogue::NAME_NAMESPACE)?;
    if empty {
        state.clear();
    }
    Ok(state)
}

/// The name catalogue and how many paths it holds. A damaged database is set
/// aside for a new one: it holds nothing a walk does not find again. Called with
/// the index lock held, before anything else opens the database.
///
/// Every page is read when `read_all` asks, and after a run that left no
/// record: damage may be what it failed on.
fn open_sound_name_state(read_all: bool) -> Result<(u64, catalogue::State)> {
    let db_path = config::state_db_path();
    let open = || {
        let state = catalogue::State::open(&db_path, catalogue::NAME_NAMESPACE)?;
        if read_all || !watch::run_is_recorded(&state)? {
            state.check()?;
        }
        Ok((state.count()? as u64, state))
    };
    open().or_else(|error| {
        if !catalogue::is_damage(&error) {
            return Err(error);
        }
        let aside = catalogue::set_aside(&db_path)?;
        // The content documents have no rows left to find them by.
        index::clear_unreferenced_pruned(&config::content_index_dir());
        log::warn!(
            "the state database was damaged ({error:#}); it is now {}, and every source is read again",
            aside.display()
        );
        open()
    })
}

fn prune_content_at_start(content_index: &tantivy::Index) {
    // The sync just deleted every catalogue row whose file is
    // gone. Their content documents would otherwise keep
    // answering searches, so clear them before serving, and
    // uncapped, because a first start after an upgrade can face
    // millions of them and the per-pass cap would take days.
    match content::prune_orphaned_content(content_index, usize::MAX) {
        Ok((0, _)) => {}
        Ok((removed, _)) => {
            log::info!("content prune: dropped {removed} row(s) for deleted files")
        }
        Err(e) => log::warn!("content prune at start failed: {e:#}"),
    }
    // Documents no state row references at all, left behind by
    // every past `clear_content_state`. Only a walk of the index
    // itself finds them.
    match content::prune_unreferenced_content_docs(content_index) {
        Ok(0) => {}
        Ok(removed) => {
            log::info!("content prune: dropped {removed} unreferenced document(s)")
        }
        Err(e) => log::warn!("unreferenced content prune failed: {e:#}"),
    }
}

/// Extract the first content batch of this start, publishing progress for
/// `status`.
fn backfill_first_batch(
    content_index: &tantivy::Index,
    pending_content: &std::sync::atomic::AtomicU64,
    activity: &std::sync::atomic::AtomicU8,
) {
    let content_limit = content::daemon_batch_limit();
    match content::pending_catalog_batch(content_limit, settings::content_cooldown()) {
        Ok(pending_batch) => {
            if let Err(e) = content::record_skipped_candidates(&pending_batch.non_candidates) {
                log::warn!("record policy-skipped entries: {e:#}");
            }
            log::debug!(
                "content backfill: {} files this start, {} deferred by cooldown (limit {content_limit} files / {} MiB)",
                pending_batch.files.len(),
                pending_batch.deferred.len(),
                content::daemon_batch_byte_limit() / (1 << 20),
            );
            pending_content.store(
                pending_batch.deferred.len() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            activity.store(
                watch::ACTIVITY_BACKFILLING,
                std::sync::atomic::Ordering::Relaxed,
            );
            if let Err(e) = content::index_content_limited(
                content_index,
                pending_batch.files,
                Some(content_limit),
            ) {
                log::error!("content pass failed: {e:#}");
            }
            activity.store(watch::ACTIVITY_IDLE, std::sync::atomic::Ordering::Relaxed);
            if !pending_batch.has_more
                && pending_batch.deferred.is_empty()
                && let Err(e) = index::mark_content_state_synced(&config::content_index_dir())
            {
                log::warn!("mark content index synced: {e:#}");
            }
        }
        Err(e) => log::error!("content backfill selection failed: {e:#}"),
    }
}

fn open_query_readers() -> Result<(tantivy::IndexReader, tantivy::IndexReader)> {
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
struct WatcherExitGuard {
    activity: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl Drop for WatcherExitGuard {
    fn drop(&mut self) {
        let wait = watch::failure_wait();
        log::error!("watcher thread exited; the daemon exits for restart in {wait:?}");
        self.activity
            .store(watch::ACTIVITY_FAILED, std::sync::atomic::Ordering::Relaxed);
        // The batch it failed on may be lost: the next start walks.
        let forget_run = || {
            let forgotten =
                catalogue::State::open(&config::state_db_path(), catalogue::WATCH_NAMESPACE)
                    .and_then(|watch_list| watch::forget_saved_run(&watch_list));
            if let Err(e) = forgotten {
                log::error!("forget the saved folders: {e:#}");
            }
        };
        forget_run();
        std::thread::sleep(wait);
        // Again: a disk full at the failure may have refused it.
        forget_run();
        std::process::exit(1);
    }
}

/// Startup reconcile with bounded retries: a transient failure (slow mount,
/// I/O hiccup) gets two more chances before the daemon gives up and exits.
fn sync_with_retry(
    index: &tantivy::Index,
    roots: &[PathBuf],
    state: &mut catalogue::State,
) -> Result<scan::SyncOutcome> {
    const ATTEMPTS: u32 = 3;
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(10);
    let mut last_error = None;
    for attempt in 1..=ATTEMPTS {
        match index::bulk_writer(index).and_then(|mut writer| scan::sync(&mut writer, roots, state))
        {
            Ok(count) => return Ok(count),
            // The next start replaces the database; trying again would not.
            Err(e) if catalogue::is_damage(&e) => return Err(e),
            Err(e) => {
                log::warn!("sync attempt {attempt}/{ATTEMPTS} failed: {e:#}");
                last_error = Some(e);
                if attempt < ATTEMPTS {
                    std::thread::sleep(RETRY_DELAY);
                }
            }
        }
    }
    Err(last_error.expect("at least one sync attempt ran"))
}

fn recover_inflated_index(
    index: &mut tantivy::Index,
    cached_paths: u64,
    cached_state: &mut catalogue::State,
) -> Result<()> {
    let indexed_documents = index::document_count(&index.reader()?);
    if !index::is_divergent_document_count(indexed_documents, cached_paths) {
        return Ok(());
    }

    if index::is_deflated_document_count(indexed_documents, cached_paths) {
        let deficit = cached_paths.saturating_sub(indexed_documents);
        if deficit <= index::max_repairable_name_deficit(cached_paths) {
            log::warn!(
                "index/cache deficit detected: {deficit} missing name docs; repairing index"
            );
            index::repair_deflated_against_state(index, cached_state)?;
            return Ok(());
        }
    }

    log::warn!(
        "index/cache divergence detected: {indexed_documents} indexed docs for {} cached paths; rebuilding index",
        cached_paths
    );
    *index = index::recreate_on_disk(&config::index_dir())?;
    cached_state.clear();
    cached_state.persist()?;
    Ok(())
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
