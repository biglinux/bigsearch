use super::*;
use crate::history::disk::filesystem_id;
use crate::history::tests::version_owners;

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

/// The document whose folder is gone gets no filesystem.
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
