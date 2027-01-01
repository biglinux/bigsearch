//! Versions recorded together, when a record is refused or the document changes before it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use big_search::history::{HistoryEvent, Reason, SaveOutcome, SharedHistory, VersionBatch};
use rusqlite::Connection;

use super::{heard_save, is_kept, listed_objects, wait_until, with_worker, write_by_replacing};

/// The store undoes the whole transaction, as on a full disk.
const ROLL_BACK_RECORDS: &str = "CREATE TRIGGER refuse BEFORE INSERT ON versions
    BEGIN SELECT RAISE(ROLLBACK, 'disk failure'); END";

/// The copies in the store, by their path under `objects`.
fn stored_copies(home: &Path) -> Vec<PathBuf> {
    let mut copies: Vec<PathBuf> = std::fs::read_dir(home.join("data/big-search/history/objects"))
        .expect("the copies")
        .flat_map(|folder| std::fs::read_dir(folder.expect("folder").path()).expect("folder"))
        .map(|copy| copy.expect("copy").path())
        .collect();
    copies.sort();
    copies
}

fn store_of(home: &Path) -> Connection {
    Connection::open(home.join("data/big-search/history.sqlite")).expect("the store")
}

/// The copies the store has a row for.
fn recorded_copies(home: &Path) -> Vec<PathBuf> {
    let store = store_of(home);
    let mut query = store.prepare("SELECT object FROM versions").expect("query");
    let objects = home.join("data/big-search/history/objects");
    let mut copies: Vec<PathBuf> = query
        .query_map([], |row| row.get::<_, String>(0))
        .expect("versions")
        .map(|object| objects.join(object.expect("object")))
        .collect();
    copies.sort();
    copies
}

fn batch_of<'store>(history: &'store SharedHistory, documents: &[&Path]) -> VersionBatch<'store> {
    let mut batch = VersionBatch::new(history);
    for document in documents {
        assert_eq!(batch.copy(document).expect("copy"), None);
    }
    batch
}

/// The first document has older versions to thin, which its new one replaces.
pub(super) fn refused_version_spares_its_batch(history: &SharedHistory, home: &Path) {
    let [thinned, refused, last] =
        ["um.odt", "dois.odt", "tres.odt"].map(|name| home.join("Documentos").join(name));
    for save in 0..6 {
        write_by_replacing(&thinned, &format!("um {save}"));
        assert!(heard_save(history, &thinned));
    }
    write_by_replacing(&thinned, "um, outra vez");
    std::fs::write(&refused, "dois").expect("write");
    std::fs::write(&last, "tres").expect("write");
    let store = store_of(home);
    store
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON versions WHEN NEW.was_named = 'dois.odt'
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .expect("refuse one version");
    let of_thinned = || {
        let count = "SELECT count(*) FROM versions WHERE was_named = 'um.odt'";
        let rows = store_of(home).query_row(count, [], |row| row.get::<_, i64>(0));
        rows.expect("count")
    };
    let before = of_thinned();
    let outcomes = batch_of(history, &[&thinned, &refused, &last]).record();
    store
        .execute_batch("DROP TRIGGER refuse")
        .expect("accept versions again");
    assert!(matches!(
        outcomes[..],
        [Ok(SaveOutcome::Kept), Err(_), Ok(SaveOutcome::Kept)]
    ));
    assert!(is_kept(history, &thinned) && !is_kept(history, &refused) && is_kept(history, &last));
    assert_eq!(of_thinned(), before, "one in, one out");
    assert_eq!(stored_copies(home), recorded_copies(home));
    assert!(heard_save(history, &refused));
}

pub(super) fn unrecorded_batch_leaves_no_copy(history: &SharedHistory, home: &Path) {
    let document = home.join("Documentos/interrompido.odt");
    std::fs::write(&document, "interrompido").expect("write");
    let before = stored_copies(home);
    let batch = batch_of(history, &[&document]);
    assert_eq!(stored_copies(home).len(), before.len() + 1);
    drop(batch);
    assert_eq!(stored_copies(home), before);
    assert!(heard_save(history, &document));
}

/// The document is forgotten under the name it got during the batch.
pub(super) fn forget_during_a_batch(history: &SharedHistory, home: &Path) {
    let [forgotten, renamed, unseen] = ["esquecido.odt", "escondido.odt", "novo.odt"]
        .map(|name| home.join("Documentos").join(name));
    std::fs::write(&forgotten, "antes").expect("write");
    assert!(heard_save(history, &forgotten));
    write_by_replacing(&forgotten, "segredo");
    std::fs::write(&unseen, "novo").expect("write");
    let batch = batch_of(history, &[&forgotten, &unseen]);
    std::fs::rename(&forgotten, &renamed).expect("rename");
    history.forget(&[&renamed], Some(&renamed)).expect("forget");
    let outcomes = batch.record();
    assert!(matches!(
        outcomes[..],
        [Ok(SaveOutcome::NotKept), Ok(SaveOutcome::Kept)]
    ));
    assert!(listed_objects(history, &forgotten).is_empty());
    assert_eq!(stored_copies(home), recorded_copies(home));
}

pub(super) fn restore_during_a_batch(history: &SharedHistory, home: &Path) {
    let document = home.join("Documentos/restaurado.odt");
    std::fs::write(&document, "primeiro").expect("write");
    let batch = batch_of(history, &[&document]);
    write_by_replacing(&document, "segundo, maior");
    let undo = history
        .save_version(&document, Reason::BeforeRestore)
        .expect("keep the undo");
    assert_eq!(undo, SaveOutcome::Kept);
    let outcomes = batch.record();
    assert!(matches!(outcomes[..], [Ok(SaveOutcome::Kept)]));
    write_by_replacing(&document, "de volta");
    let sizes: Vec<u64> = history
        .versions(&[&document])
        .expect("versions")
        .iter()
        .map(|version| version.size)
        .collect();
    assert_eq!(
        sizes,
        ["segundo, maior".len() as u64, "primeiro".len() as u64]
    );
}

/// Another program holds the database: the batch waits once, not once for each copy,
/// and a document forgotten meanwhile is not tried again.
pub(super) fn locked_store_refuses_the_batch(history: &SharedHistory, home: &Path) {
    let documents: Vec<PathBuf> = (0..8)
        .map(|n| home.join(format!("Documentos/ocupado-{n}.odt")))
        .collect();
    for document in &documents {
        std::fs::write(document, "ocupado").expect("write");
    }
    let paths: Vec<&Path> = documents.iter().map(PathBuf::as_path).collect();
    let before = stored_copies(home);
    let batch = batch_of(history, &paths);
    history
        .forget(&[&documents[0]], Some(&documents[0]))
        .expect("forget");
    let other = store_of(home);
    other.execute_batch("BEGIN IMMEDIATE").expect("lock");
    let start = Instant::now();
    let outcomes: Vec<SaveOutcome> = batch
        .record()
        .into_iter()
        .map(|outcome| outcome.expect("an outcome"))
        .collect();
    assert!(start.elapsed() < Duration::from_secs(4));
    assert_eq!(stored_copies(home), before);
    other.execute_batch("ROLLBACK").expect("unlock");
    assert_eq!(outcomes[0], SaveOutcome::NotKept);
    assert_eq!(outcomes[1..], [SaveOutcome::Busy; 7]);
    assert!(paths.iter().all(|path| heard_save(history, path)));
}

/// More documents than one batch takes.
pub(super) fn worker_tries_unrecorded_again(history: &SharedHistory, home: &Path) {
    let documents: Vec<PathBuf> = (0..18)
        .map(|n| home.join(format!("Documentos/pendente-{n}.odt")))
        .collect();
    let before = stored_copies(home);
    let store = store_of(home);
    store
        .execute_batch(ROLL_BACK_RECORDS)
        .expect("refuse versions");
    let prepared = || {
        let count = "SELECT count(*) FROM files WHERE current_path LIKE '%/pendente-%'";
        let rows = store.query_row(count, [], |row| row.get::<_, i64>(0));
        rows.expect("count")
    };
    with_worker(history, |events| {
        for document in &documents {
            std::fs::write(document, "pendente").expect("write");
            events
                .send(HistoryEvent::Changed(document.clone()))
                .expect("the worker listens");
        }
        wait_until("the first tries", || {
            prepared() == 18 && stored_copies(home) == before
        });
        assert!(!documents.iter().any(|document| is_kept(history, document)));
        store
            .execute_batch("DROP TRIGGER refuse")
            .expect("accept versions again");
        wait_until("the versions", || {
            documents.iter().all(|document| is_kept(history, document))
        });
    });
    assert_eq!(stored_copies(home).len(), before.len() + documents.len());
}

/// Thinning deletes a file before its row, so a store that refuses one row would
/// refuse the others too.
pub(super) fn failed_thinning_stops(history: &SharedHistory, home: &Path) {
    let documents =
        ["fila-1.odt", "fila-2.odt", "fila-3.odt"].map(|name| home.join("Documentos").join(name));
    for document in &documents {
        for save in 0..6 {
            write_by_replacing(document, &format!("fila {save}"));
            assert!(heard_save(history, document));
        }
        write_by_replacing(document, "fila, outra vez");
    }
    let store = store_of(home);
    store
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE DELETE ON versions
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .expect("refuse deletions");
    let paths = documents.each_ref().map(PathBuf::as_path);
    let outcomes = batch_of(history, &paths).record();
    store
        .execute_batch("DROP TRIGGER refuse")
        .expect("accept deletions again");
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, Ok(SaveOutcome::Kept)))
    );
    assert_eq!(recorded_copies(home).len(), stored_copies(home).len() + 1);
}

pub(super) fn refused_undo_says_why(history: &SharedHistory, home: &Path) {
    let document = home.join("Documentos/sem-desfazer.odt");
    std::fs::write(&document, "sem desfazer").expect("write");
    let before = stored_copies(home);
    let store = store_of(home);
    store
        .execute_batch(ROLL_BACK_RECORDS)
        .expect("refuse versions");
    let refused = history
        .save_version(&document, Reason::BeforeRestore)
        .expect_err("no undo was kept");
    store
        .execute_batch("DROP TRIGGER refuse")
        .expect("accept versions again");
    assert!(
        format!("{refused:#}").contains("disk failure"),
        "{refused:#}"
    );
    assert_eq!(stored_copies(home), before);
}
