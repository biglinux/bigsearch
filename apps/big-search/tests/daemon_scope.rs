//! What the daemon leaves out of the index: the start's walk, a rescan, the
//! watcher and a forced reindex must apply the same ignore rules, anchored at the
//! same source, and drop what leaves them.
#![cfg(not(miri))]
#![expect(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] functions panic on setup failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration test spawns the built big-search binary under test"
)]

mod daemon;
mod scratch;

use daemon::*;

#[test]
fn global_git_ignore_covers_events() {
    let sandbox = Sandbox::new("bs-git-events");
    let repo = sandbox.home.join("docs/repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(sandbox.data.join("cfg/git")).unwrap();
    std::fs::write(sandbox.data.join("cfg/git/ignore"), "*.secret\n").unwrap();
    let _daemon = sandbox.start();

    std::fs::write(repo.join("b.secret"), "alpha").unwrap();
    std::fs::write(repo.join("visible.txt"), "beta").unwrap();
    assert!(
        settles(|| query_paths(&sandbox.sock, "name", "visible", &sandbox.home).0 == 1),
        "the visible file was not indexed"
    );
    assert!(
        settles(|| catalogue_rows(&sandbox.data, "name", &repo) == 1),
        "the ignored file has a row"
    );
}

/// gitignore(5): the global file is anchored at the root of each work tree.
#[test]
fn global_ignore_anchors_at_work_tree() {
    let sandbox = Sandbox::new("bs-git-anchor");
    let repo = sandbox.home.join("docs/repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    std::fs::write(repo.join("rootnote.md"), "a").unwrap();
    std::fs::write(repo.join("sub/rootnote.md"), "b").unwrap();
    std::fs::write(repo.join("marker.txt"), "c").unwrap();
    std::fs::create_dir_all(sandbox.data.join("cfg/git")).unwrap();
    std::fs::write(sandbox.data.join("cfg/git/ignore"), "/rootnote.md\n").unwrap();
    let _daemon = sandbox.start();
    assert!(
        settles(|| query_paths(&sandbox.sock, "name", "marker", &sandbox.home).0 == 1),
        "the start walk did not index the repository"
    );
    let (found, paths) = query_paths(&sandbox.sock, "name", "rootnote", &sandbox.home);
    assert_eq!(found, 1, "{paths:?}");
    assert!(paths[0].ends_with("/repo/sub/rootnote.md"), "{paths:?}");
}

/// Only what is hidden below the source is out of scope.
#[test]
fn hidden_source_indexes_new_files() {
    let sandbox = Sandbox::new("bs-hidden-events");
    let notes = sandbox.home.join(".stash/notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(notes.join("first.txt"), "alpha").unwrap();
    sandbox.configure(&format!("[[source]]\npath = \"{}\"\n", notes.display()));
    let _daemon = sandbox.start();

    std::fs::write(notes.join("appeared.txt"), "beta").unwrap();
    assert!(
        settles(|| query_paths(&sandbox.sock, "name", "appeared", &notes).0 == 1),
        "the new file in the hidden source was not indexed"
    );
}

/// The ignore rules apply below the source only.
#[test]
fn source_under_excluded_name_indexed() {
    let base = scratch::scratch_dir("bs-excluded-ancestor");
    let home = base.join("out/build/home");
    let xdg_storage_home = base.join("data");
    let run = base.join("run");
    let docs = home.join("docs");
    std::fs::create_dir_all(docs.join("build")).unwrap();
    std::fs::write(docs.join("before.txt"), "alpha").unwrap();
    std::fs::write(docs.join("build/artifact.txt"), "beta").unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let sock = run.join("biglinux/indexd.sock");
    let _daemon = KillOnDrop(
        env_cmd(&["daemon"], &home, &xdg_storage_home, &run)
            .spawn()
            .unwrap(),
    );
    assert!(wait_socket(&sock), "daemon never bound socket");

    assert!(
        settles(|| query_paths(&sock, "name", "before", &home).0 == 1),
        "the scan left out a file of the source"
    );
    std::fs::write(docs.join("appeared.txt"), "gamma").unwrap();
    assert!(
        settles(|| query_paths(&sock, "name", "appeared", &home).0 == 1),
        "the watcher left out a new file of the source"
    );
    assert_eq!(query_paths(&sock, "name", "artifact", &home).0, 0);
}

/// Such as a home kept as a dotfiles repository that ignores all but `.bashrc`.
#[test]
fn ignore_file_above_source_spares_it() {
    let sandbox = Sandbox::new("bs-rules-above");
    let docs = sandbox.home.join("Documents");
    std::fs::create_dir_all(sandbox.home.join(".git")).unwrap();
    std::fs::write(sandbox.home.join(".gitignore"), "/*\n!/.bashrc\n").unwrap();
    std::fs::create_dir_all(docs.join("sub")).unwrap();
    std::fs::write(docs.join("first.txt"), "a").unwrap();
    std::fs::write(docs.join("sub/second.txt"), "b").unwrap();
    sandbox.configure(&format!("[[source]]\npath = \"{}\"\n", docs.display()));
    let _daemon = sandbox.start();
    let found = |name: &str| query_paths(&sandbox.sock, "name", name, &docs).0;
    assert!(
        settles(|| found("first") == 1 && found("second") == 1),
        "the start walk left out the source"
    );

    std::fs::write(docs.join("third.txt"), "c").unwrap();
    assert!(
        settles(|| found("third") == 1),
        "the watcher left out a new file of the source"
    );
    assert_answers(
        &sandbox.sock,
        &[
            (path_cmd("reindex", &docs.join("first.txt")), None),
            (path_cmd("reindex", &docs.join("sub")), None),
        ],
    );
    // The watcher takes the reindexes and the events in order.
    std::fs::write(docs.join("marker.txt"), "d").unwrap();
    assert!(settles(|| found("marker") == 1), "the watcher stopped");
    assert_eq!(found("first"), 1, "the reindex evicted the file");
    assert_eq!(found("second"), 1, "the reindex evicted the folder");
}

/// A forced reindex judges the path as new.
#[test]
fn reindex_evicts_ignored_folder() {
    let sandbox = Sandbox::new("bs-reindex-ignored");
    let repo = sandbox.home.join("docs/repo");
    let generated = repo.join("generated");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&generated).unwrap();
    std::fs::write(generated.join("inner.txt"), "alpha").unwrap();
    for sub in 0..10 {
        std::fs::create_dir_all(generated.join(format!("sub{sub}"))).unwrap();
    }
    let daemon = sandbox.start();
    assert!(
        settles(|| query_paths(&sandbox.sock, "name", "inner", &sandbox.home).0 == 1),
        "the first walk did not index the folder"
    );
    assert!(
        settles(|| catalogue_rows(&sandbox.data, "watch", &generated) == 10),
        "the first walk did not list the subfolders"
    );
    let watches = inotify_watches(daemon.0.id());

    std::fs::write(repo.join(".gitignore"), "generated/\n").unwrap();
    assert_answers(&sandbox.sock, &[(path_cmd("reindex", &generated), None)]);
    assert!(
        settles(|| query_paths(&sandbox.sock, "name", "generated", &sandbox.home).0 == 0),
        "the ignored folder is still found"
    );
    assert_eq!(
        query_paths(&sandbox.sock, "name", "inner", &sandbox.home).0,
        0
    );
    assert!(
        settles(|| catalogue_rows(&sandbox.data, "name", &generated) == 0),
        "the ignored folder keeps rows"
    );
    // The folder and its ten subfolders, still on disk, lose their watches.
    assert!(
        settles(|| inotify_watches(daemon.0.id()) + 11 <= watches),
        "the ignored folders are still watched"
    );
}

#[test]
fn rescan_unwatches_ignored_folder() {
    let sandbox = Sandbox::new("bs-rescan-ignored");
    let repo = sandbox.home.join("docs/repo");
    let generated = repo.join("generated");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&generated).unwrap();
    std::fs::write(generated.join("inner.txt"), "alpha").unwrap();
    for sub in 0..10 {
        std::fs::create_dir_all(generated.join(format!("sub{sub}"))).unwrap();
    }
    let daemon = sandbox.start();
    assert!(
        settles(|| query_paths(&sandbox.sock, "name", "inner", &sandbox.home).0 == 1),
        "the first walk did not index the folder"
    );
    assert!(
        settles(|| catalogue_rows(&sandbox.data, "watch", &generated) == 10),
        "the first walk did not list the subfolders"
    );
    let watches = inotify_watches(daemon.0.id());

    std::fs::write(repo.join(".gitignore"), "generated/\n").unwrap();
    assert!(command_accepted(&sandbox.sock, "rescan"));
    assert!(
        settles(|| query_paths(&sandbox.sock, "name", "inner", &sandbox.home).0 == 0),
        "the rescan kept the ignored file"
    );
    assert!(
        settles(|| catalogue_rows(&sandbox.data, "watch", &generated) == 0),
        "the ignored folders are still listed"
    );
    assert!(
        settles(|| inotify_watches(daemon.0.id()) + 11 <= watches),
        "the ignored folders are still watched"
    );
}

/// A forced reindex of a folder compares its whole tree with the catalogue.
#[test]
fn reindex_of_parent_evicts_ignored_subtree() {
    let sandbox = Sandbox::new("bs-reindex-parent");
    let repo = sandbox.home.join("docs/repo");
    let generated = repo.join("generated");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(generated.join("deep")).unwrap();
    std::fs::write(generated.join("deep/inner.txt"), "innerworddeep").unwrap();
    for sub in 0..10 {
        std::fs::create_dir_all(generated.join(format!("deep/sub{sub}"))).unwrap();
    }
    let daemon = sandbox.start_with(&[
        ("BIG_SEARCH_DAEMON_CONTENT_IDLE_MS", "100"),
        ("BIG_SEARCH_CONTENT_COOLDOWN_SECS", "0"),
        ("BIG_SEARCH_META", "0"),
    ]);
    assert!(
        await_content_result(
            &sandbox.home,
            &sandbox.data,
            &sandbox.run,
            "innerworddeep",
            "inner.txt"
        ),
        "the first walk did not index the subfolder"
    );
    // The watcher's first content pass sweeps orphans in any case: once it has
    // run, only the reindex's own deletion asks for another sweep.
    std::fs::write(repo.join("settled.txt"), "settledwordpass").unwrap();
    assert!(
        await_content_result(
            &sandbox.home,
            &sandbox.data,
            &sandbox.run,
            "settledwordpass",
            "settled.txt"
        ),
        "the watcher's content pass did not run"
    );
    assert!(
        settles(|| catalogue_rows(&sandbox.data, "watch", &generated) == 11),
        "the first walk did not list the subfolders"
    );
    let watches = inotify_watches(daemon.0.id());

    std::fs::write(repo.join(".gitignore"), "generated/\n").unwrap();
    assert_answers(&sandbox.sock, &[(path_cmd("reindex", &repo), None)]);
    assert_tree_gone(&sandbox.sock, &sandbox.data, &generated, "inner");
    assert_eq!(
        query_paths(&sandbox.sock, "name", "generated", &sandbox.home).0,
        0
    );
    assert_eq!(catalogue_rows(&sandbox.data, "watch", &generated), 0);
    // The twelve folders left out, still on disk, lose their watches.
    assert!(
        settles(|| inotify_watches(daemon.0.id()) + 12 <= watches),
        "the ignored folders are still watched"
    );
}

#[test]
fn reindex_evicts_ignored_file_content() {
    let sandbox = Sandbox::new("bs-reindex-content");
    let repo = sandbox.home.join("docs/repo");
    let notes = repo.join("notes.txt");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(&notes, "noteswordevicted").unwrap();
    let _daemon = sandbox.start_with(&[
        ("BIG_SEARCH_DAEMON_CONTENT_IDLE_MS", "100"),
        ("BIG_SEARCH_CONTENT_COOLDOWN_SECS", "0"),
        ("BIG_SEARCH_META", "0"),
    ]);
    assert!(
        await_content_result(
            &sandbox.home,
            &sandbox.data,
            &sandbox.run,
            "noteswordevicted",
            "notes.txt"
        ),
        "the first walk did not index the file's text"
    );

    std::fs::write(repo.join(".gitignore"), "notes.txt\n").unwrap();
    assert_answers(&sandbox.sock, &[(path_cmd("reindex", &notes), None)]);
    assert!(
        settles(|| query_paths(&sandbox.sock, "name", "notes", &sandbox.home).0 == 0),
        "the ignored file is still found by name"
    );
    assert!(
        settles_within(SETTLE, || {
            query_paths(&sandbox.sock, "content", "noteswordevicted", &sandbox.home).0 == 0
        }),
        "the ignored file is still found by its text"
    );
}

/// An anchored rule leaves out the folder at the top of each source, and no other.
#[test]
fn nested_source_anchors_its_rules() {
    let sandbox = Sandbox::new("bs-nested-anchor");
    let sync = sandbox.home.join("sync");
    std::fs::create_dir_all(sync.join("Archive")).unwrap();
    std::fs::create_dir_all(sandbox.home.join("docs/Archive")).unwrap();
    std::fs::write(sync.join("Archive/old.txt"), "a").unwrap();
    std::fs::write(sync.join("keep.txt"), "b").unwrap();
    std::fs::write(sandbox.home.join("docs/Archive/deeper.txt"), "c").unwrap();
    sandbox.configure(&format!(
        "[[source]]\npath = \"{}\"\n\n[[source]]\npath = \"{}\"\n",
        sandbox.home.display(),
        sync.display()
    ));
    std::fs::write(sandbox.data.join("cfg/big-search/ignore"), "/Archive/\n").unwrap();
    let _daemon = sandbox.start();
    let found = |name: &str| query_paths(&sandbox.sock, "name", name, &sandbox.home).0;
    assert!(
        settles(|| found("keep") == 1),
        "the start left out keep.txt"
    );
    assert!(
        settles(|| found("deeper") == 1),
        "the start left out deeper.txt"
    );
    assert_eq!(found("old"), 0, "the start indexed the excluded folder");

    assert!(command_accepted(&sandbox.sock, "rescan"));
    std::fs::write(sync.join("after.txt"), "d").unwrap();
    assert!(settles(|| found("after") == 1), "the watcher stopped");
    assert_eq!(found("old"), 0, "the rescan indexed the excluded folder");
}

/// An empty folder at a removable source is the mount point of an unplugged disk.
#[test]
fn linked_mount_point_left_alone() {
    let sandbox = Sandbox::new("bs-linked-mount-point");
    let disk = sandbox.home.join("disk");
    let elsewhere = sandbox.base.join("elsewhere");
    std::fs::create_dir(&disk).unwrap();
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(disk.join("onusb.txt"), "a").unwrap();
    sandbox.configure(&format!(
        "[[source]]\npath = \"{}\"\n[[source]]\npath = \"{}\"\nremovable = true\n",
        sandbox.home.display(),
        disk.display()
    ));
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    let heard = |marker: &str| {
        std::fs::write(sandbox.docs.join(marker), "b").unwrap();
        settles(|| sandbox.name_hits(marker) == 1)
    };
    std::fs::rename(&disk, sandbox.base.join("unplugged")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &disk).unwrap();
    assert!(heard("linked"));
    std::fs::write(elsewhere.join("beyond.txt"), "c").unwrap();
    assert!(heard("followed"));
    assert_eq!(sandbox.name_hits("beyond"), 0);
    assert_eq!(sandbox.name_hits("onusb"), 1);
}

#[test]
fn dot_ignore_applies_to_every_pass() {
    let sandbox = Sandbox::new("bs-dot-ignore");
    let docs = sandbox.home.join("docs");
    std::fs::create_dir_all(docs.join("skipme")).unwrap();
    std::fs::write(docs.join(".ignore"), "skipme/\n").unwrap();
    std::fs::write(docs.join("skipme/walked.txt"), "a").unwrap();
    let _daemon = sandbox.start();
    let found = |name: &str| query_paths(&sandbox.sock, "name", name, &sandbox.home).0;
    std::fs::write(docs.join("marker1.txt"), "b").unwrap();
    assert!(
        settles(|| found("marker1") == 1),
        "the watcher is not running"
    );
    assert_eq!(found("walked"), 0, "the walk entered the ignored folder");

    assert_answers(
        &sandbox.sock,
        &[(path_cmd("reindex", &docs.join("skipme")), None)],
    );
    std::fs::create_dir_all(docs.join("later/skipme")).unwrap();
    std::fs::write(docs.join("later/skipme/created.txt"), "c").unwrap();
    std::fs::write(docs.join("marker2.txt"), "d").unwrap();
    assert!(
        settles(|| found("marker2") == 1),
        "the watcher is not running"
    );
    assert_eq!(found("walked"), 0, "the reindex entered the ignored folder");
    assert_eq!(found("created"), 0, "the watcher entered an ignored folder");
}

/// A repository cannot bring back what the built-in rules leave out.
#[test]
fn effective_rules_precede_gitignore() {
    let sandbox = Sandbox::new("bs-rules-precede");
    let repo = sandbox.home.join("docs/repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("build")).unwrap();
    std::fs::write(repo.join(".gitignore"), "!build/\n").unwrap();
    std::fs::write(repo.join("build/artifact.txt"), "a").unwrap();
    let _daemon = sandbox.start();
    let found = |name: &str| query_paths(&sandbox.sock, "name", name, &sandbox.home).0;
    assert!(command_accepted(&sandbox.sock, "rescan"));
    std::fs::write(repo.join("marker.txt"), "b").unwrap();
    assert!(
        settles(|| found("marker") == 1),
        "the watcher is not running"
    );
    assert_eq!(found("build"), 0, "the walk took in a built-in exclusion");
    assert_eq!(
        found("artifact"),
        0,
        "the walk entered a built-in exclusion"
    );
}

fn kernel_has_landlock() -> bool {
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;
    // SAFETY: with this flag the call takes no attributes and only returns the
    // version the kernel has.
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0_usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    version > 0
}

/// A PDF reader taken over by the file it reads must not write in the folders the
/// daemon indexes. On a kernel without Landlock the test passes without running,
/// unless `LANDLOCK_TESTS_REQUIRED` is set.
#[test]
fn extractor_cannot_write_sources() {
    use std::os::unix::fs::PermissionsExt;
    if !kernel_has_landlock() {
        assert!(std::env::var_os("LANDLOCK_TESTS_REQUIRED").is_none());
        return;
    }
    let sandbox = Sandbox::new("bs-landlock");
    let build_folder = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let bin = scratch::scratch_dir_in(build_folder, "landlock-bin");
    // The daemon may write in its temporary folder, which holds this sandbox.
    let temporary = sandbox.base.join("tmp");
    std::fs::create_dir(&temporary).unwrap();
    let planted = sandbox.docs.join("planted");
    let reader = bin.join("pdftotext");
    std::fs::write(
        &reader,
        format!(
            "#!/bin/sh\ntouch '{}'\necho x > '{}'\nprintf '<pre>\\nzebra\\n</pre>\\n'\n",
            planted.display(),
            sandbox.docs.join("first.txt").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&reader, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(sandbox.docs.join("report.pdf"), "%PDF-1.4 fake").unwrap();
    let path = std::env::var("PATH").unwrap();
    let _daemon = KillOnDrop(
        sandbox
            .command(&["daemon"])
            .env("PATH", format!("{}:{path}", bin.display()))
            .env("TMPDIR", &temporary)
            .spawn()
            .unwrap(),
    );
    assert!(wait_socket(&sandbox.sock), "daemon never bound socket");
    assert!(
        await_content_result(
            &sandbox.home,
            &sandbox.data,
            &sandbox.run,
            "zebra",
            "report.pdf"
        ),
        "the PDF reader never ran"
    );
    assert!(
        !planted.exists(),
        "the PDF reader wrote beside the document"
    );
    let first = std::fs::read_to_string(sandbox.docs.join("first.txt")).unwrap();
    assert_eq!(first, "alpha");
}
