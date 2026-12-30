//! The content pass: a small pool of throttled workers reads the documents the
//! catalogue holds and the content index does not, and a single writer applies the
//! results.
//!
//! It selects the files, batches them and records which are done. What a document says
//! belongs to `extract` and `meta`; when a pass runs, to `watch`.
use crate::catalogue::StaleEntry;
use crate::index::{ContentFields, content_fields};
use crate::regular_file::{self, OnLease, Unopened};
use crate::{catalogue, extract, throttle};
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tantivy::indexer::UserOperation;
use tantivy::{Index, IndexWriter, TantivyDocument};

pub(crate) struct PendingContentBatch {
    pub files: Vec<PathBuf>,
    pub has_more: bool,
    /// Files that changed less than the cooldown ago. They are retried after
    /// `retry_in`, or at once when a content search warms the backfill.
    pub deferred: Vec<PathBuf>,
    /// Time until the earliest deferred file leaves its cooldown.
    pub retry_in: Option<Duration>,
    /// Catalogue entries with nothing to extract, for [`record_skipped_candidates`]:
    /// without a row, every pass would list them again.
    pub non_candidates: Vec<StaleEntry>,
}

impl PendingContentBatch {
    fn empty() -> Self {
        Self {
            files: Vec::new(),
            has_more: false,
            deferred: Vec::new(),
            retry_in: None,
            non_candidates: Vec::new(),
        }
    }
}

/// Most entries a batch passes over without reading them, for the memory of a pass over
/// a catalogue of files that hold no text or were just written.
const PASSED_OVER_BATCH: usize = 4096;

/// Gives entries with nothing to extract a content row, which takes them out of the
/// pending join. After a change of the indexing policy, only `big-search rebuild`
/// clears these rows. The document of an entry that held text before, as a file that a
/// link or a folder has replaced, is deleted first, with the writer `open_writer` gives.
pub(crate) fn record_skipped_candidates<'w>(
    index: &Index,
    open_writer: impl FnOnce() -> Result<&'w mut IndexWriter>,
    entries: &[StaleEntry],
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    if entries.iter().any(|entry| entry.done.is_some()) {
        let path_field = content_fields(index)?.path;
        let searcher = crate::index::fixed_reader(index)?.searcher();
        let mut replaced = Vec::new();
        for entry in entries.iter().filter(|entry| entry.done.is_some()) {
            let term = crate::scan::path_term(path_field, &entry.path);
            if searcher.doc_freq(&term)? > 0 {
                replaced.push(term);
            }
        }
        if !replaced.is_empty() {
            let writer = open_writer()?;
            for term in replaced {
                writer.delete_term(term);
            }
            writer.commit().context("commit replaced content prune")?;
        }
    }
    let mut content_state = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    )?;
    for entry in entries {
        content_state.set(&entry.path, entry.mtime, entry.size);
    }
    content_state.persist()
}

/// The last catalogue path a pass has considered; `None` before it starts and after it
/// ends.
pub(crate) type CatalogCursor = Option<String>;

/// Deletes the documents whose path the name catalogue does not have, and returns how
/// many went: those [`clear_content_state`] left without the row
/// [`prune_orphaned_content`] finds a document by. It walks every live document, so it
/// is a repair at the start.
pub fn prune_unreferenced_content_docs(index: &Index) -> Result<usize> {
    let index_dir = crate::paths::content_index_dir();
    if crate::index::is_unreferenced_pruned(&index_dir) {
        return Ok(0); // no content row was cleared since the last sweep
    }
    let catalog = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::NAME_NAMESPACE,
    )?;
    let mut doomed: Vec<PathBuf> = Vec::new();
    crate::index::for_each_indexed_path(index, |path| {
        if !catalog.contains(path)? {
            doomed.push(path.to_path_buf());
        }
        Ok(())
    })?;
    if doomed.is_empty() {
        crate::index::mark_unreferenced_pruned(&index_dir)?;
        return Ok(0);
    }
    let f = content_fields(index)?;
    let mut writer = crate::index::background_writer(index)?;
    for path in &doomed {
        writer.delete_term(crate::scan::path_term(f.path, path));
    }
    writer
        .commit()
        .context("commit unreferenced content prune")?;
    // Only after the commit: a crash before it leaves the documents in place, and the
    // next start must still look for them.
    crate::index::mark_unreferenced_pruned(&index_dir)?;
    Ok(doomed.len())
}

/// Rows read at a time, so the orphan set is never held whole.
const ORPHAN_PRUNE_BATCH: usize = 2048;
/// Limit of the prune inside a content pass, so the loss of a large tree does not block
/// the watcher. The prune at a start has none.
pub(crate) const ORPHAN_PRUNE_STEADY_LIMIT: usize = 8192;

/// Drops the content documents and rows of paths missing from the catalogue, at most
/// `limit`; returns how many went and whether more remain. A document goes before its
/// row: a crash in between leaves a row that the next run deletes again, and the
/// reverse order a document that answers searches until a rebuild.
pub fn prune_orphaned_content(index: &Index, limit: usize) -> Result<(usize, bool)> {
    const FLUSH_EVERY: usize = 16 * ORPHAN_PRUNE_BATCH;

    let mut content_state = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    )?;
    let f = content_fields(index)?;
    let mut writer: Option<IndexWriter> = None;
    let mut cursor: Option<String> = None;
    let mut removed = 0usize;
    let mut since_flush = 0usize;
    let mut more = false;

    while removed < limit {
        let want = ORPHAN_PRUNE_BATCH.min(limit - removed);
        let orphans =
            content_state.paths_missing_from(catalogue::NAME_NAMESPACE, cursor.as_deref(), want)?;
        if orphans.is_empty() {
            break;
        }
        let batch = orphans.len();
        cursor = orphans.last().map(|p| p.to_string_lossy().into_owned());
        let active = match writer.as_mut() {
            Some(active) => active,
            None => writer.insert(crate::index::background_writer(index)?),
        };
        for path in &orphans {
            active.delete_term(crate::scan::path_term(f.path, path));
            content_state.remove(path);
        }
        removed += batch;
        since_flush += batch;
        if since_flush >= FLUSH_EVERY {
            active.commit().context("commit orphan content prune")?;
            content_state.persist()?;
            since_flush = 0;
        }
        if batch < want {
            break; // the last orphan is in this batch
        }
        more = removed >= limit;
    }

    if let Some(mut writer) = writer {
        writer.commit().context("commit orphan content prune")?;
    }
    content_state.persist()?;
    Ok((removed, more))
}

const CATALOG_PATH_BATCH: usize = 2048;
const DEFAULT_CATALOG_CONTENT_BATCH: usize = 1000;

/// Two workers, or one on a machine with little memory or at most two logical CPUs.
pub(crate) fn default_workers() -> usize {
    let cores = std::thread::available_parallelism()
        .map(std::num::NonZero::get)
        .unwrap_or(1);
    let requested = std::env::var("BIG_SEARCH_CONTENT_WORKERS").ok();
    pool_width(
        cores,
        crate::settings::low_memory_machine(),
        requested.as_deref(),
    )
}

fn pool_width(cores: usize, low_memory: bool, requested: Option<&str>) -> usize {
    let default = if low_memory || cores <= 2 { 1 } else { 2 };
    requested
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|workers| *workers > 0)
        .unwrap_or(default)
        .min(4)
}

fn content_channel_capacity() -> usize {
    if crate::settings::low_memory_machine() {
        2
    } else {
        4
    }
}

/// Reads every pending document for `reindex`, streaming the catalogue in batches.
/// Nothing merges until the pass ends in one segment
/// ([`crate::index::merge_into_one_segment`]).
pub fn index_pending_catalog(index: &Index) -> Result<u64> {
    if !crate::settings::content_index_enabled() {
        return Ok(0);
    }
    let f = content_fields(index)?;
    let mut writer = crate::index::background_writer(index).context("content writer")?;
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let pass = index_catalog_batches(&mut writer, &f);
    // A failed pass has committed its first batches: merging them saves the
    // service's queries one segment per batch.
    let merged = crate::index::merge_into_one_segment(writer).context("merge the content index");
    let indexed = pass?;
    merged?;
    Ok(indexed)
}

fn index_catalog_batches(writer: &mut IndexWriter, f: &ContentFields) -> Result<u64> {
    let mut indexed_total = 0u64;
    let mut cursor: CatalogCursor = None;
    loop {
        // An explicit reindex bypasses the edit cooldown.
        let (batch, next_cursor) =
            pending_catalog_batch_after(cursor, catalog_content_batch_limit(), Duration::ZERO)?;
        cursor = next_cursor;
        let index = writer.index().clone();
        record_skipped_candidates(&index, || Ok(&mut *writer), &batch.non_candidates)?;
        if batch.files.is_empty() {
            if batch.has_more {
                continue; // the batch held only entries with nothing to extract
            }
            break;
        }
        let read = index_content(writer, f, batch.files)?;
        indexed_total = indexed_total.saturating_add(read.indexed);
        if !batch.has_more {
            break;
        }
    }
    Ok(indexed_total)
}

pub(crate) struct BatchRead {
    pub(crate) indexed: u64,
    /// Files another process held, or read while descriptors or memory were short. They
    /// get no content row, so a later pass reads them.
    pub(crate) busy: Vec<PathBuf>,
}

pub(crate) fn index_content(
    writer: &mut IndexWriter,
    f: &ContentFields,
    files: Vec<PathBuf>,
) -> Result<BatchRead> {
    let mut content_state = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    )?;
    let queue = Arc::new(Mutex::new(files.into_iter()));
    // Bounded: workers block when the writer falls behind, so extracted bodies never
    // pile up in memory.
    let (tx, rx) = mpsc::sync_channel::<ContentResult>(content_channel_capacity());
    let mut workers = Vec::new();
    for _ in 0..default_workers() {
        let queue = queue.clone();
        let tx = tx.clone();
        workers.push(std::thread::spawn(move || {
            run_extraction_worker(&queue, &tx)
        }));
    }
    drop(tx); // the channel closes once every worker ends

    let indexed = write_content_results(writer, f, rx, &mut content_state)?;
    let mut busy = Vec::new();
    for w in workers {
        // A worker that panicked outside `extract_body` loses its list with the file it
        // was reading.
        busy.extend(w.join().unwrap_or_default());
    }
    content_state.persist()?;
    Ok(BatchRead { indexed, busy })
}

/// Drains the queue, sending one result per file it could read, and returns the files
/// it found busy. A file whose disk fails or goes away is in neither: it keeps its text
/// and gets no row, so it waits for a pass over the whole catalogue instead of waking a
/// failing disk.
fn run_extraction_worker(
    queue: &Mutex<std::vec::IntoIter<PathBuf>>,
    tx: &mpsc::SyncSender<ContentResult>,
) -> Vec<PathBuf> {
    throttle::lower_priority();
    let mut busy = Vec::new();
    loop {
        let next = {
            let mut q = queue.lock().expect("queue lock");
            q.next()
        };
        let Some(path) = next else { break };
        throttle::yield_for_pressure();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let (mtime, size) = catalogue::meta_pair(&metadata);
        let mut forbidden = false;
        // Only a regular file is read: a link would duplicate its target's body. While
        // the descriptor is open no other process can take a write lease, so no reader
        // below finds the file busy.
        let read = match regular_file::open_with(&path, libc::O_NOFOLLOW, OnLease::Fail) {
            Ok(_lease_bar) => regular_file::unless_faulted(|| extract_body(&path)),
            Err(Unopened::NotAFile) => Ok(None),
            Err(Unopened::Forbidden) => {
                forbidden = true;
                Ok(None)
            }
            Err(unread @ (Unopened::Unreadable | Unopened::Busy)) => Err(unread),
        };
        let body = match read {
            Ok(body) => body,
            Err(Unopened::Busy) => {
                busy.push(path);
                continue;
            }
            Err(Unopened::Unreadable | Unopened::Forbidden | Unopened::NotAFile) => continue,
        };
        let sent = tx.send(ContentResult {
            path,
            mtime,
            size,
            body,
            forbidden,
        });
        if sent.is_err() {
            break; // the writer failed and takes no more
        }
    }
    busy
}

/// The file's text and media metadata, as the policy of its source asks.
fn extract_body(path: &Path) -> Option<String> {
    let (do_content, do_metadata) = crate::sources::policy_for(path);
    // A parser that panics on an untrusted file costs that file its body, not the
    // worker and its queue. The file still gets its row, so it waits until it changes.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // The metadata is appended to the text: joining the two would copy a body of
        // tens of megabytes.
        let mut body = do_content.then(|| extract::content(path)).flatten();
        if do_metadata && let Some(meta) = crate::meta::metadata_text(path) {
            match &mut body {
                Some(text) => {
                    text.push('\n');
                    text.push_str(&meta);
                }
                None => body = Some(meta),
            }
        }
        body
    }))
    .unwrap_or_else(|_| {
        log::warn!("content extraction panicked on {}", path.display());
        None
    })
}

/// Returns how many bodies were indexed.
fn write_content_results(
    writer: &mut IndexWriter,
    f: &ContentFields,
    rx: mpsc::Receiver<ContentResult>,
    content_state: &mut catalogue::State,
) -> Result<u64> {
    // The caller persists the rows after this commit: a row persisted first would mark
    // as done a file that a crash leaves unindexed.
    let mut indexed = 0u64;
    let mut uncommitted = false;
    // The index as this call found it, opened for the first file without text.
    let mut found: Option<tantivy::Searcher> = None;
    for result in rx {
        if let Some(body) = result.body {
            upsert_with_body(writer, f, &result.path, &body)?;
            indexed += 1;
            uncommitted = true;
        } else if !result.forbidden {
            // The text it had must not answer for it. A commit is spared when it had
            // none.
            let term = crate::scan::path_term(f.path, &result.path);
            if !uncommitted {
                let searcher = match &found {
                    Some(searcher) => searcher,
                    None => found.insert(crate::index::fixed_reader(writer.index())?.searcher()),
                };
                uncommitted = searcher.doc_freq(&term)? > 0;
            }
            writer.delete_term(term);
        }
        content_state.set(&result.path, result.mtime, result.size);
    }
    if uncommitted {
        writer.commit().context("commit content")?;
    }
    Ok(indexed)
}

/// One batch of pending documents after `cursor`, and the cursor of the next call,
/// `None` once the catalogue ends. One indexed join of the two namespaces selects them,
/// with no `stat` and no query per file. Files whose recorded mtime is younger than
/// `min_change_age` are deferred; `Duration::ZERO` bypasses that cooldown.
pub(crate) fn pending_catalog_batch_after(
    cursor: CatalogCursor,
    limit: usize,
    min_change_age: Duration,
) -> Result<(PendingContentBatch, CatalogCursor)> {
    if !crate::settings::content_index_enabled() {
        return Ok((PendingContentBatch::empty(), None));
    }
    let catalog_state = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::NAME_NAMESPACE,
    )?;
    pending_catalog_batch_with_byte_limit(
        &catalog_state,
        cursor,
        limit,
        daemon_batch_byte_limit(),
        min_change_age,
    )
}

/// [`pending_catalog_batch_after`] over `paths` alone, so its cost follows the list and
/// not the catalogue. `cursor` is the last listed path handled.
pub(crate) fn pending_listed_batch(
    paths: &BTreeSet<String>,
    cursor: CatalogCursor,
    limit: usize,
    min_change_age: Duration,
) -> Result<(PendingContentBatch, CatalogCursor)> {
    if !crate::settings::content_index_enabled() || limit == 0 {
        return Ok((PendingContentBatch::empty(), None));
    }
    let db_path = crate::paths::state_db_path();
    let catalog_state = catalogue::State::open(&db_path, crate::catalogue::NAME_NAMESPACE)?;
    let content_state = catalogue::State::open(&db_path, crate::catalogue::CONTENT_NAMESPACE)?;
    let mut selection =
        CatalogSelection::new(limit, daemon_batch_byte_limit(), cursor, min_change_age);
    let start = selection
        .after
        .clone()
        .map_or(Bound::Unbounded, Bound::Excluded);
    for path_key in paths.range::<String, _>((start, Bound::Unbounded)) {
        let path = Path::new(path_key);
        let Some((mtime, size)) = catalog_state.recorded(path)? else {
            continue;
        };
        let done = content_state.recorded(path)?;
        if done == Some((mtime, size)) {
            continue;
        }
        let path = path.to_path_buf();
        if !selection.take(StaleEntry {
            path,
            mtime,
            size,
            done,
        }) {
            return Ok(selection.finish());
        }
    }
    selection.after = None;
    Ok(selection.finish())
}

/// Drops the content documents and rows of the listed paths that the name catalogue
/// does not have.
pub(crate) fn prune_gone_paths(
    writer: &mut IndexWriter,
    fields: &ContentFields,
    paths: &BTreeSet<String>,
) -> Result<usize> {
    let db_path = crate::paths::state_db_path();
    let catalog_state = catalogue::State::open(&db_path, crate::catalogue::NAME_NAMESPACE)?;
    let mut content_state = catalogue::State::open(&db_path, crate::catalogue::CONTENT_NAMESPACE)?;
    let mut removed = 0;
    for path_key in paths {
        let path = Path::new(path_key);
        if catalog_state.contains(path)? {
            continue;
        }
        writer.delete_term(crate::scan::path_term(fields.path, path));
        content_state.remove(path);
        removed += 1;
    }
    if removed > 0 {
        // Documents first, as in [`prune_orphaned_content`].
        writer.commit().context("commit gone content prune")?;
        content_state.persist()?;
    }
    Ok(removed)
}

fn catalog_content_batch_limit() -> usize {
    crate::settings::test_seam("BIG_SEARCH_CATALOG_CONTENT_BATCH")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(DEFAULT_CATALOG_CONTENT_BATCH)
}

/// The `(mtime, size)` that marks a content row stale: no file has it, so the next pass
/// reads the file again.
const STALE_CONTENT: (i64, u64) = (i64::MIN, 0);

/// Makes the content pass read `paths` again although their size and mtime are the same,
/// as after a write of `user.xdg.tags`, and returns those it had read. Their rows stay,
/// marked stale: [`prune_orphaned_content`] finds the document by the row if the path
/// leaves the catalogue first.
pub(crate) fn mark_content_stale<'a>(
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<Vec<&'a PathBuf>> {
    let mut content_state = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    )?;
    let (mtime, size) = STALE_CONTENT;
    let mut marked = Vec::new();
    for path in paths {
        if content_state.contains(path)? {
            content_state.set(path, mtime, size);
            marked.push(path);
        }
    }
    content_state.persist()?;
    Ok(marked)
}

/// Raise it when the readers of [`REREAD_EXTENSIONS`] find text they missed before: the
/// next start reads those documents again, once, and the files no reader took before.
const READERS_VERSION: i64 = 2;
const READERS_VERSION_KEY: &str = "content_readers_version";
const REREAD_EXTENSIONS: [&str; 17] = [
    "csv", "doc", "docx", "eml", "epub", "htm", "html", "odp", "ods", "odt", "pptx", "rtf", "srt",
    "tex", "txt", "xhtml", "xlsx",
];

/// Marks stale the documents read under an older `READERS_VERSION`. Each keeps
/// answering searches with the text it has until it is read again.
pub fn mark_older_readings_stale() -> Result<()> {
    const PAGE: usize = 2048;
    let mut content_state = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    )?;
    if content_state.meta(READERS_VERSION_KEY)? == Some(READERS_VERSION) {
        return Ok(());
    }
    let (stale_mtime, stale_size) = STALE_CONTENT;
    let mut after = None;
    loop {
        let page = content_state.entries_after(after.as_deref(), PAGE)?;
        for (path, _, _) in &page {
            if !extract::is_content_path(path)
                || extract::ext_of(path).is_none_or(|ext| REREAD_EXTENSIONS.contains(&ext.as_str()))
            {
                content_state.set(path, stale_mtime, stale_size);
            }
        }
        content_state.persist()?;
        match page.last() {
            Some((last, _, _)) if page.len() == PAGE => {
                after = Some(last.to_string_lossy().into_owned());
            }
            _ => break,
        }
    }
    content_state.set_meta(READERS_VERSION_KEY, Some(READERS_VERSION))
}

/// Forgets every content row except those of the folders `kept` and below, so every
/// other file is read again.
pub fn clear_content_state(kept: &[PathBuf]) -> Result<()> {
    // Dropping rows leaves their documents with nothing to find them by, so the sweep
    // of unreferenced documents has to run again.
    crate::index::clear_unreferenced_pruned(&crate::paths::content_index_dir());
    let mut content_state = catalogue::State::open(
        &crate::paths::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    )?;
    content_state.clear_except(kept);
    content_state.persist()
}

pub(crate) fn daemon_batch_limit() -> usize {
    crate::settings::test_seam("BIG_SEARCH_DAEMON_CONTENT_BATCH")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(250)
}

pub(crate) fn daemon_batch_byte_limit() -> u64 {
    crate::settings::test_seam("BIG_SEARCH_DAEMON_CONTENT_BATCH_MB")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|megabytes| *megabytes > 0)
        .unwrap_or_else(|| {
            if crate::settings::low_memory_machine() {
                8
            } else {
                32
            }
        })
        .saturating_mul(1 << 20)
}

pub(crate) fn daemon_idle_delay() -> Duration {
    crate::settings::test_seam("BIG_SEARCH_DAEMON_CONTENT_IDLE_MS")
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|milliseconds| *milliseconds > 0)
        .map(Duration::from_millis)
        .unwrap_or_else(|| Duration::from_secs(5))
}

fn pending_catalog_batch_with_byte_limit(
    catalog_state: &catalogue::State,
    cursor: CatalogCursor,
    limit: usize,
    byte_limit: u64,
    min_change_age: Duration,
) -> Result<(PendingContentBatch, CatalogCursor)> {
    if limit == 0 {
        return Ok((PendingContentBatch::empty(), cursor));
    }

    let mut selection = CatalogSelection::new(limit, byte_limit, cursor, min_change_age);
    'pass: loop {
        let pending = catalog_state.entries_stale_against(
            catalogue::CONTENT_NAMESPACE,
            selection.after.as_deref(),
            CATALOG_PATH_BATCH,
        )?;
        if pending.is_empty() {
            selection.after = None; // the next call starts a new pass
            break;
        }
        for entry in pending {
            if !selection.take(entry) {
                break 'pass;
            }
        }
    }
    Ok(selection.finish())
}

/// How many files after `cursor` a pass over the whole catalogue still has to read.
/// Judged by their names, so one that is gone counts too, and a tagged one does not:
/// the disk is not asked about every file of a home.
pub(crate) fn count_unread_after(mut cursor: CatalogCursor) -> Result<usize> {
    let catalogue =
        catalogue::State::open(&crate::paths::state_db_path(), catalogue::NAME_NAMESPACE)?;
    let folders =
        catalogue::State::open(&crate::paths::state_db_path(), catalogue::WATCH_NAMESPACE)?;
    let mut unread = 0;
    loop {
        let page = catalogue.entries_stale_against(
            catalogue::CONTENT_NAMESPACE,
            cursor.as_deref(),
            CATALOG_PATH_BATCH,
        )?;
        let Some(last) = page.last() else {
            return Ok(unread);
        };
        cursor = Some(last.path.to_string_lossy().into_owned());
        for entry in &page {
            // Most folders have a name a document could have.
            if is_named_candidate(&entry.path) && !folders.contains(&entry.path)? {
                unread += 1;
            }
        }
    }
}

/// A batch being filled from stale entries in path order; `after` is the last entry
/// handled.
struct CatalogSelection {
    limit: usize,
    byte_limit: u64,
    now_epoch_secs: i64,
    cooldown_secs: i64,
    after: CatalogCursor,
    files: Vec<PathBuf>,
    estimated_bytes: u64,
    has_more: bool,
    deferred: Vec<PathBuf>,
    soonest_retry_secs: Option<i64>,
    non_candidates: Vec<StaleEntry>,
    /// Unplugged sources, looked up at the first path that is missing.
    offline: std::cell::OnceCell<Vec<PathBuf>>,
}

impl CatalogSelection {
    fn is_offline(&self, path: &Path) -> bool {
        self.offline
            .get_or_init(crate::scan::retained_offline_roots)
            .iter()
            .any(|root| path.starts_with(root))
    }

    fn new(limit: usize, byte_limit: u64, after: CatalogCursor, min_change_age: Duration) -> Self {
        Self {
            limit,
            byte_limit,
            now_epoch_secs: crate::epoch::now_secs(),
            cooldown_secs: min_change_age.as_secs() as i64,
            after,
            files: Vec::new(),
            estimated_bytes: 0,
            has_more: false,
            deferred: Vec::new(),
            soonest_retry_secs: None,
            non_candidates: Vec::new(),
            offline: std::cell::OnceCell::new(),
        }
    }

    /// Handles one stale entry. Returns false when the batch is full, with the cursor
    /// where the next one must continue.
    fn take(&mut self, entry: StaleEntry) -> bool {
        let path_key = entry.path.to_string_lossy().into_owned();
        // A marked file is read whatever it is: a tag that left, or an older reader,
        // may have had it indexed, and its document has to go.
        let marked = entry.done == Some(STALE_CONTENT);
        // A vanished file gets its row here, or every later pass would list it again. A
        // folder's mtime moves with its entries, and opening a FIFO would block the
        // worker, so neither goes to extraction.
        let to_read = match std::fs::symlink_metadata(&entry.path) {
            Ok(md) if !md.is_file() => Ok(false),
            Ok(_) if marked => Ok(true),
            Ok(_) => is_extraction_candidate(&entry.path),
            Err(e) if crate::paths::is_absent(e.kind()) && !self.is_offline(&entry.path) => {
                Ok(false)
            }
            Err(e) => Err(e),
        };
        // Out of reach is not gone: a row would record the file as read.
        let Ok(to_read) = to_read else {
            self.after = Some(path_key);
            return true;
        };
        if !to_read {
            self.after = Some(path_key);
            self.non_candidates.push(entry);
            return self.has_room_to_pass_over();
        }
        let StaleEntry {
            path, mtime, size, ..
        } = entry;
        // A file changed less than the cooldown ago is still being edited. One with a
        // future mtime (a wrong clock) is read rather than deferred forever.
        let change_age_secs = self.now_epoch_secs.saturating_sub(mtime);
        if self.cooldown_secs > 0 && (0..self.cooldown_secs).contains(&change_age_secs) {
            let remaining = self.cooldown_secs - change_age_secs;
            self.soonest_retry_secs = Some(
                self.soonest_retry_secs
                    .map_or(remaining, |soonest| soonest.min(remaining)),
            );
            self.deferred.push(path);
            self.after = Some(path_key);
            return self.has_room_to_pass_over();
        }
        let estimated = estimated_read_bytes(&path, size);
        if self.files.len() >= self.limit
            || (!self.files.is_empty()
                && self.estimated_bytes.saturating_add(estimated) > self.byte_limit)
        {
            self.has_more = true;
            return false;
        }
        self.estimated_bytes = self.estimated_bytes.saturating_add(estimated);
        self.files.push(path);
        self.after = Some(path_key);
        true
    }

    /// Whether the batch can pass over one more entry; the next one continues where a
    /// full one ends.
    fn has_room_to_pass_over(&mut self) -> bool {
        self.has_more = self.non_candidates.len() + self.deferred.len() >= PASSED_OVER_BATCH;
        !self.has_more
    }

    fn finish(self) -> (PendingContentBatch, CatalogCursor) {
        (
            PendingContentBatch {
                files: self.files,
                has_more: self.has_more,
                deferred: self.deferred,
                retry_in: self
                    .soonest_retry_secs
                    .map(|secs| Duration::from_secs(secs.max(1) as u64)),
                non_candidates: self.non_candidates,
            },
            self.after,
        )
    }
}

/// What a file adds to a batch. A picture counted by its size would fill one alone, and
/// each batch ends in a commit, which opens every segment again.
fn estimated_read_bytes(path: &Path, size: u64) -> u64 {
    const MEDIA_HEADER: u64 = 64 << 10;
    if extract::ext_of(path).is_none_or(|ext| extract::is_text_like_ext(&ext)) {
        size.min(extract::max_extract_bytes() as u64)
    } else if crate::meta::is_media_path(path) {
        size.min(MEDIA_HEADER)
    } else if extract::is_content_path(path) {
        size
    } else {
        // Only its tags.
        0
    }
}

/// Whether there is something to read in `path`: its name says so, or it is tagged.
/// An error when only its attributes could tell and they cannot be read.
pub(crate) fn is_extraction_candidate(path: &Path) -> std::io::Result<bool> {
    Ok(is_named_candidate(path)
        || (crate::sources::policy_for(path).1 && crate::meta::is_tagged(path)?))
}

/// [`is_extraction_candidate`] by the name alone, without asking the disk.
pub(crate) fn is_named_candidate(path: &Path) -> bool {
    let (do_content, do_metadata) = crate::sources::policy_for(path);
    (do_content && extract::is_content_path(path))
        || (do_metadata && crate::meta::is_media_path(path))
}

struct ContentResult {
    path: PathBuf,
    mtime: i64,
    size: u64,
    body: Option<String>,
    /// The person may not read the file, so the text read before stays.
    forbidden: bool,
}

fn upsert_with_body(
    writer: &IndexWriter,
    f: &ContentFields,
    path: &Path,
    body: &str,
) -> Result<()> {
    let mut document = TantivyDocument::default();
    document.add_text(f.path, path.to_string_lossy());
    document.add_text(f.body, body);
    writer.run([
        UserOperation::Delete(crate::scan::path_term(f.path, path)),
        UserOperation::Add(document),
    ])?;
    Ok(())
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
