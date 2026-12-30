use super::*;
use tantivy::schema::FieldType;

#[test]
fn compacts_after_a_tenth_changes() {
    assert!(!worth_compacting(&[]));
    assert!(!worth_compacting(&[(1000, 0)]));
    assert!(!worth_compacting(&[(1000, 50), (40, 0)]));
    // 60 files edited: 60 deletions and 60 new documents, 6 % of 1060.
    assert!(!worth_compacting(&[(1000, 60), (60, 0)]));
    assert!(worth_compacting(&[(1000, 120), (120, 0)]));
    assert!(worth_compacting(&[(1000, 100)]));
    assert!(worth_compacting(&[(1000, 0), (70, 0), (50, 0)]));
    // A name index in use: 1 of 3 documents of its largest segment dead.
    assert!(worth_compacting(&[
        (102_746, 34_296),
        (18_215, 851),
        (16_389, 9),
        (7_403, 1),
        (1, 0)
    ]));
}

#[test]
fn schema_avoids_position_indexing() {
    let schema = build_name_schema();
    let path = schema.get_field("path").unwrap();
    let name = schema.get_field("name").unwrap();
    let source = schema.get_field("source").unwrap();

    let path_entry = schema.get_field_entry(path);
    assert!(path_entry.is_indexed());
    assert!(path_entry.is_stored());
    assert!(!path_entry.has_fieldnorms());

    let name_entry = schema.get_field_entry(name);
    let name_record = match name_entry.field_type() {
        FieldType::Str(options) => options.get_indexing_options().unwrap().index_option(),
        other => panic!("name should be text, got {other:?}"),
    };
    let source_entry = schema.get_field_entry(source);

    assert_eq!(name_record, IndexRecordOption::Basic);
    // Norms rank the shorter of two names with the same grams first.
    assert!(name_entry.has_fieldnorms());
    assert!(!source_entry.is_indexed());
    assert!(source_entry.is_stored());
}

#[test]
fn body_stays_out_of_name_index() {
    assert!(build_name_schema().get_field("body").is_err());

    let _lock = crate::test_env::env_lock();
    for (mode, record) in [
        ("basic", IndexRecordOption::Basic),
        ("freqs", IndexRecordOption::WithFreqs),
    ] {
        let _mode = crate::test_env::EnvVarGuard::set("BIG_SEARCH_CONTENT_INDEX_MODE", mode);
        let content_schema = build_content_schema();
        let body = content_schema.get_field("body").unwrap();
        let FieldType::Str(options) = content_schema.get_field_entry(body).field_type() else {
            panic!("the body is no text field");
        };
        let indexing = options.get_indexing_options().unwrap();
        assert_eq!(indexing.index_option(), record, "{mode}");
    }
}

#[test]
fn read_only_content_keeps_stored_profile() {
    for record in [IndexRecordOption::Basic, IndexRecordOption::WithFreqs] {
        let dir = crate::test_env::scratch_dir(&format!("big-search-read-profile-{record:?}"));
        let index = create_content_fixture(&dir, record).unwrap();
        let fields = content_fields(&index).unwrap();
        let mut writer = index.writer::<TantivyDocument>(15_000_000).unwrap();
        writer
            .add_document(tantivy::doc!(fields.path => "/sample.txt", fields.body => "CAFÉ 東京"))
            .unwrap();
        writer.commit().unwrap();
        writer.wait_merging_threads().unwrap();
        let before = std::fs::read(dir.join("meta.json")).unwrap();
        drop(index);
        let read_only = open_read_only(&dir).unwrap();
        assert_eq!(read_only.schema(), build_content_schema_for(record));
        let reader = read_only.reader().unwrap();
        for query in ["cafe", "東京"] {
            let hits = crate::query::search_content(&reader, query, 10).unwrap();
            assert_eq!(hits.len(), 1, "{record:?}: {query}");
            assert_eq!(hits[0].path, "/sample.txt");
        }
        assert_eq!(std::fs::read(dir.join("meta.json")).unwrap(), before);
        drop(reader);
        drop(read_only);
    }
}

/// The service resolves `auto` by its memory limit and a shell command by the machine's
/// RAM, and both open the same index.
#[test]
fn auto_keeps_stored_content_detail() {
    use crate::test_env::{EnvVarGuard, env_lock};
    let _lock = env_lock();
    for (stored, explicit, explicit_record) in [
        (
            IndexRecordOption::Basic,
            "freqs",
            IndexRecordOption::WithFreqs,
        ),
        (
            IndexRecordOption::WithFreqs,
            "basic",
            IndexRecordOption::Basic,
        ),
    ] {
        let dir = crate::test_env::scratch_dir(&format!("bs-content-detail-{stored:?}"));
        let index = create_content_fixture(&dir, stored).unwrap();
        let fields = content_fields(&index).unwrap();
        let mut writer = index.writer::<TantivyDocument>(15_000_000).unwrap();
        writer
            .add_document(tantivy::doc!(fields.path => "/kept.txt", fields.body => "kept"))
            .unwrap();
        writer.commit().unwrap();
        writer.wait_merging_threads().unwrap();
        drop(index);

        let auto = EnvVarGuard::set("BIG_SEARCH_CONTENT_INDEX_MODE", "auto");
        let reopened = open_content_or_create(&dir).unwrap();
        assert_eq!(reopened.schema(), build_content_schema_for(stored));
        assert_eq!(document_count(&reopened.reader().unwrap()), 1, "{stored:?}");
        drop(reopened);
        drop(auto);

        let _explicit = EnvVarGuard::set("BIG_SEARCH_CONTENT_INDEX_MODE", explicit);
        let rebuilt = open_content_or_create(&dir).unwrap();
        assert_eq!(rebuilt.schema(), build_content_schema_for(explicit_record));
        assert_eq!(document_count(&rebuilt.reader().unwrap()), 0, "{explicit}");
        drop(rebuilt);
    }
}

#[test]
fn corrupt_index_is_recreated() {
    let dir = crate::test_env::scratch_dir("bs-index-corrupt");
    std::fs::write(dir.join("meta.json"), b"not tantivy metadata").unwrap();

    let index = open_or_create(&dir).unwrap();

    assert_eq!(document_count(&index.reader().unwrap()), 0);
}

/// A closed name index of two segments, one of its three documents deleted.
fn stored_index(label: &str) -> crate::test_env::ScratchDir {
    let dir = crate::test_env::scratch_dir(label);
    let index = open_or_create(&dir).unwrap();
    let f = fields(&index).unwrap();
    let mut writer = bulk_writer(&index).unwrap();
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    for names in [&["alpha", "beta"][..], &["gamma"]] {
        for name in names {
            let path = Path::new("/catalog").join(name);
            crate::scan::add_name_only(&writer, &f, &path, None).unwrap();
        }
        writer.commit().unwrap();
    }
    writer.delete_term(crate::scan::path_term(f.path, Path::new("/catalog/alpha")));
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    dir
}

/// What a power cut or another version can leave of a file, given its bytes.
type Harm = fn(&Path, Vec<u8>) -> std::io::Result<()>;
const HARMS: [(&str, Harm); 8] = [
    ("missing", |file, _| std::fs::remove_file(file)),
    ("empty", |file, _| std::fs::write(file, b"")),
    ("one byte", |file, bytes| std::fs::write(file, &bytes[..1])),
    ("half", |file, bytes| {
        std::fs::write(file, &bytes[..bytes.len() / 2])
    }),
    ("last byte cut", |file, bytes| {
        std::fs::write(file, &bytes[..bytes.len() - 1])
    }),
    ("zeros", |file, bytes| {
        std::fs::write(file, vec![0; bytes.len()])
    }),
    ("zeros at the end", |file, mut bytes| {
        let half = bytes.len() / 2;
        bytes[half..].fill(0);
        std::fs::write(file, bytes)
    }),
    ("format of another version", |file, mut bytes| {
        let format = b"\"index_format_version\":";
        if let Some(at) = memchr::memmem::find(&bytes, format) {
            bytes[at + format.len()] = b'1';
        }
        std::fs::write(file, bytes)
    }),
];

fn filled_files(dir: &Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|file| std::fs::metadata(file).unwrap().len() > 0)
        .collect()
}

#[test]
fn damaged_index_files_let_service_start() {
    let kinds: std::collections::BTreeSet<_> = filled_files(&stored_index("bs-index-kinds"))
        .iter()
        .map(|file| file.extension().unwrap().to_str().unwrap().to_owned())
        .collect();
    let mut recreated = std::collections::BTreeSet::new();
    for kind in &kinds {
        for (harm, apply) in HARMS {
            let dir = stored_index("bs-index-damage");
            for file in filled_files(&dir) {
                if file
                    .extension()
                    .is_some_and(|extension| extension == &**kind)
                {
                    apply(&file, std::fs::read(&file).unwrap()).unwrap();
                }
            }
            let index =
                open_or_create(&dir).unwrap_or_else(|error| panic!("{kind} {harm}: {error:#}"));
            let documents = document_count(&index.reader().unwrap());
            assert!([0, 2].contains(&documents), "{kind} {harm}: {documents}");
            if documents == 0 {
                recreated.insert((kind.as_str(), harm));
            }
        }
    }
    for told in [
        ("term", "missing"),
        ("term", "half"),
        ("term", "format of another version"),
        ("json", "zeros"),
    ] {
        assert!(recreated.contains(&told), "{told:?}");
    }
}

#[test]
fn folder_without_index_gets_one() {
    let dir = crate::test_env::scratch_dir("bs-index-foreign");
    std::fs::write(dir.join("notes.txt"), "not an index").unwrap();
    let index = open_or_create(&dir).unwrap();
    assert_eq!(document_count(&index.reader().unwrap()), 0);
}

#[test]
fn system_codes_tell_faults_from_damage() {
    use std::io::{Error, ErrorKind};
    use tantivy::TantivyError;
    use tantivy::directory::error::{LockError, OpenReadError};
    let file = Path::new("a.term");
    let unread = |error| TantivyError::from(OpenReadError::wrap_io_error(error, file.into()));
    for code in [libc::EMFILE, libc::ENFILE, libc::ENOMEM, libc::EACCES] {
        let of_system = || Error::from_raw_os_error(code);
        for error in [unread(of_system()), TantivyError::from(of_system())] {
            let error = anyhow::Error::from(error).context("open index reader");
            assert!(is_passing_fault(&error), "{error:#}");
        }
    }
    let held = TantivyError::LockFailure(LockError::LockBusy, None);
    assert!(is_passing_fault(&held.into()));
    for error in [
        unread(ErrorKind::UnexpectedEof.into()),
        TantivyError::from(Error::new(ErrorKind::InvalidData, "footer")),
        unread(Error::from_raw_os_error(libc::EIO)),
        TantivyError::from(OpenReadError::FileDoesNotExist(file.into())),
    ] {
        assert!(!is_passing_fault(&error.into()));
    }
}

/// `/proc/self/mem` opens as a regular file and refuses its first byte with EIO, as a
/// file with a damaged block does.
#[test]
fn unreadable_index_is_recreated() {
    let dir = stored_index("bs-index-eio");
    let meta = dir.join("meta.json");
    std::fs::remove_file(&meta).unwrap();
    std::os::unix::fs::symlink("/proc/self/mem", &meta).unwrap();
    let index = open_or_create(&dir).unwrap();
    assert_eq!(document_count(&index.reader().unwrap()), 0);
}

/// Found again, a deleted document would cost a commit that drops nothing.
#[test]
fn deleted_document_leaves_the_tree() {
    let base = crate::test_env::scratch_dir("bs-indexed-tree");
    let index = open_content_or_create(&base.join("content")).unwrap();
    let field = content_fields(&index).unwrap().path;
    let mut writer = background_writer(&index).unwrap();
    for path in ["/d/a", "/d/b", "/d/b/c", "/d0"] {
        writer.add_document(tantivy::doc!(field => path)).unwrap();
    }
    writer.commit().unwrap();
    let tree = |path| indexed_tree(&fixed_reader(&index).unwrap().searcher(), field, path).unwrap();
    assert_eq!(tree("/d/b"), ["/d/b", "/d/b/c"]);

    for path in ["/d/b", "/d/b/c"] {
        writer.delete_term(tantivy::Term::from_field_text(field, path));
    }
    writer.commit().unwrap();
    assert!(tree("/d/b").is_empty());
    assert_eq!(tree("/d"), ["/d/a"]);
}
