use super::disk::filesystem_id;
use super::shared_history::identity_at;
use super::store::{BEHIND_LINK, follow_renames};
use super::*;

pub(super) fn store_with(conn: Connection, dir: &Path) -> History {
    History {
        conn: Some(conn),
        objects: dir.join("objects"),
        support: Support::Ready,
        hopeless_devices: Vec::new(),
        budget_bytes: 0,
        keep_versions: 1,
        keep_days: 1,
        paused_for_space: false,
        budget_unchecked: false,
        git: GitPolicy {
            skip_repositories: false,
            respect_gitignore: false,
        },
        started_at: 0,
        gone: HashMap::new(),
        restored: HashMap::new(),
        copying: HashMap::new(),
    }
}

fn version_owners(conn: &Connection) -> Vec<(String, String)> {
    conn.prepare(
        "SELECT f.current_path, v.object FROM versions v JOIN files f ON f.id = v.file_id
          ORDER BY v.object",
    )
    .unwrap()
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// `mv a.md b.md` over a document with its own history keeps every version
/// of both under the new name.
#[test]
fn rename_over_a_kept_document() {
    let dir = crate::test_env::scratch_dir("bs-history-rename");
    let conn = open_store(&dir.join("history.sqlite")).unwrap();
    for (id, path) in [(1, "/d/a.md"), (2, "/d/b.md")] {
        conn.execute(
            "INSERT INTO files(id, current_path, created_at) VALUES (?1, ?2, 0)",
            params![id, path],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
             VALUES (?1, 0, 0, 0, 1, ?2, 'saved')",
            params![id, format!("object-{id}")],
        )
        .unwrap();
    }
    let transaction = conn.unchecked_transaction().unwrap();
    follow_renames(
        &transaction,
        [(Path::new("/d/a.md"), Path::new("/d/b.md"))],
        &HashMap::new(),
        &HashMap::new(),
    )
    .unwrap();
    transaction.commit().unwrap();
    assert_eq!(
        version_owners(&conn),
        [
            ("/d/b.md".to_string(), "object-1".to_string()),
            ("/d/b.md".to_string(), "object-2".to_string()),
        ]
    );
}

/// A row whose document was found gone takes part in no rename: one at the
/// destination held nothing the rename overwrote, and one at the source
/// moves only with its own file. Both are parked.
#[test]
fn rename_with_a_missing_document() {
    let dir = crate::test_env::scratch_dir("bs-history-rename-missing");
    let conn = open_store(&dir.join("history.sqlite")).unwrap();
    for (id, path, missing_since) in [
        (1, "/d/a.md", None),
        (2, "/d/b.md", Some(5)),
        (3, "/d/c.md", Some(5)),
    ] {
        conn.execute(
            "INSERT INTO files(id, current_path, created_at, missing_since) VALUES (?1, ?2, 0, ?3)",
            params![id, path, missing_since],
        )
        .unwrap();
    }
    let transaction = conn.unchecked_transaction().unwrap();
    follow_renames(
        &transaction,
        [
            (Path::new("/d/a.md"), Path::new("/d/b.md")),
            (Path::new("/d/c.md"), Path::new("/d/e.md")),
        ],
        &HashMap::new(),
        &HashMap::new(),
    )
    .unwrap();
    transaction.commit().unwrap();
    let rows: Vec<(i64, Option<String>, Option<String>)> = conn
        .prepare("SELECT id, current_path, parked_from FROM files ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        [
            (1, Some("/d/b.md".to_string()), None),
            (2, None, Some("/d/b.md".to_string())),
            (3, None, Some("/d/c.md".to_string())),
        ]
    );
}

/// The row at a saved document's path is its own when it records the file,
/// or another file the service heard arrive (an editor's save); it is parked
/// for one that arrived unheard: where its document was found gone, or born
/// before the run began.
#[test]
fn path_row_kept_or_parked() {
    let dir = crate::test_env::scratch_dir("bs-history-path-row");
    let mut store = store_with(open_store(&dir.join("history.sqlite")).unwrap(), &dir);
    let notes = dir.join("notes.odt");
    std::fs::write(&notes, b"new").unwrap();
    let metadata = std::fs::metadata(&notes).unwrap();
    let file = identity(&notes, &metadata).unwrap();
    let (fs, ino, born) = file;
    let born = born.expect("this filesystem records birth times");
    // (recorded inode, missing since, run started at, the row stays the path's)
    for (row_ino, missing_since, started_at, kept) in [
        (ino, None, 0, true),
        (ino, Some(5), i64::MAX, true),
        (ino + 1, None, 0, true),
        (ino + 1, Some(5), 0, false),
        (ino + 1, None, born + 1, false),
    ] {
        let conn = store.conn.as_ref().unwrap();
        conn.execute("DELETE FROM files", []).unwrap();
        conn.execute(
            "INSERT INTO files(id, current_path, fs, ino, born, created_at, missing_since)
             VALUES (7, ?1, ?2, ?3, ?4, 0, ?5)",
            params![notes.to_str().unwrap(), fs, row_ino, born, missing_since],
        )
        .unwrap();
        store.started_at = started_at;
        let id = store
            .upsert_file(&notes, store.row_at(&notes).unwrap(), &metadata, file)
            .unwrap();
        let conn = store.conn.as_ref().unwrap();
        let parked_from: Option<String> = conn
            .query_row("SELECT parked_from FROM files WHERE id = 7", [], |row| {
                row.get(0)
            })
            .unwrap();
        let case = format!("{row_ino} {missing_since:?} {started_at}");
        assert_eq!(id == 7, kept, "{case}");
        assert_eq!(
            parked_from.is_none(),
            kept,
            "{case}: parked from {parked_from:?}"
        );
    }
}

/// A path that is not UTF-8 never finds the row of the file whose name its
/// lossy form spells.
#[test]
fn non_utf8_path_has_no_row() {
    use std::os::unix::ffi::OsStrExt;
    let dir = crate::test_env::scratch_dir("bs-history-utf8");
    let conn = open_store(&dir.join("history.sqlite")).unwrap();
    conn.execute(
        "INSERT INTO files(id, current_path, created_at) VALUES (1, '/d/Relat\u{FFFD}rios/a.md', 0)",
        [],
    )
    .unwrap();
    let latin1 = Path::new(std::ffi::OsStr::from_bytes(b"/d/Relat\xf3rios/a.md"));
    assert_eq!(file_id_for_path(&conn, latin1).unwrap(), None);
}

/// After a restart the pass over the catalogue checks only what the newest
/// version does not already hold, without touching the disk.
#[test]
fn catalogue_pass_skips_kept_documents() {
    let dir = crate::test_env::scratch_dir("bs-history-unkept");
    let conn = open_store(&dir.join("history.sqlite")).unwrap();
    for (id, path) in [(1, "/d/kept.md"), (2, "/d/edited.md")] {
        conn.execute(
            "INSERT INTO files(id, current_path, created_at) VALUES (?1, ?2, 0)",
            params![id, path],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
             VALUES (?1, 0, 10, 0, 5, 'x', 'saved')",
            params![id],
        )
        .unwrap();
    }
    let store = store_with(conn, &dir);

    let unkept = store.unkept(vec![
        (PathBuf::from("/d/kept.md"), 10, 5),
        (PathBuf::from("/d/edited.md"), 11, 5),
        (PathBuf::from("/d/new.md"), 10, 5),
    ]);
    assert_eq!(
        unkept,
        [PathBuf::from("/d/edited.md"), PathBuf::from("/d/new.md")]
    );
}

#[test]
fn disabled_store_erases_its_files() {
    let _env = crate::test_env::env_lock();
    let xdg_data = crate::test_env::scratch_dir("bs-history-erase");
    let _data_home = crate::test_env::EnvVarGuard::set("XDG_DATA_HOME", xdg_data.to_str().unwrap());
    let objects = crate::paths::history_dir().join("objects/ab");
    std::fs::create_dir_all(&objects).unwrap();
    std::fs::write(objects.join("cdef"), "kept").unwrap();
    drop(open_store(&crate::paths::history_db_path()).unwrap());

    let mut store = History::open(&big_search_config::FileHistory {
        enabled: false,
        ..Default::default()
    });
    store.forget_everything().unwrap();
    assert!(!crate::paths::history_dir().join("objects").exists());
    assert!(!crate::paths::history_db_path().exists());
}

/// Two objects never collide, and each lands in a shard.
#[test]
fn every_object_gets_its_own_name() {
    let first = object_name().unwrap();
    let second = object_name().unwrap();
    assert_ne!(first, second);
    assert_eq!(first.len(), 33, "{first}");
    assert_eq!(&first[2..3], "/");
}

fn store_with_versions(name: &str, objects: &[&str]) -> (crate::test_env::ScratchDir, History) {
    let dir = crate::test_env::scratch_dir(name);
    let conn = open_store(&dir.join("history.sqlite")).unwrap();
    conn.execute(
        "INSERT INTO files(id, current_path, created_at) VALUES (1, '/d/a.md', 0)",
        [],
    )
    .unwrap();
    for object in objects {
        conn.execute(
            "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
             VALUES (1, 0, 0, 0, 1, ?1, 'saved')",
            params![object],
        )
        .unwrap();
    }
    let store = store_with(conn, &dir);
    (dir, store)
}

fn kept_objects(store: &History) -> Vec<String> {
    let mut objects = store.all_object_names().unwrap();
    objects.sort();
    objects
}

/// The sweep removes what a crash left, an object without a row and a row
/// without an object, and keeps every version whose object is in place.
#[test]
fn sweep_drops_only_orphans() {
    let (dir, mut store) = store_with_versions("bs-history-sweep", &["aa/kept", "aa/lost"]);
    let shard = dir.join("objects/aa");
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join("kept"), "v1").unwrap();
    std::fs::write(shard.join("stray"), "v0").unwrap();
    std::fs::write(dir.join("objects/notes.txt"), "not a shard").unwrap();

    store.sweep_orphans().unwrap();
    assert_eq!(kept_objects(&store), ["aa/kept"]);
    assert!(shard.join("kept").exists());
    assert!(!shard.join("stray").exists());
    assert!(dir.join("objects/notes.txt").exists());
}

/// A shard the sweep cannot list is an error, never proof that its versions
/// are gone: taking it for one would drop the rows, then the objects.
#[test]
fn unreadable_shard_keeps_versions() {
    if crate::test_env::runs_as_root() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let (dir, mut store) = store_with_versions("bs-history-sweep-denied", &["bb/one"]);
    let shard = dir.join("objects/bb");
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join("one"), "v1").unwrap();
    std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o000)).unwrap();

    let swept = store.sweep_orphans();
    std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(swept.is_err());
    assert_eq!(kept_objects(&store), ["bb/one"]);
    assert!(shard.join("one").exists());

    // Nor is a folder of objects that cannot be listed.
    std::fs::rename(dir.join("objects"), dir.join("elsewhere")).unwrap();
    std::fs::write(dir.join("objects"), "not a folder").unwrap();
    assert!(store.sweep_orphans().is_err());
    assert_eq!(kept_objects(&store), ["bb/one"]);
}

/// Guards: persisted data: a restore overwrites the document next, so a state
/// that could not be copied is an error, where an ordinary save goes unkept.
#[test]
fn uncopied_state_stops_a_restore() {
    let (dir, mut store, real, _) = alias_fixture("bs-history-uncopied");
    std::fs::write(&real, "unsaved work").unwrap();
    let mut finish = |reason, refusal| {
        let mut version = copy_in_flight(&mut store, &dir, &real, "ff/copy");
        version.reason = reason;
        store.finish_version(version, Err(refusal))
    };
    for (refusal, outcome) in [
        (Refusal::File, SaveOutcome::NotKept),
        (Refusal::Busy, SaveOutcome::Busy),
    ] {
        assert_eq!(finish(Reason::Saved, refusal).unwrap(), outcome);
    }
    for refusal in [Refusal::File, Refusal::Busy] {
        assert!(finish(Reason::BeforeRestore, refusal).is_err());
    }
}

/// A store beside `real/a.txt` and `alias`, a link to `real`; returns the
/// file's real and alias spellings.
fn alias_fixture(name: &str) -> (crate::test_env::ScratchDir, History, PathBuf, PathBuf) {
    let dir = crate::test_env::scratch_dir(name);
    let store = store_with(open_store(&dir.join("history.sqlite")).unwrap(), &dir);
    std::fs::create_dir_all(dir.join("real")).unwrap();
    std::os::unix::fs::symlink(dir.join("real"), dir.join("alias")).unwrap();
    let (real, alias) = (dir.join("real/a.txt"), dir.join("alias/a.txt"));
    std::fs::write(&real, "kept").unwrap();
    (dir, store, real, alias)
}

/// Row `id` under `path`, with `file`'s identity and one version `object-{id}`.
fn insert_kept(conn: &Connection, path: &Path, id: i64, file: &Path) {
    let (fs, ino, born) = identity(file, &std::fs::symlink_metadata(file).unwrap()).unwrap();
    conn.execute(
        "INSERT INTO files(id, current_path, fs, ino, born, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 0)",
        params![id, path.to_str().unwrap(), fs, ino, born],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
         VALUES (?1, 0, ?1, 0, 1, ?2, 'saved')",
        params![id, format!("object-{id}")],
    )
    .unwrap();
}

/// A restore through a spelling with versions kept under it is refused,
/// naming both paths, when it leads to a file; with no file there, or no
/// versions under it, it proceeds. The rows stay where they are.
#[test]
fn restore_through_kept_spelling() {
    let (dir, store, real, alias) = alias_fixture("bs-history-restore-spelling");
    insert_kept(store.conn.as_ref().unwrap(), &alias, 1, &real);
    let history = SharedHistory::new(store);
    let refusal = history
        .check_restore_through(&alias, &real)
        .unwrap_err()
        .to_string();
    let named = format!("{} leads to {} now", alias.display(), real.display());
    assert!(refusal.contains(&named), "{refusal}");
    history
        .check_restore_through(&alias, &dir.join("real/missing.txt"))
        .unwrap();
    history
        .check_restore_through(&dir.join("alias/other.txt"), &real)
        .unwrap();
    assert_eq!(row_ids(history.lock().conn.as_ref().unwrap()), [1]);
}

/// Guards: concurrency: a restore between the look at the disk and the rename
/// puts a file in the row, which what the disk said before is not about.
#[test]
fn row_restored_during_rename_stays() {
    let (dir, mut store, real, _alias) = alias_fixture("bs-history-restored-during-rename");
    insert_kept(store.conn.as_ref().unwrap(), &real, 1, &real);
    let from = dir.join("renamed.txt");
    let missing_since = |store: &History| -> Option<i64> {
        let conn = store.conn.as_ref().unwrap();
        conn.query_row("SELECT missing_since FROM files", [], |row| row.get(0))
            .unwrap()
    };
    let observed = |store: &History| {
        let (_, there) = store.rows_met_by_rename(&from, &real).unwrap();
        let behind_link = there.into_iter().map(|kept| (kept, Some(BEHIND_LINK)));
        behind_link.collect::<Vec<_>>()
    };

    let before = observed(&store);
    let conn = store.conn.as_ref().unwrap();
    conn.execute("UPDATE files SET ino = ino + 1", []).unwrap();
    store.note_rename(&from, &real, before).unwrap();
    assert_eq!(missing_since(&store), None);

    let now = observed(&store);
    store.note_rename(&from, &real, now).unwrap();
    assert_eq!(missing_since(&store), Some(BEHIND_LINK));
}

/// Guards: persisted data: once the document a folder was moved to has versions
/// of its own, a path through the link left behind lists and restores those;
/// until then, the ones kept before the move.
#[test]
fn moved_document_answers_through_link() {
    let (_dir, store, real, alias) = alias_fixture("bs-history-moved-through-link");
    let conn = store.conn.as_ref().unwrap();
    insert_kept(conn, &alias, 1, &real);
    let behind_link = params![store::BEHIND_LINK];
    conn.execute("UPDATE files SET missing_since = ?1", behind_link)
        .unwrap();
    let history = SharedHistory::new(store);
    let execute = |sql: &str| {
        let store = history.lock();
        store.conn.as_ref().unwrap().execute(sql, []).unwrap();
    };
    let spellings = [alias.clone(), real.clone()];
    let listed = || -> Vec<i64> {
        let versions = history.versions(&spellings).unwrap();
        versions.iter().map(|version| version.id).collect()
    };
    let old = listed();
    assert_eq!(old.len(), 1);
    history.check_restore_through(&alias, &real).unwrap_err();
    insert_kept(history.lock().conn.as_ref().unwrap(), &real, 2, &real);
    // As a first copy that failed leaves the row.
    execute("DELETE FROM versions WHERE file_id = 2");
    assert_eq!(listed(), old);
    execute("DELETE FROM files WHERE id = 2");
    insert_kept(history.lock().conn.as_ref().unwrap(), &real, 2, &real);
    let new = listed();
    assert_eq!(new.len(), 1);
    assert_ne!(new, old);
    history.check_restore_through(&alias, &real).unwrap();
    // Deleted at the new place.
    execute("UPDATE files SET missing_since = 1 WHERE id = 2");
    assert_eq!(listed(), new);
}

/// A copy of `real` into the object `name`, taken without the lock, as the
/// worker takes it.
fn copy_in_flight(store: &mut History, dir: &Path, real: &Path, name: &str) -> VersionToCopy {
    let object = dir.join("objects").join(name);
    std::fs::create_dir_all(object.parent().unwrap()).unwrap();
    std::fs::write(&object, "copied").unwrap();
    store.budget_unchecked = false;
    let judged_for = store.row_at(real).unwrap().map_or(0, |kept| kept.id);
    store.copying.insert(name.to_string(), judged_for);
    VersionToCopy {
        path: real.to_path_buf(),
        object,
        name: name.to_string(),
        metadata: std::fs::metadata(real).unwrap(),
        reason: Reason::Saved,
        judged_at: Instant::now(),
        saved_at: now_secs(),
    }
}

/// Guards: persisted data: a rename onto the path, or a forget, while the
/// worker copies leaves the copy recorded under the row its path has, or
/// removed with nothing recorded.
#[test]
fn copy_follows_rows_changed_meanwhile() {
    let (dir, mut store, real, _) = alias_fixture("bs-history-copy-race");
    let renamed = dir.join("real/b.txt");
    {
        let conn = store.conn.as_ref().unwrap();
        insert_kept(conn, &renamed, 1, &real);
        insert_kept(conn, &real, 2, &real);
    }
    let version = copy_in_flight(&mut store, &dir, &real, "ff/renamed");
    let transaction = store
        .conn
        .as_ref()
        .unwrap()
        .unchecked_transaction()
        .unwrap();
    follow_renames(
        &transaction,
        [(renamed.as_path(), real.as_path())],
        &HashMap::new(),
        &HashMap::new(),
    )
    .unwrap();
    transaction.commit().unwrap();
    assert_eq!(
        store.finish_version(version, Ok(())).unwrap(),
        SaveOutcome::Kept
    );
    let owner: i64 = store
        .conn
        .as_ref()
        .unwrap()
        .query_row(
            "SELECT file_id FROM versions WHERE object = 'ff/renamed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(owner, 1);

    let version = copy_in_flight(&mut store, &dir, &real, "ff/forgotten");
    let object = version.object.clone();
    store.forget(&[&real], None, None).unwrap();
    assert_eq!(
        store.finish_version(version, Ok(())).unwrap(),
        SaveOutcome::NotKept
    );
    assert!(!object.exists());
    assert_eq!(kept_objects(&store), Vec::<String>::new());

    let version = copy_in_flight(&mut store, &dir, &real, "ff/replaced");
    let object = version.object.clone();
    let other = dir.join("real/other.txt");
    std::fs::write(&other, "another document").unwrap();
    insert_kept(store.conn.as_ref().unwrap(), &real, 3, &other);
    assert_eq!(
        store.finish_version(version, Ok(())).unwrap(),
        SaveOutcome::NotKept
    );
    assert!(!object.exists());
    assert_eq!(kept_objects(&store), ["object-3"]);
}

/// Keep the undo of a restore over `real`, as a request does while the worker
/// copies.
fn restore_meanwhile(store: &mut History, real: &Path) -> String {
    let metadata = std::fs::symlink_metadata(real).unwrap();
    let file = identity(real, &metadata).unwrap();
    let kept = store.row_at(real).unwrap();
    let undo = store
        .prepare_version(real, kept, metadata, file, Reason::BeforeRestore)
        .unwrap()
        .expect("no version holds this state yet");
    std::fs::create_dir_all(undo.object.parent().unwrap()).unwrap();
    std::fs::write(&undo.object, "undo").unwrap();
    let name = undo.name.clone();
    store.finish_version(undo, Ok(())).unwrap();
    name
}

/// The objects of `real`'s versions, newest first.
fn listed_objects(store: &History, real: &Path) -> Vec<String> {
    let (_, versions) = store.kept_versions(&[real]).unwrap().expect("versions");
    let below = |object: PathBuf| object.strip_prefix(&store.objects).unwrap().to_owned();
    versions
        .into_iter()
        .map(|(version, _)| below(version.object).to_str().unwrap().to_owned())
        .collect()
}

/// Guards: persisted data: a restore during an ordinary copy, of a document
/// saved again since or not, loses neither the copied state nor the version
/// chosen, and is listed after that state, once.
#[test]
fn copy_kept_beside_restore() {
    for (save_again, outcome) in [
        ("replaced", SaveOutcome::Kept),
        ("in place", SaveOutcome::Kept),
        ("not saved", SaveOutcome::NotKept),
    ] {
        let (dir, mut store, real, _) = alias_fixture("bs-history-restore-during-copy");
        store.keep_versions = 10;
        store.keep_days = 30;
        let conn = store.conn.as_ref().unwrap();
        insert_kept(conn, &real, 1, &real);
        conn.execute(
            "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
             VALUES (1, ?1, 0, 0, 1, 'chosen', 'saved')",
            params![now_secs() - 5],
        )
        .unwrap();
        let copied = copy_in_flight(&mut store, &dir, &real, "ff/copied");
        let object = copied.object.clone();
        if save_again == "replaced" {
            let new = dir.join("real/new.txt");
            std::fs::write(&new, "saved again").unwrap();
            std::fs::rename(&new, &real).unwrap();
        } else if save_again == "in place" {
            std::fs::write(&real, "saved again").unwrap();
        }
        let undo = restore_meanwhile(&mut store, &real);
        assert_eq!(
            store.finish_version(copied, Ok(())).unwrap(),
            outcome,
            "{save_again}"
        );
        let mut expected = vec![undo.as_str(), "ff/copied", "chosen", "object-1"];
        if outcome == SaveOutcome::NotKept {
            expected.remove(1);
        }
        assert_eq!(listed_objects(&store, &real), expected, "{save_again}");
        assert_eq!(
            object.exists(),
            outcome == SaveOutcome::Kept,
            "{save_again}"
        );
    }
}

/// Guards: privacy action: a document forgotten while the worker copied it, then
/// saved in place and restored, keeps nothing of the copy: the new row may
/// have the old one's id and records the same file.
#[test]
fn forgotten_copy_dropped_after_restore() {
    let (dir, mut store, real, _) = alias_fixture("bs-history-forget-during-copy");
    insert_kept(store.conn.as_ref().unwrap(), &real, 1, &real);
    let copied = copy_in_flight(&mut store, &dir, &real, "ff/copied");
    let object = copied.object.clone();
    store.forget(&[&real], None, None).unwrap();
    std::fs::write(&real, "saved again").unwrap();
    let undo = restore_meanwhile(&mut store, &real);
    assert_eq!(row_ids(store.conn.as_ref().unwrap()), [1]);
    assert_eq!(
        store.finish_version(copied, Ok(())).unwrap(),
        SaveOutcome::NotKept
    );
    assert_eq!(kept_objects(&store), [undo]);
    assert!(!object.exists());
}

/// Guards: privacy action: a copy the database refused to record is removed,
/// since a forget finds copies by their rows.
#[test]
fn unrecorded_copy_removed() {
    let (dir, mut store, real, _) = alias_fixture("bs-history-unrecorded");
    let conn = store.conn.as_ref().unwrap();
    insert_kept(conn, &real, 1, &real);
    conn.execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON versions
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .unwrap();
    let version = copy_in_flight(&mut store, &dir, &real, "ff/unrecorded");
    let object = version.object.clone();
    assert!(store.finish_version(version, Ok(())).is_err());
    assert!(!object.exists());
}

/// Guards: persisted data: a version recorded when its older ones cannot be
/// thinned (a row the store cannot read) is reported kept and counted against
/// the budget.
#[test]
fn version_kept_when_thinning_fails() {
    let (dir, mut store, real, _) = alias_fixture("bs-history-thinning-fails");
    {
        let conn = store.conn.as_ref().unwrap();
        insert_kept(conn, &real, 1, &real);
        conn.execute("UPDATE versions SET object = X'00'", [])
            .unwrap();
    }
    let version = copy_in_flight(&mut store, &dir, &real, "ff/kept");
    assert_eq!(
        store.finish_version(version, Ok(())).unwrap(),
        SaveOutcome::Kept
    );
    assert!(store.budget_unchecked);
    let kept: i64 = store
        .conn
        .as_ref()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM versions WHERE object = 'ff/kept'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1);
}

/// A document untouched for longer than versions are kept, then saved over: what
/// it said before is the only way back, and its days count from now.
#[test]
fn stale_document_keeps_its_way_back() {
    const DAY: i64 = 24 * 60 * 60;
    let (_dir, mut store) = store_with_versions("bs-history-stale", &["aa/a", "bb/b", "cc/c"]);
    store.keep_versions = 10;
    let now = now_secs();
    let conn = store.conn.as_ref().unwrap();
    for (object, saved_at) in [
        ("aa/a", now - 90 * DAY),
        ("bb/b", now - 40 * DAY),
        ("cc/c", now),
    ] {
        conn.execute(
            "UPDATE versions SET saved_at = ?2 WHERE object = ?1",
            params![object, saved_at],
        )
        .unwrap();
    }
    // The newest costs nothing; of the other two, "bb/b" has the later successor.
    let first_out = store.oldest_versions_totaling(1).unwrap();
    assert_eq!(first_out[0].1, "aa/a");
    let file_id = row_ids(store.conn.as_ref().unwrap())[0];
    store.prune_file(file_id, now).unwrap();
    assert_eq!(kept_objects(&store), ["bb/b", "cc/c"]);
}

/// Somebody who saves every twenty minutes for eight hours can go back hour by
/// hour, and still to the days before.
#[test]
fn working_day_kept_by_the_hour() {
    const HOUR: i64 = 60 * 60;
    let days: Vec<String> = (0..8).map(|day| format!("day/{day}")).collect();
    let days: Vec<&str> = days.iter().map(String::as_str).collect();
    let (_dir, mut store) = store_with_versions("bs-history-workday", &days);
    store.keep_versions = 10;
    store.keep_days = 30;
    // On a clock hour, so that the saves of an hour share it.
    let morning = 500_000 * HOUR;
    let conn = store.conn.as_ref().unwrap();
    for (age, object) in (2..).zip(&days) {
        conn.execute(
            "UPDATE versions SET saved_at = ?2 WHERE object = ?1",
            params![object, morning - age * 24 * HOUR],
        )
        .unwrap();
    }
    for save in 0..25 {
        let now = morning + save * HOUR / 3;
        conn.execute(
            "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
             VALUES (1, ?1, 0, 0, 1, ?2, 'saved')",
            params![now, format!("save/{save:02}")],
        )
        .unwrap();
        store.prune_file(1, now).unwrap();
    }
    let kept = kept_objects(&store);
    // The days before up to the count, and the first state ever kept.
    assert_eq!(
        kept[..6],
        ["day/0", "day/1", "day/2", "day/3", "day/4", "day/7"]
    );
    // The last save of each of the last hours, and the newest.
    assert_eq!(
        kept[6..],
        ["save/14", "save/17", "save/20", "save/23", "save/24"]
    );
}

/// Five days of work in a row, saved from 09:00 to 17:00: each leaves its last
/// version, however often it was saved.
#[test]
fn working_days_each_keep_one() {
    const HOUR: i64 = 60 * 60;
    let label = |at: i64| {
        let (day, minute) = (at / HOUR / 24 - 20_000, at / 60 % (24 * 60));
        format!("{day} {:02}:{:02}", minute / 60, minute % 60)
    };
    for (minutes, last_day) in [
        (20, ["13:40", "14:40", "15:40", "16:40", "17:00"]),
        (60, ["13:00", "14:00", "15:00", "16:00", "17:00"]),
        (120, ["09:00", "11:00", "13:00", "15:00", "17:00"]),
    ] {
        let (_dir, mut store) = store_with_versions("bs-history-workdays", &["aa/a"]);
        store.keep_versions = 10;
        store.keep_days = 30;
        let conn = store.conn.as_ref().unwrap();
        conn.execute("DELETE FROM versions", []).unwrap();
        for day in 1..=5 {
            let morning = (20_000 + day) * 24 * HOUR + 9 * HOUR;
            for now in (morning..=morning + 8 * HOUR).step_by(minutes * 60) {
                conn.execute(
                    "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
                     VALUES (1, ?1, 0, 0, 1, ?2, 'saved')",
                    params![now, label(now)],
                )
                .unwrap();
                store.prune_file(1, now).unwrap();
            }
        }
        let mut expected = vec!["1 09:00".to_owned()];
        expected.extend((1..=4).map(|day| format!("{day} 17:00")));
        expected.extend(last_day.map(|time| format!("5 {time}")));
        assert_eq!(kept_objects(&store), expected, "every {minutes} minutes");
    }
}

/// A computer that starts with its clock years behind drops no version for it.
#[test]
fn early_clock_drops_nothing() {
    const DAY: i64 = 24 * 60 * 60;
    let days: Vec<String> = (0..8).map(|day| format!("day/{day}")).collect();
    let days: Vec<&str> = days.iter().map(String::as_str).collect();
    let (_dir, mut store) = store_with_versions("bs-history-early-clock", &days);
    store.keep_versions = 10;
    store.keep_days = 30;
    let conn = store.conn.as_ref().unwrap();
    let real_time = now_secs();
    for (age, object) in (1..).zip(&days) {
        conn.execute(
            "UPDATE versions SET saved_at = ?2 WHERE object = ?1",
            params![object, real_time - age * DAY],
        )
        .unwrap();
    }
    store.prune_file(1, real_time - 3650 * DAY).unwrap();
    assert_eq!(kept_objects(&store), days);
}

/// The way back kept before a restore must not take the place of the version the
/// person chose, which is read next.
#[test]
fn restore_keeps_the_chosen_version() {
    let (dir, mut store, real, _) = alias_fixture("bs-history-chosen");
    store.keep_versions = 10;
    let now = now_secs();
    let conn = store.conn.as_ref().unwrap();
    insert_kept(conn, &real, 1, &real);
    conn.execute("UPDATE versions SET saved_at = ?1", params![now - 7200])
        .unwrap();
    conn.execute(
        "INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
         VALUES (1, ?1, 0, 0, 1, 'chosen', 'saved')",
        params![now - 1],
    )
    .unwrap();
    let mut version = copy_in_flight(&mut store, &dir, &real, "ff/undo");
    version.reason = Reason::BeforeRestore;
    assert_eq!(
        store.finish_version(version, Ok(())).unwrap(),
        SaveOutcome::Kept
    );
    assert_eq!(kept_objects(&store), ["chosen", "ff/undo", "object-1"]);
}

/// Guards: privacy action: the name of a forgotten document is in no file of
/// the store.
#[test]
fn forget_erases_the_name() {
    let dir = crate::test_env::scratch_dir("bs-history-forget-name");
    let file = dir.join("divorce-letter.txt");
    std::fs::write(&file, "kept").unwrap();
    let mut store = store_with(open_store(&dir.join("history.sqlite")).unwrap(), &dir);
    insert_kept(store.conn.as_ref().unwrap(), &file, 1, &file);
    let holds_name = || {
        ["history.sqlite", "history.sqlite-wal"].iter().any(|name| {
            let bytes = std::fs::read(dir.join(name)).unwrap_or_default();
            memchr::memmem::find(&bytes, b"divorce-letter").is_some()
        })
    };
    assert!(holds_name());
    store
        .forget(&[&file], Some(&file), identity_at(&file).unwrap())
        .unwrap();
    assert!(!holds_name());

    // One that could not erase is finished by the next, which finds no row.
    insert_kept(store.conn.as_ref().unwrap(), &file, 1, &file);
    let other = open_store(&dir.join("history.sqlite")).unwrap();
    other
        .execute_batch("BEGIN; SELECT count(*) FROM files;")
        .unwrap();
    assert!(
        store
            .forget(&[&file], Some(&file), identity_at(&file).unwrap())
            .is_err()
    );
    drop(other);
    assert!(holds_name());
    store
        .forget(&[&file], Some(&file), identity_at(&file).unwrap())
        .unwrap();
    assert!(!holds_name());
}

/// Guards: privacy action: a copy that could not be deleted is reported and
/// stays listed, by a forget of one document or of everything, and the other
/// copies still go.
#[test]
fn undeletable_copy_reported() {
    let (dir, mut store, real, _) = alias_fixture("bs-history-undeletable");
    // Not even root removes a folder as a file.
    std::fs::create_dir_all(dir.join("objects/object-1")).unwrap();
    let other = dir.join("real/other.txt");
    std::fs::write(&other, "another document").unwrap();
    let conn = store.conn.as_ref().unwrap();
    insert_kept(conn, &real, 1, &real);
    insert_kept(conn, &other, 2, &other);
    assert!(
        store
            .forget(&[&real], Some(&real), identity_at(&real).unwrap())
            .is_err()
    );
    assert_eq!(kept_objects(&store), ["object-1", "object-2"]);
    assert!(store.forget_everything().is_err());
    assert_eq!(kept_objects(&store), ["object-1"]);
}

/// Ids of the rows left, in order.
fn row_ids(conn: &Connection) -> Vec<i64> {
    conn.prepare("SELECT id FROM files ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Guards: privacy action: forget erases every row seen through the path:
/// the rows kept under or parked from each spelling, and every row recorded
/// for the file the path leads to, whoever they were kept for.
#[test]
fn forget_reaches_the_file_rows() {
    let (dir, mut store, real, alias) = alias_fixture("bs-history-forget-rows");
    let other = dir.join("other.txt");
    std::fs::write(&other, "another document").unwrap();
    let elsewhere = dir.join("gone/a.txt");
    // Rows as (key, id, the file whose identity it records).
    let mut left_after = |rows: &[(&Path, i64, &Path)], spellings: &[&Path]| {
        let conn = store.conn.as_ref().unwrap();
        conn.execute_batch("DELETE FROM versions; DELETE FROM files;")
            .unwrap();
        for (key, id, file) in rows {
            insert_kept(conn, key, *id, file);
        }
        store
            .forget(spellings, Some(&real), identity_at(&real).unwrap())
            .unwrap();
        row_ids(store.conn.as_ref().unwrap())
    };
    let other_at_alias = [
        (alias.as_path(), 1, other.as_path()),
        (&real, 2, &real),
        (&other, 3, &other),
    ];
    assert_eq!(left_after(&other_at_alias, &[&alias, &real]), [3]);
    let moved_at_alias = [(alias.as_path(), 1, real.as_path()), (&real, 2, &real)];
    assert_eq!(
        left_after(&moved_at_alias, &[&alias, &real]),
        Vec::<i64>::new()
    );
    let stale_at_real = [(real.as_path(), 1, other.as_path()), (&elsewhere, 2, &real)];
    assert_eq!(left_after(&stale_at_real, &[&real]), Vec::<i64>::new());
    // Parked from where the path leads, for another file.
    let conn = store.conn.as_ref().unwrap();
    conn.execute_batch("DELETE FROM versions; DELETE FROM files;")
        .unwrap();
    insert_kept(conn, &real, 1, &other);
    park(conn, 1).unwrap();
    store
        .forget(&[&alias, &real], Some(&real), identity_at(&real).unwrap())
        .unwrap();
    assert_eq!(row_ids(store.conn.as_ref().unwrap()), Vec::<i64>::new());
}

/// Rows are never moved to a key that is not UTF-8: it would name no file.
#[test]
fn rename_into_non_utf8_refused() {
    use std::os::unix::ffi::OsStrExt;
    let dir = crate::test_env::scratch_dir("bs-history-rename-utf8");
    let conn = open_store(&dir.join("history.sqlite")).unwrap();
    conn.execute(
        "INSERT INTO files(id, current_path, created_at) VALUES (1, '/d/a.md', 0)",
        [],
    )
    .unwrap();
    let latin1 = Path::new(std::ffi::OsStr::from_bytes(b"/d/Relat\xf3rios.md"));
    let transaction = conn.unchecked_transaction().unwrap();
    assert!(
        follow_renames(
            &transaction,
            [(Path::new("/d/a.md"), latin1)],
            &HashMap::new(),
            &HashMap::new()
        )
        .is_err()
    );
    drop(transaction);
    assert_eq!(
        file_id_for_path(&conn, Path::new("/d/a.md")).unwrap(),
        Some(1)
    );
}

/// The store as it was created while rows recorded `st_dev` and every row
/// needed a key, with one document and one version.
const STORE_RECORDING_DEVICES: &str = "
    CREATE TABLE files (
        id INTEGER PRIMARY KEY,
        current_path TEXT NOT NULL UNIQUE,
        dev INTEGER,
        ino INTEGER,
        created_at INTEGER NOT NULL,
        missing_since INTEGER,
        born INTEGER
    );
    CREATE INDEX idx_files_dev_ino ON files(dev, ino);
    CREATE TABLE versions (
        id INTEGER PRIMARY KEY,
        file_id INTEGER NOT NULL REFERENCES files(id),
        saved_at INTEGER NOT NULL,
        mtime_s INTEGER NOT NULL,
        mtime_ns INTEGER NOT NULL,
        size INTEGER NOT NULL,
        object TEXT NOT NULL,
        reason TEXT NOT NULL,
        was_named TEXT
    );
    INSERT INTO files(id, current_path, dev, ino, created_at, missing_since, born)
    VALUES (4, '/d/a.md', 1, 2, 3, NULL, 5);
    INSERT INTO versions(file_id, saved_at, mtime_s, mtime_ns, size, object, reason)
    VALUES (4, 6, 7, 8, 9, 'ab/cd', 'saved');
";

/// A migrated row: key, filesystem, inode, created, missing since, born,
/// parked from.
type MigratedRow = (
    Option<String>,
    Option<i64>,
    i64,
    i64,
    Option<i64>,
    Option<i64>,
    Option<String>,
);

/// [`STORE_RECORDING_DEVICES`] at `db`, with a second document kept at
/// `kept_here`.
fn write_store_recording_devices(db: &Path, kept_here: &Path) {
    let old = sqlite::open_store(db, std::time::Duration::ZERO).unwrap();
    old.execute_batch(STORE_RECORDING_DEVICES).unwrap();
    old.execute(
        "INSERT INTO files(id, current_path, dev, ino, created_at) VALUES (6, ?1, 1, 2, 3)",
        params![kept_here.to_str().unwrap()],
    )
    .unwrap();
}

/// The rows of a migrated store, in id order.
fn migrated_rows(conn: &Connection) -> Vec<MigratedRow> {
    conn.prepare(
        "SELECT current_path, fs, ino, created_at, missing_since, born, parked_from
           FROM files ORDER BY id",
    )
    .unwrap()
    .query_map([], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
        ))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// Guards: persisted format: a store whose rows recorded `st_dev` and all
/// needed a key opens with its rows, versions and indexes kept, each keyed
/// row given its folder's filesystem (none when the folder is gone), and
/// takes a row with none.
#[test]
fn store_recording_devices_migrated() {
    let dir = crate::test_env::scratch_dir("bs-history-migrate");
    let db = dir.join("history.sqlite");
    let kept_here = dir.join("b.md");
    write_store_recording_devices(&db, &kept_here);

    let conn = open_store(&db).unwrap();
    let rows = migrated_rows(&conn);
    let here = filesystem_id(&dir, &std::fs::metadata(&dir).unwrap()).unwrap();
    assert_eq!(
        rows,
        [
            (Some("/d/a.md".to_string()), None, 2, 3, None, Some(5), None),
            (
                kept_here.to_str().map(str::to_string),
                Some(here),
                2,
                3,
                None,
                None,
                None
            ),
        ]
    );
    assert_eq!(
        version_owners(&conn),
        [("/d/a.md".to_string(), "ab/cd".to_string())]
    );
    let index: Option<String> = conn
        .query_row(
            "SELECT name FROM pragma_index_list('files') WHERE name = 'idx_files_fs_ino'",
            [],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert!(index.is_some(), "the identity index is missing");
    conn.execute(
        "INSERT INTO files(id, current_path, created_at) VALUES (5, NULL, 0)",
        [],
    )
    .unwrap();
    let dangling: Option<i64> = conn
        .query_row("SELECT 1 FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .optional()
        .unwrap();
    assert_eq!(dangling, None);
    assert!(
        conn.execute("DELETE FROM files WHERE id = 4", []).is_err(),
        "versions still refer to their row"
    );
}

/// The filesystem in a file's identity is the `f_fsid` coreutils reports
/// (its two words printed in the other order), or the device number where
/// the filesystem reports none.
#[test]
#[expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "coreutils is the oracle, outside this crate"
)]
fn identity_names_the_filesystem() {
    let dir = crate::test_env::scratch_dir("bs-history-fsid");
    let file = dir.join("a.odt");
    std::fs::write(&file, "kept").unwrap();
    let metadata = std::fs::symlink_metadata(&file).unwrap();
    let (fs, _, _) = identity(&file, &metadata).unwrap();
    let output = std::process::Command::new("stat")
        .args(["--file-system", "--format=%i"])
        .arg(&file)
        .output()
        .unwrap();
    let printed =
        u64::from_str_radix(String::from_utf8(output.stdout).unwrap().trim(), 16).unwrap();
    let expected = if printed == 0 {
        metadata.dev()
    } else {
        printed.rotate_left(32)
    };
    assert_eq!(fs.cast_unsigned(), expected);
}
