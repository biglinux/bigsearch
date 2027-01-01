use super::*;
use crate::test_env::{EnvVarGuard, env_lock, fake_programs, scratch_dir, xdg_dirs_in};

fn index_files(index: &Index, files: Vec<PathBuf>) -> Result<u64> {
    let mut writer = crate::index::background_writer(index)?;
    let read = index_content(&mut writer, &content_fields(index)?, files)?;
    writer.wait_merging_threads()?;
    Ok(read.indexed)
}

#[test]
fn catalog_batch_defers_recent_edits() {
    let base = scratch_dir("lsearch-content-cooldown");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    // A missing file would get a row instead of being queued.
    let quiet = base.join("quieto.md");
    let editing = base.join("sendo-editado.md");
    std::fs::write(&quiet, b"conteudo").unwrap();
    std::fs::write(&editing, b"conteudo").unwrap();

    let mut catalog =
        catalogue::State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE)
            .unwrap();
    catalog.set(&quiet, now - 3_600, 10);
    catalog.set(&editing, now - 10, 20);
    catalog.persist().unwrap();

    let cooldown = Duration::from_secs(900);
    let (batch, _) =
        pending_catalog_batch_with_byte_limit(&catalog, None, 10, u64::MAX, cooldown).unwrap();
    assert_eq!(batch.files, vec![quiet.clone()]);
    assert_eq!(
        batch.deferred.len(),
        1,
        "file inside cooldown must be deferred"
    );
    let retry = batch.retry_in.expect("deferred file sets a retry");
    assert!(retry <= cooldown && retry >= Duration::from_secs(1));

    // A content search passes no cooldown.
    let (warm, _) =
        pending_catalog_batch_with_byte_limit(&catalog, None, 10, u64::MAX, Duration::ZERO)
            .unwrap();
    assert_eq!(warm.files.len(), 2);
    assert!(warm.deferred.is_empty());
}

#[test]
fn deleted_files_stop_answering_content_searches() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-ghost");
    std::fs::create_dir_all(base.join("files")).unwrap();
    let _xdg = xdg_dirs_in(&base);
    let _content = EnvVarGuard::unset("BIG_SEARCH_NAMES_ONLY");

    let kept = base.join("files").join("mantido.md");
    let removed = base.join("files").join("removido.md");
    std::fs::write(&kept, b"palavrachave em um arquivo que fica").unwrap();
    std::fs::write(&removed, b"palavrachave em um arquivo que some").unwrap();

    let mut catalog = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::NAME_NAMESPACE,
    )
    .unwrap();
    for path in [&kept, &removed] {
        let (mtime, size) = catalogue::meta(path).unwrap();
        catalog.set(path, mtime, size);
    }
    catalog.persist().unwrap();

    let index = crate::index::open_content_or_create(&base.join("content-idx")).unwrap();
    assert_eq!(index_pending_catalog(&index).unwrap(), 2);
    assert_eq!(
        crate::query::search_content(&index.reader().unwrap(), "palavrachave", 10)
            .unwrap()
            .len(),
        2
    );

    // A file emptied, or overwritten with bytes that are not text, stops too.
    let erased = [base.join("files/vazio.md"), base.join("files/binario.md")];
    for (text, hits) in [(Some(&b"segredo aqui"[..]), 2), (None, 0)] {
        for (at, path) in erased.iter().enumerate() {
            let fallback = if at == 0 { &b""[..] } else { &[0_u8; 64][..] };
            std::fs::write(path, text.unwrap_or(fallback)).unwrap();
            let (mtime, size) = catalogue::meta(path).unwrap();
            catalog.set(path, mtime, size);
        }
        catalog.persist().unwrap();
        index_pending_catalog(&index).unwrap();
        let found = crate::query::search_content(&index.reader().unwrap(), "segredo", 10).unwrap();
        assert_eq!(found.len(), hits);
    }

    // The watcher and the scan drop the catalogue row with the file.
    std::fs::remove_file(&removed).unwrap();
    let mut catalog = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::NAME_NAMESPACE,
    )
    .unwrap();
    catalog.remove(&removed);
    catalog.persist().unwrap();

    let (pruned, more) = prune_orphaned_content(&index, 100).unwrap();
    assert_eq!(pruned, 1);
    assert!(!more);

    let hits = crate::query::search_content(&index.reader().unwrap(), "palavrachave", 10).unwrap();
    assert_eq!(hits.len(), 1, "the deleted file must not answer any more");
    assert_eq!(hits[0].path, kept.to_string_lossy());

    assert_eq!(prune_orphaned_content(&index, 100).unwrap(), (0, false));
}

/// Read as an empty catalogue, it would have the sweep delete every document.
#[test]
fn unopenable_catalogue_sweeps_nothing() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-empty-catalogue");
    let _xdg = xdg_dirs_in(&base);
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let fields = content_fields(&index).unwrap();
    let mut writer = crate::index::background_writer(&index).unwrap();
    upsert_with_body(&writer, &fields, Path::new("/d/a.txt"), "zebra").unwrap();
    writer.commit().unwrap();
    drop(writer);
    std::fs::create_dir(crate::paths::state_db_path()).unwrap();
    assert!(prune_unreferenced_content_docs(&index).is_err());
    assert_eq!(crate::index::document_count(&index.reader().unwrap()), 1);
}

/// The service may be killed around the commit, before the caller writes the real rows.
#[test]
fn unfinished_batch_leaves_no_lost_text() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-unfinished-batch");
    let _xdg = xdg_dirs_in(&base);
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let fields = content_fields(&index).unwrap();
    let path = base.join("a.txt");
    let db_path = crate::paths::state_db_path();
    let open_rows =
        || catalogue::State::open(&db_path, crate::catalogue::CONTENT_NAMESPACE).unwrap();
    let write = || {
        let mut writer = crate::index::background_writer(&index).unwrap();
        let (sent, results) = mpsc::sync_channel(1);
        sent.send(ContentResult {
            path: path.clone(),
            mtime: 1,
            size: 5,
            body: Some("zebra".to_owned()),
            forbidden: false,
        })
        .unwrap();
        drop(sent);
        write_content_results(&mut writer, &fields, results, &mut open_rows())
    };
    let documents = || crate::index::document_count(&index.reader().unwrap());

    drop(open_rows());
    let db = crate::sqlite::open_as_found(&db_path, Duration::from_secs(1)).unwrap();
    db.execute_batch(
        "CREATE TRIGGER full BEFORE INSERT ON file_state
         BEGIN SELECT RAISE(ABORT, 'disk full'); END",
    )
    .unwrap();
    assert!(write().is_err());
    assert_eq!(documents(), 0, "no text without its row");
    db.execute_batch("DROP TRIGGER full").unwrap();

    write().unwrap();
    assert_eq!(documents(), 1);
    let row = open_rows().recorded(&path).unwrap();
    assert_eq!(row, Some(STALE_CONTENT), "read again");
    assert_eq!(prune_orphaned_content(&index, 10).unwrap(), (1, false));
    assert_eq!(documents(), 0);
}

#[test]
fn clearing_state_rearms_unreferenced_sweep() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-rearm");
    let _xdg = xdg_dirs_in(&base);
    let dir = crate::paths::content_index_dir();
    std::fs::create_dir_all(&dir).unwrap();

    crate::index::mark_unreferenced_pruned(&dir).unwrap();
    assert!(crate::index::is_unreferenced_pruned(&dir));

    clear_content_state(&[]).unwrap();
    assert!(
        !crate::index::is_unreferenced_pruned(&dir),
        "emptied rows leave documents for the sweep to find"
    );
}

#[test]
fn skipped_entries_become_tombstones() {
    let base = scratch_dir("lsearch-content-tombstone");

    let movie = base.join("filme.bin");
    let note = base.join("nota.md");
    // Catalogued, then deleted before the content pass reached it.
    let vanished = base.join("apagado.md");
    // Without an extension its bytes would be read for a type.
    let folder = base.join("uma-pasta");
    let pipe = base.join("fila.txt");
    std::fs::write(&movie, b"binario").unwrap();
    std::fs::write(&note, b"texto").unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    crate::test_env::make_fifo(&pipe);

    let mut catalog =
        catalogue::State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE)
            .unwrap();
    catalog.set(&movie, 100, 50);
    catalog.set(&note, 100, 10);
    catalog.set(&vanished, 100, 10);
    catalog.set(&folder, 100, 4096);
    catalog.set(&pipe, 100, 0);
    catalog.persist().unwrap();

    let (batch, _) =
        pending_catalog_batch_with_byte_limit(&catalog, None, 10, u64::MAX, Duration::ZERO)
            .unwrap();
    assert_eq!(batch.files, vec![note.clone()]);
    assert!(
        batch.deferred.is_empty(),
        "a directory must never be deferred"
    );
    let skipped: Vec<&PathBuf> = batch.non_candidates.iter().map(|e| &e.path).collect();
    assert_eq!(
        skipped,
        [&vanished, &pipe, &movie, &folder],
        "deleted file, FIFO, policy-skipped file and directory are all tombstoned"
    );

    let mut content_state = catalogue::State::open(
        &base.join("state.sqlite"),
        crate::catalogue::CONTENT_NAMESPACE,
    )
    .unwrap();
    for entry in &batch.non_candidates {
        content_state.set(&entry.path, entry.mtime, entry.size);
    }
    content_state.set(&note, 100, 10);
    content_state.persist().unwrap();

    let (next, _) =
        pending_catalog_batch_with_byte_limit(&catalog, None, 10, u64::MAX, Duration::ZERO)
            .unwrap();
    assert!(next.files.is_empty());
    assert!(next.non_candidates.is_empty());
    assert!(!next.has_more);
}

/// The words of a note must not answer for the link, the folder or the FIFO now at its
/// path.
#[test]
fn replaced_file_loses_its_text() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-content-replaced");
    let _xdg = xdg_dirs_in(&base);
    let notes = ["linked.md", "folder.md", "pipe.md", "kept.md"].map(|name| base.join(name));
    for note in &notes {
        std::fs::write(note, "zebra").unwrap();
    }
    let index = crate::index::open_content_or_create(&base.join("idx")).unwrap();
    assert_eq!(index_files(&index, notes.to_vec()).unwrap(), 4);

    let [linked, folder, pipe, kept] = &notes;
    for note in [linked, folder, pipe] {
        std::fs::remove_file(note).unwrap();
    }
    std::os::unix::fs::symlink(kept, linked).unwrap();
    std::fs::create_dir(folder).unwrap();
    crate::test_env::make_fifo(pipe);
    let db = crate::paths::state_db_path();
    let mut catalog = catalogue::State::open(&db, catalogue::NAME_NAMESPACE).unwrap();
    for note in [linked, folder, pipe] {
        catalog.set(note, 1, 1);
    }
    catalog.persist().unwrap();
    assert_eq!(index_pending_catalog(&index).unwrap(), 0);

    let hits = crate::query::search_content(&index.reader().unwrap(), "zebra", 10).unwrap();
    let found: Vec<&str> = hits.iter().map(|hit| hit.path.as_str()).collect();
    assert_eq!(found, [kept.to_str().unwrap()]);
}

#[test]
fn symlinks_skip_content_extraction() {
    use std::os::unix::fs::symlink;

    // `index_content` opens the state database under `XDG_DATA_HOME`: without the lock
    // it would race other tests for the variable, and unset it is the real database.
    let _lock = env_lock();
    let base = scratch_dir("lsearch-content-symlink");
    let target = base.join("target.md");
    let link = base.join("link.md");
    let _xdg = xdg_dirs_in(&base);
    std::fs::write(&target, b"same target").unwrap();
    symlink(&target, &link).unwrap();

    let index = crate::index::open_content_or_create(&base.join("idx")).unwrap();
    index_files(&index, vec![target.clone(), link]).unwrap();
    let hits = crate::query::search_content(&index.reader().unwrap(), "target", 10).unwrap();
    assert_eq!(hits.len(), 1, "only the real file is extracted");
    assert_eq!(hits[0].path, target.to_string_lossy());
}

#[test]
fn extraction_passes_over_fifo() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-content-fifo");
    let note = base.join("note.md");
    let pipe = base.join("pipe.txt");
    let _xdg = xdg_dirs_in(&base);
    std::fs::write(&note, b"reachable body").unwrap();
    crate::test_env::make_fifo(&pipe);

    // A file can become a FIFO between the selection and the read.
    let index = crate::index::open_content_or_create(&base.join("idx")).unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker_index = index.clone();
    std::thread::spawn(move || {
        let indexed = index_files(&worker_index, vec![pipe, note]);
        let _ = done_tx.send(indexed.map_err(|e| format!("{e:#}")));
    });
    let indexed = done_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("extraction waits on the FIFO");
    assert_eq!(indexed, Ok(1));
    let hits = crate::query::search_content(&index.reader().unwrap(), "reachable", 10).unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
fn leased_file_waits_for_next_pass() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-content-lease");
    let shared = base.join("shared.md");
    let _xdg = xdg_dirs_in(&base);
    std::fs::write(&shared, b"leased body").unwrap();
    let index = crate::index::open_content_or_create(&base.join("idx")).unwrap();

    let mut holder = crate::test_env::hold_write_lease(&shared);
    let under_lease = index_files(&index, vec![shared.clone()]);
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_eq!(under_lease.unwrap(), 0);
    assert_eq!(index_files(&index, vec![shared]).unwrap(), 1);
    let hits = crate::query::search_content(&index.reader().unwrap(), "leased", 10).unwrap();
    assert_eq!(hits.len(), 1);
}

/// `/proc/self/mem` opens as a regular file and refuses its first byte with EIO, as a
/// failing disk does.
#[test]
fn failed_read_is_no_answer() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-content-eio");
    for name in [
        "a.txt", "a.html", "a.docx", "a.epub", "a.eml", "a.rtf", "a.doc", "a.pdf", "a.png",
        "a.mp3", "a",
    ] {
        let path = base.join(name);
        std::os::unix::fs::symlink("/proc/self/mem", &path).unwrap();
        let read = regular_file::unless_faulted(|| extract_body(&path));
        assert!(
            matches!(read, Err(Unopened::Unreadable)),
            "{name}: a failed read"
        );
        for bytes in [
            &b""[..],
            b"PK\x03\x04 cut short",
            b"\x89PNG\r\n\x1a\n",
            b"ID3\x04",
        ] {
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, bytes).unwrap();
            let read = regular_file::unless_faulted(|| extract_body(&path));
            assert!(read.is_ok(), "{name}: {bytes:?}");
        }
    }
}

#[test]
fn pulled_disk_keeps_the_text() {
    // The program sees the error, or a limit ends it by a signal.
    for ending in ["exit 1", "kill -KILL $$"] {
        let script = format!(
            r#"#!/bin/sh
disk=${{3%/*}}
[ -e "$disk.pulled" ] || exec echo zebra
mv "$disk" "$disk.away"
{ending}
"#
        );
        let _programs = fake_programs(&[("pdftotext", &script)]);
        // Moving the folder may wait for a busy disk longer than the fakes' short limit.
        let _patient = EnvVarGuard::set("BIG_SEARCH_PDF_TIMEOUT_SECS", "60");
        let base = scratch_dir("lsearch-pulled-disk");
        let _xdg = xdg_dirs_in(&base);
        let document = base.join("disk/a.pdf");
        std::fs::create_dir(base.join("disk")).unwrap();
        std::fs::write(&document, "%PDF-1.7 first").unwrap();
        let index = crate::index::open_content_or_create(&base.join("idx")).unwrap();
        assert_eq!(index_files(&index, vec![document.clone()]).unwrap(), 1);

        std::fs::write(&document, "%PDF-1.7 second, longer").unwrap();
        let (mtime, size) = catalogue::meta(&document).unwrap();
        std::fs::write(base.join("disk.pulled"), "").unwrap();
        let read = index_files(&index, vec![document.clone()]).unwrap();
        assert_eq!(read, 0, "{ending}");

        let hits = crate::query::search_content(&index.reader().unwrap(), "zebra", 10).unwrap();
        assert_eq!(hits.len(), 1, "{ending}");
        let rows = catalogue::State::open(
            &crate::paths::state_db_path(),
            crate::catalogue::CONTENT_NAMESPACE,
        )
        .unwrap();
        assert_ne!(rows.recorded(&document).unwrap(), Some((mtime, size)));
    }
}

fn readable_files(dir: &Path) -> [PathBuf; 2] {
    use std::io::Write as _;
    let (note, letter) = (dir.join("note.txt"), dir.join("letter.docx"));
    std::fs::write(&note, "zebra").unwrap();
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&letter).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("word/document.xml", options).unwrap();
    zip.write_all(b"<w:document><w:p><w:t>zebra</w:t></w:p></w:document>")
        .unwrap();
    zip.finish().unwrap();
    [note, letter]
}

/// Panics unless `path` is busy or its text holds "zebra".
fn found_busy(path: &Path) -> bool {
    let queue = Mutex::new(vec![path.to_path_buf()].into_iter());
    let (tx, rx) = mpsc::sync_channel(1);
    let busy = run_extraction_worker(&queue, &tx);
    let sent = rx.try_recv().ok();
    let body = sent.as_ref().map(|sent| sent.body.as_deref());
    match (busy.len(), body) {
        (1, None) => true,
        (0, Some(Some(body))) if body.contains("zebra") => false,
        other => panic!("{}: {other:?}", path.display()),
    }
}

/// The limit holds for a whole process, so the test runs again in one of its own.
#[test]
#[expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the shell lowers the limit of this test program, outside the crate"
)]
fn few_descriptors_leave_files_busy() {
    const LIMITED: &str = "BIG_SEARCH_TEST_FEW_DESCRIPTORS";
    if std::env::var_os(LIMITED).is_none() {
        let limited = std::process::Command::new("sh")
            .args(["-c", r#"ulimit -n 64 && exec "$0" --exact "$1""#])
            .arg(std::env::current_exe().unwrap())
            .arg("content::tests::few_descriptors_leave_files_busy")
            .env(LIMITED, "1")
            .env("BIG_SEARCH_KEEP_PRIORITY", "1")
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&limited.stdout);
        assert!(report.contains("1 passed"), "{report}");
        return;
    }
    let script = "#!/bin/sh\necho zebra\n";
    let _programs = fake_programs(&[("pdftotext", script)]);
    let dir = scratch_dir("lsearch-few-descriptors");
    let pdf = dir.join("document.pdf");
    std::fs::write(&pdf, "%PDF fake").unwrap();
    let [note, letter] = readable_files(&dir);
    let files = [&note, &letter, &pdf];
    let busy = || files.iter().filter(|path| found_busy(path)).count();
    assert_eq!(busy(), 0);
    let mut taken: Vec<_> = std::iter::from_fn(|| std::fs::File::open("/dev/null").ok()).collect();
    let mut delayed = 0;
    for _ in 0..20 {
        delayed += busy();
        taken.pop();
    }
    assert!(delayed > files.len(), "none was busy past the first open");
    assert_eq!(busy(), 0);
}

/// A power cut can lose the row of a committed document.
#[test]
fn emptied_file_without_row_stops_answering() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-content-rowless");
    let _xdg = xdg_dirs_in(&base);
    let note = base.join("note.md");
    std::fs::write(&note, "zebra").unwrap();
    let index = crate::index::open_content_or_create(&base.join("idx")).unwrap();
    assert_eq!(index_files(&index, vec![note.clone()]).unwrap(), 1);
    let mut rows = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    )
    .unwrap();
    rows.remove(&note);
    rows.persist().unwrap();
    drop(rows);

    std::fs::write(&note, "").unwrap();
    assert_eq!(index_files(&index, vec![note]).unwrap(), 0);
    let hits = crate::query::search_content(&index.reader().unwrap(), "zebra", 10).unwrap();
    assert!(hits.is_empty());
}

#[test]
fn content_knobs_resolve_overrides() {
    let _lock = env_lock();
    let _clear = [
        EnvVarGuard::unset("BIG_SEARCH_CATALOG_CONTENT_BATCH"),
        EnvVarGuard::unset("BIG_SEARCH_DAEMON_CONTENT_BATCH"),
        EnvVarGuard::unset("BIG_SEARCH_DAEMON_CONTENT_BATCH_MB"),
        EnvVarGuard::unset("BIG_SEARCH_DAEMON_CONTENT_IDLE_MS"),
    ];
    let low_memory = crate::settings::low_memory_machine();
    let default_batch_bytes = if low_memory { 8u64 } else { 32u64 } << 20;

    assert_eq!(content_channel_capacity(), if low_memory { 2 } else { 4 });
    assert_eq!(catalog_content_batch_limit(), DEFAULT_CATALOG_CONTENT_BATCH);
    assert_eq!(daemon_batch_limit(), 250);
    assert_eq!(daemon_batch_byte_limit(), default_batch_bytes);
    assert_eq!(daemon_idle_delay(), Duration::from_secs(5));

    {
        let _zeros = [
            EnvVarGuard::set("BIG_SEARCH_CATALOG_CONTENT_BATCH", "0"),
            EnvVarGuard::set("BIG_SEARCH_DAEMON_CONTENT_BATCH", "0"),
            EnvVarGuard::set("BIG_SEARCH_DAEMON_CONTENT_BATCH_MB", "0"),
            EnvVarGuard::set("BIG_SEARCH_DAEMON_CONTENT_IDLE_MS", "0"),
        ];
        assert_eq!(catalog_content_batch_limit(), DEFAULT_CATALOG_CONTENT_BATCH);
        assert_eq!(daemon_batch_limit(), 250);
        assert_eq!(daemon_batch_byte_limit(), default_batch_bytes);
        assert_eq!(daemon_idle_delay(), Duration::from_secs(5));
    }
    {
        let _values = [
            EnvVarGuard::set("BIG_SEARCH_CATALOG_CONTENT_BATCH", "7"),
            EnvVarGuard::set("BIG_SEARCH_DAEMON_CONTENT_BATCH", "5"),
            EnvVarGuard::set("BIG_SEARCH_DAEMON_CONTENT_BATCH_MB", "2"),
            EnvVarGuard::set("BIG_SEARCH_DAEMON_CONTENT_IDLE_MS", "250"),
        ];
        assert_eq!(catalog_content_batch_limit(), 7);
        assert_eq!(daemon_batch_limit(), 5);
        assert_eq!(daemon_batch_byte_limit(), 2 << 20);
        assert_eq!(daemon_idle_delay(), Duration::from_millis(250));
    }
}

#[test]
fn worker_pool_width_follows_machine() {
    assert_eq!(pool_width(8, false, None), 2);
    assert_eq!(pool_width(2, false, None), 1);
    assert_eq!(pool_width(8, true, None), 1);
    assert_eq!(
        pool_width(8, false, Some("0")),
        2,
        "0 workers is not usable"
    );
    assert_eq!(pool_width(8, false, Some("three")), 2);
    assert_eq!(pool_width(2, false, Some("3")), 3);
    assert_eq!(
        pool_width(8, false, Some("9")),
        4,
        "pool width is capped at 4"
    );
}

#[test]
fn catalog_byte_budget_is_exclusive() {
    let base = scratch_dir("lsearch-catalog-byte-boundary");
    let mib = 1u64 << 20;
    // The budget counts the recorded sizes; the files only have to exist.
    let (a, b, c) = (base.join("a.txt"), base.join("b.txt"), base.join("c.txt"));
    for path in [&a, &b, &c] {
        std::fs::write(path, b"x").unwrap();
    }
    let mut catalog =
        catalogue::State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE)
            .unwrap();
    catalog.set(&a, 1_000, mib);
    catalog.set(&b, 1_000, mib);
    catalog.set(&c, 1_000, mib);
    catalog.persist().unwrap();

    // Reaching the budget exactly does not exceed it.
    let (batch, _) =
        pending_catalog_batch_with_byte_limit(&catalog, None, 10, 2 * mib, Duration::ZERO).unwrap();
    assert_eq!(batch.files, vec![a.clone(), b.clone()]);
    assert!(batch.has_more);

    // A file larger than the budget is still read, or the pass would never advance.
    let (one, _) =
        pending_catalog_batch_with_byte_limit(&catalog, None, 10, 1, Duration::ZERO).unwrap();
    assert_eq!(one.files, vec![a.clone()]);
    assert!(one.has_more);
}

/// Its document would answer for the tag it lost.
#[test]
fn marked_file_read_by_every_pass() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-catalog-marked");
    let db = base.join("state.sqlite");
    let mut catalog = catalogue::State::open(&db, crate::catalogue::NAME_NAMESPACE).unwrap();
    let mut done = catalogue::State::open(&db, crate::catalogue::CONTENT_NAMESPACE).unwrap();
    let (untagged, skipped) = (base.join("backup.bin"), base.join("other.bin"));
    for path in [&untagged, &skipped] {
        std::fs::write(path, b"x").unwrap();
        catalog.set(path, 1_000, 1);
    }
    let (mtime, size) = STALE_CONTENT;
    done.set(&untagged, mtime, size);
    catalog.persist().unwrap();
    done.persist().unwrap();

    let (batch, _) =
        pending_catalog_batch_with_byte_limit(&catalog, None, 10, 1 << 20, Duration::ZERO).unwrap();
    assert_eq!(batch.files, [untagged]);
}

#[test]
fn pictures_share_a_batch() {
    let _lock = env_lock();
    let _meta = EnvVarGuard::set("BIG_SEARCH_META", "1");
    let base = scratch_dir("lsearch-catalog-pictures");
    let mut catalog =
        catalogue::State::open(&base.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE)
            .unwrap();
    let pictures = ["a.jpg", "b.jpg", "c.mp4"].map(|name| base.join(name));
    for path in &pictures {
        std::fs::write(path, b"x").unwrap();
        catalog.set(path, 1_000, 50 << 20);
    }
    catalog.persist().unwrap();

    let (batch, _) =
        pending_catalog_batch_with_byte_limit(&catalog, None, 10, 1 << 20, Duration::ZERO).unwrap();
    assert_eq!(batch.files, pictures);
}

#[test]
fn catalog_pass_indexes_every_batch() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-catalog-pass");
    std::fs::create_dir_all(base.join("files")).unwrap();
    let _xdg = xdg_dirs_in(&base);
    let _env = [
        EnvVarGuard::set("BIG_SEARCH_CATALOG_CONTENT_BATCH", "1"),
        EnvVarGuard::unset("BIG_SEARCH_NAMES_ONLY"),
    ];

    let notes = ["one.md", "two.md", "three.md"].map(|name| base.join("files").join(name));
    for (position, note) in notes.iter().enumerate() {
        std::fs::write(note, format!("corpo da nota {position}")).unwrap();
    }
    let movie = base.join("files").join("movie.bin");
    std::fs::write(&movie, b"not text").unwrap();

    let mut catalog = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::NAME_NAMESPACE,
    )
    .unwrap();
    for path in notes.iter().chain(std::iter::once(&movie)) {
        let (mtime, size) = catalogue::meta(path).unwrap();
        catalog.set(path, mtime, size);
    }
    catalog.persist().unwrap();

    let index = crate::index::open_content_or_create(&base.join("content-idx")).unwrap();
    assert_eq!(
        index_pending_catalog(&index).unwrap(),
        3,
        "every batch of the pass is extracted"
    );
    assert_eq!(
        index.searchable_segment_ids().unwrap().len(),
        1,
        "the pass ends in one segment"
    );
    let content_state = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    )
    .unwrap();
    assert!(
        content_state.contains(&movie).unwrap(),
        "policy-skipped entry becomes a tombstone"
    );
    assert_eq!(index_pending_catalog(&index).unwrap(), 0, "pass converged");
}

#[test]
fn unreadable_file_keeps_its_text() {
    use std::os::unix::fs::PermissionsExt;
    if crate::test_env::runs_as_root() {
        eprintln!("skipped: root reads any file");
        return;
    }
    let _lock = env_lock();
    let base = scratch_dir("lsearch-unreadable");
    let _xdg = xdg_dirs_in(&base);
    let path = base.join("a.md");
    let index = crate::index::open_content_or_create(&base.join("content")).unwrap();
    for (text, mode) in [("zebra", 0o644), ("zebra and more", 0o000)] {
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(mode)).unwrap();
        let (mtime, size) = catalogue::meta(&path).unwrap();
        let mut catalog = catalogue::State::open(
            &crate::paths::state_db_path(),
            crate::catalogue::NAME_NAMESPACE,
        )
        .unwrap();
        catalog.set(&path, mtime, size);
        catalog.persist().unwrap();
        index_pending_catalog(&index).unwrap();
        let found = crate::query::search_content(&index.reader().unwrap(), "zebra", 10).unwrap();
        assert_eq!(found.len(), 1, "mode {mode:o}");
    }
}

#[test]
fn older_readings_read_again_once() {
    let _lock = env_lock();
    let base = scratch_dir("lsearch-reread");
    let _xdg = xdg_dirs_in(&base);
    let open = || {
        catalogue::State::open(
            &crate::paths::state_db_path(),
            crate::catalogue::CONTENT_NAMESPACE,
        )
        .unwrap()
    };
    let (document, note) = (Path::new("/h/Old.DOC"), Path::new("/h/note.md"));
    let others = [
        "/h/page.html",
        "/h/book.epub",
        "/h/letter.eml",
        "/h/a.txt",
        // Skipped before: no reader took them.
        "/h/song.mp3",
        "/h/LEIAME",
    ]
    .map(Path::new);
    let mut rows = open();
    rows.set(document, 5, 7);
    for other in others {
        rows.set(other, 5, 7);
    }
    rows.set(note, 5, 7);
    rows.persist().unwrap();

    mark_older_readings_stale().unwrap();
    let mut rows = open();
    assert_eq!(rows.recorded(document).unwrap(), Some(STALE_CONTENT));
    for other in others {
        assert_eq!(
            rows.recorded(other).unwrap(),
            Some(STALE_CONTENT),
            "{other:?}"
        );
    }
    assert_eq!(rows.recorded(note).unwrap(), Some((5, 7)));

    rows.set(document, 5, 7);
    rows.persist().unwrap();
    mark_older_readings_stale().unwrap();
    assert_eq!(open().recorded(document).unwrap(), Some((5, 7)));
}

/// The second is no document by its name, so only its tags could tell.
#[test]
fn unreachable_file_stays_pending() {
    use std::os::unix::fs::PermissionsExt;
    if crate::test_env::runs_as_root() {
        eprintln!("skipped: root reads any folder");
        return;
    }
    let base = scratch_dir("lsearch-unreachable");
    for (name, denied) in [("a.md", "folder"), ("tagged.bin", "folder/tagged.bin")] {
        let file = base.join("folder").join(name);
        std::fs::create_dir_all(base.join("folder")).unwrap();
        std::fs::write(&file, "zebra").unwrap();
        let denied = base.join(denied);
        let mut selection = CatalogSelection::new(10, u64::MAX, None, Duration::ZERO);
        std::fs::set_permissions(&denied, PermissionsExt::from_mode(0o000)).unwrap();
        let taken = selection.take(StaleEntry {
            path: file,
            mtime: 1,
            size: 5,
            done: None,
        });
        std::fs::set_permissions(&denied, PermissionsExt::from_mode(0o700)).unwrap();
        assert!(taken, "{name}");
        let (batch, _) = selection.finish();
        assert!(batch.files.is_empty(), "{name}");
        assert!(batch.non_candidates.is_empty(), "{name}");
    }
}

#[test]
fn document_text_indexed_once() {
    let _lock = env_lock();
    let dir = scratch_dir("lsearch-body-once");
    let page = "<!DOCTYPE html><html><body>segredo</body></html>";
    let marked = format!("\u{feff}\n{page}");
    for (name, page) in [
        ("page.html", page),
        ("page", page),
        ("page.docx", page),
        ("page.pdf", page),
        ("page.doc", page),
        ("marked.doc", &marked),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, page).unwrap();
        let body = extract_body(&path).unwrap_or_default();
        assert_eq!(body.matches("segredo").count(), 1, "{name}: {body:?}");
        assert!(!body.contains("<body>"), "{name}: {body:?}");
    }
}

#[test]
fn body_upsert_keeps_one_document() {
    let base = scratch_dir("lsearch-content");
    let path = base.join("note.txt");

    let content_index = crate::index::open_content_or_create(&base.join("content-idx")).unwrap();
    let content_fields = crate::index::content_fields(&content_index).unwrap();
    // One writer: a process another test is starting can hold a dropped one's lock
    // until it runs its program.
    let mut writer = crate::index::background_writer(&content_index).unwrap();
    for body in ["old text", "new text"] {
        upsert_with_body(&writer, &content_fields, &path, body).unwrap();
        writer.commit().unwrap();
    }
    let reader = content_index.reader().unwrap();
    assert_eq!(crate::query::count(&reader), 1);
    assert_eq!(
        crate::query::search_content(&reader, "new", 10)
            .unwrap()
            .len(),
        1
    );
    assert!(
        crate::query::search_content(&reader, "old", 10)
            .unwrap()
            .is_empty()
    );
}
