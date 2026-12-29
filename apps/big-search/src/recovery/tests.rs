use super::*;
use crate::index::{bulk_writer, document_count, fields, open_or_create};
use std::path::Path;

#[test]
fn surplus_allows_small_drift() {
    assert!(!has_surplus(0, 0));
    assert!(has_surplus(1, 0));
    assert!(!has_surplus(120_000, 100_000));
    assert!(has_surplus(120_001, 100_000));
}

#[test]
fn missing_names_added_back() {
    let dir = crate::test_env::scratch_dir("bs-index-repair");

    let index = open_or_create(&dir.join("idx")).unwrap();
    let f = fields(&index).unwrap();
    let mut writer = bulk_writer(&index).unwrap();
    crate::scan::add_name_only(&writer, &f, Path::new("/catalog/keep-alpha.txt"), None).unwrap();
    writer.commit().unwrap();
    drop(writer);

    let mut state =
        State::open(&dir.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();
    state.set(Path::new("/catalog/keep-alpha.txt"), 10, 1);
    state.set(Path::new("/catalog/missing-beta.txt"), 20, 2);
    state.set(Path::new("/catalog/missing-gamma.txt"), 30, 3);
    state.persist().unwrap();
    let mut state =
        State::open(&dir.join("state.sqlite"), crate::catalogue::NAME_NAMESPACE).unwrap();

    add_missing_names(&index, &mut state).unwrap();
    assert_eq!(document_count(&index.reader().unwrap()), 3);
    assert_eq!(
        crate::query::search(
            &index.reader().unwrap(),
            "alpha",
            &big_indexd_client::Filter::default(),
            10
        )
        .unwrap()[0]
            .path,
        "/catalog/keep-alpha.txt"
    );
}
