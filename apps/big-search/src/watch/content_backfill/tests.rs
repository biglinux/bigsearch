use super::*;
use crate::catalogue::{self, NAME_NAMESPACE};
use crate::index::fields;
use crate::test_env::{EnvVarGuard, env_lock, xdg_dirs_in};
use std::path::{Path, PathBuf};

fn backfill_env(base: &Path, batch: &str, cooldown_secs: &str) -> [EnvVarGuard; 5] {
    let [data, config] = xdg_dirs_in(base);
    [
        data,
        config,
        EnvVarGuard::set("BIG_SEARCH_DAEMON_CONTENT_BATCH", batch),
        EnvVarGuard::set("BIG_SEARCH_CONTENT_COOLDOWN_SECS", cooldown_secs),
        EnvVarGuard::unset("BIG_SEARCH_NAMES_ONLY"),
    ]
}

fn catalogue_files(files: &[PathBuf]) {
    let mut catalog =
        catalogue::State::open(&crate::paths::state_db_path(), NAME_NAMESPACE).unwrap();
    for path in files {
        let (mtime, size) = catalogue::meta(path).unwrap();
        catalog.set(path, mtime, size);
    }
    catalog.persist().unwrap();
}

#[test]
fn busy_file_keeps_the_backfill_pending() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-busy");
    let _env = backfill_env(&base, "250", "0");
    let shared = base.join("shared.md");
    std::fs::write(&shared, b"leased body").unwrap();
    catalogue_files(std::slice::from_ref(&shared));
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let status: Arc<DaemonStatus> = Arc::default();
    let unread = || status.pending_content.load(Ordering::Relaxed);
    let mut backfill = ContentBackfill::new(Arc::clone(&status));
    backfill.request();
    let mut writer = None;

    let mut holder = crate::test_env::hold_write_lease(&shared);
    let under_lease = run_content_backfill_batch(&index, &mut writer, &f, &mut backfill);
    let first_wait = backfill.wait_before_batch();
    let still_leased = run_content_backfill_batch(&index, &mut writer, &f, &mut backfill);
    let second_wait = backfill.wait_before_batch();
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(
        !under_lease.unwrap(),
        "a pass that left a file unread is not complete"
    );
    assert!(!still_leased.unwrap());
    assert!(
        second_wait > first_wait,
        "{second_wait:?} after {first_wait:?}"
    );
    assert_eq!(unread(), 1);
    assert!(backfill.should_run_when_idle(false));

    assert!(run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
    assert_eq!(unread(), 0);
    let hits = crate::query::search_content(&index.reader().unwrap(), "leased", 10).unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
fn changed_file_counts_as_unread() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-unread");
    let _env = backfill_env(&base, "1", "0");
    let files = ["a.md", "b.md"].map(|name| base.join(name));
    for path in &files {
        std::fs::write(path, b"note body").unwrap();
    }
    let folder = base.join("folder");
    std::fs::create_dir(&folder).unwrap();
    catalogue_files(&files);
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let status: Arc<DaemonStatus> = Arc::default();
    let unread = || status.pending_content.load(Ordering::Relaxed);
    let mut backfill = ContentBackfill::new(Arc::clone(&status));
    backfill.full = false;
    for path in [&files[0], &files[1], &files[0], &folder] {
        backfill.touch(path);
    }
    assert_eq!(unread(), 2);
    let mut writer = None;
    for left in [1, 0] {
        run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap();
        assert_eq!(unread(), left);
    }
}

#[test]
fn unlisted_changes_count_as_unread() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-unlisted");
    let _env = backfill_env(&base, "1", "0");
    let file = base.join("a.md");
    std::fs::write(&file, b"note body").unwrap();
    catalogue_files(std::slice::from_ref(&file));
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let status: Arc<DaemonStatus> = Arc::default();
    let unread = || status.pending_content.load(Ordering::Relaxed);
    let mut backfill = ContentBackfill::new(Arc::clone(&status));
    backfill.touch(&file);
    backfill.note_changes(catalogue::Changes {
        overflow: true,
        unlisted_texts: 5000,
        ..Default::default()
    });
    assert_eq!(unread(), 5001);
    run_until_done(&index, &mut None, &f, &mut backfill);
    assert_eq!(unread(), 0);
}

#[test]
fn whole_catalogue_pass_begins_at_once() {
    let mut backfill = ContentBackfill::new(Arc::default());
    assert_eq!(backfill.wait_before_batch(), Duration::ZERO);
    backfill.next_batch_at = None;
    assert_ne!(backfill.wait_before_batch(), Duration::ZERO);
    backfill.request_full();
    assert_eq!(backfill.wait_before_batch(), Duration::ZERO);
}

#[test]
fn catalogue_pass_counts_files_ahead() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-ahead");
    let _env = backfill_env(&base, "1", "0");
    let files = ["a.md", "b.md", "c.md", "d.o"].map(|name| base.join(name));
    for path in &files {
        std::fs::write(path, b"note body").unwrap();
    }
    catalogue_files(&files);
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let status: Arc<DaemonStatus> = Arc::default();
    let mut backfill = ContentBackfill::new(Arc::clone(&status));
    backfill.request();
    let mut writer = None;
    let left = [(); 3].map(|()| {
        run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap();
        status.pending_content.load(Ordering::Relaxed)
    });
    assert_eq!(left, [2, 1, 0]);
}

#[test]
fn only_quick_batches_grow() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-fit");
    let _env = backfill_env(&base, "250", "0");
    let mut backfill = ContentBackfill::new(Arc::default());
    let mut limit_after = |ahead, millis| {
        backfill.pass_ahead = ahead;
        backfill.fit_batch(Duration::from_millis(millis));
        backfill.batch_limit
    };
    assert_eq!(limit_after(5000, 200), 500);
    assert_eq!(limit_after(5000, 1500), 500);
    assert_eq!(limit_after(5000, 200), 1000);
    assert_eq!(limit_after(5000, 200), 1000);
    assert_eq!(limit_after(5000, 2500), 250, "a slow batch");
    assert_eq!(limit_after(1000, 200), 250, "a short pass");
}

#[test]
fn early_deferral_keeps_pass_pending() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-deferred");
    let _env = backfill_env(&base, "1", "3600");
    let files = ["a.md", "b.md", "c.md"].map(|name| base.join(name));
    for path in &files {
        std::fs::write(path, b"note body").unwrap();
    }
    // `a.md` was just edited; `b.md` and `c.md` are old and fill one batch each.
    let long_ago = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    for path in &files[1..] {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
    }
    catalogue_files(&files);
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let status: Arc<DaemonStatus> = Arc::default();
    let unread = || status.pending_content.load(Ordering::Relaxed);
    let mut backfill = ContentBackfill::new(Arc::clone(&status));
    backfill.request();
    let mut writer = None;

    assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
    assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
    assert_eq!(unread(), 1);
    assert!(backfill.should_run_when_idle(false));
}

/// A file being edited must not make every change cost the whole catalogue.
#[test]
fn deferred_catalogue_pass_retries_its_files() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-retry-listed");
    let _env = backfill_env(&base, "250", "3600");
    let edited = base.join("edited.md");
    let settled = base.join("settled.md");
    std::fs::write(&edited, b"draft body").unwrap();
    std::fs::write(&settled, b"final body").unwrap();
    let long_ago = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::options()
        .write(true)
        .open(&settled)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    catalogue_files(&[edited.clone(), settled]);
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let mut backfill = ContentBackfill::new(Arc::default());
    backfill.request();
    let mut writer = None;

    assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
    assert!(backfill.pass.is_none(), "the pass did not end");
    assert!(!backfill.full, "the retry compares the whole catalogue");
    assert_eq!(
        backfill.changed,
        BTreeSet::from([edited.to_string_lossy().into_owned()])
    );
    assert_eq!(content_hits(&index, "final"), 1);

    // The retry lists: a catalogue entry nobody reported stays unread.
    let unreported = base.join("unreported.md");
    std::fs::write(&unreported, b"silent body").unwrap();
    catalogue_files(std::slice::from_ref(&unreported));
    backfill.warm();
    run_until_done(&index, &mut writer, &f, &mut backfill);
    assert_eq!(content_hits(&index, "draft"), 1);
    assert_eq!(content_hits(&index, "silent"), 0);
}

/// Otherwise a file kept inside the cooldown would grow the list forever.
#[test]
fn listed_pass_retries_only_unread() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-listed-unread");
    let _env = backfill_env(&base, "250", "3600");
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let mut backfill = ContentBackfill::new(Arc::default());
    let mut writer = None;
    run_until_done(&index, &mut writer, &f, &mut backfill);

    let edited = base.join("edited.md");
    let settled = base.join("settled.md");
    std::fs::write(&edited, b"draft body").unwrap();
    std::fs::write(&settled, b"final body").unwrap();
    let long_ago = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::options()
        .write(true)
        .open(&settled)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    catalogue_files(&[edited.clone(), settled.clone()]);
    backfill.touch(&edited);
    backfill.touch(&settled);
    assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());

    assert!(backfill.pass.is_none(), "the pass did not end");
    assert_eq!(content_hits(&index, "final"), 1);
    assert_eq!(
        backfill.changed,
        BTreeSet::from([edited.to_string_lossy().into_owned()])
    );
}

#[test]
fn too_many_unread_retries_whole_catalogue() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-unread-overflow");
    let _env = backfill_env(&base, "250", "3600");
    let files: Vec<PathBuf> = (0..=MAX_LISTED)
        .map(|n| base.join(format!("{n}.md")))
        .collect();
    for path in &files {
        std::fs::write(path, b"x").unwrap();
    }
    catalogue_files(&files);
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let mut backfill = ContentBackfill::new(Arc::default());
    let mut writer = None;
    assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
    assert!(backfill.pass.is_some(), "one batch held every file");
    while backfill.pass.is_some() {
        assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut backfill).unwrap());
    }

    assert!(backfill.full, "the retry lists more than MAX_LISTED files");
    assert!(backfill.changed.is_empty());
    assert!(!backfill.deletion_seen, "no deletion went unlisted");
}

fn run_until_done(
    index: &Index,
    writer: &mut Option<IndexWriter>,
    f: &ContentFields,
    backfill: &mut ContentBackfill,
) {
    while !run_content_backfill_batch(index, writer, f, backfill).unwrap() {}
}

fn name_state() -> catalogue::State {
    catalogue::State::open(&crate::paths::state_db_path(), NAME_NAMESPACE).unwrap()
}

fn content_hits(index: &Index, word: &str) -> usize {
    crate::query::search_content(&index.reader().unwrap(), word, 10)
        .unwrap()
        .len()
}

/// A catalogue entry nobody reported proves that no pass compares the whole
/// catalogue.
#[test]
fn reported_changes_only_are_read() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-listed");
    let _env = backfill_env(&base, "250", "0");
    let first = base.join("first.md");
    let second = base.join("second.md");
    std::fs::write(&first, b"alpha body").unwrap();
    std::fs::write(&second, b"beta body").unwrap();
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let mut backfill = ContentBackfill::new(Arc::default());
    let mut writer = None;
    run_until_done(&index, &mut writer, &f, &mut backfill);

    catalogue_files(&[first.clone(), second]);
    let mut state = name_state();
    state.set(&first, 1, 1);
    state.persist().unwrap();
    backfill.note_changes(state.take_changes());
    run_until_done(&index, &mut writer, &f, &mut backfill);

    assert_eq!(content_hits(&index, "alpha"), 1);
    assert_eq!(content_hits(&index, "beta"), 0);
    assert!(!backfill.full);
}

/// A file removed and written again before the pass is listed as gone and as set.
#[test]
fn listed_deletion_drops_the_document() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-gone");
    let _env = backfill_env(&base, "250", "0");
    let gone = base.join("gone.md");
    let back = base.join("back.md");
    std::fs::write(&gone, b"vanished body").unwrap();
    std::fs::write(&back, b"returned body").unwrap();
    catalogue_files(&[gone.clone(), back.clone()]);
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let mut backfill = ContentBackfill::new(Arc::default());
    let mut writer = None;
    run_until_done(&index, &mut writer, &f, &mut backfill);
    assert_eq!(content_hits(&index, "vanished"), 1);

    // One take after two persists: both removed, then `back` written again.
    let mut state = name_state();
    state.remove(&gone);
    state.remove(&back);
    state.persist().unwrap();
    std::fs::write(&back, b"returned again body").unwrap();
    let (mtime, size) = catalogue::meta(&back).unwrap();
    state.set(&back, mtime, size);
    state.persist().unwrap();
    backfill.note_changes(state.take_changes());
    assert!(!backfill.deletion_seen && !backfill.full);
    run_until_done(&index, &mut writer, &f, &mut backfill);

    assert_eq!(content_hits(&index, "vanished"), 0);
    assert_eq!(content_hits(&index, "again"), 1);
}

/// `deletion_seen` asks for the comparison of every content row with the catalogue.
#[test]
fn deleted_folder_drops_only_its_documents() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-gone-folder");
    let _env = backfill_env(&base, "250", "0");
    let folder = base.join("notes");
    std::fs::create_dir(&folder).unwrap();
    std::fs::create_dir(base.join("notes-kept")).unwrap();
    let held = [folder.join("a.md"), folder.join("b.md")];
    let sibling = base.join("notes-kept/c.md");
    for path in held.iter().chain([&sibling]) {
        std::fs::write(path, b"shared body").unwrap();
    }
    catalogue_files(&[held.as_slice(), std::slice::from_ref(&sibling)].concat());
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let mut backfill = ContentBackfill::new(Arc::default());
    let mut writer = None;
    run_until_done(&index, &mut writer, &f, &mut backfill);
    assert_eq!(content_hits(&index, "shared"), 3);

    // A new folder takes the name before the pass: its path is listed as set.
    for replaced in [true, false] {
        let mut state = name_state();
        state.remove_tree(&folder);
        if replaced {
            state.set(&folder, 1, 0);
            state.set(&held[1], 1, 1);
        }
        state.persist().unwrap();
        backfill.note_changes(state.take_changes());
        assert!(!backfill.deletion_seen && !backfill.full);
        run_until_done(&index, &mut writer, &f, &mut backfill);
        assert_eq!(content_hits(&index, "shared"), if replaced { 2 } else { 1 });
    }
}

/// One file leaves before it is read, the other held no text.
#[test]
fn deletion_without_text_commits_nothing() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-gone-unread");
    let _env = backfill_env(&base, "250", "0");
    let (brief, tool) = (base.join("brief.md"), base.join("tool.o"));
    std::fs::write(&tool, b"object").unwrap();
    catalogue_files(std::slice::from_ref(&tool));
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let mut backfill = ContentBackfill::new(Arc::default());
    run_until_done(&index, &mut None, &f, &mut backfill);
    let has_row = || {
        let rows = catalogue::State::open(&crate::paths::state_db_path(), CONTENT_NAMESPACE);
        rows.unwrap().contains(&tool).unwrap()
    };
    assert!(has_row());
    let before = index.load_metas().unwrap().opstamp;

    let mut state = name_state();
    state.set(&brief, 1, 1);
    state.persist().unwrap();
    state.remove(&brief);
    state.remove(&tool);
    state.persist().unwrap();
    backfill.note_changes(state.take_changes());
    run_until_done(&index, &mut None, &f, &mut backfill);

    assert!(!has_row());
    assert_eq!(index.load_metas().unwrap().opstamp, before);
}

/// A batch that failed after its commit left the document and no row.
#[test]
fn document_without_a_row_is_dropped() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-gone-rowless");
    let _env = backfill_env(&base, "250", "0");
    let gone = base.join("gone.md");
    std::fs::write(&gone, b"vanished body").unwrap();
    catalogue_files(std::slice::from_ref(&gone));
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let mut backfill = ContentBackfill::new(Arc::default());
    let mut writer = None;
    run_until_done(&index, &mut writer, &f, &mut backfill);
    let mut rows =
        catalogue::State::open(&crate::paths::state_db_path(), CONTENT_NAMESPACE).unwrap();
    rows.remove(&gone);
    rows.persist().unwrap();
    backfill.retry_after_failure();

    let mut state = name_state();
    state.remove(&gone);
    state.persist().unwrap();
    backfill.note_changes(state.take_changes());
    run_until_done(&index, &mut writer, &f, &mut backfill);

    assert_eq!(content_hits(&index, "vanished"), 0);
}

/// More rows than a listed prune takes leave first, by the comparison of all rows.
#[test]
fn rowless_document_outlasts_large_deletion() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-gone-many");
    let _env = backfill_env(&base, "250", "0");
    let gone = base.join("gone.md");
    std::fs::write(&gone, b"vanished body").unwrap();
    catalogue_files(std::slice::from_ref(&gone));
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let mut backfill = ContentBackfill::new(Arc::default());
    let mut writer = None;
    run_until_done(&index, &mut writer, &f, &mut backfill);
    let folder = base.join("folder");
    let mut names = name_state();
    let mut rows =
        catalogue::State::open(&crate::paths::state_db_path(), CONTENT_NAMESPACE).unwrap();
    rows.remove(&gone);
    for n in 0..=MAX_LISTED {
        rows.set(&folder.join(format!("{n}.txt")), 1, 1);
    }
    rows.persist().unwrap();

    std::fs::remove_file(&gone).unwrap();
    names.remove(&gone);
    names.persist().unwrap();
    backfill.note_changes(names.take_changes());
    backfill.gone.insert(folder.to_str().unwrap().to_owned());
    run_until_done(&index, &mut writer, &f, &mut backfill);

    assert_eq!(content_hits(&index, "vanished"), 0);
    assert!(
        rows.tree_missing_from(NAME_NAMESPACE, folder.to_str().unwrap(), 1)
            .unwrap()
            .is_empty()
    );
}

/// A daemon killed between a batch's documents and its rows reads the files again, but
/// one may be deleted before the pass reaches it.
#[test]
fn deletion_ahead_of_repair_is_dropped() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-gone-unrepaired");
    let _env = backfill_env(&base, "1", "0");
    let folder = base.join("folder");
    std::fs::create_dir(&folder).unwrap();
    let files = [base.join("a.md"), base.join("b.md"), folder.join("c.md")];
    std::fs::write(&files[0], b"remaining body").unwrap();
    std::fs::write(&files[1], b"vanished body").unwrap();
    std::fs::write(&files[2], b"vanished body").unwrap();
    catalogue_files(&files);
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let mut writer = None;
    run_until_done(
        &index,
        &mut writer,
        &f,
        &mut ContentBackfill::new(Arc::default()),
    );
    let mut rows =
        catalogue::State::open(&crate::paths::state_db_path(), CONTENT_NAMESPACE).unwrap();
    for file in &files {
        rows.remove(file);
    }
    rows.persist().unwrap();

    let mut restarted = ContentBackfill::new(Arc::default());
    assert!(!run_content_backfill_batch(&index, &mut writer, &f, &mut restarted).unwrap());
    std::fs::remove_file(&files[1]).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    let mut state = name_state();
    state.remove(&files[1]);
    state.remove_tree(&folder);
    state.persist().unwrap();
    restarted.note_changes(state.take_changes());
    run_until_done(&index, &mut writer, &f, &mut restarted);

    assert_eq!(content_hits(&index, "vanished"), 0);
    assert_eq!(content_hits(&index, "remaining"), 1);
}

/// Too many new files to list say nothing about deletions, which stay listed.
#[test]
fn overflow_scans_after_deletions() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-overflow");
    let _env = backfill_env(&base, "250", "0");
    let mut state = name_state();
    state.set(&base.join("old.md"), 1, 1);
    state.persist().unwrap();
    state.take_changes();
    for deletes in [false, true] {
        let mut backfill = ContentBackfill::new(Arc::default());
        backfill.deletion_seen = false;
        backfill.full = false;
        for n in 0..=MAX_LISTED {
            state.set(&base.join(format!("{n}.txt")), 1, 1);
        }
        if deletes {
            state.remove(&base.join("old.md"));
        }
        state.persist().unwrap();
        backfill.note_changes(state.take_changes());
        assert!(backfill.full);
        assert_eq!(backfill.deletion_seen, deletes);
    }
}

#[test]
fn failed_batch_is_read_again() {
    let _lock = env_lock();
    let base = crate::test_env::scratch_dir("bs-backfill-retry");
    let _env = backfill_env(&base, "1", "0");
    let first = base.join("a.md");
    let second = base.join("b.md");
    std::fs::write(&first, b"earlier body").unwrap();
    std::fs::write(&second, b"later body").unwrap();
    catalogue_files(&[first, second]);
    let index = crate::index::open_content_or_create(&crate::paths::content_index_dir()).unwrap();
    let f = crate::index::content_fields(&index).unwrap();
    let mut backfill = ContentBackfill::new(Arc::default());
    let mut writer = None;
    // The batch is taken, then its read fails before a file is indexed.
    assert_eq!(next_batch(&mut backfill).unwrap().files.len(), 1);
    backfill.retry_after_failure();
    run_until_done(&index, &mut writer, &f, &mut backfill);

    assert_eq!(content_hits(&index, "earlier"), 1);
    assert_eq!(content_hits(&index, "later"), 1);
}

#[test]
fn repeated_warm_keeps_the_deadline() {
    let mut backfill = ContentBackfill::new(Arc::default());
    backfill.request();
    backfill.next_batch_at = None;
    backfill.warm();
    let first = backfill.wait_before_batch();
    std::thread::sleep(Duration::from_millis(20));
    backfill.warm();
    assert!(backfill.wait_before_batch() < first);
}

fn commit_name(writer: &mut IndexWriter, f: &crate::index::Fields, n: usize) {
    let path = std::path::PathBuf::from(format!("/docs/{n}.md"));
    crate::scan::add_name_only(writer, f, &path, None).unwrap();
    writer.commit().unwrap();
}

/// The documents of each segment, fewest first.
fn segment_sizes(index: &Index) -> Vec<u32> {
    let mut sizes: Vec<u32> = index
        .searchable_segment_metas()
        .unwrap()
        .iter()
        .map(|meta| meta.max_doc())
        .collect();
    sizes.sort_unstable();
    sizes
}

fn compact(index: &Index, writer: IndexWriter) {
    let mut writer = Some(writer);
    compact_when_worth_it(index, &mut writer, "test").unwrap();
    close_index_writer(&mut writer).unwrap();
}

#[test]
fn compaction_merges_into_one_segment() {
    let dir = crate::test_env::scratch_dir("bs-compact");
    let index = crate::index::open_or_create(&dir).unwrap();
    let f = fields(&index).unwrap();
    let mut writer = crate::index::background_writer(&index).unwrap();
    for n in 0..4 {
        commit_name(&mut writer, &f, n);
    }
    assert_eq!(segment_sizes(&index), [1, 1, 1, 1]);
    compact(&index, writer);
    assert_eq!(segment_sizes(&index), [4]);

    let before = index.searchable_segment_ids().unwrap();
    compact(&index, crate::index::background_writer(&index).unwrap());
    assert_eq!(index.searchable_segment_ids().unwrap(), before);
}

/// Under a tenth of the documents changed, which is not worth a merge of them all.
#[test]
fn small_segments_joined_at_threshold() {
    let dir = crate::test_env::scratch_dir("bs-join-segments");
    let index = crate::index::open_or_create(&dir).unwrap();
    let f = fields(&index).unwrap();
    let mut writer = crate::index::background_writer(&index).unwrap();
    for n in 0..200 {
        let path = std::path::PathBuf::from(format!("/docs/{n}.md"));
        crate::scan::add_name_only(&writer, &f, &path, None).unwrap();
    }
    writer.commit().unwrap();
    for n in 200..200 + JOIN_SEGMENTS - 2 {
        commit_name(&mut writer, &f, n);
    }
    compact(&index, writer);
    assert_eq!(segment_sizes(&index), [1, 1, 1, 200]);

    let mut writer = crate::index::background_writer(&index).unwrap();
    commit_name(&mut writer, &f, 300);
    compact(&index, writer);
    assert_eq!(segment_sizes(&index), [4, 200]);
}
