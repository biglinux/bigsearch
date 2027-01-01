use super::event_batch::{MAX_FOLDERS, MAX_PATHS, Rescan};
use super::*;
use crate::history::HistoryEvent;
use crate::test_env::{EnvVarGuard, env_lock, scratch_dir, xdg_dirs_in};
use notify::event::{CreateKind, EventKind, Flag, ModifyKind, RenameMode};
use std::collections::BTreeSet;

#[test]
fn stop_window_keeps_late_rename() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-stop");
    let _xdg = xdg_dirs_in(&base);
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
    assert_eq!(watch_loop.run_until_stopped(), 0);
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

/// Without them the next start parks those documents' rows.
#[test]
fn paused_loop_keeps_history_events() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-paused");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    let (watch_loop, tx, history_rx) = stopping_loop(&base, &roots);
    watch_loop.status.set_paused(true);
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
    assert_eq!(watch_loop.run_until_stopped(), 0);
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

/// A rename is told once, by its pair; its halves, and the event of the moved folder
/// itself, repeat it unless the folder is a source.
#[test]
fn history_events_keep_order() {
    let (wake, _woken) = std::sync::mpsc::channel();
    let heard = Heard::new(vec![PathBuf::from("/d")], wake);
    let name = |mode| EventKind::Modify(ModifyKind::Name(mode));
    let removed = EventKind::Remove(notify::event::RemoveKind::File);
    // The cookie of a rename, none where a folder tells of its own move.
    for (kind, cookie, paths) in [
        (EventKind::Create(CreateKind::File), None, vec!["/d/a.odt"]),
        (EventKind::Create(CreateKind::File), None, vec!["/d/a.odt"]),
        (removed, None, vec!["/d/a.odt"]),
        (removed, None, vec!["/d/a.o"]),
        (name(RenameMode::From), Some(1), vec!["/d/b.odt"]),
        (name(RenameMode::To), Some(1), vec!["/d/a.odt"]),
        (
            name(RenameMode::Both),
            Some(1),
            vec!["/d/b.odt", "/d/a.odt"],
        ),
        (EventKind::Create(CreateKind::File), None, vec!["/d/a.odt"]),
        (name(RenameMode::From), Some(2), vec!["/d/.new"]),
        (name(RenameMode::To), Some(2), vec!["/d/c.odt"]),
        (name(RenameMode::Both), Some(2), vec!["/d/.new", "/d/c.odt"]),
        (name(RenameMode::From), Some(3), vec!["/d/c.odt"]),
        (name(RenameMode::To), Some(3), vec!["/d/.new"]),
        (name(RenameMode::Both), Some(3), vec!["/d/c.odt", "/d/.new"]),
        (name(RenameMode::From), Some(4), vec!["/d/folder"]),
        (name(RenameMode::From), None, vec!["/d/folder"]),
        (name(RenameMode::From), None, vec!["/d"]),
    ] {
        let mut event = paths.iter().fold(notify::Event::new(kind), |event, path| {
            event.add_path(PathBuf::from(path))
        });
        if let Some(cookie) = cookie {
            event = event.set_tracker(cookie);
        }
        heard.hear(Ok(event));
    }
    let batch = heard.take().unwrap();
    assert_eq!(
        history_told(&batch),
        [
            "changed /d/a.odt",
            "gone /d/a.odt",
            "renamed /d/b.odt /d/a.odt",
            "changed /d/a.odt",
            "renamed /d/.new /d/c.odt",
            "renamed /d/c.odt /d/.new",
            "changed /d/c.odt",
            "gone /d/folder",
            "gone /d",
        ]
    );
    assert!(!batch.history_missed);
    heard.hear(Err(notify::Error::generic("lost")));
    assert!(heard.take().unwrap().history_missed);
}

/// Told as a save at the new name, a rename would hand over a deleted document's
/// row. A file moved in from an unwatched folder has no pair.
#[test]
fn parted_rename_told_by_pair() {
    let (wake, _woken) = std::sync::mpsc::channel();
    let heard = Heard::new(vec![PathBuf::from("/d")], wake);
    for (mode, cookie, paths, told) in [
        (RenameMode::From, 1, vec!["/d/a.odt"], vec!["gone /d/a.odt"]),
        (RenameMode::To, 1, vec!["/d/b.odt"], vec![]),
        (
            RenameMode::Both,
            1,
            vec!["/d/a.odt", "/d/b.odt"],
            vec!["renamed /d/a.odt /d/b.odt"],
        ),
        (
            RenameMode::To,
            2,
            vec!["/d/c.odt"],
            vec!["changed /d/c.odt"],
        ),
    ] {
        let kind = EventKind::Modify(ModifyKind::Name(mode));
        let event = paths.iter().fold(
            notify::Event::new(kind).set_tracker(cookie),
            |event, path| event.add_path(PathBuf::from(path)),
        );
        heard.hear(Ok(event));
        assert_eq!(history_told(&heard.take().unwrap()), told, "{mode:?}");
    }
}

/// A log or a download in progress is written many times a second.
#[test]
fn writes_wait_for_the_close() {
    let (wake, woken) = std::sync::mpsc::channel();
    let heard = Heard::new(vec![PathBuf::from("/d")], wake);
    let event = |kind| notify::Event::new(kind).add_path(PathBuf::from("/d/app.log"));
    let written = EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Any));
    let closed = EventKind::Access(notify::event::AccessKind::Close(
        notify::event::AccessMode::Write,
    ));
    for _ in 0..3 {
        heard.hear(Ok(event(written)));
    }
    let wait = heard.open_files_wait().unwrap();
    assert!(wait > DEBOUNCE * 4, "due in {wait:?}");
    assert_eq!(woken.try_iter().count(), 1);

    heard.hear(Ok(event(closed)));
    heard.hear(Ok(event(written)));
    assert_eq!(heard.open_files_wait(), None);
    assert_eq!(woken.try_iter().count(), 1);
    assert_eq!(heard.take().unwrap().paths.len(), 1);

    heard.hear(Ok(event(written)));
    assert!(heard.open_files_wait().is_some());
}

#[test]
fn open_file_leaves_the_loop_asleep() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-open-file");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    let (mut watch_loop, tx, _history_rx) = stopping_loop(&base, &roots);
    let written = EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Any));
    let event = notify::Event::new(written).add_path(roots[0].join("app.log"));
    watch_loop.heard.hear(Ok(event));
    let stop = std::thread::spawn(move || {
        std::thread::sleep(DEBOUNCE);
        tx.send(WatchMessage::Stop(0)).unwrap();
    });
    assert!(matches!(
        watch_loop.next_message().unwrap(),
        WatchMessage::Stop(0)
    ));
    stop.join().unwrap();
    assert!(watch_loop.heard.take().is_some());
}

fn history_told(batch: &WatchBatch) -> Vec<String> {
    batch
        .history_events
        .iter()
        .map(|event| match event {
            HistoryEvent::Changed(path) => format!("changed {}", path.display()),
            HistoryEvent::Renamed(from, to) => {
                format!("renamed {} {}", from.display(), to.display())
            }
            HistoryEvent::Gone(path, _) => format!("gone {}", path.display()),
            HistoryEvent::Missed | HistoryEvent::Catalogued(_) => "other".to_string(),
        })
        .collect()
}

#[test]
fn dropped_saves_begin_versions_pass() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-history-overflow");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    for (saves, pass_done) in [(512, true), (513, false)] {
        let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
        for save in 0..saves {
            let path = roots[0].join(format!("{save}.odt"));
            watch_loop.heard.hear(Ok(created(path.clone())));
            watch_loop.heard.hear(Ok(created(path)));
        }
        let batch = watch_loop.heard.take().unwrap();
        watch_loop.apply_batch(batch).unwrap();
        assert_eq!(watch_loop.history_pass_done, pass_done, "{saves} saves");
    }
}

#[test]
fn full_worker_paces_history_pass() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-history-room");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    let (mut watch_loop, _tx, history_rx) = stopping_loop(&base, &roots);
    for page in 0..2 {
        for file in 0..256 {
            let path = roots[0].join(format!("{page}-{file:03}.odt"));
            watch_loop.state.set(&path, 1, 1);
        }
    }
    watch_loop.state.persist().unwrap();
    watch_loop.heard.offer_history_again();
    watch_loop.handle(WatchMessage::Heard).unwrap();
    assert!(!watch_loop.history_pass_done);
    for (has_room, pages) in [(true, 1), (false, 0), (true, 1)] {
        watch_loop
            .history_has_room
            .store(has_room, Ordering::Relaxed);
        watch_loop.offer_history_page();
        assert_eq!(history_rx.try_iter().count(), pages);
        assert!(!watch_loop.history_has_room.load(Ordering::Relaxed));
    }
    // A page without documents never reaches the worker, which would not ask for
    // the next.
    let pictures = roots[0].join("zz.png");
    watch_loop.state.set(&pictures, 1, 1);
    watch_loop.state.persist().unwrap();
    watch_loop.history_has_room.store(true, Ordering::Relaxed);
    watch_loop.offer_history_page();
    assert!(watch_loop.history_has_room.load(Ordering::Relaxed));
}

#[test]
fn history_pass_runs_during_cooldown() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-history-cooldown");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    let (mut watch_loop, tx, history_rx) = stopping_loop(&base, &roots);
    watch_loop.state.set(&roots[0].join("a.odt"), 1, 1);
    watch_loop.state.persist().unwrap();
    watch_loop.history_pass_done = false;
    watch_loop.content_backfill.request();
    watch_loop.content_backfill.snooze_until = Some(Instant::now() + Duration::from_secs(900));
    let stop = std::thread::spawn(move || {
        std::thread::sleep(HISTORY_PASS_TICK * 2);
        tx.send(WatchMessage::Stop(0)).unwrap();
    });
    assert!(matches!(
        watch_loop.next_message().unwrap(),
        WatchMessage::Stop(0)
    ));
    stop.join().unwrap();
    assert_eq!(history_rx.try_iter().count(), 1);
}

#[test]
fn heard_paths_collapse_then_rescan() {
    let root = PathBuf::from("/r");
    let (tx, rx) = std::sync::mpsc::channel();
    let heard = Heard::new(vec![root.clone()], tx.clone());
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

    let nested = root.join("build/manual");
    let nested_heard = Heard::new(vec![root.clone(), nested.clone()], tx);
    nested_heard.hear(Ok(created(nested)));
    for n in 0..MAX_PATHS {
        nested_heard.hear(Ok(created(root.join("a").join(format!("f{n}")))));
    }
    let batch = nested_heard.take().unwrap();
    assert_eq!(batch.folders, folders(&["/r/a", "/r/build/manual"]));

    let left = |path: PathBuf| {
        let from = EventKind::Modify(ModifyKind::Name(RenameMode::From));
        heard.hear(Ok(notify::Event::new(from).add_path(path)));
    };
    for n in 0..MAX_PATHS {
        left(root.join(format!("a/f{n}")));
    }
    hear(root.join("a/late"));
    left(root.join("b/moved"));
    let batch = heard.take().unwrap();
    assert_eq!(batch.moved.len(), MAX_PATHS);
    assert!(batch.folders.contains(&root.join("b")));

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

/// A save in place shows only through the walk of its folder.
#[test]
fn collapsed_folder_reads_changes() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-collapse");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    let folder = roots[0].join("sub");
    let file = folder.join("a.txt");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(&file, "a").unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    watch_loop.walk_sources().unwrap();
    let size = |watch_loop: &WatchLoop<'_>| {
        watch_loop
            .state
            .recorded(&file)
            .unwrap()
            .map(|(_, size)| size)
    };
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

/// A stop before the resume's walk would leave a record that vouches for the
/// changes dropped while paused.
#[test]
fn overtaken_pause_forgets_the_run() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-overtaken-pause");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    let watch_list = State::open(&base.join("state.db"), crate::catalogue::WATCH_NAMESPACE);
    let inotify = start_inotify(std::sync::mpsc::channel().0, roots.to_vec()).unwrap();
    watch_loop.watches = Watches::new(
        inotify.watcher,
        &watch_loop.status,
        watch_list.unwrap(),
        Some(7),
    );
    watch_loop.watches.record_run(SystemTime::now()).unwrap();
    let recorded =
        |watch_loop: &WatchLoop<'_>| saved_run_started(&watch_loop.watches.dirs, 7).is_some();
    assert!(recorded(&watch_loop));
    watch_loop
        .handle(WatchMessage::ControlCommand(WatchControlCommand::Pause))
        .unwrap();
    assert!(!recorded(&watch_loop));

    // Nor may a walk cut short, or a run that failed to watch a folder.
    watch_loop.watches.record_run(SystemTime::now()).unwrap();
    assert!(recorded(&watch_loop));
    watch_loop.watches.walk_begins().unwrap();
    assert!(!recorded(&watch_loop));
    watch_loop
        .watches
        .status
        .unwatched_dirs
        .store(1, Ordering::Relaxed);
    watch_loop.watches.record_run(SystemTime::now()).unwrap();
    assert!(!recorded(&watch_loop));
}

#[test]
fn pause_stops_indexing() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-pause-indexing");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    std::fs::create_dir_all(&roots[0]).unwrap();
    let file = roots[0].join("a.txt");
    std::fs::write(&file, "alpha").unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    for paused in [true, false] {
        watch_loop.status.set_paused(paused);
        watch_loop.heard.hear(Ok(created(file.clone())));
        watch_loop.handle(WatchMessage::Heard).unwrap();
        assert_eq!(watch_loop.state.contains(&file).unwrap(), !paused);
    }
}

/// Closing the writer would hold the watcher until the merge ends.
#[test]
fn unchanged_names_leave_the_merge() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-merge");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    std::fs::create_dir_all(&roots[0]).unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    let log = roots[0].join("a.log");
    std::fs::write(&log, "one").unwrap();
    apply_created(&mut watch_loop, &log);
    watch_loop.names.writer().unwrap();
    watch_loop.names.merging = true;

    std::fs::write(&log, "one, two").unwrap();
    apply_created(&mut watch_loop, &log);
    assert!(watch_loop.names.open.is_some());

    let named = roots[0].join("b.txt");
    std::fs::write(&named, "text").unwrap();
    apply_created(&mut watch_loop, &named);
    assert!(watch_loop.names.open.is_none() && !watch_loop.names.merging);

    watch_loop.names.compact().unwrap();
    assert!(watch_loop.names.open.is_some() && watch_loop.names.merging);
    let deadline = Instant::now() + Duration::from_secs(10);
    while watch_loop.names.open.is_some() {
        assert!(Instant::now() < deadline, "the writer outlived its merge");
        std::thread::sleep(Duration::from_millis(20));
        watch_loop.names.compact().unwrap();
    }
    assert!(!watch_loop.names.merging);
}

/// An open writer holds threads and memory while nothing changes.
#[test]
fn applied_batch_closes_the_writer() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-writer");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    std::fs::create_dir_all(&roots[0]).unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    for (name, documents) in [("a.txt", 1), ("b.txt", 2)] {
        let path = roots[0].join(name);
        std::fs::write(&path, "text").unwrap();
        apply_created(&mut watch_loop, &path);
        assert!(watch_loop.names.open.is_none());
        let reader = watch_loop.names.index.reader().unwrap();
        assert_eq!(reader.searcher().num_docs(), documents);
    }
}

/// The rebuild was already answered `ok` when the pause overtook it.
#[test]
fn overtaken_rebuild_runs_on_resume() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-rebuild-resume");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    std::fs::create_dir_all(&roots[0]).unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    watch_loop.history_pass_done = true;
    // A document the catalogue does not know, which only a rebuild clears.
    let writer = watch_loop.names.writer().unwrap();
    writer
        .add_document(tantivy::doc!(watch_loop.f.path => "/elsewhere/a.txt"))
        .unwrap();
    writer.commit().unwrap();
    let mut documents_after = |paused, command| {
        watch_loop.status.set_paused(paused);
        watch_loop
            .handle(WatchMessage::ControlCommand(command))
            .unwrap();
        watch_loop
            .names
            .index
            .reader()
            .unwrap()
            .searcher()
            .num_docs()
    };
    assert_eq!(documents_after(true, WatchControlCommand::Rebuild), 1);
    assert_eq!(documents_after(false, WatchControlCommand::Resume), 0);
    // The versions of saves dropped during the pause wait on this pass.
    assert!(!watch_loop.history_pass_done);
}

/// The next start parks the rows of documents whose saves are not passed on.
#[test]
fn failed_index_passes_saves_on() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-failed");
    let _xdg = xdg_dirs_in(&base);
    let _wait = EnvVarGuard::set("BIG_SEARCH_FAILURE_WAIT_MS", "60000");
    let roots = [base.join("docs")];
    std::fs::create_dir_all(&roots[0]).unwrap();
    let (during, after) = (roots[0].join("during.odt"), roots[0].join("after.odt"));
    std::fs::write(&during, "during").unwrap();
    let (mut watch_loop, tx, history_rx) = stopping_loop(&base, &roots);
    // Without this table every walk fails.
    crate::sqlite::open_store(&base.join("state.db"), Duration::ZERO)
        .unwrap()
        .execute_batch("DROP TABLE file_state")
        .unwrap();
    let heard = Arc::clone(&watch_loop.heard);
    let status = Arc::clone(&watch_loop.status);
    heard.hear(Ok(created(during.clone())));
    let mut batch = heard.take().unwrap();
    batch.folders.insert(roots[0].clone());
    assert!(watch_loop.apply_batch(batch).is_err());

    tx.send(WatchMessage::ControlCommand(WatchControlCommand::Rescan))
        .unwrap();
    let (late_save, late_status) = (after.clone(), Arc::clone(&status));
    let late = std::thread::spawn(move || {
        while late_status.activity() != Activity::Failed {
            std::thread::sleep(Duration::from_millis(5));
        }
        heard.hear(Ok(created(late_save)));
        tx.send(WatchMessage::Stop(75)).unwrap();
    });
    assert_eq!(watch_loop.run_until_stopped(), 75);
    late.join().unwrap();
    let kept: Vec<PathBuf> = history_rx
        .try_iter()
        .filter_map(|event| match event {
            HistoryEvent::Changed(path) => Some(path),
            _ => None,
        })
        .collect();
    assert_eq!(kept, [during, after]);
}

/// Has the state database refuse every change of the run record.
const FILL_DISK: &str = "
    CREATE TRIGGER full_for_insert BEFORE INSERT ON meta
    BEGIN SELECT RAISE(ABORT, 'disk full'); END;
    CREATE TRIGGER full_for_delete BEFORE DELETE ON meta
    BEGIN SELECT RAISE(ABORT, 'disk full'); END;";
const FREE_DISK: &str = "DROP TRIGGER full_for_insert; DROP TRIGGER full_for_delete;";

#[test]
fn failed_start_forgets_saved_run() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-failed-start");
    let _xdg = xdg_dirs_in(&base);
    let _wait = EnvVarGuard::set("BIG_SEARCH_FAILURE_WAIT_MS", "60000");
    let roots = [base.join("docs")];
    std::fs::create_dir_all(&roots[0]).unwrap();
    let inode = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&roots[0]).unwrap());
    let state_db = base.join("state.db");
    let open_state = |namespace| State::open(&state_db, namespace).unwrap();
    let watch_list = open_state(crate::catalogue::WATCH_NAMESPACE);
    watch_list.set_meta("watch_fingerprint", Some(1)).unwrap();
    let state = open_state(crate::catalogue::NAME_NAMESPACE);
    let disk = crate::sqlite::open_store(&state_db, Duration::ZERO).unwrap();
    disk.execute_batch(FILL_DISK).unwrap();

    let status = Arc::new(DaemonStatus::starting());
    let (tx, rx) = std::sync::mpsc::channel();
    let inotify = start_inotify(tx.clone(), roots.to_vec()).unwrap();
    let seen = Arc::clone(&status);
    let stop = std::thread::spawn(move || {
        while seen.activity() != Activity::Failed {
            std::thread::sleep(Duration::from_millis(5));
        }
        disk.execute_batch(FREE_DISK).unwrap();
        tx.send(WatchMessage::Stop(75)).unwrap();
    });
    let (index, content_index) = empty_indexes(&base);
    let status = run(
        index,
        content_index,
        WatchScope {
            roots: &roots,
            dirs: StartDirs::Saved(vec![(roots[0].clone(), inode)], SystemTime::now()),
            watch_list,
            started: SystemTime::now(),
            fingerprint: Some(1),
        },
        state,
        status,
        inotify,
        rx,
        crate::history::SharedHistory::new(crate::history::History::open(
            &big_search_config::FileHistory {
                enabled: false,
                ..Default::default()
            },
        )),
    );
    assert_eq!(status.unwrap(), 75);
    stop.join().unwrap();
    assert!(!run_is_recorded(&open_state(crate::catalogue::WATCH_NAMESPACE)).unwrap());
}

#[test]
fn failed_index_settles_origins() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-failed-origin");
    let _xdg = xdg_dirs_in(&base);
    let _wait = EnvVarGuard::set("BIG_SEARCH_FAILURE_WAIT_MS", "6000");
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &[]);
    let origin_db = base.join("origin.sqlite");
    watch_loop.origin_writer = origin::OriginWriter::open(origin_db.clone()).unwrap();
    let records = crate::sqlite::open_store(&origin_db, Duration::ZERO).unwrap();
    let deleted = base.join("deleted.pdf");
    records
        .execute(
            "INSERT INTO file_origin(path, kind, confidence, label, first_seen_at, updated_at)
             VALUES (?1, 'web_download', 1, 'x', 0, 0)",
            [deleted.to_str()],
        )
        .unwrap();
    let departure = origin::Departure::new(deleted, None);
    watch_loop
        .origin_departures
        .note(&watch_loop.origin_writer, departure)
        .unwrap();
    assert_eq!(watch_loop.outlast_failure(), 1);
    let left: i64 = records
        .query_row("SELECT count(*) FROM file_origin", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn stop_outranks_failed_batch() {
    let _lock = env_lock();
    let base = scratch_dir("bs-watch-stop-failed");
    let _xdg = xdg_dirs_in(&base);
    let _wait = EnvVarGuard::set("BIG_SEARCH_FAILURE_WAIT_MS", "1");
    let roots = [base.join("docs")];
    std::fs::create_dir_all(&roots[0]).unwrap();
    let saved = roots[0].join("saved.odt");
    std::fs::write(&saved, "saved").unwrap();
    for wakes in [vec![], vec![WatchMessage::Heard]] {
        let case = base.join(format!("case-{}", wakes.len()));
        let (watch_loop, tx, _history_rx) = stopping_loop(&case, &roots);
        let db = crate::sqlite::open_store(&case.join("state.db"), Duration::ZERO).unwrap();
        db.execute_batch(
            "DROP TABLE file_state;
             INSERT INTO meta(key, value) VALUES ('watch_fingerprint', 7);",
        )
        .unwrap();
        watch_loop.heard.hear(Ok(created(saved.clone())));
        for wake in wakes {
            tx.send(wake).unwrap();
        }
        tx.send(WatchMessage::Stop(75)).unwrap();
        assert_eq!(watch_loop.run_until_stopped(), 75);
        let recorded = "SELECT count(*) FROM meta WHERE key = 'watch_fingerprint'";
        let runs: i64 = db.query_row(recorded, [], |row| row.get(0)).unwrap();
        assert_eq!(runs, 0, "the lost batch's run is still trusted");
    }
}

fn created(path: PathBuf) -> notify::Event {
    notify::Event::new(EventKind::Create(CreateKind::File)).add_path(path)
}

fn apply_created(watch_loop: &mut WatchLoop<'_>, path: &std::path::Path) {
    watch_loop.heard.hear(Ok(created(path.to_path_buf())));
    let batch = watch_loop.heard.take().unwrap();
    watch_loop.apply_batch(batch).unwrap();
}

fn empty_indexes(base: &std::path::Path) -> (Index, Index) {
    let content_index = crate::index::create_content_fixture(
        &base.join("content"),
        tantivy::schema::IndexRecordOption::Basic,
    );
    let index = crate::index::open_or_create(&base.join("index"));
    (index.unwrap(), content_index.unwrap())
}

/// A watcher loop over `roots` with its index and catalogue under `base`, its
/// message sender, and what the versions worker hears.
fn stopping_loop<'a>(
    base: &std::path::Path,
    roots: &'a [PathBuf],
) -> (WatchLoop<'a>, Sender<WatchMessage>, Receiver<HistoryEvent>) {
    let (index, content_index) = empty_indexes(base);
    let state_db = base.join("state.db");
    let (tx, rx) = std::sync::mpsc::channel();
    let (history_tx, history_rx) = std::sync::mpsc::channel();
    let status: Arc<DaemonStatus> = Arc::default();
    let watch_list = State::open(&state_db, crate::catalogue::WATCH_NAMESPACE).unwrap();
    let inotify = start_inotify(tx.clone(), roots.to_vec()).unwrap();
    let watches = Watches::new(inotify.watcher, &status, watch_list, None);
    let watch_loop = WatchLoop {
        content_backfill: ContentBackfill::new(Arc::default()),
        stop_status: None,
        rebuild_on_resume: false,
        history_pass_done: true,
        history_cursor: None,
        history_has_room: Arc::new(AtomicBool::new(true)),
        history_tx: Some(history_tx),
        origin_writer: origin::OriginWriter::disabled(),
        origin_departures: origin::Departures::default(),
        watches,
        heard: inotify.heard,
        path_scope: scan::Scope::compile(),
        content_writer: None,
        content_fields: content_fields(&content_index).unwrap(),
        f: fields(&index).unwrap(),
        rx,
        status,
        state: State::open(&state_db, crate::catalogue::NAME_NAMESPACE).unwrap(),
        roots,
        content_index,
        names: NameIndex::from(index),
    };
    (watch_loop, tx, history_rx)
}

#[test]
fn rescan_begins_both_passes() {
    let _lock = env_lock();
    let base = scratch_dir("bs-history-pass");
    let _xdg = xdg_dirs_in(&base);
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
    watch_loop.offer_history_page();
    assert!(
        watch_loop.history_pass_done,
        "one page holds the whole catalogue"
    );
    assert!(
        matches!(history_rx.try_recv(), Ok(HistoryEvent::Catalogued(documents)) if documents.len() == 1),
        "the pass did not hand the document over"
    );
}

/// The walk leaves the versions pass alone and frees the mount watch to ask again.
#[test]
fn mount_walk_clears_its_request() {
    let _lock = env_lock();
    let base = scratch_dir("bs-mount-walk");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    std::fs::create_dir_all(roots[0].join("disk")).unwrap();
    std::fs::write(roots[0].join("disk/report.txt"), b"x").unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    let pending = Arc::new(AtomicBool::new(true));
    // Paused, the request is let go without a walk: resume walks.
    watch_loop.status.set_paused(true);
    watch_loop
        .handle(WatchMessage::MountsChanged(Arc::clone(&pending)))
        .unwrap();
    assert!(
        !pending.load(Ordering::Relaxed),
        "a paused watcher kept the request"
    );
    assert!(
        !watch_loop
            .state
            .contains(&roots[0].join("disk/report.txt"))
            .unwrap(),
        "a paused watcher walked"
    );
    watch_loop.status.set_paused(false);
    pending.store(true, Ordering::Relaxed);
    watch_loop
        .handle(WatchMessage::MountsChanged(Arc::clone(&pending)))
        .unwrap();
    assert!(
        !pending.load(Ordering::Relaxed),
        "the request stayed pending"
    );
    assert!(
        watch_loop
            .state
            .contains(&roots[0].join("disk/report.txt"))
            .unwrap(),
        "the walk did not find the mounted file"
    );
    assert!(
        watch_loop.history_pass_done,
        "a mount began the versions pass"
    );
}

#[test]
fn unheard_saves_reach_versions() {
    let _lock = env_lock();
    let base = scratch_dir("bs-unheard-saves");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    let folder = roots[0].join("new");
    std::fs::create_dir_all(&folder).unwrap();
    let (mut watch_loop, _tx, history_rx) = stopping_loop(&base, &roots);
    let (heard, unheard) = (roots[0].join("heard.odt"), folder.join("unheard.odt"));
    for path in [&heard, &unheard, &folder.join("program.o")] {
        std::fs::write(path, "text").unwrap();
    }
    watch_loop.heard.hear(Ok(created(heard.clone())));
    watch_loop.heard.hear(Ok(created(folder)));
    let batch = watch_loop.heard.take().unwrap();
    watch_loop.apply_batch(batch).unwrap();
    let told: Vec<PathBuf> = history_rx
        .try_iter()
        .map(|event| match event {
            HistoryEvent::Changed(path) => path,
            _ => panic!("not a save"),
        })
        .collect();
    assert_eq!(told, [heard, unheard]);
}

#[test]
fn overflow_begins_versions_pass() {
    let _lock = env_lock();
    let base = scratch_dir("bs-overflow-pass");
    let _xdg = xdg_dirs_in(&base);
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

#[test]
fn no_versions_means_no_worker() {
    let _lock = env_lock();
    let base = scratch_dir("bs-history-off");
    let _xdg = xdg_dirs_in(&base);
    let history = crate::history::SharedHistory::new(crate::history::History::open(
        &big_search_config::FileHistory {
            enabled: false,
            ..Default::default()
        },
    ));
    let (wake, _woken) = std::sync::mpsc::channel();
    let (sender, worker) = spawn_history_worker(
        &history,
        Arc::new(AtomicBool::new(true)),
        Arc::new(Heard::new(Vec::new(), wake)),
    );
    assert!(sender.is_none() && worker.is_none());
}

/// Whether the watcher hears of the note, whose lookup fails as "not a folder", or only
/// of its folder.
#[test]
fn file_over_folder_evicts_its_notes() {
    let _lock = env_lock();
    let base = scratch_dir("bs-file-over-folder");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    std::fs::create_dir_all(&roots[0]).unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    for hears_note in [true, false] {
        let folder = roots[0].join(format!("notes {hears_note}"));
        let note = folder.join("a.md");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&note, "x").unwrap();
        apply_created(&mut watch_loop, &folder);
        assert!(watch_loop.state.contains(&note).unwrap(), "{hears_note}");

        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, "a file").unwrap();
        apply_created(&mut watch_loop, if hears_note { &note } else { &folder });
        assert!(!watch_loop.state.contains(&note).unwrap(), "{hears_note}");
        assert!(!watch_loop.watches.missed, "{hears_note}");
    }
}

/// makepkg extracts `src/` before it makes `pkg/`, so the sources are indexed first.
#[test]
fn makepkg_pkg_evicts_its_sources() {
    let _lock = env_lock();
    let base = scratch_dir("bs-makepkg-live");
    let _xdg = xdg_dirs_in(&base);
    let roots = [base.join("docs")];
    let build = roots[0].join("kernel");
    let source = build.join("src/linux/main.c");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(build.join("PKGBUILD"), "pkgname=linux\n").unwrap();
    std::fs::write(&source, "int main;").unwrap();
    let (mut watch_loop, _tx, _history_rx) = stopping_loop(&base, &roots);
    apply_created(&mut watch_loop, &build);
    assert!(
        watch_loop.state.contains(&source).unwrap(),
        "the sources were not indexed"
    );

    std::fs::create_dir(build.join("pkg")).unwrap();
    apply_created(&mut watch_loop, &build.join("pkg"));
    assert!(
        !watch_loop.state.contains(&source).unwrap(),
        "the sources stayed after pkg/ made the pair a build"
    );
    assert!(!watch_loop.state.contains(&build.join("src")).unwrap());
}
