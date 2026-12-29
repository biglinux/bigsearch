//! The versions store against a real filesystem.
//!
//! This is the one test that exercises `FICLONE` itself, so it needs a disk that
//! can share blocks. On a disk that cannot (ext4, tmpfs, a container's
//! overlay) it declares itself unsupported and passes, because the suite has
//! to be green on every machine this ships from, and the feature's whole answer
//! there is "this computer keeps no versions". `HISTORY_TESTS_REQUIRED` turns that
//! into a failure, for a run on a disk chosen because it can.
//!
//! Its own process, so it can point `HOME` and `XDG_DATA_HOME` at a scratch
//! directory: the service resolves both once into statics.
#![cfg(not(miri))]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration test owns its own scratch directory"
)]

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use big_search::history::{
    History, HistoryEvent, Reason, SaveOutcome, SharedHistory, Support, Unavailable,
    check_kept_paths, run_worker,
};

#[path = "../src/test_env.rs"]
#[allow(
    dead_code,
    unused_imports,
    clippy::unwrap_used,
    reason = "the unit tests' module; this suite takes a write lease through it"
)]
mod test_env;

/// A scratch home on the same filesystem as the build directory.
///
/// Not under `/tmp`: that is usually `tmpfs`, which cannot share blocks, and the
/// test would skip itself on the very machine it was meant to cover. And no
/// hidden component anywhere in the path: the scanner excludes those, so the
/// documents would not be eligible.
fn scratch_home() -> test_env::scratch::ScratchDir {
    // Canonical, as the service's own paths are.
    let build = std::fs::canonicalize(env!("CARGO_TARGET_TMPDIR")).expect("canonical build folder");
    let home = test_env::scratch::scratch_dir_in(&build, "history-store");
    std::fs::create_dir(home.join("Documentos")).expect("scratch home");
    std::fs::create_dir(home.join("data")).expect("scratch data");
    home
}

fn write_by_replacing(path: &Path, contents: &str) {
    // The mtime clock is coarse; back-to-back writes would look unchanged.
    std::thread::sleep(std::time::Duration::from_millis(20));
    // What document editors do: write a temporary file, rename it over the
    // original. The inode changes; the path does not.
    let temporary = path.with_extension("tmp-save");
    std::fs::write(&temporary, contents).expect("write temporary");
    std::fs::rename(&temporary, path).expect("rename over the original");
}

#[test]
fn versions_survive_replacing_saves() {
    let home = scratch_home();
    let Some((mut history, document)) = open_with_a_first_version(&home) else {
        return;
    };
    replacing_save_keeps_the_earlier_state(&history, &document);
    let renamed = rename_carries_the_history(&history, &home, &document);
    state_before_a_restore_survives(&history, &renamed);
    hidden_rename_and_forget(&history, &home, &renamed);
    folder_rename_carries_the_history(&history, &home);
    forget_after_a_move_while_stopped(&history, &home);
    folder_moved_onto_a_vanished_one(&history, &home);
    document_renamed_onto_a_deleted_one(&history, &home);
    folder_renamed_after_a_deletion_inside(&history, &home);
    undo_kept_before_a_move_is_heard(&history, &home);
    folder_moved_while_stopped(&mut history, &home);
    rename_chain_while_stopped(&mut history, &home);
    created_where_a_document_left(&mut history, &home);
    parked_versions_forgotten(&mut history, &home);
    renamed_link_keeps_versions(&history, &home);
    renamed_link_lists_last_to_leave(&history, &home);
    file_in_place_of_link(&history, &home);
    linked_folder_never_kept(&history, &home);
    non_documents_never_kept(&history, &home);
    leased_document_kept_once_released(&history, &home);
    due_save_follows_its_folder(&history, &home);
    due_save_waits_for_rename(&history, &home);
}

/// The service started again: its store opened anew and the paths it keeps
/// checked before anything it hears.
fn restarted() -> SharedHistory {
    let history = SharedHistory::new(History::open(&big_search_config::FileHistory::default()));
    check_kept_paths(&history).expect("check the kept paths");
    history
}

/// What the versions worker does with a save the watcher heard: the row at
/// the path settled at once, the version kept once the file is quiet.
fn heard_save(history: &SharedHistory, path: &Path) -> bool {
    history.note_change(path).expect("note the change");
    history.save_version(path, Reason::Saved).expect("save") == SaveOutcome::Kept
}

/// Open the store in the scratch home and keep a first version of a document.
/// `None` when this filesystem keeps no versions at all.
fn open_with_a_first_version(home: &Path) -> Option<(SharedHistory, PathBuf)> {
    // SAFETY: this test binary is its own process and sets these once, before
    // anything reads them.
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_DATA_HOME", home.join("data"));
        std::env::set_var("XDG_CONFIG_HOME", home.join("config"));
        // An idle-priority worker waits for every other process of a busy host.
        std::env::set_var("BIG_SEARCH_KEEP_PRIORITY", "1");
    }

    let document = home.join("Documentos/contrato.odt");
    std::fs::write(&document, "versão A").expect("write the document");

    let history = SharedHistory::new(History::open(&big_search_config::FileHistory::default()));
    // `Saved`, not `Baseline`: a document created while the service is watching
    // earns its first version from the watcher, and the state it started from
    // has to survive thinning either way.
    let kept = heard_save(&history, &document);

    let support = history.lock().support();
    if let Support::Unavailable(reason) = support {
        assert!(
            // A container's root is an overlay, which is also how a live
            // session looks; the service keeps no versions in either.
            matches!(
                reason,
                Unavailable::NoReflink | Unavailable::OldKernel | Unavailable::LiveSession
            ),
            "unexpected reason: {}",
            reason.as_str()
        );
        assert!(
            std::env::var_os("HISTORY_TESTS_REQUIRED").is_none(),
            "HISTORY_TESTS_REQUIRED is set and this disk keeps no versions: {}",
            reason.as_str()
        );
        eprintln!(
            "this filesystem keeps no versions ({}); test declared unsupported",
            reason.as_str()
        );
        return None;
    }
    assert!(kept, "the first version was not kept");
    Some((history, document))
}

fn replacing_save_keeps_the_earlier_state(history: &SharedHistory, document: &Path) {
    write_by_replacing(document, "versão B");
    assert!(
        heard_save(history, document),
        "the save that replaced the document did not earn a version"
    );

    // One, not two: the state the document is in right now is not an *earlier*
    // version of it, so it is left out of the list.
    let versions = history.versions(&[document]).expect("read the versions");
    assert_eq!(versions.len(), 1, "{versions:?}");
    let oldest = versions.last().expect("one earlier version");
    assert_eq!(
        std::fs::read_to_string(&oldest.object).expect("read the kept version"),
        "versão A",
        "the kept version followed the document instead of preserving it"
    );
    assert_eq!(
        std::fs::read_to_string(document).expect("read the document"),
        "versão B"
    );
    // A version nobody can save over.
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(&oldest.object)
            .expect("stat")
            .permissions(),
    );
    assert_eq!(mode & 0o777, 0o400, "a version must not be writable");

    // Saving nothing new keeps nothing new.
    assert!(
        !heard_save(history, document),
        "an unchanged document earned a second version"
    );
}

fn rename_carries_the_history(history: &SharedHistory, home: &Path, document: &Path) -> PathBuf {
    // Renaming carries the history with it, instead of starting again.
    let renamed = home.join("Documentos/contrato assinado.odt");
    std::fs::rename(document, &renamed).expect("rename");
    // What the watcher does with a rename pair; the next save replaces the
    // inode, so this is the only link to the document's past.
    history
        .note_rename(document, &renamed)
        .expect("note the rename");
    write_by_replacing(&renamed, "versão C");
    heard_save(history, &renamed);
    let after_rename = history.versions(&[&renamed]).expect("versions");
    assert!(
        !after_rename.is_empty(),
        "the history did not follow the renamed document: {after_rename:?}"
    );
    // The state it started from is still there, under the new name. Two saves
    // inside the same hour share one slot, so thinning drops the middle one and
    // keeps the first.
    assert_eq!(after_rename.len(), 1, "{after_rename:?}");
    let first = after_rename.last().expect("the oldest version");
    assert_eq!(
        std::fs::read_to_string(&first.object).expect("read"),
        "versão A"
    );
    renamed
}

fn state_before_a_restore_survives(history: &SharedHistory, renamed: &Path) {
    // The state a document was in right before somebody went back to an older
    // version survives the next save, minutes later, in the same hour slot.
    // The dialog that asks promises exactly that.
    write_by_replacing(renamed, "versão D");
    heard_save(history, renamed);
    // The file manager asks for the same state again, right before writing an
    // older version over it. Nothing new to clone, and that row is the undo.
    history
        .save_version(renamed, Reason::BeforeRestore)
        .expect("keep the state before going back");
    write_by_replacing(renamed, "versão A");
    heard_save(history, renamed);
    let undo = history
        .versions(&[renamed])
        .expect("versions")
        .into_iter()
        .find(|version| version.reason == Reason::BeforeRestore)
        .expect("the undo version was thinned away");
    assert_eq!(
        std::fs::read_to_string(&undo.object).expect("read"),
        "versão D"
    );
}

fn hidden_rename_and_forget(history: &SharedHistory, home: &Path, renamed: &Path) {
    // A file manager deletes by renaming to a hidden name, then unlinking. The
    // history must not follow, or a later "forget" could never find it.
    let on_its_way_out = home.join("Documentos/.bigfiles-delete-copy-9f2c.odt");
    history
        .note_rename(renamed, &on_its_way_out)
        .expect("note the rename");
    assert!(
        !history.versions(&[renamed]).expect("versions").is_empty(),
        "the history followed the document out of reach"
    );

    // And forgetting takes the objects with it, not just the rows.
    let objects: Vec<PathBuf> = history
        .versions(&[renamed])
        .expect("versions")
        .into_iter()
        .map(|version| version.object)
        .collect();
    history.forget(&[renamed], None).expect("forget");
    assert!(history.versions(&[renamed]).expect("versions").is_empty());
    for object in objects {
        assert!(!object.exists(), "{} was left behind", object.display());
    }
}

/// A document with one earlier version listed, written at `path`.
fn kept_twice(history: &SharedHistory, path: &Path) {
    std::fs::create_dir_all(path.parent().expect("a folder")).expect("create the folder");
    std::fs::write(path, "primeira").expect("write");
    heard_save(history, path);
    write_by_replacing(path, "segunda");
    heard_save(history, path);
    assert_eq!(history.versions(&[path]).expect("versions").len(), 1);
}

/// Guards: privacy action: a folder renamed while the service runs takes the
/// history of every document in it, and of no folder that merely shares its
/// name's start, so the request to forget it through its new path finds it.
fn folder_rename_carries_the_history(history: &SharedHistory, home: &Path) {
    let docs = home.join("Documentos");
    let inside = docs.join("proj/a.odt");
    let beside = [docs.join("proj-a/b.odt"), docs.join("proj2/b.odt")];
    for document in std::iter::once(&inside).chain(&beside) {
        kept_twice(history, document);
    }
    std::fs::create_dir(docs.join("arquivo")).expect("create the archive");
    std::fs::rename(docs.join("proj"), docs.join("arquivo/proj")).expect("move the folder");
    history
        .note_rename(&docs.join("proj"), &docs.join("arquivo/proj"))
        .expect("note the rename");
    std::os::unix::fs::symlink(docs.join("arquivo/proj"), docs.join("proj")).expect("link");

    let moved = docs.join("arquivo/proj/a.odt");
    assert_eq!(history.versions(&[&moved]).expect("versions").len(), 1);
    assert!(history.versions(&[&inside]).expect("versions").is_empty());
    for document in &beside {
        assert_eq!(history.versions(&[document]).expect("versions").len(), 1);
    }
    history.forget(&[&moved], Some(&moved)).expect("forget");
    assert!(history.versions(&[&moved]).expect("versions").is_empty());
}

/// Guards: privacy action: forgetting a document through its path erases the
/// versions kept under the path it had before its folder moved while the
/// service was stopped.
fn forget_after_a_move_while_stopped(history: &SharedHistory, home: &Path) {
    let docs = home.join("Documentos");
    let before = docs.join("pasta/c.odt");
    kept_twice(history, &before);
    std::fs::rename(docs.join("pasta"), docs.join("arquivo/pasta")).expect("move the folder");
    let now_at = docs.join("arquivo/pasta/c.odt");
    history.forget(&[&now_at], Some(&now_at)).expect("forget");
    assert!(history.versions(&[&before]).expect("versions").is_empty());
}

/// Guards: persisted data: `rm -r velha; mv nova velha` offers the deleted
/// documents' versions neither as the moved one's nor as a new one's, and
/// forgetting their paths erases them.
fn folder_moved_onto_a_vanished_one(history: &SharedHistory, home: &Path) {
    let docs = home.join("Documentos");
    let vanished = docs.join("velha/e.odt");
    let unmatched = docs.join("velha/f.odt");
    let mut objects = Vec::new();
    for document in [&vanished, &unmatched] {
        kept_twice(history, document);
        objects.extend(listed_objects(history, document));
    }
    std::fs::remove_dir_all(docs.join("velha")).expect("delete the folder");
    heard_deletion(history, &docs.join("velha"));
    kept_twice(history, &docs.join("nova/e.odt"));
    let arriving = listed_objects(history, &docs.join("nova/e.odt"));
    std::fs::rename(docs.join("nova"), docs.join("velha")).expect("move the folder");
    history
        .note_rename(&docs.join("nova"), &docs.join("velha"))
        .expect("note the rename");
    assert_eq!(arriving.len(), 1);
    assert_eq!(listed_objects(history, &vanished), arriving);
    std::fs::write(&unmatched, "nova").expect("write");
    heard_save(history, &unmatched);
    assert!(
        history
            .versions(&[&unmatched])
            .expect("versions")
            .is_empty()
    );
    for document in [&vanished, &unmatched] {
        history.forget(&[document], Some(document)).expect("forget");
    }
    for object in objects {
        assert!(!object.exists(), "{} was left behind", object.display());
    }
}

fn heard_deletion(history: &SharedHistory, path: &Path) {
    history
        .lock()
        .note_gone(path, Instant::now())
        .expect("note the deletion");
}

/// Guards: persisted data: `rm a; mv b a` lists `b`'s versions at `a` and not
/// the deleted document's, while a save that deletes first, with no history of
/// its own to bring, keeps the document's.
fn document_renamed_onto_a_deleted_one(history: &SharedHistory, home: &Path) {
    let folder = home.join("Documentos/troca");
    let (deleted, renamed) = (folder.join("a.odt"), folder.join("b.odt"));
    kept_twice(history, &deleted);
    kept_twice(history, &renamed);
    let first = listed_objects(history, &deleted);
    let arriving = listed_objects(history, &renamed);

    std::fs::remove_file(&deleted).expect("delete");
    heard_deletion(history, &deleted);
    std::fs::write(&deleted, "saved after deleting").expect("write");
    heard_save(history, &deleted);
    let saved = listed_objects(history, &deleted);
    assert!(first.iter().all(|object| saved.contains(object)));

    std::fs::remove_file(&deleted).expect("delete");
    heard_deletion(history, &deleted);
    std::fs::rename(&renamed, &deleted).expect("rename");
    history
        .note_rename(&renamed, &deleted)
        .expect("note the rename");
    heard_save(history, &deleted);
    assert_eq!(listed_objects(history, &deleted), arriving);
}

/// Guards: persisted data: `rm x/a; mv x y; mv b y/a` lists `b`'s versions at
/// `y/a` and not the deleted document's, while the documents still in the
/// folder take theirs along, one put back unheard included.
fn folder_renamed_after_a_deletion_inside(history: &SharedHistory, home: &Path) {
    let docs = home.join("Documentos/pastas");
    let (folder, moved) = (docs.join("x"), docs.join("y"));
    let arriving = docs.join("b.odt");
    for name in ["a.odt", "kept.odt", "sub/back.odt"] {
        kept_twice(history, &folder.join(name));
    }
    kept_twice(history, &arriving);
    let listed = |path: &Path| listed_objects(history, path);
    let (kept, back) = (
        listed(&folder.join("kept.odt")),
        listed(&folder.join("sub/back.odt")),
    );
    let brought = listed(&arriving);

    std::fs::remove_file(folder.join("a.odt")).expect("delete");
    heard_deletion(history, &folder.join("a.odt"));
    heard_deletion(history, &folder.join("sub"));
    std::fs::rename(&folder, &moved).expect("rename the folder");
    heard_deletion(history, &folder);
    history
        .note_rename(&folder, &moved)
        .expect("note the folder's rename");
    assert_eq!(listed(&moved.join("kept.odt")), kept);
    assert_eq!(listed(&moved.join("sub/back.odt")), back);

    let arrived = moved.join("a.odt");
    std::fs::rename(&arriving, &arrived).expect("rename");
    history
        .note_rename(&arriving, &arrived)
        .expect("note the rename");
    heard_save(history, &arrived);
    assert_eq!(listed(&arrived), brought);
}

/// A folder of a document with versions, deleted as a move to another disk
/// leaves it, with the versions listed at the document's path.
fn moved_to_another_disk(history: &SharedHistory, folder: &Path) -> Vec<PathBuf> {
    let document = folder.join("a.odt");
    kept_twice(history, &document);
    std::fs::remove_dir_all(folder).expect("move the folder away");
    heard_deletion(history, &document);
    heard_deletion(history, folder);
    let kept = listed_objects(history, &document);
    assert!(!kept.is_empty());
    kept
}

/// Rename `from` to `to` and have the store hear it.
fn heard_rename(history: &SharedHistory, from: &Path, to: &Path) {
    std::fs::rename(from, to).expect("rename");
    history.note_rename(from, to).expect("note the rename");
}

/// Guards: persisted data: the versions behind a link left where a folder moved
/// to another disk was stay listed when the link, or a folder above it, is
/// renamed, checked before or not, and when a link is renamed into its place.
fn renamed_link_keeps_versions(history: &SharedHistory, home: &Path) {
    use std::os::unix::fs::symlink;
    let docs = home.join("Documentos");
    let (disk, other_disk) = (home.join("unplugged"), home.join("plugged"));
    let kept_at = |folder: &Path, kept: &[PathBuf]| {
        let document = folder.join("a.odt");
        assert_eq!(listed_objects(history, &document), kept);
        check_kept_paths(history).expect("check the kept paths");
        assert_eq!(listed_objects(history, &document), kept);
    };

    let above = docs.join("com-link");
    let kept = moved_to_another_disk(history, &above.join("pasta"));
    symlink(&disk, above.join("pasta")).expect("link");
    let moved = docs.join("com-link-novo");
    heard_rename(history, &above, &moved);
    kept_at(&moved.join("pasta"), &kept);

    // `ln -sfn` renames a new link over the old one.
    let new_link = moved.join("novo-destino");
    symlink(&other_disk, &new_link).expect("link");
    heard_rename(history, &new_link, &moved.join("pasta"));
    kept_at(&moved.join("pasta"), &kept);

    // Renamed twice before the first rename is heard.
    let (first, second) = (moved.join("primeiro"), moved.join("segundo"));
    std::fs::rename(moved.join("pasta"), &first).expect("rename");
    std::fs::rename(&first, &second).expect("rename");
    for (from, to) in [(&moved.join("pasta"), &first), (&first, &second)] {
        history.note_rename(from, to).expect("note the rename");
    }
    kept_at(&second, &kept);

    let folder = docs.join("link-renomeado");
    let kept = moved_to_another_disk(history, &folder);
    symlink(&disk, &new_link).expect("link");
    heard_rename(history, &new_link, &folder);
    kept_at(&folder, &kept);

    // A link to a document renamed over another document takes its versions.
    let (linked, live) = (docs.join("ligado.odt"), docs.join("vivo.odt"));
    kept_twice(history, &linked);
    kept_twice(history, &live);
    std::fs::remove_file(&linked).expect("move the document away");
    heard_deletion(history, &linked);
    symlink(&disk, &linked).expect("link");
    check_kept_paths(history).expect("check the kept paths");
    let mut kept = listed_objects(history, &linked);
    kept.extend(listed_objects(history, &live));
    heard_rename(history, &linked, &live);
    let listed = listed_objects(history, &live);
    assert!(kept.iter().all(|object| listed.contains(object)));
}

/// Guards: persisted data: where a document had left both names of a renamed
/// link, the new name lists the one that left last, as a folder the link stands
/// for does, checked in between or not; the other's versions are not erased.
fn renamed_link_lists_last_to_leave(history: &SharedHistory, home: &Path) {
    for (first, last, checked) in [
        ("provisorio", "pasta", false),
        ("provisorio", "pasta", true),
        ("pasta", "provisorio", false),
        ("pasta", "provisorio", true),
    ] {
        let docs = home.join(format!("Documentos/nomes-{first}-{checked}"));
        let left_first = moved_to_another_disk(history, &docs.join(first));
        if checked {
            check_kept_paths(history).expect("check the kept paths");
        }
        let left_last = moved_to_another_disk(history, &docs.join(last));
        let (link, folder) = (docs.join("provisorio"), docs.join("pasta"));
        std::os::unix::fs::symlink(home.join("unplugged"), &link).expect("link");
        heard_rename(history, &link, &folder);
        assert_eq!(
            listed_objects(history, &folder.join("a.odt")),
            left_last,
            "{first} left first, checked: {checked}"
        );
        assert!(left_first.iter().all(|object| object.exists()));
    }
}

/// Guards: persisted data: a file that takes the place of a link gets none of
/// the versions behind it, its folder renamed since or not, the link's folder
/// on another disk or not.
fn file_in_place_of_link(history: &SharedHistory, home: &Path) {
    let docs = home.join("Documentos");
    for (name, renamed) in [("troca", false), ("troca-renomeada", true)] {
        let folder = docs.join(name);
        moved_to_another_disk(history, &folder);
        std::os::unix::fs::symlink(home.join("unplugged"), &folder).expect("link");
        check_kept_paths(history).expect("check the kept paths");
        std::fs::remove_file(&folder).expect("remove the link");
        std::fs::create_dir(&folder).expect("create a folder");
        std::fs::write(folder.join("a.odt"), "outra").expect("write");
        let now_at = if renamed {
            let now_at = docs.join("troca-nova");
            heard_rename(history, &folder, &now_at);
            now_at
        } else {
            check_kept_paths(history).expect("check the kept paths");
            folder
        };
        assert!(listed_objects(history, &now_at.join("a.odt")).is_empty());
    }

    let (folder, arriving) = (docs.join("apagada"), docs.join("chegando"));
    moved_to_another_disk(history, &folder.join("pasta"));
    heard_deletion(history, &folder);
    std::fs::remove_dir(&folder).expect("delete the folder");
    std::fs::create_dir(&arriving).expect("create a folder");
    std::os::unix::fs::symlink(home.join("unplugged"), arriving.join("pasta")).expect("link");
    heard_rename(history, &arriving, &folder);
    assert!(listed_objects(history, &folder.join("pasta/a.odt")).is_empty());

    let (folder, away) = (docs.join("mesmo-disco"), home.join("fora"));
    kept_twice(history, &folder.join("a.odt"));
    std::fs::rename(&folder, &away).expect("move the folder");
    heard_deletion(history, &folder);
    std::os::unix::fs::symlink(&away, &folder).expect("link");
    let link = docs.join("mesmo-disco-novo");
    heard_rename(history, &folder, &link);
    std::fs::remove_file(&link).expect("remove the link");
    std::fs::create_dir(&link).expect("create a folder");
    std::fs::write(link.join("a.odt"), "outra").expect("write");
    heard_save(history, &link.join("a.odt"));
    assert!(listed_objects(history, &link.join("a.odt")).is_empty());
}

/// Guards: persisted data: a document restored right after `rm -r velho; mv
/// novo velho`, before either is heard, lists the state the restore replaced.
/// The same for a document moved alone.
fn undo_kept_before_a_move_is_heard(history: &SharedHistory, home: &Path) {
    for (from, to, document) in [
        ("cedo/novo", "cedo/velho", "cedo/velho/a.odt"),
        ("cedo/b.odt", "cedo/c.odt", "cedo/c.odt"),
    ] {
        let docs = home.join("Documentos");
        let (from, to, document) = (docs.join(from), docs.join(to), docs.join(document));
        let source = from.join(document.strip_prefix(&to).expect("below the destination"));
        let source = if document == to { from.clone() } else { source };
        kept_twice(history, &source);
        kept_twice(history, &document);
        let deleted_at = Instant::now();
        if to.is_dir() {
            std::fs::remove_dir_all(&to).expect("delete the folder");
        } else {
            std::fs::remove_file(&to).expect("delete the document");
        }
        std::fs::rename(&from, &to).expect("move");
        write_by_replacing(&document, "unsaved until the restore");
        assert_eq!(
            history
                .save_version(&document, Reason::BeforeRestore)
                .expect("keep the undo"),
            SaveOutcome::Kept
        );
        write_by_replacing(&document, "restored");
        history
            .lock()
            .note_gone(&to, deleted_at)
            .expect("note the deletion");
        history.note_rename(&from, &to).expect("note the rename");
        heard_save(history, &document);
        assert!(
            listed_objects(history, &document)
                .iter()
                .any(
                    |object| std::fs::read_to_string(object).expect("read a version")
                        == "unsaved until the restore"
                ),
            "{} lost its undo",
            document.display()
        );
    }
}

/// Guards: privacy action: `mv b c; mkdir b` while the service was stopped,
/// then `mv a b` heard, offers the versions of the document now in `c` for
/// no file arriving in `b`, and forgetting the document in `c` erases them.
fn folder_moved_while_stopped(history: &mut SharedHistory, home: &Path) {
    let docs = home.join("Documentos");
    let document = docs.join("destino/x.odt");
    kept_twice(history, &document);
    let kept = listed_objects(history, &document);
    std::fs::rename(docs.join("destino"), docs.join("guardada")).expect("move the folder");
    std::fs::create_dir(docs.join("destino")).expect("create its namesake");
    *history = restarted();
    std::fs::create_dir(docs.join("origem")).expect("create a folder");
    std::fs::write(docs.join("origem/x.odt"), "outra").expect("write");
    std::fs::rename(docs.join("origem"), docs.join("destino")).expect("move onto the namesake");
    history
        .note_rename(&docs.join("origem"), &docs.join("destino"))
        .expect("note the rename");
    heard_save(history, &document);
    assert!(listed_objects(history, &document).is_empty());
    let moved = docs.join("guardada/x.odt");
    history.forget(&[&moved], Some(&moved)).expect("forget");
    for object in kept {
        assert!(!object.exists(), "{} was left behind", object.display());
    }
}

/// The objects of the versions listed for `path`.
fn listed_objects(history: &SharedHistory, path: &Path) -> Vec<PathBuf> {
    history
        .versions(&[path])
        .expect("versions")
        .into_iter()
        .map(|version| version.object)
        .collect()
}

/// The pass after a start: each document whose state no version holds is
/// saved, as the watcher never heard it change.
fn caught_up(history: &SharedHistory, documents: &[&Path]) {
    for document in documents {
        history.save_version(document, Reason::Saved).expect("save");
    }
}

/// Guards: privacy action: `mv r s; mv t r` while the service was stopped
/// lists neither document's versions for the other, however a heard save
/// and the pass after the start reach them.
fn rename_chain_while_stopped(history: &mut SharedHistory, home: &Path) {
    let docs = home.join("Documentos/cadeia");
    let (r, s, t) = (docs.join("r.odt"), docs.join("s.odt"), docs.join("t.odt"));
    kept_twice(history, &r);
    kept_twice(history, &t);
    let (of_r, of_t) = (listed_objects(history, &r), listed_objects(history, &t));
    std::fs::rename(&r, &s).expect("move r");
    std::fs::rename(&t, &r).expect("move t");
    *history = restarted();
    write_by_replacing(&r, "editada");
    heard_save(history, &r);
    caught_up(history, &[&s]);
    for document in [&r, &s] {
        let listed = listed_objects(history, document);
        assert!(
            listed
                .iter()
                .all(|object| !of_r.contains(object) && !of_t.contains(object)),
            "{} lists {listed:?}",
            document.display()
        );
    }
}

/// Guards: privacy action: a document created where one moved away from
/// while the service was stopped starts its own history.
fn created_where_a_document_left(history: &mut SharedHistory, home: &Path) {
    let docs = home.join("Documentos/deixada");
    let (left, now_at) = (docs.join("d.odt"), docs.join("e.odt"));
    kept_twice(history, &left);
    std::fs::rename(&left, &now_at).expect("move d");
    *history = restarted();
    std::fs::write(&left, "nova").expect("create");
    heard_save(history, &left);
    write_by_replacing(&left, "nova, editada");
    heard_save(history, &left);
    let listed = listed_objects(history, &left);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(std::fs::read_to_string(&listed[0]).expect("read"), "nova");
}

/// Guards: privacy action: `mv r s; mv t r` and a save of `s` while the
/// service was stopped leave `r`'s versions parked, listed for neither;
/// forgetting `r` erases them.
fn parked_versions_forgotten(history: &mut SharedHistory, home: &Path) {
    let docs = home.join("Documentos/estacionada");
    let (r, s, t) = (docs.join("r.odt"), docs.join("s.odt"), docs.join("t.odt"));
    kept_twice(history, &r);
    kept_twice(history, &t);
    let of_r = listed_objects(history, &r);
    std::fs::rename(&r, &s).expect("move r");
    std::fs::rename(&t, &r).expect("move t");
    write_by_replacing(&s, "editada");
    *history = restarted();
    caught_up(history, &[&r, &s]);
    assert!(listed_objects(history, &s).is_empty());
    let at_r = listed_objects(history, &r);
    assert!(!of_r.is_empty());
    for object in &of_r {
        assert!(object.exists(), "{} is already gone", object.display());
        assert!(!at_r.contains(object), "{} is listed", object.display());
    }
    history.forget(&[&r], Some(&r)).expect("forget");
    for object in of_r {
        assert!(!object.exists(), "{} was left behind", object.display());
    }
}

/// Guards: persisted data: a save heard before a folder on the way was
/// replaced by a link keeps nothing of the file the link leads to under the
/// path, which would give the path's history that file's identity.
fn linked_folder_never_kept(history: &SharedHistory, home: &Path) {
    let docs = home.join("Documentos");
    let other = docs.join("outra/d.odt");
    std::fs::create_dir_all(other.parent().expect("a folder")).expect("create the folder");
    std::fs::write(&other, "outra").expect("write");
    std::os::unix::fs::symlink(docs.join("outra"), docs.join("ligada")).expect("link");
    let through_link = docs.join("ligada/d.odt");
    assert!(!heard_save(history, &through_link));
    assert!(
        history
            .versions(&[&through_link])
            .expect("versions")
            .is_empty()
    );
}

fn non_documents_never_kept(history: &SharedHistory, home: &Path) {
    // Non-documents never reach the store. Same test because the home folder
    // is resolved once per process.
    for name in ["filme.mkv", "senhas.txt", "cofre.kdbx", "vazio.odt"] {
        let path = home.join("Documentos").join(name);
        std::fs::write(&path, if name == "vazio.odt" { "" } else { "conteúdo" }).expect("write");
        assert!(!heard_save(history, &path), "{name} should never be kept");
    }
}

/// Wait up to half a minute for `done`.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "waited in vain for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether the newest version of the document at `path` holds its state now.
fn is_kept(history: &SharedHistory, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).expect("stat");
    let state = (path.to_path_buf(), metadata.mtime(), metadata.len());
    history.lock().unkept(vec![state]).is_empty()
}

/// Run `drive`, which tells the versions worker what the watcher hears.
fn with_worker(history: &SharedHistory, drive: impl FnOnce(&Sender<HistoryEvent>)) {
    std::thread::scope(|scope| {
        let (events, heard) = std::sync::mpsc::channel();
        let has_room = std::sync::atomic::AtomicBool::new(false);
        scope.spawn(move || run_worker(history, heard, &has_room, || {}));
        drive(&events);
    });
}

/// Guards: persisted data: a document another program holds under a write lease
/// when its version is due gets it once let go, and a restore over it
/// meanwhile is refused.
fn leased_document_kept_once_released(history: &SharedHistory, home: &Path) {
    let document = home.join("Documentos/emprestado.odt");
    std::fs::write(&document, "emprestado").expect("write");
    let mut holder = test_env::hold_write_lease(&document);
    let tried = format!(" {} ", holder.id());
    with_worker(history, |events| {
        events
            .send(HistoryEvent::Changed(document.clone()))
            .expect("the worker listens");
        wait_until("the worker's first try", || {
            std::fs::read_to_string("/proc/locks")
                .expect("read the leases")
                .lines()
                .any(|lease| lease.contains("BREAKING") && lease.contains(&tried))
        });
        assert!(
            history
                .save_version(&document, Reason::BeforeRestore)
                .is_err()
        );
        assert!(!is_kept(history, &document));
        holder.kill().expect("release the lease");
        holder.wait().expect("reap the holder");
        wait_until("the version", || is_kept(history, &document));
    });
}

/// A document saved right before its folder is renamed gets the version of that
/// save at its new path.
fn due_save_follows_its_folder(history: &SharedHistory, home: &Path) {
    let folder = home.join("Documentos/rascunhos");
    let renamed = home.join("Documentos/entregues");
    std::fs::create_dir(&folder).expect("folder");
    std::fs::write(folder.join("nota.odt"), "salva").expect("write");
    with_worker(history, |events| {
        let tell = |event| events.send(event).expect("the worker listens");
        tell(HistoryEvent::Changed(folder.join("nota.odt")));
        std::fs::rename(&folder, &renamed).expect("rename the folder");
        tell(HistoryEvent::Renamed(folder.clone(), renamed.clone()));
        wait_until("the version", || {
            is_kept(history, &renamed.join("nota.odt"))
        });
    });
}

/// A document renamed, and another given its name, before its save is due but
/// heard after it: each path lists no version of the other's document.
fn due_save_waits_for_rename(history: &SharedHistory, home: &Path) {
    let at = |name: &str| home.join("Documentos").join(name);
    let (saved, renamed, other) = (at("ata.odt"), at("ata-final.odt"), at("outra.odt"));
    std::fs::write(&saved, "ata").expect("write");
    std::fs::write(&other, "outra reunião").expect("write");
    with_worker(history, |events| {
        let tell = |event| events.send(event).expect("the worker listens");
        tell(HistoryEvent::Changed(saved.clone()));
        std::thread::sleep(Duration::from_secs(1));
        std::fs::rename(&saved, &renamed).expect("rename the document");
        std::fs::rename(&other, &saved).expect("give its name to another");
        std::thread::sleep(Duration::from_secs(3));
        tell(HistoryEvent::Renamed(saved.clone(), renamed.clone()));
        tell(HistoryEvent::Renamed(other, saved.clone()));
        wait_until("both versions", || {
            is_kept(history, &renamed) && is_kept(history, &saved)
        });
    });
    for document in [&renamed, &saved] {
        let earlier = listed_objects(history, document);
        assert!(earlier.is_empty(), "{}: {earlier:?}", document.display());
    }
}
