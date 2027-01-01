use super::*;

#[test]
fn dedup_roundtrip() {
    let dir = crate::test_env::scratch_dir("bs-state");
    let file = dir.join("state.sqlite");
    let p = Path::new("/x/y.txt");

    let mut s = State::open(&file, NAME_NAMESPACE).unwrap();
    assert_eq!(s.recorded(p).unwrap(), None);
    s.set(p, 100, 5);
    assert_eq!(s.recorded(p).unwrap(), Some((100, 5)));
    s.persist().unwrap();

    let reopened = State::open(&file, NAME_NAMESPACE).unwrap();
    assert_eq!(reopened.recorded(p).unwrap(), Some((100, 5)));

    let mut s2 = State::open(&file, NAME_NAMESPACE).unwrap();
    s2.remove(p);
    assert_eq!(s2.recorded(p).unwrap(), None);
}

#[test]
fn full_width_inode_kept() {
    let dir = crate::test_env::scratch_dir("bs-state-inode");
    let file = dir.join("state.sqlite");
    let folder = Path::new("/x/folder");
    let inode = u64::MAX - 7;
    let mut state = State::open(&file, WATCH_NAMESPACE).unwrap();
    state.set(folder, 0, inode);
    state.persist().unwrap();
    let recorded = State::open(&file, WATCH_NAMESPACE)
        .unwrap()
        .recorded(folder)
        .unwrap();
    assert_eq!(recorded, Some((0, inode)));
}

#[test]
fn cleared_state_hides_persisted_rows() {
    // A lookup that reached the wiped rows would have the rescan skip their files.
    let dir = crate::test_env::scratch_dir("bs-state-clearmem");
    let file = dir.join("state.sqlite");
    let path = Path::new("/x/persisted.md");

    let mut seeded = State::open(&file, NAME_NAMESPACE).unwrap();
    seeded.set(path, 100, 5);
    seeded.persist().unwrap();

    let reloaded = State::open(&file, NAME_NAMESPACE).unwrap();
    assert_eq!(reloaded.recorded(path).unwrap(), Some((100, 5)));

    let mut cleared = State::open(&file, NAME_NAMESPACE).unwrap();
    cleared.clear();
    assert_eq!(
        cleared.recorded(path).unwrap(),
        None,
        "clear() must hide persisted rows"
    );
    assert!(
        cleared
            .entries_stale_against(CONTENT_NAMESPACE, None, 10)
            .unwrap()
            .is_empty(),
        "cleared state must not stream stale entries"
    );
}

#[test]
fn scan_changes_ignore_page_size() {
    let dir = crate::test_env::scratch_dir("bs-state-scan");
    let mut state = State::open(&dir.join("state.sqlite"), NAME_NAMESPACE).unwrap();
    for (path, mtime) in [("/a", 1), ("/b", 1), ("/d", 1), ("/e", 1), ("/g", 1)] {
        state.set(Path::new(path), mtime, 1);
    }
    state.persist().unwrap();
    state.begin_scan().unwrap();
    for (path, mtime) in [("/a", 1), ("/b", 2), ("/c", 1), ("/e", 1), ("/f", 1)] {
        let found = Found {
            mtime,
            size: 1,
            is_file: true,
        };
        state.mark_seen(Path::new(path), Some(found)).unwrap();
    }
    state.mark_seen(Path::new("/g"), None).unwrap();

    let seen = |path: &str, mtime, recorded| ScanChange::Seen {
        path: PathBuf::from(path),
        mtime,
        size: 1,
        is_file: true,
        recorded,
    };
    let expected = vec![
        seen("/b", 2, Some((1, 1))),
        seen("/c", 1, None),
        ScanChange::Gone(PathBuf::from("/d")),
        seen("/f", 1, None),
    ];
    for limit in 1..=6 {
        let mut changes = Vec::new();
        let mut after = Some(String::new());
        while let Some(cursor) = after {
            let (page, next) = state.scan_changes_after(&cursor, limit).unwrap();
            changes.extend(page);
            after = next;
        }
        assert_eq!(changes, expected, "page size {limit}");
    }
}

#[test]
fn children_are_one_level_deep() {
    let dir = crate::test_env::scratch_dir("bs-state-children");
    let mut state = State::open(&dir.join("state.sqlite"), NAME_NAMESPACE).unwrap();
    for path in ["/p/ção", "/p/ção/a", "/p/ção/s", "/p/ção/s/b", "/p/ção-2/c"] {
        state.set(Path::new(path), 1, 1);
    }
    state.persist().unwrap();
    let mut children = state.children(Path::new("/p/ção")).unwrap();
    children.sort();
    assert_eq!(
        children,
        [PathBuf::from("/p/ção/a"), PathBuf::from("/p/ção/s")]
    );
}

#[test]
fn removed_tree_spares_its_siblings() {
    let dir = crate::test_env::scratch_dir("bs-state-tree");
    let mut state = State::open(&dir.join("state.sqlite"), NAME_NAMESPACE).unwrap();
    for path in ["/p/t", "/p/t/a", "/p/t/s/b", "/p/t-2", "/p/t0"] {
        state.set(Path::new(path), 1, 1);
    }
    state.persist().unwrap();
    state.set(Path::new("/p/t/pending"), 1, 1);

    state.remove_tree(Path::new("/p/t"));
    state.set(Path::new("/p/t/a"), 2, 2);
    assert_eq!(state.recorded(Path::new("/p/t/s/b")).unwrap(), None);
    assert_eq!(state.recorded(Path::new("/p/t/a")).unwrap(), Some((2, 2)));
    state.persist().unwrap();

    let state = State::open(&dir.join("state.sqlite"), NAME_NAMESPACE).unwrap();
    let kept: Vec<_> = [
        "/p/t",
        "/p/t/a",
        "/p/t/s/b",
        "/p/t/pending",
        "/p/t-2",
        "/p/t0",
    ]
    .into_iter()
    .filter(|path| state.contains(Path::new(path)).unwrap())
    .collect();
    assert_eq!(kept, ["/p/t/a", "/p/t-2", "/p/t0"]);
}

#[test]
fn removed_tree_spares_kept_folder() {
    let dir = crate::test_env::scratch_dir("bs-state-tree-kept");
    let mut state = State::open(&dir.join("state.sqlite"), NAME_NAMESPACE).unwrap();
    let paths = ["/p/a", "/p/usb", "/p/usb-2", "/p/usb/b", "/p/z"];
    let left = |state: &State| -> Vec<&str> {
        let is_left = |path: &&str| state.contains(Path::new(path)).unwrap();
        paths.into_iter().filter(is_left).collect()
    };
    for saved_before in [true, false] {
        for path in paths {
            state.set(Path::new(path), 1, 1);
        }
        if saved_before {
            state.persist().unwrap();
        }
        state.remove_tree_except(Path::new("/p"), &[PathBuf::from("/p/usb")]);
        assert_eq!(left(&state), ["/p/usb", "/p/usb/b"], "{saved_before}");
        state.persist().unwrap();
        assert_eq!(left(&state), ["/p/usb", "/p/usb/b"], "{saved_before}");
    }
}

#[test]
fn retained_prefix_keeps_accented_paths() {
    let dir = crate::test_env::scratch_dir("bs-state-retain");
    let mut state = State::open(&dir.join("state.sqlite"), NAME_NAMESPACE).unwrap();
    for path in [
        "/run/media/joão/USB",
        "/run/media/joão/USB/a.txt",
        "/run/media/joão/USB-2/b",
    ] {
        state.set(Path::new(path), 1, 1);
    }
    state.persist().unwrap();
    state.begin_scan().unwrap();
    state
        .mark_seen_prefixes(&[PathBuf::from("/run/media/joão/USB")])
        .unwrap();

    let (changes, _) = state.scan_changes_after("", 10).unwrap();
    assert_eq!(
        changes,
        vec![ScanChange::Gone(PathBuf::from("/run/media/joão/USB-2/b"))]
    );
}

#[test]
fn entries_after_merges_pending_rows() {
    let dir = crate::test_env::scratch_dir("bs-state-paths");
    let mut state =
        State::open(&dir.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    state.set(Path::new("/a/kept.md"), 1, 1);
    state.set(Path::new("/b/removed.md"), 1, 1);
    state.persist().unwrap();

    state.remove(Path::new("/b/removed.md"));
    state.set(Path::new("/c/added.md"), 2, 2);
    state.set(Path::new("/a/kept.md"), 3, 3);

    let all = state.entries_after(None, 10).unwrap();
    assert_eq!(
        all,
        vec![
            (PathBuf::from("/a/kept.md"), 3, 3),
            (PathBuf::from("/c/added.md"), 2, 2)
        ]
    );
    let after = state.entries_after(Some("/a/kept.md"), 10).unwrap();
    assert_eq!(after, vec![(PathBuf::from("/c/added.md"), 2, 2)]);
    assert_eq!(state.count().unwrap(), 2);
}

#[test]
fn entries_after_pages_pending_rows() {
    let dir = crate::test_env::scratch_dir("bs-state-page-pending");
    let mut state =
        State::open(&dir.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    for path in ["/a", "/b", "/c", "/d/x", "/e"] {
        state.set(Path::new(path), 1, 1);
    }
    state.persist().unwrap();
    state.remove(Path::new("/a"));
    state.remove_tree(Path::new("/d"));
    state.set(Path::new("/z"), 2, 2);

    let mut pages = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = state.entries_after(after.as_deref(), 2).unwrap();
        let full = page.len() == 2;
        after = page
            .last()
            .map(|(path, _, _)| path.to_string_lossy().into_owned());
        pages.push(
            page.into_iter()
                .map(|(path, _, _)| path)
                .collect::<Vec<_>>(),
        );
        if !full {
            break;
        }
    }
    let expected: Vec<Vec<PathBuf>> = [vec!["/b", "/c"], vec!["/e", "/z"], vec![]]
        .into_iter()
        .map(|page| page.into_iter().map(PathBuf::from).collect())
        .collect();
    assert_eq!(pages, expected);
}

#[test]
fn stale_entries_stream_pending_work() {
    let dir = crate::test_env::scratch_dir("bs-state-stale");
    let mut names =
        State::open(&dir.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    let mut content = State::open(
        &dir.join("state.sqlite"),
        crate::catalogue::CONTENT_NAMESPACE,
    )
    .unwrap();

    names.set(Path::new("/a/extracted.md"), 100, 5);
    names.set(Path::new("/b/changed.md"), 200, 9);
    names.set(Path::new("/c/never-extracted.md"), 300, 7);
    content.set(Path::new("/a/extracted.md"), 100, 5);
    content.set(Path::new("/b/changed.md"), 150, 9);
    names.persist().unwrap();
    content.persist().unwrap();

    let entry = |path: &str, mtime, size, done| StaleEntry {
        path: PathBuf::from(path),
        mtime,
        size,
        done,
    };
    let never_extracted = entry("/c/never-extracted.md", 300, 7, None);
    let resumed = names
        .entries_stale_against(CONTENT_NAMESPACE, Some("/b/changed.md"), 10)
        .unwrap();
    assert_eq!(resumed, [never_extracted]);

    let pending = names
        .entries_stale_against(CONTENT_NAMESPACE, None, 10)
        .unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0], entry("/b/changed.md", 200, 9, Some((150, 9))));
}

#[test]
fn len_tracks_pending_overlaps_and_removals() {
    let dir = crate::test_env::scratch_dir("bs-state-len");
    let mut state =
        State::open(&dir.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    state.set(Path::new("/p/a.md"), 1, 1);
    state.set(Path::new("/p/b.md"), 1, 1);
    state.persist().unwrap();
    assert_eq!(state.count().unwrap(), 2);
    assert_eq!(state.pending_len(), 0);

    state.set(Path::new("/p/a.md"), 2, 2);
    state.set(Path::new("/p/c.md"), 1, 1);
    state.set(Path::new("/p/d.md"), 1, 1);
    state.remove(Path::new("/p/b.md"));
    state.remove(Path::new("/p/x.md"));
    assert_eq!(state.pending_len(), 5);
    assert_eq!(
        state.count().unwrap(),
        3,
        "a updated, c+d added, b removed, x ignored"
    );
    assert_eq!(
        state.entries_after(None, 10).unwrap(),
        vec![
            (PathBuf::from("/p/a.md"), 2, 2),
            (PathBuf::from("/p/c.md"), 1, 1),
            (PathBuf::from("/p/d.md"), 1, 1),
        ]
    );

    state.clear();
    state.set(Path::new("/p/e.md"), 1, 1);
    assert_eq!(
        state.count().unwrap(),
        1,
        "clear hides persisted rows, keeps pending"
    );
    assert!(
        state.unseen_paths_after(None, 5).unwrap().is_empty(),
        "a cleared state has no deletions to stream"
    );
}

#[test]
fn clear_leaves_kept_folders() {
    let dir = crate::test_env::scratch_dir("bs-state-clear-kept");
    let file = dir.join("state.sqlite");
    let mut state = State::open(&file, NAME_NAMESPACE).unwrap();
    for path in [
        "/disk/a.txt",
        "/disk/sub/b.txt",
        "/disk0/c.txt",
        "/home/d.txt",
    ] {
        state.set(Path::new(path), 1, 1);
    }
    state.persist().unwrap();
    state.clear_except(&[PathBuf::from("/disk")]);
    state.persist().unwrap();
    assert_eq!(
        State::open(&file, NAME_NAMESPACE)
            .unwrap()
            .entries_after(None, 10)
            .unwrap(),
        [
            (PathBuf::from("/disk/a.txt"), 1, 1),
            (PathBuf::from("/disk/sub/b.txt"), 1, 1),
        ]
    );
}

/// A row kept from a failed pass would name work the index never got.
#[test]
fn failed_pass_leaves_no_rows() {
    let dir = crate::test_env::scratch_dir("lsearch-failed-pass");
    let db = dir.join("state.sqlite");
    let path = Path::new("/d/a.txt");
    let mut state = State::open(&db, NAME_NAMESPACE).unwrap();
    for (fails, kept) in [(true, false), (false, true)] {
        let passed = state.scan_pass(|state| {
            state.set(path, 1, 1);
            state.persist()?;
            anyhow::ensure!(!fails, "the walk failed");
            Ok(())
        });
        assert_eq!(passed.is_err(), fails);
        assert_eq!(
            State::open(&db, NAME_NAMESPACE)
                .unwrap()
                .contains(path)
                .unwrap(),
            kept
        );
    }
}

#[test]
fn persisted_changes_are_listed() {
    let dir = crate::test_env::scratch_dir("bs-state-changes");
    let file = dir.join("state.sqlite");
    let mut state = State::open(&file, NAME_NAMESPACE).unwrap();
    state.set(Path::new("/x/new.txt"), 1, 1);
    state.set(Path::new("/x/old.txt"), 1, 1);
    state.persist().unwrap();
    state.take_changes();

    state.set(Path::new("/x/edited.txt"), 2, 2);
    state.remove(Path::new("/x/old.txt"));
    state.persist().unwrap();
    let changes = state.take_changes();

    assert_eq!(changes.set, [PathBuf::from("/x/edited.txt")]);
    assert_eq!(changes.gone, [PathBuf::from("/x/old.txt")]);
    assert!(!changes.overflow && !changes.unlisted_removals);
}

#[test]
fn many_changes_overflow_the_list() {
    let dir = crate::test_env::scratch_dir("bs-state-overflow");
    let file = dir.join("state.sqlite");
    let mut state = State::open(&file, NAME_NAMESPACE).unwrap();
    for part in [0..100, 100..5000] {
        for n in part {
            state.set(Path::new(&format!("/x/{n}.txt")), 1, 1);
            state.set(Path::new(&format!("/x/{n}.o")), 1, 1);
        }
        state.persist().unwrap();
    }
    let changes = state.take_changes();

    assert!(changes.overflow);
    assert!(changes.set.is_empty());
    assert_eq!(changes.unlisted_texts, 5000);
}

#[test]
fn removed_folder_is_listed() {
    let dir = crate::test_env::scratch_dir("bs-state-tree");
    let file = dir.join("state.sqlite");
    let mut state = State::open(&file, NAME_NAMESPACE).unwrap();
    state.set(Path::new("/x/dir/a.txt"), 1, 1);
    state.persist().unwrap();
    state.take_changes();

    state.remove_tree(Path::new("/x/dir"));
    state.persist().unwrap();
    let changes = state.take_changes();

    assert_eq!(changes.gone, [PathBuf::from("/x/dir")]);
    assert!(!changes.overflow && !changes.unlisted_removals);
}

#[test]
fn only_the_name_namespace_lists_changes() {
    let dir = crate::test_env::scratch_dir("bs-state-content-changes");
    let file = dir.join("state.sqlite");
    let mut state = State::open(&file, CONTENT_NAMESPACE).unwrap();
    state.set(Path::new("/x/a.txt"), 1, 1);
    state.persist().unwrap();
    let changes = state.take_changes();

    assert!(changes.set.is_empty());
}

/// A start counts the names and reads no content row: only the check finds the damage.
#[test]
fn damaged_content_rows_are_replaced() {
    use std::os::unix::fs::FileExt;
    let dir = crate::test_env::scratch_dir("bs-state-damaged");
    let file = dir.join("state.sqlite");
    for (namespace, rows) in [(CONTENT_NAMESPACE, 2000), (NAME_NAMESPACE, 1)] {
        let mut state = State::open(&file, namespace).unwrap();
        for n in 0..rows {
            state.set(
                Path::new(&format!("/x/a folder of many files/{n}.txt")),
                1,
                1,
            );
        }
        state.persist().unwrap();
    }
    let damaged_page: u32 = {
        let state = State::open(&file, NAME_NAMESPACE).unwrap();
        state.check().unwrap();
        state
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        state
            .conn
            .query_row(
                "SELECT pageno FROM dbstat WHERE name = 'file_state' AND pagetype = 'leaf' LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    std::fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .write_all_at(&[b'x'; 4096], u64::from(damaged_page - 1) * 4096)
        .unwrap();

    let state = State::open(&file, NAME_NAMESPACE).unwrap();
    assert_eq!(state.count().unwrap(), 1);
    assert!(is_damage(&state.check().unwrap_err()));
    drop(state);
    let aside = set_aside(&file).unwrap();
    assert!(aside.exists() && !file.exists());
    assert_eq!(
        State::open(&file, NAME_NAMESPACE).unwrap().count().unwrap(),
        0
    );
}
