use super::*;
use crate::index::{fields, open_or_create};
use crate::test_env::{EnvVarGuard, env_lock, scratch_dir};

fn name_hits(index: &tantivy::Index, query: &str) -> usize {
    let filter = big_indexd_client::Filter::default();
    crate::query::search(&index.reader().unwrap(), query, &filter, 10)
        .unwrap()
        .len()
}

#[test]
fn subtree_indexes_visible_skips_hidden() {
    let base = scratch_dir("lsearch-scan");
    let tree = base.join("tree");
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    std::fs::write(tree.join("visible_file.txt"), b"x").unwrap();
    std::fs::write(tree.join(".hidden_file"), b"x").unwrap();
    std::fs::write(tree.join("sub/nested.md"), b"x").unwrap();

    let index = open_or_create(&base.join("idx")).unwrap();
    let f = fields(&index).unwrap();
    let mut writer = index.writer(15_000_000).unwrap();
    let mut state =
        State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    let mut dirs = Vec::new();
    let _ = reconcile_subtree_inline(
        &writer,
        &f,
        &mut state,
        &Scope::compile(),
        &tree,
        &mut |dir| dirs.push(dir.to_path_buf()),
    )
    .unwrap();
    writer.commit().unwrap();

    assert!(dirs.iter().any(|d| d.ends_with("sub")));
    assert_eq!(name_hits(&index, "nested"), 1);
    assert_eq!(name_hits(&index, "visible"), 1);
    assert_eq!(name_hits(&index, "hidden"), 0);

    delete_path(&writer, &f, &tree.join("sub/nested.md"));
    writer.commit().unwrap();
    assert_eq!(name_hits(&index, "nested"), 0);
}

/// The name of a folder, an empty file or a link says nothing of its type.
#[test]
fn walk_types_more_than_names() {
    let base = scratch_dir("lsearch-scan-types");
    let tree = base.join("tree");
    std::fs::create_dir_all(tree.join("parte.d")).unwrap();
    std::fs::write(tree.join("parte.mp4"), b"").unwrap();
    std::os::unix::fs::symlink("parte.d", tree.join("parte.md")).unwrap();
    let index = open_or_create(&base.join("idx")).unwrap();
    let f = fields(&index).unwrap();
    let mut writer = index.writer(15_000_000).unwrap();
    let mut state =
        State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    reconcile_folder(&mut writer, &f, &mut state, &tree, &mut |_| {}).unwrap();

    let filter = big_indexd_client::Filter::default();
    let mut types: Vec<_> = crate::query::search(&index.reader().unwrap(), "parte", &filter, 10)
        .unwrap()
        .into_iter()
        .map(|hit| (hit.name, hit.mime))
        .collect();
    types.sort();
    let expected = [
        ("parte.d", "inode/directory"),
        ("parte.md", "inode/directory"),
        ("parte.mp4", "application/x-zerosize"),
    ];
    assert_eq!(
        types,
        expected.map(|(name, mime)| (name.to_string(), mime.to_string()))
    );
}

/// The saved row would otherwise hide that its name document is missing.
#[test]
fn pass_commits_callers_names() {
    let base = scratch_dir("lsearch-scan-caller");
    let tree = base.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    let elsewhere = base.join("elsewhere.md");
    std::fs::write(&elsewhere, b"x").unwrap();
    let index = open_or_create(&base.join("idx")).unwrap();
    let f = fields(&index).unwrap();
    let mut writer = index.writer(15_000_000).unwrap();
    let mut state =
        State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    upsert_path(&writer, &f, &elsewhere, None).unwrap();
    state.set(&elsewhere, 1, 1);

    let outcome = reconcile_folder(&mut writer, &f, &mut state, &tree, &mut |_| {}).unwrap();
    assert!(!outcome.any());
    drop(writer); // what a stop before the caller's own commit leaves
    assert_eq!(name_hits(&index, "elsewhere"), 1);
}

/// The second, empty database stands for a stop between the index's commit and the
/// catalogue's.
#[test]
fn walk_replaces_unrecorded_documents() {
    let base = scratch_dir("lsearch-scan-unrecorded");
    let tree = base.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(tree.join("report.md"), b"x").unwrap();
    let index = open_or_create(&base.join("idx")).unwrap();
    for database in ["first.sqlite", "second.sqlite"] {
        let mut writer = index.writer(15_000_000).unwrap();
        let mut state =
            State::open(&base.join(database), crate::catalogue::NAME_NAMESPACE).unwrap();
        sync(&mut writer, std::slice::from_ref(&tree), &mut state).unwrap();
        let names = crate::index::document_count(&index.reader().unwrap());
        assert_eq!(names, 1, "{database}");
    }
}

#[test]
fn clear_covers_uncommitted_documents() {
    let base = scratch_dir("lsearch-scan-clear");
    let index = open_or_create(&base.join("idx")).unwrap();
    let f = fields(&index).unwrap();
    let mut writer = index.writer(15_000_000).unwrap();
    upsert_path(&writer, &f, Path::new("/committed.md"), None).unwrap();
    writer.commit().unwrap();
    upsert_path(&writer, &f, Path::new("/pending.md"), None).unwrap();
    crate::index::delete_except(&writer, f.path, None, &[]).unwrap();
    upsert_path(&writer, &f, Path::new("/after.md"), None).unwrap();
    writer.commit().unwrap();
    assert_eq!(name_hits(&index, "committed"), 0);
    assert_eq!(name_hits(&index, "pending"), 0);
    assert_eq!(name_hits(&index, "after"), 1);
}

#[test]
fn reconcile_subtree_skips_unchanged_children() {
    let base = scratch_dir("lsearch-scan-reconcile");
    let tree = base.join("tree");
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    std::fs::write(tree.join("sub/nested.md"), b"x").unwrap();

    let index = open_or_create(&base.join("idx")).unwrap();
    let f = fields(&index).unwrap();
    let mut state =
        State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    let mut writer = index.writer(15_000_000).unwrap();

    let outcome = reconcile_subtree_inline(
        &writer,
        &f,
        &mut state,
        &Scope::compile(),
        &tree,
        &mut |_| {},
    )
    .unwrap();
    assert!(outcome.index_changed && outcome.state_changed);
    writer.commit().unwrap();
    drop(writer);
    state.persist().unwrap();
    assert_eq!(crate::index::document_count(&index.reader().unwrap()), 2);

    let mut writer = index.writer(15_000_000).unwrap();
    let outcome = reconcile_subtree_inline(
        &writer,
        &f,
        &mut state,
        &Scope::compile(),
        &tree,
        &mut |_| {},
    )
    .unwrap();
    assert!(!outcome.any());
    writer.commit().unwrap();
    drop(writer);
    assert_eq!(crate::index::document_count(&index.reader().unwrap()), 2);
}

#[test]
fn ignored_parent_and_worktree_exclude() {
    let base = scratch_dir("lsearch-scan-git-layouts");
    // A rule below an ignored folder brings nothing back (gitignore(5)).
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join(".git/worktrees/wt")).unwrap();
    std::fs::create_dir_all(repo.join(".git/info")).unwrap();
    std::fs::create_dir_all(repo.join("cache")).unwrap();
    std::fs::write(repo.join(".gitignore"), "cache/\n").unwrap();
    std::fs::write(repo.join("cache/.gitignore"), "!report.txt\n").unwrap();
    std::fs::write(repo.join(".git/info/exclude"), "*.secret\n").unwrap();
    std::fs::write(repo.join(".git/worktrees/wt/commondir"), "../..\n").unwrap();
    let worktree = base.join("wt");
    std::fs::create_dir_all(&worktree).unwrap();
    let git_dir = repo.join(".git/worktrees/wt");
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", git_dir.display()),
    )
    .unwrap();

    let report = repo_ignored(&repo.join("cache/report.txt"), false);
    let secret = repo_ignored(&worktree.join("notes.secret"), false);
    let plain = repo_ignored(&worktree.join("notes.txt"), false);
    assert!(report, "a file in an ignored folder came back");
    assert!(secret, "the worktree skipped the shared exclude file");
    assert!(!plain);
}

#[test]
fn clone_inside_follows_own_rules() {
    let base = scratch_dir("lsearch-scan-nested-clone");
    std::fs::create_dir_all(base.join(".git")).unwrap();
    std::fs::create_dir_all(base.join("clone/.git")).unwrap();
    std::fs::create_dir(base.join("folder")).unwrap();
    std::fs::write(base.join(".gitignore"), "*.key\n").unwrap();
    assert!(repo_ignored(&base.join("folder/a.key"), false));
    assert!(!repo_ignored(&base.join("clone/a.key"), false));
}

/// An unpacked archive can hold a FIFO, and a plain open of one waits for a writer.
#[test]
fn fifo_commondir_passed_over() {
    let base = scratch_dir("lsearch-scan-fifo-commondir");
    std::fs::create_dir_all(base.join("g")).unwrap();
    std::fs::write(base.join(".git"), "gitdir: g\n").unwrap();
    crate::test_env::make_fifo(&base.join("g/commondir"));
    let (answer, answered) = std::sync::mpsc::channel();
    let file = base.join("notes.txt");
    std::thread::spawn(move || answer.send(repo_ignored(&file, false)));
    assert_eq!(
        answered.recv_timeout(std::time::Duration::from_secs(20)),
        Ok(false)
    );
}

/// Git matches bytes, so a line in another encoding leaves the others in force.
#[test]
fn ignore_file_bytes_and_size_bounded() {
    let base = scratch_dir("lsearch-scan-ignore-bytes");
    std::fs::create_dir(base.join(".git")).unwrap();
    std::fs::write(base.join(".gitignore"), b"# n\xe3o\n*.key\r\n").unwrap();
    assert!(repo_ignored(&base.join("a.key"), false));

    // The line the limit cuts would read `*.t`.
    let mut long = b"*.key\n".to_vec();
    long.extend(b"#\n".repeat(128 * 1024 - 4));
    long.extend(b"*.txt\n");
    std::fs::write(base.join(".gitignore"), long).unwrap();
    assert!(repo_ignored(&base.join("a.key"), false));
    assert!(!repo_ignored(&base.join("a.t"), false));
    assert!(!repo_ignored(&base.join("a.txt"), false));
    // The folders above and the other files of a folder share the limit.
    std::fs::create_dir(base.join("sub")).unwrap();
    std::fs::write(base.join("sub/.gitignore"), "*.txt\n").unwrap();
    assert!(!repo_ignored(&base.join("sub/a.txt"), false));
    std::fs::create_dir(base.join(".git/info")).unwrap();
    std::fs::write(base.join(".git/info/exclude"), "*.log\n").unwrap();
    assert!(!repo_ignored(&base.join("a.log"), false));
    std::fs::create_dir_all(base.join("clone/.git")).unwrap();
    std::fs::write(base.join("clone/.gitignore"), "*.txt\n").unwrap();
    assert!(repo_ignored(&base.join("clone/a.txt"), false));
    std::fs::write(base.join(".gitignore"), "*.key\n").unwrap();
    assert!(repo_ignored(&base.join("sub/a.txt"), false));
}

/// Taken as absent, the file would let in what it leaves out.
#[test]
fn leased_gitignore_waited_for() {
    let base = scratch_dir("lsearch-scan-leased-gitignore");
    std::fs::create_dir(base.join(".git")).unwrap();
    let rules = base.join(".gitignore");
    std::fs::write(&rules, "*.key\n").unwrap();
    let mut holder = crate::test_env::hold_write_lease(&rules);
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        holder.kill().unwrap();
        holder.wait().unwrap();
    });
    assert!(repo_ignored(&base.join("a.key"), false));
    release.join().unwrap();
}

/// gitignore(5): git does not follow a link when it reads a `.gitignore`.
#[test]
fn linked_gitignore_left_unread() {
    let base = scratch_dir("lsearch-scan-linked-gitignore");
    std::fs::create_dir_all(base.join(".git")).unwrap();
    std::fs::write(base.join("rules"), "\u{feff}*.txt\n*.md\n").unwrap();
    std::os::unix::fs::symlink("rules", base.join(".gitignore")).unwrap();
    assert!(!repo_ignored(&base.join("notes.txt"), false));
    std::fs::remove_file(base.join(".gitignore")).unwrap();
    std::fs::rename(base.join("rules"), base.join(".gitignore")).unwrap();
    // A byte order mark is no part of the first rule.
    assert!(repo_ignored(&base.join("notes.txt"), false));
    assert!(repo_ignored(&base.join("notes.md"), false));
}

/// The `ignore` crate's walker gives a Jujutsu repository the same rules.
#[test]
fn jj_repository_reads_its_gitignore() {
    let base = scratch_dir("lsearch-scan-jj");
    let repo = base.join("jjrepo");
    std::fs::create_dir_all(repo.join(".jj")).unwrap();
    std::fs::create_dir_all(repo.join("generated")).unwrap();
    std::fs::write(repo.join(".gitignore"), "generated/\n").unwrap();
    std::fs::write(repo.join("generated/out.txt"), b"x").unwrap();
    std::fs::write(repo.join("kept.txt"), b"x").unwrap();

    let generated = repo_ignored(&repo.join("generated"), true);
    let inside = repo_ignored(&repo.join("generated/out.txt"), false);
    let kept = repo_ignored(&repo.join("kept.txt"), false);
    assert!(
        generated && inside,
        "the jj repository's .gitignore was skipped"
    );
    assert!(!kept);
}

#[test]
fn repo_ignored_directory_is_skipped() {
    let base = scratch_dir("lsearch-scan-repo-ignore");
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("fuzz/corpus/archive_index")).unwrap();
    std::fs::create_dir_all(repo.join("fuzz/seeds")).unwrap();
    std::fs::write(repo.join("fuzz/.gitignore"), "corpus/\n!keep\n").unwrap();
    std::fs::write(repo.join("fuzz/corpus/archive_index/0a1b2c"), b"x").unwrap();
    std::fs::write(repo.join("fuzz/seeds/seed"), b"x").unwrap();
    // Git reads no `.gitignore` outside a work tree.
    std::fs::create_dir_all(base.join("plain/corpus")).unwrap();
    std::fs::write(base.join("plain/.gitignore"), "corpus/\n").unwrap();

    assert!(repo_ignored(&repo.join("fuzz/corpus"), true));
    assert!(repo_ignored(
        &repo.join("fuzz/corpus/archive_index/0a1b2c"),
        false
    ));
    assert!(!repo_ignored(&repo.join("fuzz/seeds/seed"), false));
    assert!(!repo_ignored(&repo.join("fuzz/keep"), false));
    assert!(!repo_ignored(&base.join("plain/corpus"), true));

    let index = open_or_create(&base.join("idx")).unwrap();
    let f = fields(&index).unwrap();
    let mut state =
        State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    let mut writer = index.writer(15_000_000).unwrap();
    let mut dirs = Vec::new();
    let outcome = reconcile_subtree_inline(
        &writer,
        &f,
        &mut state,
        &Scope::compile(),
        &repo.join("fuzz/corpus"),
        &mut |dir| dirs.push(dir.to_path_buf()),
    )
    .unwrap();
    assert!(dirs.is_empty() && !outcome.any());
    writer.commit().unwrap();
    assert_eq!(crate::index::document_count(&index.reader().unwrap()), 0);
}

#[test]
fn metadata_change_skips_name_rewrite() {
    let base = scratch_dir("lsearch-scan-metaonly");
    let tree = base.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    let file = tree.join("nota.md");
    std::fs::write(&file, b"conteudo original").unwrap();

    let index = open_or_create(&base.join("idx")).unwrap();
    let f = fields(&index).unwrap();
    let mut state =
        State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    let writer = index.writer(15_000_000).unwrap();
    let first = reconcile_subtree_inline(
        &writer,
        &f,
        &mut state,
        &Scope::compile(),
        &tree,
        &mut |_| {},
    )
    .unwrap();
    assert!(first.index_changed);

    // Another size and time on the same day.
    std::fs::write(&file, b"conteudo original mais uma linha nova").unwrap();
    let second = reconcile_subtree_inline(
        &writer,
        &f,
        &mut state,
        &Scope::compile(),
        &tree,
        &mut |_| {},
    )
    .unwrap();
    assert!(
        !second.index_changed,
        "metadata-only change must not rewrite the name index"
    );
    assert!(second.state_changed, "content work must still be scheduled");
}

/// The walker applies no rule to its own root.
#[test]
fn subtree_walk_refuses_an_excluded_root() {
    let base = scratch_dir("lsearch-scope");
    let tree = base.join("proj");
    std::fs::create_dir_all(tree.join("target/debug")).unwrap();
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::write(tree.join("target/debug/build.o"), b"artifact").unwrap();
    std::fs::write(tree.join("src/main.rs"), b"code").unwrap();

    // An explicit file: changing `XDG_*` would need the lock other tests take.
    let rules = base.join("effective.ignore");
    std::fs::write(&rules, scope::DEFAULT_IGNORE).unwrap();
    let scope = Scope::from_rules(&rules);

    assert!(scope.excluded(&tree.join("target"), true), "the dir itself");
    assert!(
        scope.excluded(&tree.join("target/debug/build.o"), false),
        "a file inside it, named alone by an inotify event"
    );
    assert!(!scope.excluded(&tree.join("src/main.rs"), false));

    let index = open_or_create(&base.join("idx")).unwrap();
    let f = fields(&index).unwrap();
    let mut state =
        State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    let writer = index.writer(15_000_000).unwrap();

    let mut dirs = Vec::new();
    let outcome = reconcile_subtree_inline(
        &writer,
        &f,
        &mut state,
        &scope,
        &tree.join("target"),
        &mut |dir| dirs.push(dir.to_path_buf()),
    )
    .unwrap();
    assert!(dirs.is_empty(), "no watch targets inside an excluded tree");
    assert!(!outcome.any(), "nothing indexed from an excluded tree");

    let in_scope = reconcile_subtree_inline(
        &writer,
        &f,
        &mut state,
        &scope,
        &tree.join("src"),
        &mut |_| {},
    )
    .unwrap();
    assert!(in_scope.index_changed);
}

#[test]
fn user_ignore_seed_keeps_edits() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("lsearch-ignore");
    let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.to_str().unwrap());

    let path = crate::paths::user_ignore();
    assert!(!path.exists());
    seed_user_ignore().unwrap();
    assert!(path.exists(), "template seeded on first run");
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("gitignore syntax"),
        "template is documented"
    );

    std::fs::write(&path, "github/\n").unwrap();
    seed_user_ignore().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "github/\n");
}

#[test]
fn seeded_ignore_examples_work() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-ignore-examples");
    let _config = EnvVarGuard::set("XDG_CONFIG_HOME", base.to_str().unwrap());
    seed_user_ignore().unwrap();
    let path = crate::paths::user_ignore();
    let seeded = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        seeded
            .replace("# *.iso\n", "*.iso\n")
            .replace("# github/\n", "github/\n"),
    )
    .unwrap();
    let scope = Scope::from_rules(&path);
    assert!(scope.excluded(Path::new("/home/ana/debian.iso"), false));
    assert!(scope.excluded(Path::new("/home/ana/github"), true));
    assert!(!scope.excluded(Path::new("/home/ana/notes.txt"), false));
}

#[test]
fn default_ignore_prunes_build_dirs() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-default-ignore");
    let home = base.join("home");
    let config = base.join("config");
    let xdg_storage_home = base.join("data");
    std::fs::create_dir_all(home.join("project/node_modules/pkg")).unwrap();
    std::fs::create_dir_all(home.join("project/app/build/generated")).unwrap();
    std::fs::create_dir_all(home.join("project/docs")).unwrap();
    std::fs::write(home.join("project/node_modules/pkg/index.js"), "ignored").unwrap();
    std::fs::write(home.join("project/app/build/generated/out.txt"), "ignored").unwrap();
    std::fs::write(home.join("project/docs/readme.md"), "visible").unwrap();

    let _env = [
        EnvVarGuard::set("XDG_CONFIG_HOME", config.to_str().unwrap()),
        EnvVarGuard::set("XDG_DATA_HOME", xdg_storage_home.to_str().unwrap()),
    ];
    write_effective_ignore().unwrap();
    let paths: Vec<String> = visible_dirs(&home)
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();

    assert!(paths.iter().any(|path| path.ends_with("/project/docs")));
    assert!(
        !paths.iter().any(|path| path.contains("node_modules")),
        "node_modules should be pruned: {paths:?}"
    );
    assert!(
        !paths.iter().any(|path| path.contains("/build/")),
        "build directories should be pruned: {paths:?}"
    );

    // A `!` line brings a folder back with what it holds, a byte that is not UTF-8
    // spoils only its own line, and a byte order mark is no part of the first one.
    std::fs::create_dir_all(home.join("Private/diary")).unwrap();
    let user = crate::paths::user_ignore();
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(
        &user,
        b"\xEF\xBB\xBFPrivate/\n# n\xe3o indexar\n!node_modules/\n",
    )
    .unwrap();
    write_effective_ignore().unwrap();
    let paths = visible_dirs(&home);
    assert!(paths.contains(&home.join("project/node_modules/pkg")));
    assert!(!paths.contains(&home.join("Private")), "{paths:?}");
    assert!(
        !paths.contains(&home.join("project/app/build")),
        "{paths:?}"
    );

    // Rules that cannot be read are an error, never an empty list.
    std::fs::remove_file(&user).unwrap();
    std::fs::create_dir(&user).unwrap();
    assert!(write_effective_ignore().is_err());
    std::fs::remove_dir(&user).unwrap();
    std::os::unix::fs::symlink("/nonexistent/ignore", &user).unwrap();
    assert!(write_effective_ignore().is_err());
}

#[test]
fn makepkg_build_dirs_left_out() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-makepkg");
    let home = base.join("home");
    let config = base.join("config");
    for dir in [
        "kernel/src/linux",
        "kernel/pkg/linux",
        "code/src",
        "code/pkg",
        "tool/src",
    ] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
    std::fs::write(home.join("kernel/PKGBUILD"), "pkgname=linux\n").unwrap();
    // Its own code in `src/`, and no `pkg/` since it was never built here.
    std::fs::write(home.join("tool/PKGBUILD"), "pkgname=tool\n").unwrap();
    let _env = [
        EnvVarGuard::set("XDG_CONFIG_HOME", config.to_str().unwrap()),
        EnvVarGuard::set("XDG_DATA_HOME", base.join("data").to_str().unwrap()),
    ];
    let walked = || -> Vec<PathBuf> {
        write_effective_ignore().unwrap();
        visible_dirs(&home).into_iter().collect()
    };

    let dirs = walked();
    for gone in ["kernel/src", "kernel/src/linux", "kernel/pkg"] {
        assert!(!dirs.contains(&home.join(gone)), "{gone} walked: {dirs:?}");
    }
    for kept in ["kernel", "code/src", "code/pkg", "tool/src"] {
        assert!(dirs.contains(&home.join(kept)), "{kept} left out: {dirs:?}");
    }
    assert!(Scope::compile().walk_skips(&home.join("kernel/pkg"), true));

    std::fs::create_dir_all(config.join("big-search")).unwrap();
    std::fs::write(crate::paths::user_ignore(), "!src/\n").unwrap();
    let dirs = walked();
    assert!(dirs.contains(&home.join("kernel/src/linux")), "{dirs:?}");
    assert!(!dirs.contains(&home.join("kernel/pkg")), "{dirs:?}");
}
