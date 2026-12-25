//! Background content pass: extract text from eligible files with a small throttled
//! worker pool, then enrich the (already name-indexed) docs with a `body` field.
//! Workers run extraction concurrently; a single writer applies the results.
use crate::index::{ContentFields, content_fields};
use crate::{catalogue, extract, throttle};
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::io::ErrorKind::{NotADirectory, NotFound};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tantivy::indexer::UserOperation;
use tantivy::{Index, IndexWriter, TantivyDocument};

pub struct PendingContentBatch {
    pub files: Vec<PathBuf>,
    pub has_more: bool,
    /// Files skipped this pass because they changed less than the cooldown ago
    /// (actively being edited). They are retried after `retry_in`, or at once
    /// when a content search warms the backfill.
    pub deferred: Vec<PathBuf>,
    /// Time until the earliest deferred file leaves its cooldown.
    pub retry_in: Option<Duration>,
    /// Catalogue entries `(path, mtime, size)` the extraction policy never
    /// touches (wrong type, or media with metadata off). The caller records
    /// them via [`record_skipped_candidates`] so the pending join stops
    /// re-reporting them on every pass.
    pub non_candidates: Vec<(PathBuf, i64, u64)>,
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

/// Upper bound of policy-skipped entries collected per batch, so one pass over
/// a media-heavy catalogue cannot hold the whole set in memory at once.
const NON_CANDIDATE_TOMBSTONE_BATCH: usize = 4096;

/// Mark policy-skipped catalogue entries as handled in the content state
/// ("tombstones"), removing them from the pending join. Changing the indexing
/// policy later (e.g. enabling metadata) requires `big-search rebuild`, which
/// clears this state.
///
/// # Errors
///
/// Returns an error when the content state cannot be written.
pub fn record_skipped_candidates(entries: &[(PathBuf, i64, u64)]) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut content_state = catalogue::State::load(
        &crate::config::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    );
    for (path, mtime, size) in entries {
        content_state.set(path, *mtime, *size);
    }
    content_state.persist()
}

/// Keyset cursor into the pending-content pass over the name catalogue: the last
/// catalogue path already considered, `None` before a pass starts or after one ends.
pub type CatalogCursor = Option<String>;

/// Delete documents whose path the name catalogue does not have, walking the
/// index rather than the content state. Returns how many went.
///
/// [`prune_orphaned_content`] cannot find these: it is driven by content state
/// rows, and [`clear_content_state`] (called among others by the daemon's own
/// startup when the name index is empty) drops the rows outside the folders it
/// keeps while leaving the documents in place. From then on nothing references
/// them, no bookkeeping can see them, and they answer content searches with
/// files that are gone.
///
/// Walks every live document, so this is a startup repair, not a per-pass step.
///
/// # Errors
///
/// Returns an error when the content index or its state cannot be read, or the deletions
/// cannot be committed.
pub fn prune_unreferenced_content_docs(index: &Index) -> Result<usize> {
    let index_dir = crate::config::content_index_dir();
    if crate::index::is_unreferenced_pruned(&index_dir) {
        return Ok(0); // swept, and nothing has cleared content state since
    }
    let catalog = catalogue::State::load(
        &crate::config::state_db_path(),
        crate::catalogue::NAME_NAMESPACE,
    );
    // Fail safe, not deadly. `State::load` degrades to an empty in-memory state
    // when the database will not open (disk full, permissions), and an empty
    // catalogue references nothing, which would make this delete every content
    // document there is. Refusing costs a stale document; the alternative costs a
    // full re-extraction of the corpus for a transient error.
    if catalog.is_empty() {
        log::warn!("skipping unreferenced-content prune: the catalogue reads as empty");
        return Ok(0);
    }
    let mut doomed: Vec<PathBuf> = Vec::new();
    crate::index::for_each_indexed_path(index, |path| {
        if !catalog.contains(path) {
            doomed.push(path.to_path_buf());
        }
        Ok(())
    })?;
    if doomed.is_empty() {
        crate::index::mark_unreferenced_pruned(&index_dir)?;
        return Ok(0);
    }
    let f = content_fields(index)?;
    let mut writer = crate::index::content_writer(index)?;
    for path in &doomed {
        writer.delete_term(crate::scan::path_term(f.path, path));
    }
    writer
        .commit()
        .context("commit unreferenced content prune")?;
    // Only after the commit: a crash before it leaves the documents in place,
    // and the next start must still find them.
    crate::index::mark_unreferenced_pruned(&index_dir)?;
    Ok(doomed.len())
}

/// Rows read (and state rows flushed) per inner batch, so the prune never holds
/// the whole orphan set in memory.
const ORPHAN_PRUNE_BATCH: usize = 2048;
/// Cap for a steady-state prune inside a backfill pass. A daemon that just lost
/// a large tree keeps working through it one pass at a time instead of blocking
/// the watcher; the startup prune runs uncapped.
pub const ORPHAN_PRUNE_STEADY_LIMIT: usize = 8192;

/// Drop content documents and rows for paths missing from the catalogue,
/// stopping after `limit` of them. Returns how many went and whether more remain.
///
/// Deleting a file removes its name document and catalogue row (three places do
/// it: the watcher's reconcile and the two scan sweeps), but leaves the content
/// side, which would answer searches with paths that have disappeared. Doing it
/// here rather than at each deletion site keeps the content index's writer out
/// of the scan code: this is the one place that already holds both.
///
/// The document always goes before its row: a crash in between leaves a row
/// whose document is already gone, and the next run deletes it again for free.
/// The reverse order would strand the document: no row left to find it by, and
/// it would answer searches until a full rebuild. Commits are batched because a
/// commit is the expensive part, and a keyset cursor (not the deletions
/// themselves) advances the scan, so nothing has to be flushed to make progress.
///
/// # Errors
///
/// Returns an error when the content state cannot be read or written, or the deletions
/// cannot be committed.
pub fn prune_orphaned_content(index: &Index, limit: usize) -> Result<(usize, bool)> {
    const FLUSH_EVERY: usize = 16 * ORPHAN_PRUNE_BATCH;

    let mut content_state = catalogue::State::load(
        &crate::config::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    );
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
            None => writer.insert(crate::index::content_writer(index)?),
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
            break; // the source ran dry inside this batch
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

/// Default worker count: 2 on desktop-class machines (the DESIGN.md §6 pool
/// width), 1 on low-memory hardware or two logical CPUs or fewer, so extraction
/// never dominates the machine.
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

/// One worker on a small machine, two otherwise; a request wins, up to 4.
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

/// Index all pending content/metadata by streaming the name catalogue from
/// SQLite in bounded batches, for `reindex`. This avoids constructing
/// `Vec<PathBuf>` for the full catalogue. Nothing merges until the pass ends in
/// one segment ([`crate::index::merge_into_one_segment`]).
///
/// # Errors
///
/// Returns an error when the catalogue or the content state cannot be read, or the content
/// index cannot be written.
pub fn index_pending_catalog(index: &Index) -> Result<u64> {
    if !crate::settings::content_index_enabled() {
        return Ok(0);
    }
    let f = content_fields(index)?;
    let mut writer = crate::index::content_writer(index).context("content writer")?;
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    let pass = index_catalog_batches(&mut writer, &f);
    // A pass that fails halfway has committed its batches: merged, they cost
    // the daemon's queries one segment instead of one per batch.
    let merged = crate::index::merge_into_one_segment(writer).context("merge the content index");
    let indexed = pass?;
    merged?;
    Ok(indexed)
}

/// The batches of [`index_pending_catalog`], each committed through `writer`.
fn index_catalog_batches(writer: &mut IndexWriter, f: &ContentFields) -> Result<u64> {
    let mut indexed_total = 0u64;
    let mut cursor: CatalogCursor = None;
    loop {
        // An explicit reindex bypasses the edit cooldown: the user asked for it now.
        let (batch, next_cursor) =
            pending_catalog_batch_after(cursor, catalog_content_batch_limit(), Duration::ZERO)?;
        cursor = next_cursor;
        record_skipped_candidates(&batch.non_candidates)?;
        if batch.files.is_empty() {
            if batch.has_more {
                continue; // batch held only tombstones; keep walking the pass
            }
            break;
        }
        let read = index_content_limited_with_writer(
            writer,
            f,
            batch.files,
            Some(catalog_content_batch_limit()),
        )?;
        indexed_total = indexed_total.saturating_add(read.indexed);
        if !batch.has_more {
            break;
        }
    }
    Ok(indexed_total)
}

/// Extracts and indexes the content of `files`, at most `limit` of them when
/// given, and returns how many were indexed.
///
/// # Errors
///
/// Returns an error when the content index or its state cannot be written.
pub fn index_content_limited(
    index: &Index,
    files: Vec<PathBuf>,
    limit: Option<usize>,
) -> Result<u64> {
    if !crate::settings::content_index_enabled() {
        return Ok(0);
    }
    let f = content_fields(index)?;
    let mut writer = crate::index::content_writer(index).context("content writer")?;
    let read = index_content_limited_with_writer(&mut writer, &f, files, limit)?;
    writer
        .wait_merging_threads()
        .context("wait content merges")?;
    Ok(read.indexed)
}

/// What one extraction batch did.
pub(crate) struct BatchRead {
    pub(crate) indexed: u64,
    /// Files another process held busy: they get no content row, so they stay
    /// pending until a later pass reads them.
    pub(crate) busy: Vec<PathBuf>,
}

pub(crate) fn index_content_limited_with_writer(
    writer: &mut IndexWriter,
    f: &ContentFields,
    files: Vec<PathBuf>,
    limit: Option<usize>,
) -> Result<BatchRead> {
    let nothing_read = BatchRead {
        indexed: 0,
        busy: Vec::new(),
    };
    if !crate::settings::content_index_enabled() {
        return Ok(nothing_read);
    }
    let mut content_state = catalogue::State::load(
        &crate::config::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    );
    let files =
        pending_batch_with_byte_limit(files, &content_state, limit.unwrap_or(usize::MAX), u64::MAX)
            .files;
    if files.is_empty() {
        return Ok(nothing_read);
    }

    let queue = Arc::new(Mutex::new(files.into_iter()));
    // Bounded channel: workers block when the writer falls behind, so extracted
    // bodies never pile up unboundedly in memory (backpressure).
    let (tx, rx) = mpsc::sync_channel::<ContentResult>(content_channel_capacity());
    let mut workers = Vec::new();
    for _ in 0..default_workers() {
        let queue = queue.clone();
        let tx = tx.clone();
        workers.push(std::thread::spawn(move || {
            run_extraction_worker(&queue, &tx)
        }));
    }
    drop(tx); // close channel once all workers finish

    let indexed = write_content_results(writer, f, rx, &mut content_state)?;
    let mut busy = Vec::new();
    for w in workers {
        // A worker that panicked outside the extractors' catch_unwind takes
        // its list with it, as it already took the file it was reading.
        busy.extend(w.join().unwrap_or_default());
    }
    content_state.persist()?;
    Ok(BatchRead { indexed, busy })
}

/// One extraction worker: drains the shared queue at background priority and
/// sends one result per file it could stat and another process does not hold
/// busy; returns the files it found busy.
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
        let mut unreadable = false;
        // Only a regular file is read: a link would duplicate its target's body.
        // The descriptor is held through the extraction: while it is open no
        // other process can take a write lease, so no reader below skips the file.
        let body = match extract::open_regular_with(&path, libc::O_NOFOLLOW, extract::OnLease::Fail)
        {
            Ok(_lease_bar) => extract_body(&path),
            // No result: the file stays pending and a later pass reads it.
            Err(extract::Unopened::Busy) => {
                busy.push(path);
                continue;
            }
            Err(extract::Unopened::NotAFile) => None,
            Err(extract::Unopened::Unreadable) => {
                unreadable = true;
                None
            }
        };
        let _ = tx.send(ContentResult {
            path,
            mtime,
            size,
            body,
            unreadable,
        });
    }
    busy
}

/// The indexed body of one file: its text and/or media metadata, as the
/// policy for its path asks.
fn extract_body(path: &Path) -> Option<String> {
    let (do_content, do_metadata) = crate::settings::policy_for(path);
    // The parsers read untrusted bytes. A panic in one costs this
    // file its body, not the worker and the rest of its queue; the
    // state row is still written, so the file waits until it changes.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // The extracted text is the accumulator, never a part to be
        // joined: joining copies the whole body a second time, and a
        // body here can be tens of megabytes.
        let mut body = do_content.then(|| extract::content(path)).flatten();
        if do_metadata && let Some(meta) = crate::meta::metadata_text(path, do_content) {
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

/// Apply worker results on the single writer and record each file in the
/// content state; returns how many bodies were indexed.
fn write_content_results(
    writer: &mut IndexWriter,
    f: &ContentFields,
    rx: mpsc::Receiver<ContentResult>,
    content_state: &mut catalogue::State,
) -> Result<u64> {
    // State is persisted only after the commit that holds its documents: a row
    // persisted first would mark a file done that a crash leaves unindexed.
    let mut indexed = 0u64;
    let mut uncommitted = false;
    let mut since_checkpoint = 0u64;
    for result in rx {
        if let Some(body) = result.body {
            upsert_with_body(writer, f, &result.path, &body)?;
            indexed += 1;
            uncommitted = true;
        } else if !result.unreadable {
            // What it held before must not answer for it. Without a row there
            // was most likely no document, and the delete waits for a commit.
            writer.delete_term(crate::scan::path_term(f.path, &result.path));
            uncommitted |= content_state.contains(&result.path);
        }
        content_state.set(&result.path, result.mtime, result.size);
        since_checkpoint += 1;
        if since_checkpoint >= 2000 {
            if uncommitted {
                writer.commit().context("commit content batch")?;
                uncommitted = false;
            }
            content_state.persist()?;
            since_checkpoint = 0;
        }
    }
    if uncommitted {
        writer.commit().context("commit content")?;
    }
    Ok(indexed)
}

/// One pending backfill batch selected from the complete name catalogue without
/// loading the catalogue into RAM (a fresh pass; see `pending_catalog_batch_after`).
/// `min_change_age` defers files changed more recently than that (cooldown).
///
/// # Errors
///
/// Returns an error when the catalogue or the content state cannot be read.
pub fn pending_catalog_batch(
    limit: usize,
    min_change_age: Duration,
) -> Result<PendingContentBatch> {
    Ok(pending_catalog_batch_after(None, limit, min_change_age)?.0)
}

/// One pending backfill batch, resuming a pass at `cursor`. Pending work is
/// selected with a single indexed SQL join between the name and content state
/// namespaces (no `stat` and no per-file query), so a full pass over the
/// catalogue costs O(catalogue) once, not per batch. Returns the batch plus the
/// cursor for the next call (`None` when this pass reached the catalogue end).
/// Files whose catalogued mtime is younger than `min_change_age` are deferred,
/// not extracted; pass `Duration::ZERO` to bypass the cooldown.
pub(crate) fn pending_catalog_batch_after(
    cursor: CatalogCursor,
    limit: usize,
    min_change_age: Duration,
) -> Result<(PendingContentBatch, CatalogCursor)> {
    if !crate::settings::content_index_enabled() {
        return Ok((PendingContentBatch::empty(), None));
    }
    let catalog_state = catalogue::State::load(
        &crate::config::state_db_path(),
        crate::catalogue::NAME_NAMESPACE,
    );
    pending_catalog_batch_with_byte_limit(
        &catalog_state,
        cursor,
        limit,
        daemon_batch_byte_limit(),
        min_change_age,
    )
}

/// [`pending_catalog_batch_after`] over `paths` alone: the listed files whose
/// catalogue row differs from the content row, so the cost follows the list and
/// not the catalogue. `cursor` is the last listed path already handled.
pub(crate) fn pending_listed_batch(
    paths: &BTreeSet<String>,
    cursor: CatalogCursor,
    limit: usize,
    min_change_age: Duration,
) -> Result<(PendingContentBatch, CatalogCursor)> {
    if !crate::settings::content_index_enabled() || limit == 0 {
        return Ok((PendingContentBatch::empty(), None));
    }
    let db_path = crate::config::state_db_path();
    // Opened, not loaded: an empty stand-in for a database that will not open
    // would skip every listed file and end the pass as complete.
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
        let Some((mtime, size)) = catalog_state.recorded(path) else {
            continue;
        };
        if content_state.unchanged(path, mtime, size) {
            continue;
        }
        if !selection.take(path.to_path_buf(), mtime, size) {
            return Ok(selection.finish());
        }
    }
    selection.after = None;
    Ok(selection.finish())
}

/// Drop the content documents and rows of listed paths the name catalogue no
/// longer has. A path that came back stays: the catalogue decides.
///
/// # Errors
///
/// Returns an error when the content index or its state cannot be written.
pub(crate) fn prune_gone_paths(
    writer: &mut IndexWriter,
    fields: &ContentFields,
    paths: &BTreeSet<String>,
) -> Result<usize> {
    let db_path = crate::config::state_db_path();
    // Opened, not loaded: an empty stand-in would hold none of the paths and
    // drop the documents of files that are still there.
    let catalog_state = catalogue::State::open(&db_path, crate::catalogue::NAME_NAMESPACE)?;
    let mut content_state = catalogue::State::open(&db_path, crate::catalogue::CONTENT_NAMESPACE)?;
    let mut removed = 0;
    for path_key in paths {
        let path = Path::new(path_key);
        if catalog_state.contains(path) {
            continue;
        }
        writer.delete_term(crate::scan::path_term(fields.path, path));
        content_state.remove(path);
        removed += 1;
    }
    if removed > 0 {
        // Documents first: a row persisted before its document's deletion
        // commits would leave the document with nothing to find it by.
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

/// The `(mtime, size)` a content row is given so the next pass reads its file
/// again: no file has it, so the row matches no catalogue entry.
const STALE_CONTENT: (i64, u64) = (i64::MIN, 0);

/// Make the content pass read one path again although neither its size nor its
/// modification time changed.
///
/// This is the whole shape of a tag write. A tag lives in the `user.xdg.tags`
/// extended attribute, and writing an extended attribute leaves size and
/// modification time exactly as they were, so `pending_batch_with_byte_limit` calls the file
/// unchanged and skips it. Forgetting the catalogue row alone does not help:
/// the content index keeps its own record, and the tag token lives there.
/// Without this, the forced reindex commits a name-index document with nothing
/// new in it, the content pass declines the work, and the tag is never findable.
///
/// The row stays, only marked stale: it is what [`prune_orphaned_content`]
/// finds the document by when the path leaves the catalogue before the pass
/// reads it again.
pub(crate) fn mark_content_stale(path: &Path) -> Result<()> {
    let mut content_state = catalogue::State::load(
        &crate::config::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    );
    if !content_state.contains(path) {
        return Ok(());
    }
    let (mtime, size) = STALE_CONTENT;
    content_state.set(path, mtime, size);
    content_state.persist()
}

/// Raised when the readers find text in documents of [`REREAD_EXTENSIONS`] that
/// they missed before, so that a start reads those again, once.
const READERS_VERSION: i64 = 1;
const READERS_VERSION_KEY: &str = "content_readers_version";
const REREAD_EXTENSIONS: [&str; 13] = [
    "doc", "docx", "eml", "epub", "htm", "html", "odp", "ods", "odt", "pptx", "rtf", "xhtml",
    "xlsx",
];

/// Marks the documents an older version's readers may have read badly, for the
/// content pass to read again. Each keeps answering searches with the text it
/// has until then.
///
/// # Errors
///
/// Returns an error when the content state cannot be read or written.
pub fn mark_older_readings_stale() -> Result<()> {
    const PAGE: usize = 2048;
    let mut content_state = catalogue::State::open(
        &crate::config::state_db_path(),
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
            if extract::ext_of(path).is_some_and(|ext| REREAD_EXTENSIONS.contains(&ext.as_str())) {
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

/// Forgets every content state row but those of the folders `kept` and below,
/// so every other file is extracted again.
///
/// # Errors
///
/// Returns an error when the content state cannot be cleared.
pub fn clear_content_state(kept: &[PathBuf]) -> Result<()> {
    // These rows are the only thing referencing the content documents, so
    // dropping them is exactly what strands documents. Re-arm the sweep.
    crate::index::clear_unreferenced_pruned(&crate::config::content_index_dir());
    let mut content_state = catalogue::State::load(
        &crate::config::state_db_path(),
        crate::catalogue::CONTENT_NAMESPACE,
    );
    content_state.clear_except(kept);
    content_state.persist()
}

pub fn daemon_batch_limit() -> usize {
    crate::settings::test_seam("BIG_SEARCH_DAEMON_CONTENT_BATCH")
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(250)
}

pub fn daemon_batch_byte_limit() -> u64 {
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

pub fn daemon_idle_delay() -> Duration {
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
            selection.after = None; // pass complete: the next call starts a fresh pass
            break;
        }
        for (path, mtime, size) in pending {
            if !selection.take(path, mtime, size) {
                break 'pass;
            }
        }
    }
    Ok(selection.finish())
}

/// One catalogue batch being filled while the pass walks stale entries in
/// path order; `after` is the cursor of the last entry handled.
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
    non_candidates: Vec<(PathBuf, i64, u64)>,
    /// Unplugged sources, read at the first path that is not there.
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
        let now_epoch_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        Self {
            limit,
            byte_limit,
            now_epoch_secs,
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

    /// Handle one stale entry. Returns `false` when the batch is full; the
    /// cursor then stays where the next batch must continue.
    fn take(&mut self, path: PathBuf, mtime: i64, size: u64) -> bool {
        let path_key = path.to_string_lossy().into_owned();
        // Three ways a catalogue entry is settled without extracting it: the
        // policy never wants it, it is already gone, or it is not a regular
        // file. All get a tombstone.
        //
        // The vanished case has to be caught here, not in the worker: there
        // `catalogue::meta` fails and the path is skipped with no result, so no
        // content row is ever written and every later pass re-lists it. That
        // is the pass which kept reporting "processed 4 files, indexed 0
        // bodies" every few minutes forever, each one a full catalogue walk.
        // Only this side still holds the catalogue's mtime/size, which is
        // what the pending join compares against.
        //
        // The scan catalogues every file type, and `meta::is_meta_candidate`
        // answers `sniff_type` (on by default) for anything without an
        // extension. A directory's mtime changes whenever an entry inside it
        // does, so `$HOME` itself would sit inside the edit cooldown; a FIFO
        // blocks the worker that opens it, and with it the whole pass.
        let settled = match std::fs::symlink_metadata(&path) {
            Ok(md) => !md.is_file(),
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) && !self.is_offline(&path) => {
                true // gone before the pass reached it
            }
            // Out of reach, not gone: a row would say it was read.
            Err(_) => {
                self.after = Some(path_key);
                return true;
            }
        };
        if !is_extraction_candidate(&path) || settled {
            self.after = Some(path_key);
            self.non_candidates.push((path, mtime, size));
            if self.non_candidates.len() >= NON_CANDIDATE_TOMBSTONE_BATCH {
                self.has_more = true; // bound memory; the next batch continues here
                return false;
            }
            return true;
        }
        // Cooldown: a file changed less than the quiet period ago is being
        // edited: defer its (re-)extraction. A future mtime (bad clock)
        // is treated as eligible rather than deferred forever.
        let change_age_secs = self.now_epoch_secs.saturating_sub(mtime);
        if self.cooldown_secs > 0 && (0..self.cooldown_secs).contains(&change_age_secs) {
            let remaining = self.cooldown_secs - change_age_secs;
            self.soonest_retry_secs = Some(
                self.soonest_retry_secs
                    .map_or(remaining, |soonest| soonest.min(remaining)),
            );
            self.deferred.push(path);
            self.after = Some(path_key);
            return true;
        }
        let estimated = estimated_read_bytes(&path, size);
        if self.files.len() >= self.limit
            || (!self.files.is_empty()
                && self.estimated_bytes.saturating_add(estimated) > self.byte_limit)
        {
            // Batch full: keep the cursor *before* this row so the next
            // batch picks it up.
            self.has_more = true;
            return false;
        }
        self.estimated_bytes = self.estimated_bytes.saturating_add(estimated);
        self.files.push(path);
        self.after = Some(path_key);
        true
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

fn pending_batch_with_byte_limit(
    files: Vec<PathBuf>,
    content_state: &catalogue::State,
    limit: usize,
    byte_limit: u64,
) -> PendingContentBatch {
    if limit == 0 {
        return PendingContentBatch::empty();
    }

    let mut candidates = Vec::new();
    for path in files {
        if !is_extraction_candidate(&path) {
            continue;
        }
        let Some((mtime, size)) = catalogue::meta(&path) else {
            continue;
        };
        if content_state.unchanged(&path, mtime, size) {
            continue;
        }
        candidates.push((estimated_read_bytes(&path, size), path));
    }
    candidates.sort_by(|(left_bytes, left_path), (right_bytes, right_path)| {
        left_bytes
            .cmp(right_bytes)
            .then_with(|| left_path.cmp(right_path))
    });

    let mut pending = Vec::new();
    let mut has_more = false;
    let mut estimated_bytes = 0u64;
    for (estimated, path) in candidates {
        if pending.len() >= limit {
            has_more = true;
            break;
        }
        if !pending.is_empty() && estimated_bytes.saturating_add(estimated) > byte_limit {
            has_more = true;
            break;
        }
        estimated_bytes = estimated_bytes.saturating_add(estimated);
        pending.push(path);
    }
    PendingContentBatch {
        files: pending,
        has_more,
        deferred: Vec::new(),
        retry_in: None,
        non_candidates: Vec::new(),
    }
}

fn estimated_read_bytes(path: &Path, size: u64) -> u64 {
    let Some(ext) = extract::ext_of(path) else {
        return size;
    };
    if extract::is_text_like_ext(&ext) {
        size.min(extract::max_extract_bytes() as u64)
    } else {
        size
    }
}

pub(crate) fn is_extraction_candidate(path: &Path) -> bool {
    let (do_content, do_metadata) = crate::settings::policy_for(path);
    (do_content && extract::is_content_path(path))
        || (do_metadata && crate::meta::is_meta_candidate(path))
}

struct ContentResult {
    path: PathBuf,
    mtime: i64,
    size: u64,
    body: Option<String>,
    /// It could not be opened, which says nothing of its text: what was read
    /// before stays.
    unreadable: bool,
}

/// Replace a content doc with one carrying path + body.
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
