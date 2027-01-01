//! A daemon that starts again: it watches the saved folders without a walk, and
//! catches up with what changed while it was stopped.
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
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A file rewritten in place changes no folder, so it waits for `rescan`.
#[test]
fn restart_watches_without_walking() {
    let sandbox = Sandbox::new("bs-restart");
    sandbox.age_folders();
    let first = sandbox.docs.join("first.txt");
    let daemon = sandbox.start();
    assert!(
        settles(|| sandbox.catalogued_size(&first) == Some(5)),
        "first start did not walk"
    );
    sandbox.stop(daemon);

    std::fs::write(&first, "alphabet").unwrap();
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert_eq!(sandbox.catalogued_size(&first), Some(5));

    let rescan = sandbox.command(&["rescan"]).output().unwrap();
    assert!(
        rescan.status.success(),
        "rescan failed: {}",
        String::from_utf8_lossy(&rescan.stderr)
    );
    assert!(
        settles(|| sandbox.catalogued_size(&first) == Some(8)),
        "rescan did not read the file rewritten while stopped"
    );
}

#[test]
fn folder_made_while_stopped_is_watched() {
    let sandbox = Sandbox::new("bs-new-folder");
    let daemon = sandbox.start();
    sandbox.stop(daemon);

    std::fs::create_dir(sandbox.docs.join("later")).unwrap();
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    std::fs::write(sandbox.docs.join("later/inside.txt"), "beta").unwrap();
    assert!(
        settles(|| sandbox.name_hits("inside") == 1),
        "the folder made while stopped is not watched"
    );
}

/// `cp -a` and `rsync -a` set the folder's modification time back.
#[test]
fn folder_time_set_back_caught_up() {
    let sandbox = Sandbox::new("bs-time-set-back");
    sandbox.age_folders();
    let daemon = sandbox.start();
    sandbox.stop(daemon);

    std::fs::write(sandbox.docs.join("restored.txt"), "beta").unwrap();
    std::fs::File::open(&sandbox.docs)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert_eq!(sandbox.name_hits("restored"), 1);
}

/// inotify follows a link; the walk never does.
#[test]
fn symlinked_folder_left_alone() {
    let sandbox = Sandbox::new("bs-symlinked-folder");
    let outside = sandbox.base.join("outside");
    std::fs::create_dir_all(outside.join("inner")).unwrap();
    std::fs::create_dir_all(sandbox.docs.join("linked/inner")).unwrap();
    let stale = sandbox.docs.join("linked/inner/stale.txt");
    std::fs::write(&stale, "beta").unwrap();
    let daemon = sandbox.start();
    assert!(
        settles(|| sandbox.catalogued_size(&stale).is_some()),
        "first start did not walk"
    );
    sandbox.stop(daemon);

    std::fs::rename(sandbox.docs.join("linked"), sandbox.docs.join("old")).unwrap();
    std::os::unix::fs::symlink(&outside, sandbox.docs.join("linked")).unwrap();
    let _daemon = sandbox.start();
    assert!(sandbox.await_idle(), "the restart never finished watching");
    std::fs::write(outside.join("inner/intruder.txt"), "gamma").unwrap();
    sandbox.await_docs_watched();
    assert_eq!(sandbox.name_hits("intruder"), 0);
    assert_eq!(sandbox.catalogued_size(&stale), None);
    assert_eq!(
        query_paths(&sandbox.sock, "name", "stale", &sandbox.docs.join("linked")).0,
        0
    );
}

#[test]
fn unreadable_folder_keeps_the_record() {
    if scratch::runs_as_root() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new("bs-unreadable");
    let locked = sandbox.docs.join("locked");
    std::fs::create_dir(&locked).unwrap();
    let inside = locked.join("inside.txt");
    std::fs::write(&inside, "alpha").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    sandbox.age_folders();
    let daemon = sandbox.start();
    let recorded = settles(|| sandbox.run_recorded());
    drop(daemon);
    let _ = std::fs::remove_file(&sandbox.sock);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(recorded, "the run did not record its folders");

    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert_eq!(sandbox.catalogued_size(&inside), Some(5));
}

/// A new analyzer leaves the content index empty at a start.
#[test]
fn emptied_content_index_refilled() {
    let sandbox = Sandbox::new("bs-content-refilled");
    std::fs::write(sandbox.docs.join("note.md"), "epsilon-unique-word").unwrap();
    sandbox.age_folders();
    let daemon = sandbox.start();
    let found = |what: &str| {
        await_content_result(
            &sandbox.home,
            &sandbox.data,
            &sandbox.run,
            "epsilon-unique-word",
            what,
        )
    };
    assert!(found("note.md"), "the note was never indexed");
    sandbox.stop(daemon);
    for entry in std::fs::read_dir(sandbox.data.join("big-search/content-index")).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }

    let _daemon = sandbox.start();
    assert!(
        found("note.md"),
        "the emptied content index was not filled again"
    );
}

/// Two empty folders can have the same time and size, so the inode tells them apart.
#[test]
fn renamed_over_folder_relisted() {
    use std::os::unix::fs::MetadataExt;
    let sandbox = Sandbox::new("bs-renamed-over");
    let project = sandbox.docs.join("proj");
    let replacement = sandbox.docs.join("proj.new");
    let an_hour_ago = SystemTime::now() - Duration::from_secs(3600);
    for folder in [&project, &replacement] {
        std::fs::create_dir(folder).unwrap();
        std::fs::File::open(folder)
            .unwrap()
            .set_modified(an_hour_ago)
            .unwrap();
    }
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    std::fs::rename(&replacement, &project).unwrap();
    let inode = std::fs::symlink_metadata(&project).unwrap().ino();
    let listed = |db: rusqlite::Connection| {
        db.query_row(
            "SELECT size FROM file_state WHERE namespace = 'watch' AND path = ?1",
            [project.to_str().unwrap()],
            |row| row.get::<_, i64>(0),
        )
    };
    assert!(
        settles(|| sandbox
            .state_db()
            .and_then(listed)
            .is_ok_and(|size| u64::try_from(size) == Ok(inode))),
        "the folder renamed into place is listed with the old inode"
    );
    std::fs::write(project.join("plan.txt"), "delta").unwrap();
    assert!(
        settles(|| sandbox.name_hits("plan") == 1),
        "the folder renamed into place is not watched"
    );
}

/// A failed lookup does not show that the files are gone.
#[test]
fn unreadable_saved_folder_keeps_entries() {
    if scratch::runs_as_root() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new("bs-unreadable-saved");
    let outer = sandbox.docs.join("outer");
    let inner = outer.join("inner");
    let deep = inner.join("deep");
    std::fs::create_dir_all(&deep).unwrap();
    let inside = inner.join("inside.txt");
    std::fs::write(&inside, "alpha").unwrap();
    sandbox.age_folders();
    let daemon = sandbox.start();
    let recorded = settles(|| sandbox.run_recorded());
    drop(daemon);
    let _ = std::fs::remove_file(&sandbox.sock);
    assert!(recorded, "the run did not record its folders");

    std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable_again = Readable(&outer);
    let daemon = sandbox.start();
    assert!(sandbox.await_idle(), "the start never finished");
    let recorded_while_unread = sandbox.run_recorded();
    // A folder only this user cannot read does not keep the rescan's run from
    // being recorded.
    assert!(command_accepted(&sandbox.sock, "rescan"));
    sandbox.await_docs_watched();
    let kept = sandbox.catalogued_size(&inside);
    let recorded_after_rescan = settles(|| sandbox.run_recorded());
    drop(daemon);
    let _ = std::fs::remove_file(&sandbox.sock);
    drop(readable_again);
    assert!(
        !recorded_while_unread,
        "a run that missed a folder was recorded"
    );
    assert_eq!(
        kept,
        Some(5),
        "the rescan dropped what the unread folder held"
    );
    assert!(recorded_after_rescan, "the rescan did not record its run");

    let _daemon = sandbox.start();
    assert!(sandbox.await_idle(), "the start never finished");
    std::fs::write(deep.join("arrived.txt"), "beta").unwrap();
    assert!(
        settles(|| sandbox.name_hits("arrived") == 1),
        "a folder below the unreadable one lost its watch"
    );
}

/// Gives a folder its mode back however the test ends, so it can be removed.
struct Readable<'a>(&'a std::path::Path);

impl Drop for Readable<'_> {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o700));
    }
}

#[test]
fn folder_made_readable_is_indexed() {
    if scratch::runs_as_root() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new("bs-made-readable");
    let locked = sandbox.docs.join("locked");
    std::fs::create_dir(&locked).unwrap();
    let inside = locked.join("inside.txt");
    std::fs::write(&inside, "alpha").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        settles(|| sandbox.catalogued_size(&inside) == Some(5)),
        "the folder made readable was not indexed"
    );
    std::fs::write(locked.join("later.txt"), "beta").unwrap();
    assert!(
        settles(|| sandbox.name_hits("later") == 1),
        "the folder made readable is not watched"
    );
}

/// Another machine may have changed it without moving its folder times.
#[test]
fn removable_source_walks_at_start() {
    let sandbox = Sandbox::new("bs-removable");
    sandbox.age_folders();
    sandbox.configure(&format!(
        "[[source]]\npath = \"{}\"\nremovable = true\n",
        sandbox.home.display()
    ));
    let first = sandbox.docs.join("first.txt");
    let daemon = sandbox.start();
    assert!(
        settles(|| sandbox.catalogued_size(&first) == Some(5)),
        "first start did not walk"
    );
    sandbox.stop(daemon);

    std::fs::write(&first, "alphabet").unwrap();
    let _daemon = sandbox.start();
    assert!(
        settles(|| sandbox.catalogued_size(&first) == Some(8)),
        "the removable source was not walked at start"
    );
}

/// No walk can read the unplugged source until it is back.
#[test]
fn rebuild_keeps_unplugged_source() {
    let sandbox = Sandbox::new("bs-rebuild-unplugged");
    // Below the home source, and a neighbor whose name sorts right after it.
    let disk = sandbox.home.join("disk");
    let neighbor = sandbox.home.join("disk0");
    std::fs::create_dir_all(disk.join("sub")).unwrap();
    std::fs::create_dir_all(&neighbor).unwrap();
    std::fs::write(disk.join("sub/onusb.txt"), "zebra").unwrap();
    std::fs::write(neighbor.join("stale.txt"), "giraffe").unwrap();
    sandbox.configure(&format!(
            "[defaults]\ncontent_cooldown_secs = 0\n\n[[source]]\npath = \"{}\"\n\n[[source]]\npath = \"{}\"\nremovable = true\n",
            sandbox.home.display(),
            disk.display()
        ));
    let content_hits = |word: &str| query_paths(&sandbox.sock, "content", word, &sandbox.home).0;
    let daemon = sandbox.start();
    assert!(
        settles(|| content_hits("zebra") == 1 && content_hits("giraffe") == 1),
        "first start did not read the files"
    );
    sandbox.stop(daemon);

    std::fs::rename(disk.join("sub"), sandbox.base.join("unplugged")).unwrap();
    // Of the same size and time, so only a rebuild reads it.
    let stale = neighbor.join("stale.txt");
    let recorded = std::fs::metadata(&stale).unwrap().modified().unwrap();
    std::fs::write(&stale, "buffalo").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(recorded)
        .unwrap();
    let _daemon = sandbox.start();
    assert!(sandbox.await_idle());
    assert_eq!(content_hits("buffalo"), 0);
    assert!(command_accepted(&sandbox.sock, "rebuild"));
    assert!(settles(|| content_hits("buffalo") == 1));
    assert_eq!(sandbox.name_hits("onusb"), 1);
    assert_eq!(sandbox.name_hits("stale"), 1);
    assert_eq!(content_hits("zebra"), 1);
}

/// Unmounting leaves the empty folder the disk was mounted on.
#[test]
fn unmounted_disk_stays_in_search() {
    let sandbox = Sandbox::new("bs-unmounted-live");
    let parent = sandbox.home.join("disks");
    let disk = parent.join("disk");
    let plugged = parent.join("plugged-disk");
    std::fs::create_dir_all(disk.join("sub")).unwrap();
    std::fs::create_dir(&plugged).unwrap();
    std::fs::write(disk.join("sub/onusb.txt"), "zebra").unwrap();
    std::fs::write(plugged.join("steady.txt"), "x").unwrap();
    std::fs::write(parent.join("beside.txt"), "giraffe").unwrap();
    let removable = |dir: &Path| {
        format!(
            "[[source]]\npath = \"{}\"\nremovable = true\n",
            dir.display()
        )
    };
    sandbox.configure(&format!(
        "[[source]]\npath = \"{}\"\n{}{}",
        sandbox.home.display(),
        removable(&disk),
        removable(&plugged)
    ));
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert!(settles(|| sandbox.name_hits("onusb") == 1));

    let stays_after = |step: &str| {
        std::fs::write(sandbox.docs.join(step), "x").unwrap();
        assert!(settles(|| sandbox.name_hits(step) == 1), "{step}");
        assert_eq!(sandbox.name_hits("onusb"), 1, "{step}");
        let on_disk = disk.join("sub/onusb.txt");
        assert_eq!(sandbox.catalogued_size(&on_disk), Some(5), "{step}");
    };
    std::fs::rename(disk.join("sub"), sandbox.base.join("unmounted")).unwrap();
    stays_after("emptied");

    let replacement = sandbox.base.join("replacement");
    std::fs::create_dir_all(replacement.join("disk")).unwrap();
    std::fs::rename(&plugged, replacement.join("plugged-disk")).unwrap();
    std::fs::rename(&parent, sandbox.base.join("replaced")).unwrap();
    std::fs::rename(&replacement, &parent).unwrap();
    stays_after("parent");
    assert_eq!(sandbox.name_hits("beside"), 0);
    assert_eq!(sandbox.name_hits("steady"), 1);

    std::fs::rename(&disk, sandbox.base.join("mounted")).unwrap();
    std::fs::create_dir(&disk).unwrap();
    stays_after("mountpoint");
    std::fs::write(disk.join("copied.txt"), "x").unwrap();
    assert!(
        settles(|| sandbox.name_hits("copied") == 1),
        "the folder left at the mount point is not watched"
    );
}

/// The rules hide `.config`, not the source inside it.
#[test]
fn moved_folder_brings_its_hidden_source() {
    let sandbox = Sandbox::new("bs-hidden-source-moved");
    let project = sandbox.home.join("project");
    let notes = project.join(".config/notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(notes.join("minutes.md"), "x").unwrap();
    sandbox.configure(&format!(
        "[[source]]\npath = \"{}\"\n[[source]]\npath = \"{}\"\n",
        sandbox.home.display(),
        notes.display()
    ));
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert!(settles(|| sandbox.name_hits("minutes") == 1));

    let away = sandbox.home.join("away");
    std::fs::rename(&project, &away).unwrap();
    assert!(settles(|| sandbox.name_hits("minutes") == 0));
    std::fs::rename(&away, &project).unwrap();
    assert!(settles(|| sandbox.name_hits("minutes") == 1));
    std::fs::write(notes.join("agenda.md"), "x").unwrap();
    assert!(settles(|| sandbox.name_hits("agenda") == 1));
}

/// Neither source is in a folder that is watched.
#[test]
fn replaced_source_renews_the_one_inside() {
    let sandbox = Sandbox::new("bs-source-replaced");
    let project = sandbox.base.join("project");
    let replacement = sandbox.base.join("replacement");
    let notes = project.join(".config/notes");
    for (folder, name) in [(&project, "early"), (&replacement, "late")] {
        std::fs::create_dir_all(folder.join(".config/notes")).unwrap();
        std::fs::write(folder.join(format!(".config/notes/{name}.md")), "x").unwrap();
        std::fs::write(folder.join(format!("{name}.txt")), "x").unwrap();
    }
    sandbox.configure(&format!(
        "[[source]]\npath = \"{}\"\n[[source]]\npath = \"{}\"\n",
        project.display(),
        notes.display()
    ));
    let found = |name: &str| query_paths(&sandbox.sock, "name", name, &sandbox.base).0;
    let _daemon = sandbox.start();
    assert!(settles(|| found("early") == 2));

    std::fs::rename(&project, sandbox.base.join("replaced")).unwrap();
    std::fs::rename(&replacement, &project).unwrap();
    assert!(settles(|| found("late") == 2 && found("early") == 0));
    std::fs::write(notes.join("agenda.md"), "x").unwrap();
    assert!(settles(|| found("agenda") == 1));
}

/// The folder that holds the source is not there at the start.
#[test]
fn rescan_keeps_late_hidden_source() {
    let sandbox = Sandbox::new("bs-hidden-source-late");
    let project = sandbox.base.join("project");
    let brought = sandbox.home.join("project");
    let notes = brought.join(".config/notes");
    std::fs::create_dir_all(project.join(".config/notes")).unwrap();
    std::fs::write(project.join(".config/notes/minutes.md"), "x").unwrap();
    sandbox.configure(&format!(
        "[[source]]\npath = \"{}\"\n[[source]]\npath = \"{}\"\n",
        sandbox.home.display(),
        notes.display()
    ));
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    std::fs::rename(&project, &brought).unwrap();
    assert!(settles(|| sandbox.name_hits("minutes") == 1));

    assert!(command_accepted(&sandbox.sock, "rescan"));
    std::fs::write(sandbox.docs.join("marker"), "x").unwrap();
    assert!(settles(|| sandbox.name_hits("marker") == 1));
    assert_eq!(sandbox.name_hits("minutes"), 1);
    std::fs::write(notes.join("agenda.md"), "x").unwrap();
    assert!(settles(|| sandbox.name_hits("agenda") == 1));
}

#[test]
fn empty_source_is_watched() {
    let sandbox = Sandbox::new("bs-empty-source");
    let scans = sandbox.base.join("scans");
    std::fs::create_dir(&scans).unwrap();
    sandbox.configure(&format!("[[source]]\npath = \"{}\"\n", scans.display()));
    let _daemon = sandbox.start();
    assert!(sandbox.await_idle());
    std::fs::write(scans.join("receipt.txt"), "x").unwrap();
    assert!(settles(|| query_paths(
        &sandbox.sock,
        "name",
        "receipt",
        &scans
    )
    .0 == 1));
}

/// Both renames fit in one batch, after which the folder reads as it was.
#[test]
fn folder_moved_back_is_watched() {
    let sandbox = Sandbox::new("bs-moved-back");
    let folder = sandbox.docs.join("folder");
    let away = sandbox.docs.join("away");
    std::fs::create_dir_all(folder.join("sub")).unwrap();
    std::fs::write(folder.join("sub/early.txt"), "x").unwrap();
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert!(settles(|| sandbox.name_hits("early") == 1));

    std::fs::rename(&folder, &away).unwrap();
    std::fs::rename(&away, &folder).unwrap();
    std::fs::write(sandbox.docs.join("marker"), "x").unwrap();
    assert!(settles(|| sandbox.name_hits("marker") == 1));
    assert_eq!(sandbox.name_hits("early"), 1);

    std::fs::write(folder.join("top.txt"), "x").unwrap();
    std::fs::write(folder.join("sub/deep.txt"), "x").unwrap();
    assert!(settles(|| sandbox.name_hits("top") == 1), "folder");
    assert!(settles(|| sandbox.name_hits("deep") == 1), "folder/sub");
}

#[test]
fn removed_source_leaves_on_restart() {
    let sandbox = Sandbox::new("bs-removed-source");
    let kept = sandbox.home.join("kept");
    let dropped = sandbox.home.join("dropped");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::create_dir_all(dropped.join("sub")).unwrap();
    std::fs::write(kept.join("kept.txt"), "alpha").unwrap();
    std::fs::write(dropped.join("sub/gone.txt"), "beta").unwrap();
    let source = |dir: &Path| format!("[[source]]\npath = \"{}\"\n", dir.display());
    sandbox.configure(&(source(&kept) + &source(&dropped)));

    let daemon = sandbox.start();
    assert!(
        settles(|| sandbox.name_hits("gone") == 1),
        "the second source was not indexed"
    );
    sandbox.stop(daemon);
    assert!(catalogue_rows(&sandbox.data, "watch", &dropped) > 0);

    sandbox.configure(&source(&kept));
    let _daemon = sandbox.start();
    assert!(
        settles(|| sandbox.name_hits("gone") == 0),
        "the removed source is still searchable"
    );
    assert!(
        settles(|| catalogue_rows(&sandbox.data, "watch", &dropped) == 0),
        "the removed source is still in the saved folder list"
    );
}

/// A watched folder has a pass of its own, so its parent's does not walk it.
#[test]
fn catch_up_skips_watched_subtrees() {
    let sandbox = Sandbox::new("bs-catch-up-depth");
    let deep = sandbox.docs.join("big/deep");
    std::fs::create_dir_all(&deep).unwrap();
    let inner = deep.join("inner.txt");
    std::fs::write(&inner, "alpha").unwrap();
    sandbox.age_folders();
    let daemon = sandbox.start();
    assert!(
        settles(|| sandbox.catalogued_size(&inner) == Some(5)),
        "first start did not walk"
    );
    sandbox.stop(daemon);

    // `docs` and `big` change; `deep` does not, so its file waits for a rescan.
    std::fs::write(sandbox.docs.join("top.txt"), "beta").unwrap();
    std::fs::write(sandbox.docs.join("big/added.txt"), "beta").unwrap();
    std::fs::write(&inner, "alphabet").unwrap();
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert_eq!(sandbox.name_hits("added"), 1);
    assert_eq!(sandbox.catalogued_size(&inner), Some(5));
}

#[test]
fn swapped_folder_leaves_no_ghosts() {
    let sandbox = Sandbox::new("bs-swapped-folder");
    let proj = sandbox.docs.join("proj");
    std::fs::create_dir_all(proj.join("sub")).unwrap();
    std::fs::write(proj.join("sub/ghost.txt"), "alpha").unwrap();
    // Older than the first start: only the renamed folder's own time moves.
    let fresh = sandbox.docs.join("proj.new");
    std::fs::create_dir_all(fresh.join("sub")).unwrap();
    std::fs::write(fresh.join("sub/fresh.txt"), "beta").unwrap();
    sandbox.age_folders();
    let daemon = sandbox.start();
    assert!(
        settles(|| sandbox.name_hits("ghost") == 1),
        "first start did not walk"
    );
    sandbox.stop(daemon);

    std::fs::rename(&proj, sandbox.docs.join("proj.old")).unwrap();
    std::fs::rename(&fresh, &proj).unwrap();
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert_eq!(sandbox.catalogued_size(&proj.join("sub/ghost.txt")), None);
    assert!(
        sandbox
            .catalogued_size(&proj.join("sub/fresh.txt"))
            .is_some()
    );
}

/// Only what is hidden below the source is out of scope.
#[test]
fn hidden_source_keeps_its_files() {
    let sandbox = Sandbox::new("bs-hidden-source");
    let notes = sandbox.home.join(".stash/notes");
    std::fs::create_dir_all(&notes).unwrap();
    let kept = notes.join("kept.txt");
    std::fs::write(&kept, "alpha").unwrap();
    sandbox.configure(&format!("[[source]]\npath = \"{}\"\n", notes.display()));
    let daemon = sandbox.start();
    sandbox.stop(daemon);

    std::fs::write(notes.join("later.txt"), "beta").unwrap();
    let _daemon = sandbox.start();
    assert!(
        settles(|| sandbox.catalogued_size(&notes.join("later.txt")).is_some()),
        "the file added while stopped was not found"
    );
    assert_eq!(sandbox.catalogued_size(&kept), Some(5));
}

#[test]
fn global_git_ignore_change_walks() {
    let sandbox = Sandbox::new("bs-git-excludes");
    let repo = sandbox.docs.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let secret = repo.join("a.secret");
    std::fs::write(&secret, "alpha").unwrap();
    let daemon = sandbox.start();
    assert!(
        settles(|| sandbox.catalogued_size(&secret).is_some()),
        "first start did not walk"
    );
    sandbox.stop(daemon);

    let excludes = sandbox.data.join("cfg/git/ignore");
    std::fs::create_dir_all(excludes.parent().unwrap()).unwrap();
    std::fs::write(&excludes, "*.secret\n").unwrap();
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert_eq!(
        sandbox.catalogued_size(&secret),
        None,
        "the newly ignored file is still catalogued"
    );
}

#[test]
fn folder_turned_file_leaves_no_ghosts() {
    let sandbox = Sandbox::new("bs-folder-to-file");
    let sub = sandbox.docs.join("sub");
    std::fs::create_dir(&sub).unwrap();
    let ghost = sub.join("ghostfile.txt");
    std::fs::write(&ghost, "alpha").unwrap();
    let daemon = sandbox.start();
    assert!(
        settles(|| sandbox.catalogued_size(&ghost).is_some()),
        "first start did not walk"
    );
    sandbox.stop(daemon);

    std::fs::remove_dir_all(&sub).unwrap();
    std::fs::write(&sub, "x").unwrap();
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert_eq!(sandbox.catalogued_size(&ghost), None);
    assert_eq!(
        query_paths(&sandbox.sock, "name", "ghostfile", &sandbox.home).0,
        0
    );
    assert_eq!(sandbox.catalogued_size(&sub), Some(1));
}

/// The root itself is never a catalogue entry.
#[test]
fn recreated_root_leaves_no_ghosts() {
    let sandbox = Sandbox::new("bs-recreated-root");
    let first = sandbox.docs.join("first.txt");
    let daemon = sandbox.start();
    assert!(
        settles(|| sandbox.catalogued_size(&first).is_some()),
        "first start did not walk"
    );
    sandbox.stop(daemon);

    std::fs::rename(&sandbox.home, sandbox.base.join("home.old")).unwrap();
    std::fs::create_dir_all(&sandbox.docs).unwrap();
    let fresh = sandbox.docs.join("fresh.txt");
    std::fs::write(&fresh, "beta").unwrap();
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert_eq!(sandbox.catalogued_size(&first), None);
    assert!(sandbox.catalogued_size(&fresh).is_some());
    assert_eq!(sandbox.catalogued_size(&sandbox.home), None);
}

/// A kill between the two saves leaves a folder listed but not catalogued.
#[test]
fn listed_uncataloged_folder_is_walked() {
    let sandbox = Sandbox::new("bs-listed-only");
    let sub = sandbox.docs.join("sub");
    std::fs::create_dir(&sub).unwrap();
    let inner = sub.join("inner.txt");
    std::fs::write(&inner, "alpha").unwrap();
    sandbox.age_folders();
    let daemon = sandbox.start();
    sandbox.stop(daemon);

    let db = rusqlite::Connection::open(sandbox.data.join("big-search/state.sqlite")).unwrap();
    db.execute(
        "DELETE FROM file_state WHERE namespace = 'name' AND (path = ?1 OR path = ?2)",
        [sub.to_str().unwrap(), inner.to_str().unwrap()],
    )
    .unwrap();
    drop(db);
    std::fs::write(sandbox.docs.join("top.txt"), "beta").unwrap();
    let _daemon = sandbox.start();
    sandbox.await_docs_watched();
    assert_eq!(sandbox.catalogued_size(&inner), Some(5));
}

#[test]
fn browser_downloads_read_when_allowed() {
    let sandbox = Sandbox::new("bs-browser-history");
    let download = sandbox.docs.join("report.pdf");
    std::fs::write(&download, "pdf").unwrap();
    let profile = sandbox.data.join("cfg/chromium/Default");
    std::fs::create_dir_all(&profile).unwrap();
    // Chromium counts microseconds since 1601.
    let finished = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 11_644_473_600)
        * 1_000_000;
    let history = rusqlite::Connection::open(profile.join("History")).unwrap();
    history
        .execute_batch(
            "CREATE TABLE downloads (id INTEGER PRIMARY KEY, current_path TEXT,
                 target_path TEXT, start_time INTEGER, end_time INTEGER, state INTEGER);
             CREATE TABLE downloads_url_chains (id INTEGER, chain_index INTEGER, url TEXT);
             INSERT INTO downloads_url_chains
                 VALUES (1, 0, 'https://files.example.org/report.pdf?token=secret');",
        )
        .unwrap();
    history
        .execute(
            "INSERT INTO downloads VALUES (1, ?1, ?1, ?2, ?2, 1)",
            rusqlite::params![download.to_str().unwrap(), finished.cast_signed()],
        )
        .unwrap();
    drop(history);
    let origin = || ask(&sandbox.sock, &path_cmd("origin", &download))["origin"].clone();

    sandbox.configure("[origin]\nbrowser_history = false\n");
    let daemon = sandbox.start();
    assert!(sandbox.await_idle(), "the first start never finished");
    assert!(origin().is_null(), "read while off: {}", origin());
    sandbox.stop(daemon);

    sandbox.configure("[origin]\nbrowser_history = true\n");
    let _daemon = sandbox.start();
    assert!(sandbox.await_idle(), "the second start never finished");
    assert_eq!(origin()["source_domain"], "files.example.org");
}

/// A database that cannot be opened, as on a full disk, must not cost the names.
#[test]
fn unopenable_catalogue_keeps_names() {
    let sandbox = Sandbox::new("bs-restart-unopenable");
    let daemon = sandbox.start();
    assert!(sandbox.await_idle());
    sandbox.stop(daemon);
    let database = sandbox.data.join("big-search/state.sqlite");
    let aside = sandbox.base.join("state.sqlite");
    std::fs::rename(&database, &aside).unwrap();
    std::fs::create_dir(&database).unwrap();
    let daemon = sandbox.start();
    assert!(settles(|| {
        send_daemon_request(&sandbox.sock, "{\"v\":2,\"cmd\":\"status\"}")
            .contains("\"activity\":\"failed\"")
    }));
    assert_eq!(sandbox.name_hits("first"), 1);
    drop(daemon);
    std::fs::remove_file(&sandbox.sock).unwrap();

    std::fs::remove_dir(&database).unwrap();
    std::fs::rename(&aside, &database).unwrap();
    let _daemon = sandbox.start();
    assert!(sandbox.await_idle());
    assert_eq!(sandbox.name_hits("first"), 1);
}

#[test]
#[cfg(debug_assertions)] // release builds ignore the shortened wait
fn damaged_catalogue_rebuilds_names() {
    use std::os::unix::fs::FileExt;
    let sandbox = Sandbox::new("bs-restart-damaged");
    let database = sandbox.data.join("big-search/state.sqlite");
    let daemon = sandbox.start();
    assert!(sandbox.await_idle());
    sandbox.stop(daemon);
    for (damage, added) in [("header", "second"), ("rows", "third")] {
        std::fs::write(sandbox.docs.join(format!("{added}.txt")), "beta").unwrap();
        let connection = rusqlite::Connection::open(&database).unwrap();
        let page_of_rows: u32 = connection
            .query_row(
                "SELECT rootpage FROM sqlite_schema WHERE name = 'file_state'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // Closed last, a connection leaves no log behind.
        connection.close().unwrap();
        let page = if damage == "header" {
            0
        } else {
            page_of_rows - 1
        };
        std::fs::OpenOptions::new()
            .write(true)
            .open(&database)
            .unwrap()
            .write_all_at(&[b'x'; 4096], u64::from(page) * 4096)
            .unwrap();
        if damage == "rows" {
            // The walk meets the damage and ends this run; the next start checks.
            let failed = sandbox
                .command(&["daemon"])
                .env("BIG_SEARCH_FAILURE_WAIT_MS", "0")
                .status()
                .unwrap();
            assert_eq!(failed.code(), Some(1));
            let _ = std::fs::remove_file(&sandbox.sock);
        }
        let daemon = sandbox.start();
        assert!(sandbox.await_idle(), "{damage}: the start never finished");
        assert_eq!(sandbox.name_hits("first"), 1, "{damage}");
        assert_eq!(sandbox.name_hits(added), 1, "{damage}");
        assert!(database.with_added_extension("damaged").exists());
        sandbox.stop(daemon);
        std::fs::remove_file(database.with_added_extension("damaged")).unwrap();
    }
}

/// As a downgrade finds the stores of a later release.
#[test]
fn newer_stores_left_untouched() {
    for journal in ["WAL", "DELETE"] {
        newer_stores_untouched(journal);
    }
}

fn write_later_store(store: &Path, schema: &str, journal: &str) {
    let later = rusqlite::Connection::open(store).unwrap();
    later.pragma_update(None, "journal_mode", journal).unwrap();
    later.execute_batch("CREATE TABLE later (x)").unwrap();
    later.execute_batch(schema).unwrap();
    later.close().unwrap();
}

fn newer_stores_untouched(journal: &str) {
    let sandbox = Sandbox::new("bs-restart-newer");
    let data_dir = sandbox.data.join("big-search");
    std::fs::create_dir_all(&data_dir).unwrap();
    let stores = [
        ("history.sqlite", "PRAGMA user_version = 99"),
        (
            "origin.sqlite",
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta VALUES ('schema_version', '99')",
        ),
    ]
    .map(|(name, schema)| {
        let store = data_dir.join(name);
        write_later_store(&store, schema, journal);
        let bytes = std::fs::read(&store).unwrap();
        (store, bytes)
    });
    let configured = sandbox
        .command(&["config", "set", "origin", "true"])
        .status()
        .unwrap();
    assert!(configured.success());
    let daemon = sandbox.start();
    assert!(sandbox.await_idle());
    let file = sandbox.docs.join("first.txt");
    for command in ["versions", "origin"] {
        let answer = sandbox
            .command(&[command, file.to_str().unwrap()])
            .output()
            .unwrap();
        let said = [answer.stdout, answer.stderr].concat();
        let said = String::from_utf8_lossy(&said).into_owned();
        // The service opens no store of versions where the root is an overlay.
        let unopened = command == "versions"
            && said.contains("live session")
            && std::env::var_os("HISTORY_TESTS_REQUIRED").is_none();
        assert!(
            unopened || said.contains("version of big-search"),
            "{command}: {said}"
        );
    }
    sandbox.stop(daemon);
    for (store, bytes) in stores {
        assert!(
            std::fs::read(&store).unwrap() == bytes,
            "{journal}: {}",
            store.display()
        );
        let mut log = store.into_os_string();
        log.push("-wal");
        assert!(std::fs::metadata(log).map_or(0, |log| log.len()) == 0);
    }
}
