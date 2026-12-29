use super::*;

fn temporary_origin_path(label: &str) -> PathBuf {
    let dir = crate::test_env::scratch_dir(&format!(
        "bs-origin-{label}-{}-{}",
        std::process::id(),
        now_secs()
    ));
    dir.join("origin.sqlite")
}

fn set_format(conn: &Connection, version: &str) {
    conn.execute(
        "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
        [version],
    )
    .unwrap();
}

/// A store of a later release, met after a downgrade, is refused and keeps
/// every byte.
#[test]
fn newer_format_left_untouched() {
    let db = temporary_origin_path("newer");
    let conn = open_writer(&db).unwrap();
    set_format(&conn, "99");
    drop(conn);
    let before = std::fs::read(&db).unwrap();
    for refused in [
        OriginWriter::open(db.clone()).map(drop),
        OriginReader::new(db.clone())
            .origin(Path::new("/any"))
            .map(drop),
        forget_all(&db),
    ] {
        let reason = refused.unwrap_err().to_string();
        assert!(reason.contains("format 99"), "{reason}");
    }
    assert_eq!(std::fs::read(&db).unwrap(), before);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// Another writer holding the lock for a while (the watcher set aside by
/// the scheduler mid-transaction) delays a writer instead of failing it.
#[test]
fn writer_waits_for_open_transaction() {
    let db = temporary_origin_path("busy");
    drop(OriginWriter::open(db.clone()).unwrap());
    let holder = open_writer(&db).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        holder.execute_batch("COMMIT").unwrap();
    });
    let writer = open_writer(&db).unwrap();
    record(&writer, Path::new("/waited"), 1, "waited", 0);
    release.join().unwrap();
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// Statistics taken while the store held one record, as the first release
/// left them, would have every lookup read the whole table once it grew;
/// opening the store drops them, also for a connection already open.
#[test]
fn upgrade_drops_statistics() {
    let db = temporary_origin_path("statistics");
    let insert = "INSERT INTO file_origin(path, fs, ino, kind, confidence, label,
                                          first_seen_at, updated_at)
                  VALUES (?1, 1, ?2, 'downloaded', 1, 'x', 0, 0)";
    {
        let conn = open_writer(&db).unwrap();
        conn.execute(insert, params!["/0", 0]).unwrap();
        conn.execute_batch("ANALYZE").unwrap();
        for ino in 1..2000 {
            conn.execute(insert, params![format!("/{ino}"), ino])
                .unwrap();
        }
        set_format(&conn, "1");
    }
    let plan = |conn: &Connection| -> String {
        conn.query_row(
            "EXPLAIN QUERY PLAN SELECT path FROM file_origin
              WHERE fs = 1 AND ino = 7 ORDER BY updated_at DESC LIMIT 1",
            [],
            |row| row.get(3),
        )
        .unwrap()
    };
    let watcher = sqlite::open_store(&db, Duration::ZERO).unwrap();
    assert!(!plan(&watcher).contains("idx_file_origin_fs_ino"));
    let conn = open_writer(&db).unwrap();
    // A statement that runs, unlike EXPLAIN, notices the schema changed.
    watcher
        .query_row("SELECT count(*) FROM file_origin", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    for conn in [&conn, &watcher] {
        let plan = plan(conn);
        assert!(plan.contains("idx_file_origin_fs_ino"), "{plan}");
    }
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn forget_all_empties_the_database() {
    let db = temporary_origin_path("forget");
    let conn = open_writer(&db).unwrap();
    conn.execute(
        "INSERT INTO file_origin(path, kind, confidence, label, first_seen_at, updated_at)
         VALUES ('/a', 'downloaded', 1, 'x', 0, 0)",
        [],
    )
    .unwrap();
    forget_all(&db).unwrap();
    let left: i64 = conn
        .query_row("SELECT count(*) FROM file_origin", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 0);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn fresh_store_has_no_origin() {
    let db = temporary_origin_path("schema");
    let _writer = OriginWriter::open(db.clone()).unwrap();
    assert!(
        OriginReader::new(db.clone())
            .origin(Path::new("/missing"))
            .unwrap()
            .is_none()
    );
    assert!(db.exists());
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// The browser's list names a path, not a file: it must not overwrite what
/// is known about a file that took a deleted download's name.
#[test]
fn a_download_never_replaces_another_origin() {
    let db = temporary_origin_path("kinds");
    let conn = open_writer(&db).unwrap();
    let record = |kind, domain: Option<&str>| OriginRecord {
        path: "/d/report.pdf".to_string(),
        fs: None,
        ino: None,
        born: None,
        kind,
        confidence: OriginConfidence::High,
        source_app: None,
        source_path: None,
        source_device_id: None,
        source_device_label: None,
        source_domain: domain.map(str::to_string),
        first_seen_at: 1,
        updated_at: 1,
    };
    let stored = || select_record(&conn, "/d/report.pdf").unwrap().unwrap();

    upsert_record(&conn, &record(OriginKind::WebDownload, Some("a.example"))).unwrap();
    upsert_record(&conn, &record(OriginKind::WebDownload, Some("b.example"))).unwrap();
    assert_eq!(stored().source_domain.as_deref(), Some("b.example"));
    upsert_record(&conn, &record(OriginKind::AppCreated, None)).unwrap();
    upsert_record(&conn, &record(OriginKind::WebDownload, Some("c.example"))).unwrap();
    assert_eq!(stored().kind, OriginKind::AppCreated);
    assert_eq!(stored().source_domain, None);
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// The label is built from the fields when read; the database keeps no
/// sentence in any language.
#[test]
fn label_built_on_read() {
    let db = temporary_origin_path("label");
    let conn = open_writer(&db).unwrap();
    let record = OriginRecord {
        path: "/d/copy.pdf".to_string(),
        fs: None,
        ino: None,
        born: None,
        kind: OriginKind::RemovableCopy,
        confidence: OriginConfidence::High,
        source_app: None,
        source_path: Some("/media/stick/copy.pdf".to_string()),
        source_device_id: Some("stick".to_string()),
        source_device_label: Some("KINGSTON".to_string()),
        source_domain: None,
        first_seen_at: 1,
        updated_at: 1,
    };
    upsert_record(&conn, &record).unwrap();
    let stored: String = conn
        .query_row("SELECT label FROM file_origin", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stored, "");
    let read = select_record(&conn, "/d/copy.pdf").unwrap().unwrap();
    assert_eq!(read.label(), "Copied from the removable drive KINGSTON");
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

/// A renamed file keeps its origin, found by its identity under the new
/// name; a file given a deleted one's inode number, born later, does not
/// take it.
#[test]
fn renamed_file_found_by_identity() {
    let db = temporary_origin_path("identity");
    let folder = db.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&folder).unwrap();
    let (before, after) = (folder.join("report.pdf"), folder.join("renamed.pdf"));
    std::fs::write(&before, b"pdf").unwrap();
    let conn = open_writer(&db).unwrap();
    let arrived =
        OriginRecord::arrived(&before, OriginKind::WebDownload, OriginConfidence::High, 1);
    upsert_record(&conn, &arrived).unwrap();
    std::fs::rename(&before, &after).unwrap();
    let key = path_key(&after);
    let by_name = |conn: &Connection| select_record(conn, &key).unwrap();
    let in_listing = |conn: &Connection| select_records(conn, std::slice::from_ref(&key)).unwrap();
    assert_eq!(
        by_name(&conn).map(|record| record.kind),
        Some(OriginKind::WebDownload)
    );
    assert!(in_listing(&conn).contains_key(&key));

    conn.execute("UPDATE file_origin SET born = born + 1", [])
        .unwrap();
    assert!(by_name(&conn).is_none());
    assert!(in_listing(&conn).is_empty());
    let _ = std::fs::remove_dir_all(&folder);
}

/// Forgetting reaches the disk while another connection stays open, as the
/// watcher's does.
#[test]
fn forgotten_origins_leave_the_files() {
    let db = temporary_origin_path("forgotten");
    let watcher = open_writer(&db).unwrap();
    let arrived = OriginRecord::arrived(
        Path::new("/home/me/segredo.pdf"),
        OriginKind::WebDownload,
        OriginConfidence::High,
        1,
    );
    upsert_record(&watcher, &arrived).unwrap();
    forget_all(&db).unwrap();
    for entry in std::fs::read_dir(db.parent().unwrap()).unwrap() {
        let path = entry.unwrap().path();
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            memchr::memmem::find(&bytes, b"segredo.pdf").is_none(),
            "{}",
            path.display()
        );
    }
}

/// The store as it was while rows recorded `st_dev`.
const STORE_RECORDING_DEVICES: &str = "
    CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    INSERT INTO meta(key, value) VALUES ('schema_version', '1');
    CREATE TABLE file_origin (
        path TEXT PRIMARY KEY,
        dev INTEGER,
        ino INTEGER,
        kind TEXT NOT NULL,
        confidence INTEGER NOT NULL,
        label TEXT NOT NULL,
        source_app TEXT,
        source_path TEXT,
        source_device_id TEXT,
        source_device_label TEXT,
        source_domain TEXT,
        first_seen_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX idx_file_origin_dev_ino ON file_origin(dev, ino);
";

/// An old store at `db` with a row per `(path, ino)`, each on device `dev`.
fn write_store_recording_devices(db: &Path, dev: i64, rows: &[(String, i64)]) {
    let old = sqlite::open_store(db, Duration::ZERO).unwrap();
    old.execute_batch(STORE_RECORDING_DEVICES).unwrap();
    for (path, ino) in rows {
        old.execute(
            "INSERT INTO file_origin(path, dev, ino, kind, confidence, label,
                                     first_seen_at, updated_at)
             VALUES (?1, ?2, ?3, 'web_download', 3, '', 1, 1)",
            params![path, dev, ino],
        )
        .unwrap();
    }
}

fn origin_index_names(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT name FROM pragma_index_list('file_origin') ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Guards: persisted format: a store whose rows recorded `st_dev` opens with
/// its rows kept, each given the identity of the file at its path when that
/// is still the file it recorded, and none otherwise.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "writes the st_dev an older build recorded"
)]
fn store_recording_devices_migrated() {
    let db = temporary_origin_path("migrate");
    let folder = db.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("kept.pdf");
    std::fs::write(&file, b"pdf").unwrap();
    let metadata = std::fs::symlink_metadata(&file).unwrap();
    let (dev, ino) = (metadata.dev().cast_signed(), metadata.ino().cast_signed());
    write_store_recording_devices(
        &db,
        dev,
        &[
            (path_key(&file), ino),
            (path_key(&folder.join("replaced.pdf")), ino + 1),
            ("/gone/x.pdf".to_string(), ino),
        ],
    );
    std::fs::write(folder.join("replaced.pdf"), b"another").unwrap();

    let conn = open_writer(&db).unwrap();
    let identities: Vec<(Option<i64>, Option<i64>)> = conn
        .prepare("SELECT fs, born FROM file_origin ORDER BY rowid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let (fs, _, born) = crate::history::identity(&file, &metadata).unwrap();
    assert_eq!(identities, [(Some(fs), born), (None, None), (None, None)]);
    let indexes = origin_index_names(&conn);
    assert!(
        indexes.contains(&"idx_file_origin_fs_ino".to_string()),
        "{indexes:?}"
    );
    assert!(
        !indexes.contains(&"idx_file_origin_dev_ino".to_string()),
        "{indexes:?}"
    );
    drop(conn);
    // Opened again, nothing changes.
    let conn = open_writer(&db).unwrap();
    let rows: i64 = conn
        .query_row(
            "SELECT count(*) FROM file_origin WHERE fs IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
    let _ = std::fs::remove_dir_all(&folder);
}

/// Records an origin labeled `label` at `updated_at` for the file at `path`,
/// `born` then on an inode every file here had in turn.
fn record(conn: &Connection, path: &Path, born: i64, label: &str, updated_at: i64) {
    conn.execute(
        "INSERT INTO file_origin(path, fs, ino, born, kind, confidence, label, first_seen_at, updated_at)
         VALUES (?1, 1, 1, ?2, 'downloaded', 1, ?3, 0, ?4)",
        params![path.to_str(), born, label, updated_at],
    )
    .unwrap();
}

/// Guards: persisted data: a record follows a rename whose two halves were
/// heard apart, gives way to that of a file that arrived at the new name since,
/// and waits anew when its file is deleted again.
#[test]
fn departures_settle_by_what_followed() {
    let db = temporary_origin_path("departures");
    let folder = db.parent().unwrap().to_path_buf();
    let at = |name: &str| folder.join(name);
    let writer = OriginWriter::open(db.clone()).unwrap();
    let conn = open_writer(&db).unwrap();
    for (born, name) in (1..).zip(["a", "c", "old", "reused", "twice"]) {
        record(&conn, &at(name), born, name, 0);
    }
    let mut departures = Departures::default();
    let mut note = |from: &str, to: Option<&str>| {
        let departure = Departure::new(at(from), to.map(at));
        departures.note(&writer, departure).unwrap();
    };
    note("twice", None);
    note("a", None);
    note("c", None);
    note("a", Some("b"));
    note("old", Some("new"));
    record(&conn, &at("b"), 1, "a observed again", now_secs() + 1);
    record(&conn, &at("new"), 9, "arrived", now_secs() + 1);
    note("reused", Some("first"));
    conn.execute(
        "UPDATE file_origin SET label = 'second', updated_at = ?2 WHERE path = ?1",
        params![at("reused").to_str(), now_secs() + 1],
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(3));
    note("twice", None);
    note("reused", Some("other"));
    let left = || -> Vec<(String, String)> {
        conn.prepare("SELECT path, label FROM file_origin ORDER BY path")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let key = |name: &str| at(name).to_str().unwrap().to_string();
    std::thread::sleep(std::time::Duration::from_millis(2500));
    departures.settle(&writer).unwrap();
    assert_eq!(
        left(),
        [
            (key("b"), "a".to_string()),
            (key("new"), "arrived".to_string()),
            (key("reused"), "second".to_string()),
            (key("twice"), "twice".to_string()),
        ]
    );
    while let Some(wait) = departures.wait() {
        std::thread::sleep(wait);
        departures.settle(&writer).unwrap();
    }
    assert_eq!(
        left(),
        [
            (key("b"), "a".to_string()),
            (key("new"), "arrived".to_string()),
            (key("other"), "second".to_string()),
        ]
    );
    let _ = std::fs::remove_dir_all(folder);
}
