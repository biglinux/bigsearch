use super::event_batch::{MAX_FOLDERS, MAX_PATHS, Rescan};
use super::*;
use crate::history::HistoryEvent;
use crate::test_env::{ENV_LOCK, EnvVarGuard, scratch_dir};
use notify::event::{CreateKind, EventKind, Flag, ModifyKind, RenameMode};
use std::collections::BTreeSet;

/// Guards: persisted data: a rename the inotify thread passes on after the
/// stop, behind a request, still reaches the versions worker.
#[test]
fn stop_window_keeps_late_rename() {
    let _lock = ENV_LOCK.lock().unwrap();
    let base = scratch_dir("bs-watch-stop");
    let _data = EnvVarGuard::set("XDG_DATA_HOME", base.join("data").to_str().unwrap());
    let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.join("config").to_str().unwrap());
    let roots = [base.join("docs")];
    let (watch_loop, tx, history_rx) = stopping_loop(&base, &roots);
    let (from, to) = (roots[0].join("a.txt"), roots[0].join("b.txt"));
    let renamed = notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
        .add_path(from.clone())
        .add_path(to.clone());
    tx.send(WatchMessage::Stop(0)).unwrap();
    tx.send(WatchMessage::ControlCommand(
        WatchControlCommand::WarmContent,
    ))
    .unwrap();
    // Well inside the window, and after the loop took the stop.
    let heard = Arc::clone(&watch_loop.heard);
    let late = std::thread::spawn(move || {
        std::thread::sleep(DEBOUNCE / 5);
        heard.hear(Ok(renamed));
    });
    assert_eq!(watch_loop.run_until_stopped().unwrap(), 0);
    late.join().unwrap();
    let heard: Vec<HistoryEvent> = history_rx.try_iter().collect();
    assert!(
        heard
            .iter()
            .any(|event| matches!(event, HistoryEvent::Renamed(a, b) if *a == from && *b == to)),
        "the versions worker heard {} events, not the rename",
        heard.len()
    );
}

/// Guards: persisted data: saves and renames heard while paused, before and
/// after a stop, still reach the versions worker, or the next start parks
/// those documents' rows.
#[test]
fn paused_loop_keeps_history_events() {
    let _lock = ENV_LOCK.lock().unwrap();
    let base = scratch_dir("bs-watch-paused");
    let _data = EnvVarGuard::set("XDG_DATA_HOME", base.join("data").to_str().unwrap());
    let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.join("config").to_str().unwrap());
    let roots = [base.join("docs")];
    let (watch_loop, tx, history_rx) = stopping_loop(&base, &roots);
    watch_loop.runtime.paused.store(true, Ordering::Relaxed);
    let saved = roots[0].join("a.odt");
    let (from, to) = (roots[0].join("b.odt"), roots[0].join("c.odt"));
    let renamed = notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
        .add_path(from.clone())
        .add_path(to.clone());
    watch_loop.heard.hear(Ok(created(saved.clone())));
    tx.send(WatchMessage::Stop(0)).unwrap();
    let heard = Arc::clone(&watch_loop.heard);
    let late = std::thread::spawn(move || {
        std::thread::sleep(DEBOUNCE / 5);
        heard.hear(Ok(renamed));
    });
    assert_eq!(watch_loop.run_until_stopped().unwrap(), 0);
    late.join().unwrap();
    let heard: Vec<HistoryEvent> = history_rx.try_iter().collect();
    assert!(
        heard
            .iter()
            .any(|event| matches!(event, HistoryEvent::Changed(path) if *path == saved)),
        "a save heard while paused never reached the versions worker"
    );
    assert!(
        heard
            .iter()
            .any(|event| matches!(event, HistoryEvent::Renamed(a, b) if *a == from && *b == to)),
        "a rename heard at a stop while paused never reached the versions worker"
    );
}

/// A burst past [`MAX_PATHS`] collapses into the folders that hold its
/// paths, a source standing for itself, and past [`MAX_FOLDERS`] into a walk
/// of the sources, told apart from a kernel overflow; the loop is woken once
/// per batch.
#[test]
fn heard_paths_collapse_then_rescan() {
    let root = PathBuf::from("/r");
    let (tx, rx) = std::sync::mpsc::channel();
    let heard = Heard::new(vec![root.clone()], tx);
    let hear = |path: PathBuf| heard.hear(Ok(created(path)));
    let folders =
        |paths: &[&str]| -> BTreeSet<PathBuf> { paths.iter().map(PathBuf::from).collect() };

    for n in 0..=MAX_PATHS {
        hear(root.join(["a", "b/c"][n % 2]).join(format!("f{n}")));
    }
    hear(root.join("a/late"));
    let batch = heard.take().unwrap();
    assert!(batch.paths.is_empty() && batch.rescan.is_none());
    assert_eq!(batch.folders, folders(&["/r/a", "/r/b/c"]));
    assert_eq!(rx.try_iter().count(), 1, "one wake per batch");

    hear(root.clone());
    for n in 0..MAX_PATHS {
        hear(root.join("a").join(format!("f{n}")));
    }
    let batch = heard.take().unwrap();
    assert_eq!(batch.folders, folders(&["/r"]));

    for n in 0..=MAX_PATHS {
        hear(root.join(format!("d{}/f{n}", n % (MAX_FOLDERS + 1))));
    }
    hear(root.join("after"));
    let batch = heard.take().unwrap();
    assert_eq!(batch.rescan, Some(Rescan::Collapsed));
    assert!(batch.paths.is_empty() && batch.folders.is_empty());
    assert!(heard.take().is_none());

    hear(root.join("before"));
    heard.hear(Ok(
        notify::Event::new(EventKind::Other).set_flag(Flag::Rescan)
    ));
    let batch = heard.take().unwrap();
    assert_eq!(batch.rescan, Some(Rescan::Overflowed));
    assert!(batch.paths.is_empty());
}

/// Guards: an in-place save heard among more paths than a batch holds still
/// reaches the catalogue, through the walk of its folder.
#[test]
fn collapsed_folder_reads_changes() {
    let _lock = ENV_LOCK.lock().unwrap();
    let base = scratch_dir("bs-watch-collapse");
    let _data = EnvVarGuard::set("XDG_DATA_HOME", base.join("data").to_str().unwrap());
    let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.join("config").to_str().unwrap());
    let roots = [base.join("docs")];
    let folder = roots[0].join("sub");
    let file = folder.join("a.txt");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(&file, "a").unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    watch_loop.walk_sources().unwrap();
    let size = |watch_loop: &WatchLoop<'_>| watch_loop.state.recorded(&file).map(|(_, size)| size);
    assert_eq!(size(&watch_loop), Some(1));

    // Rewritten in place, so its folder's time does not move.
    std::fs::write(&file, "edited").unwrap();
    for n in 0..=MAX_PATHS {
        watch_loop
            .heard
            .hear(Ok(created(folder.join(format!("unpacked-{n}")))));
    }
    let batch = watch_loop.heard.take().unwrap();
    assert_eq!(batch.folders, BTreeSet::from([folder]));
    watch_loop.apply_batch(batch).unwrap();
    assert_eq!(size(&watch_loop), Some(6));
}

fn created(path: PathBuf) -> notify::Event {
    notify::Event::new(EventKind::Create(CreateKind::File)).add_path(path)
}

/// A watcher loop over `roots` with its index and catalogue under `base`, and
/// the ends a test drives it through: its message sender and what the
/// versions worker hears.
fn stopping_loop<'a>(
    base: &std::path::Path,
    roots: &'a [PathBuf],
) -> (WatchLoop<'a>, Sender<WatchMessage>, Receiver<HistoryEvent>) {
    let index = crate::index::open_or_create(&base.join("index")).unwrap();
    let content_index = crate::index::create_content_fixture(
        &base.join("content"),
        tantivy::schema::IndexRecordOption::Basic,
    )
    .unwrap();
    let state_db = base.join("state.db");
    let (tx, rx) = std::sync::mpsc::channel();
    let (history_tx, history_rx) = std::sync::mpsc::channel();
    let runtime = WatchRuntime::new(
        Arc::default(),
        Arc::default(),
        Arc::default(),
        Arc::default(),
    );
    let watch_list = State::empty(&state_db, crate::catalogue::WATCH_NAMESPACE).unwrap();
    let inotify = start_inotify(tx.clone(), roots.to_vec()).unwrap();
    let watches = Watches::new(inotify.watcher, &runtime, watch_list, None);
    let watch_loop = WatchLoop {
        content_backfill: ContentBackfill::new(Arc::default()),
        stop_status: None,
        history_pass_done: true,
        history_cursor: None,
        history_tx: Some(history_tx),
        origin_writer: origin::OriginWriter::disabled(),
        watches,
        heard: inotify.heard,
        path_scope: scan::Scope::compile(),
        content_writer: None,
        writer: Some(crate::index::background_writer(&index).unwrap()),
        content_fields: content_fields(&content_index).unwrap(),
        f: fields(&index).unwrap(),
        rx,
        runtime,
        state: State::empty(&state_db, crate::catalogue::NAME_NAMESPACE).unwrap(),
        roots,
        content_index,
        index,
    };
    (watch_loop, tx, history_rx)
}

/// A rescan offers every document to the versions worker and has every
/// file's content checked.
#[test]
fn rescan_begins_both_passes() {
    let _lock = ENV_LOCK.lock().unwrap();
    let base = scratch_dir("bs-history-pass");
    let _data = EnvVarGuard::set("XDG_DATA_HOME", base.join("data").to_str().unwrap());
    let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.join("config").to_str().unwrap());
    let roots = [base.join("docs")];
    std::fs::create_dir_all(&roots[0]).unwrap();
    let (mut watch_loop, _tx, history_rx) = stopping_loop(&base, &roots);
    watch_loop.content_backfill.full = false;
    watch_loop
        .handle(WatchMessage::ControlCommand(WatchControlCommand::Rescan))
        .unwrap();
    assert!(!watch_loop.history_pass_done, "a rescan did not begin it");
    assert!(
        watch_loop.content_backfill.full,
        "a rescan read only the listed files"
    );
    watch_loop.state.set(&roots[0].join("a.odt"), 1, 2);
    watch_loop.state.persist().unwrap();
    assert!(
        watch_loop.history_page(),
        "one page holds the whole catalogue"
    );
    assert!(
        matches!(history_rx.try_recv(), Ok(HistoryEvent::Catalogued(documents)) if documents.len() == 1),
        "the pass did not hand the document over"
    );
}

/// Guards: performance: a disk mounted in a source walks the sources once,
/// frees the mount watch to ask again, and leaves the versions pass alone.
#[test]
fn mount_walk_clears_its_request() {
    let _lock = ENV_LOCK.lock().unwrap();
    let base = scratch_dir("bs-mount-walk");
    let _data = EnvVarGuard::set("XDG_DATA_HOME", base.join("data").to_str().unwrap());
    let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.join("config").to_str().unwrap());
    let roots = [base.join("docs")];
    std::fs::create_dir_all(roots[0].join("disk")).unwrap();
    std::fs::write(roots[0].join("disk/report.txt"), b"x").unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    let pending = Arc::new(AtomicBool::new(true));
    // Paused, the request is let go without a walk: resume walks.
    watch_loop.runtime.paused.store(true, Ordering::Relaxed);
    watch_loop
        .handle(WatchMessage::MountsChanged(Arc::clone(&pending)))
        .unwrap();
    assert!(
        !pending.load(Ordering::Relaxed),
        "a paused watcher kept the request"
    );
    assert!(
        !watch_loop.state.contains(&roots[0].join("disk/report.txt")),
        "a paused watcher walked"
    );
    watch_loop.runtime.paused.store(false, Ordering::Relaxed);
    pending.store(true, Ordering::Relaxed);
    watch_loop
        .handle(WatchMessage::MountsChanged(Arc::clone(&pending)))
        .unwrap();
    assert!(
        !pending.load(Ordering::Relaxed),
        "the request stayed pending"
    );
    assert!(
        watch_loop.state.contains(&roots[0].join("disk/report.txt")),
        "the walk did not find the mounted file"
    );
    assert!(
        watch_loop.history_pass_done,
        "a mount began the versions pass"
    );
}

/// Saves lost with an overflowed kernel queue are offered again by the
/// versions pass the rescan begins.
#[test]
fn overflow_begins_versions_pass() {
    let _lock = ENV_LOCK.lock().unwrap();
    let base = scratch_dir("bs-overflow-pass");
    let _data = EnvVarGuard::set("XDG_DATA_HOME", base.join("data").to_str().unwrap());
    let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.join("config").to_str().unwrap());
    let roots = [base.join("docs")];
    std::fs::create_dir_all(&roots[0]).unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    watch_loop
        .heard
        .hear(Err(notify::Error::generic("queue overflow")));
    let batch = watch_loop.heard.take().unwrap();
    watch_loop.apply_batch(batch).unwrap();
    assert!(!watch_loop.history_pass_done);
}

/// Guards: performance: with versions turned off a start spawns no versions
/// worker and opens no channel to one.
#[test]
fn no_versions_means_no_worker() {
    let _lock = ENV_LOCK.lock().unwrap();
    let base = scratch_dir("bs-history-off");
    let _data = EnvVarGuard::set("XDG_DATA_HOME", base.join("data").to_str().unwrap());
    let history = crate::history::SharedHistory::new(crate::history::History::open(
        &big_search_config::FileHistory {
            enabled: false,
            ..Default::default()
        },
    ));
    let (sender, worker) = spawn_history_worker(&history);
    assert!(sender.is_none() && worker.is_none());
}

/// makepkg extracts `src/` before it makes `pkg/`: the watcher indexes the
/// sources, and `pkg/` appearing beside the `PKGBUILD` takes them out.
#[test]
fn makepkg_pkg_evicts_its_sources() {
    let _lock = ENV_LOCK.lock().unwrap();
    let base = scratch_dir("bs-makepkg-live");
    let _data = EnvVarGuard::set("XDG_DATA_HOME", base.join("data").to_str().unwrap());
    let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.join("config").to_str().unwrap());
    let roots = [base.join("docs")];
    let build = roots[0].join("kernel");
    let source = build.join("src/linux/main.c");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(build.join("PKGBUILD"), "pkgname=linux\n").unwrap();
    std::fs::write(&source, "int main;").unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    watch_loop.heard.hear(Ok(created(build.clone())));
    let batch = watch_loop.heard.take().unwrap();
    watch_loop.apply_batch(batch).unwrap();
    assert!(
        watch_loop.state.contains(&source),
        "the sources were not indexed"
    );

    std::fs::create_dir(build.join("pkg")).unwrap();
    watch_loop.heard.hear(Ok(created(build.join("pkg"))));
    let batch = watch_loop.heard.take().unwrap();
    watch_loop.apply_batch(batch).unwrap();
    assert!(
        !watch_loop.state.contains(&source),
        "the sources stayed after pkg/ made the pair a build"
    );
    assert!(!watch_loop.state.contains(&build.join("src")));
}
