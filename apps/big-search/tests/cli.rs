//! End-to-end CLI contract for the `count` and `list` subcommands: drive the real
//! binary against a throwaway index so the thin `cmd_*` wrappers (which only wire
//! stdout to the query layer) are exercised, not just the query functions beneath.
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

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

/// The built binary with an isolated HOME/XDG env, so it never touches the real
/// index.
fn big_search(home: &Path, xdg_storage_home: &Path, args: &[&str]) -> Command {
    daemon::env_cmd(args, home, xdg_storage_home, &xdg_storage_home.join("run"))
}

/// Run [`big_search`]. Returns trimmed stdout; panics on a non-zero exit.
fn run(home: &Path, xdg_storage_home: &Path, args: &[&str]) -> String {
    let output = big_search(home, xdg_storage_home, args)
        .output()
        .expect("spawn big-search");
    assert!(
        output.status.success(),
        "args {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

#[test]
fn count_and_list_subcommands_report_catalog() {
    let base = scratch::scratch_dir("bs-cli");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(home.join("sub")).unwrap();
    fs::create_dir_all(&xdg_storage_home).unwrap();
    fs::write(home.join("a.txt"), "alpha one").unwrap();
    fs::write(home.join("sub/b.md"), "beta two").unwrap();
    // Visible entries strictly under home: a.txt, sub/ (dir), sub/b.md → 3 cataloged.
    let home_str = home.to_str().unwrap();
    let sub_str = home.join("sub").to_str().unwrap().to_string();

    run(&home, &xdg_storage_home, &["reindex", home_str]);

    assert_eq!(run(&home, &xdg_storage_home, &["count"]), "3");
    // count --under DIR: scoped tally (sub/ + sub/b.md).
    assert_eq!(
        run(&home, &xdg_storage_home, &["count", "--under", &sub_str]),
        "2"
    );

    let listed: Vec<String> = run(&home, &xdg_storage_home, &["list"])
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(listed.len(), 3);
    let mut sorted = listed.clone();
    sorted.sort();
    assert_eq!(listed, sorted, "list output must be sorted");
    assert!(listed.iter().any(|p| p.ends_with("/a.txt")));
    assert!(listed.iter().any(|p| p.ends_with("/sub/b.md")));

    // list --under DIR: scoped to the subtree.
    let scoped = run(&home, &xdg_storage_home, &["list", "--under", &sub_str]);
    assert_eq!(scoped.lines().count(), 2);
    assert!(scoped.lines().all(|p| p.starts_with(&sub_str)));

    // -n N caps the output.
    assert_eq!(
        run(&home, &xdg_storage_home, &["list", "-n", "1"])
            .lines()
            .count(),
        1
    );
}

/// A reindex after an index directory was deleted must re-extract content even
/// though the content state still records every file as done.
#[test]
fn reindex_rebuilds_either_missing_index() {
    for lost in ["index", "content-index"] {
        let base = scratch::scratch_dir(&format!("bs-cli-lost-{lost}"));
        let home = base.join("home");
        let xdg_storage_home = base.join("data");
        fs::create_dir_all(home.join("docs")).unwrap();
        fs::create_dir_all(&xdg_storage_home).unwrap();
        fs::write(home.join("docs/release-runbook.md"), "cassia nutricao").unwrap();

        run(&home, &xdg_storage_home, &["reindex"]);
        assert!(
            run(&home, &xdg_storage_home, &["content", "cassia"]).contains("release-runbook.md")
        );

        fs::remove_dir_all(xdg_storage_home.join("big-search").join(lost)).unwrap();
        run(&home, &xdg_storage_home, &["reindex"]);
        assert!(
            run(&home, &xdg_storage_home, &["content", "cassia"]).contains("release-runbook.md"),
            "content lost after deleting {lost}"
        );
    }
}

/// The service reads config.toml once, when it starts; a change says so.
#[test]
fn config_change_names_the_restart() {
    let base = scratch::scratch_dir("bs-cli-config");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_storage_home).unwrap();
    for args in [
        &["config", "set", "names-only", "true"][..],
        &["config", "preset", "balanced"][..],
    ] {
        let out = run(&home, &xdg_storage_home, args);
        assert!(
            out.contains("systemctl --user restart big-search"),
            "{args:?}: {out}"
        );
    }
}

/// Showing the settings writes no file, since a new config.toml restarts the
/// service through big-search-config.path; `config path`, asked before an
/// edit, seeds the documented template.
#[test]
fn config_show_writes_no_file() {
    let base = scratch::scratch_dir("bs-cli-show");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_storage_home).unwrap();
    let shown = run(&home, &xdg_storage_home, &["config", "show"]);
    let file = shown
        .lines()
        .find_map(|line| line.strip_prefix("Configuration file: "))
        .unwrap_or_else(|| panic!("no file line: {shown}"));
    assert!(!Path::new(file).exists(), "config show wrote {file}");
    run(&home, &xdg_storage_home, &["config", "path"]);
    assert!(Path::new(file).exists(), "config path seeds {file}");
}

/// `config show` and the documented file name the same settings with the same
/// values, so neither misses a key or states another default.
#[test]
fn config_show_matches_documented_file() {
    let base = scratch::scratch_dir("bs-cli-keys");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_storage_home).unwrap();
    // Each `key = value` under its table, a commented-out one included.
    let settings = |text: &str| -> BTreeSet<String> {
        let mut table = String::new();
        let mut found = BTreeSet::new();
        for line in text.lines() {
            let line = line.trim_start_matches("# ");
            let line = line.split_once('#').map_or(line, |(code, _)| code).trim();
            if line.starts_with('[') {
                table = line.to_owned();
            } else if let Some((key, _)) = line.split_once(" = ")
                && key.chars().all(|c| c.is_ascii_lowercase() || c == '_')
                && table != "[[source]]"
            {
                found.insert(format!("{table} {line}"));
            }
        }
        found
    };
    let shown = run(&home, &xdg_storage_home, &["config", "show"]);
    let file = run(&home, &xdg_storage_home, &["config", "path"]);
    let documented = settings(&fs::read_to_string(file.trim()).unwrap());
    assert!(
        documented.contains("[history] keep_days = 30"),
        "{documented:?}"
    );
    assert_eq!(settings(&shown), documented);

    fs::write(file.trim(), "[defaults]\ncontents = false\n").unwrap();
    let shown = run(&home, &xdg_storage_home, &["config", "show"]);
    assert!(
        shown.contains(r#""contents" is not a setting of [defaults]"#),
        "{shown}"
    );
}

/// The optional features are switched by command, each in its own table of
/// the file, and a value that is not a yes or no is refused.
#[test]
fn optional_features_switch_by_command() {
    let base = scratch::scratch_dir("bs-cli-optional");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_storage_home).unwrap();
    for (key, flag) in [
        ("history", "false"),
        ("origin", "false"),
        ("origin-browser-history", "true"),
    ] {
        run(&home, &xdg_storage_home, &["config", "set", key, flag]);
    }
    let path = run(&home, &xdg_storage_home, &["config", "path"]);
    let text = fs::read_to_string(path.lines().last().unwrap().trim()).unwrap();
    // The lines of one table: from its header to the next header.
    let table = |name: &str| -> String {
        text.lines()
            .skip_while(|line| line.trim() != name)
            .skip(1)
            .take_while(|line| !line.trim_start().starts_with('['))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(table("[history]").contains("enabled = false"));
    let origin = table("[origin]");
    assert!(origin.contains("enabled = false") && origin.contains("browser_history = true"));
    let refused = big_search(
        &home,
        &xdg_storage_home,
        &["config", "set", "history", "maybe"],
    )
    .status()
    .unwrap();
    assert_eq!(refused.code(), Some(2));
}

/// `config show` reports the posting detail the content index holds, which
/// `auto` keeps, not what this shell's memory would choose for a new one.
#[test]
fn config_show_reads_stored_detail() {
    let base = scratch::scratch_dir("bs-cli-detail");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_storage_home).unwrap();
    fs::write(home.join("a.txt"), "alpha").unwrap();
    let shown = || run(&home, &xdg_storage_home, &["config", "show"]);
    let before = shown();
    assert!(before.contains("for a new content index"), "{before}");
    let reindexed = big_search(&home, &xdg_storage_home, &["reindex"])
        .env("BIG_SEARCH_CONTENT_INDEX_MODE", "basic")
        .status()
        .unwrap();
    assert!(reindexed.success());
    let after = shown();
    assert!(
        after.contains("content_index_mode = \"auto\"  # basic, from the content index"),
        "{after}"
    );
}

/// A file name is outside text: its control characters reach the terminal
/// escaped, never as an escape sequence.
#[test]
fn file_names_print_without_control_characters() {
    let base = scratch::scratch_dir("bs-cli-escape");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_storage_home).unwrap();
    fs::write(home.join("rel\u{1b}]0;title\u{7}.txt"), "corpo").unwrap();
    fs::write(home.join("relfdp.\u{202e}txt.exe"), "corpo").unwrap();
    run(
        &home,
        &xdg_storage_home,
        &["reindex", home.to_str().unwrap()],
    );
    for args in [&["rel"][..], &["list"][..], &["both", "rel"][..]] {
        let out = run(&home, &xdg_storage_home, args);
        assert!(
            out.contains("rel\\u{1b}]0;title\\u{7}.txt"),
            "{args:?}: {out:?}"
        );
        assert!(out.contains("relfdp.\\u{202e}txt.exe"), "{args:?}: {out:?}");
        assert!(
            !out.contains(['\u{1b}', '\u{7}', '\u{202e}']),
            "{args:?}: {out:?}"
        );
    }
    // For a program the names come as they are, whatever they hold.
    for args in [&["-0", "rel"][..], &["list", "--null"][..]] {
        let out = run(&home, &xdg_storage_home, args);
        assert!(out.ends_with('\0'), "{args:?}: {out:?}");
        assert!(
            out.split('\0')
                .any(|path| path.ends_with("/rel\u{1b}]0;title\u{7}.txt")),
            "{args:?}: {out:?}"
        );
    }
}

/// An error exits 1, a command line that is not understood 2; a search with no
/// hits is no error.
#[test]
fn exit_status_tells_error_from_empty() {
    let base = scratch::scratch_dir("bs-cli-exit");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_storage_home).unwrap();
    run(
        &home,
        &xdg_storage_home,
        &["reindex", home.to_str().unwrap()],
    );
    let status = |args: &[&str]| {
        big_search(&home, &xdg_storage_home, args)
            .output()
            .unwrap()
            .status
            .code()
    };
    assert_eq!(status(&["nothing-matches-this"]), Some(0));
    assert_eq!(status(&["reindex", "/no/such/folder"]), Some(1));
    assert_eq!(status(&["config", "set", "no-such-key", "1"]), Some(2));
    let homeless = big_search(&home, &xdg_storage_home, &["list"])
        .env("HOME", "relative")
        .status()
        .unwrap();
    assert_eq!(homeless.code(), Some(1));
}

/// `reindex ROOT` stores absolute paths whatever the working directory, and a
/// missing ROOT is refused before the index it would replace is touched.
#[test]
fn reindex_root_absolute_and_checked() {
    let base = scratch::scratch_dir("bs-cli-root");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(home.join("docs")).unwrap();
    fs::create_dir_all(&xdg_storage_home).unwrap();
    fs::write(home.join("docs/a.txt"), "alpha").unwrap();
    let in_home = |args: &[&str]| {
        big_search(&home, &xdg_storage_home, args)
            .current_dir(&home)
            .output()
            .unwrap()
    };
    assert!(in_home(&["reindex", "docs"]).status.success());
    let listed = run(&home, &xdg_storage_home, &["list"]);
    let file = fs::canonicalize(home.join("docs/a.txt")).unwrap();
    assert!(
        listed.lines().any(|line| Path::new(line) == file),
        "{listed}"
    );
    let missing = in_home(&["reindex", "no-such-folder"]);
    assert_eq!(missing.status.code(), Some(1));
    assert_eq!(in_home(&["reindex", "docs/a.txt"]).status.code(), Some(1));
    let docs = home.join("docs");
    let mode = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
    fs::set_permissions(&docs, mode(0o000)).unwrap();
    let unreadable = in_home(&["reindex", "docs"]);
    fs::set_permissions(&docs, mode(0o700)).unwrap();
    assert_eq!(unreadable.status.code(), Some(1));
    // Only docs/a.txt: the entries strictly under the root.
    assert_eq!(run(&home, &xdg_storage_home, &["count"]), "1");
}

/// A reindex whose state database will not open is refused before it touches
/// the name index, since the catalogue it built would be kept nowhere.
#[test]
fn reindex_refuses_unopenable_state() {
    let base = scratch::scratch_dir("bs-cli-state");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg_storage_home).unwrap();
    fs::write(home.join("alpha.txt"), "a").unwrap();
    let home_str = home.to_str().unwrap();
    run(&home, &xdg_storage_home, &["reindex", home_str]);
    let storage = xdg_storage_home.join("big-search");
    for name in ["state.sqlite", "state.sqlite-wal", "state.sqlite-shm"] {
        let _ = fs::remove_file(storage.join(name));
    }
    fs::create_dir(storage.join("state.sqlite")).unwrap();
    let index_meta = || fs::read(storage.join("index/meta.json")).unwrap();
    let before = index_meta();
    for args in [&["reindex"][..], &["reindex", home_str][..]] {
        let output = big_search(&home, &xdg_storage_home, args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(index_meta() == before, "{args:?} rewrote the name index");
    }
}

/// `--under` names a folder the way the shell does, relative to where the
/// command runs, `..` included.
#[test]
fn under_relative_to_working_directory() {
    let base = scratch::scratch_dir("bs-cli-under");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(home.join("docs")).unwrap();
    fs::create_dir_all(&xdg_storage_home).unwrap();
    fs::write(home.join("docs/report.txt"), "x").unwrap();
    fs::write(home.join("report.txt"), "x").unwrap();
    run(
        &home,
        &xdg_storage_home,
        &["reindex", home.to_str().unwrap()],
    );
    let file = fs::canonicalize(home.join("docs/report.txt")).unwrap();
    for (folder, working) in [("docs", home.clone()), ("../docs", home.join("docs"))] {
        let output = big_search(&home, &xdg_storage_home, &["report", "--under", folder])
            .current_dir(&working)
            .output()
            .unwrap();
        let hits = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            hits.lines().map(Path::new).collect::<Vec<_>>(),
            [file.as_path()],
            "{folder}"
        );
    }
}

/// The commands that need the service say so when it is not running, instead
/// of a bare connection error that reads as the named file missing.
#[test]
fn versions_without_service_named() {
    let base = scratch::scratch_dir("bs-cli-nodaemon");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(xdg_storage_home.join("run")).unwrap();
    for command in ["versions", "forget-versions"] {
        let output = big_search(&home, &xdg_storage_home, &[command, "/etc/hosts"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{command}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("daemon"), "{command}: {stderr}");
    }
}

/// An argument a command does not take is refused, never dropped: `rebuild
/// Documents` would otherwise rebuild everything.
#[test]
fn stray_arguments_refused() {
    let base = scratch::scratch_dir("bs-cli-stray");
    let (home, data) = (base.join("home"), base.join("data"));
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(data.join("run")).unwrap();
    for args in [
        &["daemon", "x"][..],
        &["rebuild", "Documents"],
        &["status", "extra"],
        &["-n", "abc", "x"],
        &["list", "--under"],
        &["x", "-e"],
        &["x", "--ext="],
        &["versions"],
        &["config", "show", "extra"],
    ] {
        let output = big_search(&home, &data, args).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    assert!(run(&home, &data, &["daemon", "--help"]).contains("Usage"));
    assert!(run(&home, &data, &["config", "set", "-h"]).contains("names-only"));
}

/// An option a command does not know is named, never searched for: a query
/// would change its meaning the day the option exists.
#[test]
fn unknown_options_named() {
    let base = scratch::scratch_dir("bs-cli-unknown");
    let (home, data) = (base.join("home"), base.join("data"));
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    for (args, option) in [
        (&["invoice", "--limits", "5"][..], "--limits"),
        (&["content", "invoice", "-x"], "-x"),
        (&["list", "--ext", "pdf"], "--ext"),
        (&["count", "-n", "3"], "-n"),
        (&["versions", "--all"], "--all"),
        (&["reindex", "--force"], "--force"),
        (&["config", "path", "--quiet"], "--quiet"),
        (&["x", "--origin=yes"], "--origin"),
        (&["--color", "sometimes", "x"], "--color"),
    ] {
        let output = big_search(&home, &data, args).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains(option), "{args:?}: {stderr}");
    }
}

/// After `--` every argument is the query or the file, whatever it looks like.
#[test]
fn text_after_dashes_taken_literally() {
    let base = scratch::scratch_dir("bs-cli-literal");
    let (home, data) = (base.join("home"), base.join("data"));
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    for name in ["about --color.txt", "about --help.txt", "status.txt"] {
        fs::write(home.join(name), "x").unwrap();
    }
    run(&home, &data, &["reindex"]);
    for (args, name) in [
        (&["--", "--color"][..], "about --color.txt"),
        (&["--ext=txt", "--", "--help"], "about --help.txt"),
        (&["--", "status"], "status.txt"),
    ] {
        let found = run(&home, &data, args);
        assert!(found.ends_with(name), "{args:?}: {found}");
        assert_eq!(found.lines().count(), 1, "{args:?}: {found}");
    }
    assert!(run(&home, &data, &["origin", "--", "--help"]).starts_with("--help"));
}

/// A name that is not UTF-8 is refused in words, not by a panic.
#[test]
fn argument_not_utf8_refused() {
    use std::os::unix::ffi::OsStrExt;
    let base = scratch::scratch_dir("bs-cli-bytes");
    let (home, data) = (base.join("home"), base.join("data"));
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    let output = big_search(&home, &data, &[])
        .arg(std::ffi::OsStr::from_bytes(b"caf\xe9"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

/// README: files on an unplugged removable disk stay searchable, whether its
/// folder is left empty or goes away with it, and named directly or by a link.
#[test]
fn reindex_keeps_unplugged_source() {
    for case in 0..8 {
        let (follow, folder_stays, linked) = (case & 1 == 0, case & 2 == 0, case & 4 == 0);
        let base = scratch::scratch_dir(&format!("bs-cli-unplugged-{case}"));
        let (home, data) = (base.join("home"), base.join("data"));
        let disk = base.join("media/BACKUP");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&disk).unwrap();
        fs::write(disk.join("zebrafish.txt"), "aquarium").unwrap();
        let source = if linked {
            std::os::unix::fs::symlink("media/BACKUP", base.join("Backup")).unwrap();
            base.join("Backup")
        } else {
            disk.clone()
        };
        let config_home = data.join("cfg");
        fs::create_dir_all(config_home.join("big-search")).unwrap();
        fs::write(
            config_home.join("big-search/config.toml"),
            format!(
                "[[source]]\npath = \"{}\"\n\n[[source]]\npath = \"{}\"\nremovable = true\nfollow_symlinks = {follow}\n",
                home.display(),
                source.display()
            ),
        )
        .unwrap();
        run(&home, &data, &["reindex"]);

        fs::rename(&disk, base.join("unplugged")).unwrap();
        if folder_stays {
            fs::create_dir(&disk).unwrap();
        }
        run(&home, &data, &["reindex"]);
        for args in [&["zebrafish"][..], &["content", "aquarium"]] {
            assert!(
                run(&home, &data, args).contains("zebrafish.txt"),
                "follow_symlinks {follow}, folder stays {folder_stays}, linked {linked}: {args:?}"
            );
        }
    }
}

/// With no rules written yet, a service that cannot read the user's own must
/// not index what they, or the built-in ones, exclude. It answers and says so
/// for a while before it exits for a new start.
#[cfg(debug_assertions)] // release builds ignore the shortened pause
#[test]
fn first_start_needs_ignore_rules() {
    let base = scratch::scratch_dir("bs-cli-first-rules");
    let (home, data) = (base.join("home"), base.join("data"));
    fs::create_dir_all(home.join("node_modules")).unwrap();
    fs::create_dir_all(data.join("run")).unwrap();
    fs::create_dir_all(data.join("cfg/big-search/ignore")).unwrap();
    let start = |wait_ms| {
        daemon::KillOnDrop(
            big_search(&home, &data, &["daemon"])
                .env("BIG_SEARCH_FAILURE_WAIT_MS", wait_ms)
                .spawn()
                .unwrap(),
        )
    };
    assert_eq!(start("1").0.wait().unwrap().code(), Some(1));
    let _service = start("600000");
    assert!(daemon::settles(|| {
        let status = big_search(&home, &data, &["status"]).output().unwrap();
        String::from_utf8_lossy(&status.stdout).contains("indexing failed")
    }));
}

/// A session without a runtime directory (cron, `su`) searches the index.
#[test]
fn search_without_runtime_directory() {
    let base = scratch::scratch_dir("bs-cli-no-runtime");
    let (home, data) = (base.join("home"), base.join("data"));
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::write(home.join("alpha.txt"), "zebra").unwrap();
    run(&home, &data, &["reindex"]);
    for args in [&["alpha"][..], &["content", "zebra"]] {
        let output = big_search(&home, &data, args)
            .env_remove("XDG_RUNTIME_DIR")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("alpha.txt"));
    }
}
