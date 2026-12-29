//! Tantivy indexes: a compact name index (`path`, `name`, `source`) and a
//! separate content index (`path`, `body`).
use crate::analysis::{BODY, NGRAM, register_body_tokenizer, register_name_tokenizer};
use crate::settings::{ContentIndexMode, ResolvedContentIndexMode};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use tantivy::indexer::IndexWriterOptions;
use tantivy::schema::{
    Field, IndexRecordOption, NumericOptions, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::{Index, IndexWriter, TantivyDocument};

/// The least tantivy accepts.
const BACKGROUND_WRITER_BYTES: usize = 15 << 20;
const BULK_WRITER_BYTES: usize = 32 << 20;
const LOW_MEMORY_BULK_WRITER_BYTES: usize = 16 << 20;

/// Posting detail for a new content index. An explicit mode that differs from
/// the stored one recreates the content index at the next writer open; `auto`
/// keeps what is stored (see `reusable_content_schema`).
pub fn content_record_option() -> IndexRecordOption {
    match crate::settings::resolved_content_index_mode() {
        ResolvedContentIndexMode::Basic => IndexRecordOption::Basic,
        ResolvedContentIndexMode::Freqs => IndexRecordOption::WithFreqs,
    }
}

/// Build the name schema: `path` (stored identity) + `name` (ngram-indexed for substring).
fn build_name_schema() -> Schema {
    let mut sb = Schema::builder();
    sb.add_text_field("path", raw_identifier_options(true));
    // Field norms make a shorter name rank above a longer one with the same
    // grams, which is most often the one meant: "go" -> "GO.pdf" first.
    let name_indexing = TextFieldIndexing::default()
        .set_tokenizer(NGRAM)
        .set_index_option(IndexRecordOption::Basic);
    sb.add_text_field(
        "name",
        TextOptions::default().set_indexing_options(name_indexing),
    );
    // Source/device display name (stored, untokenised) so a hit can report which
    // device it lives on, kept even when that device is offline.
    sb.add_text_field("source", TextOptions::default().set_stored());
    // Every folder above the file and its lowercase extension, one exact term
    // each, so "under DIR" and "ext only" filters are single posting lists.
    sb.add_text_field("dir", raw_identifier_options(false));
    sb.add_text_field("ext", raw_identifier_options(false));
    // The media type (see `mime`), then its `major/*` group: "every video" is
    // one term, extension or not. Stored for the hits to carry.
    sb.add_text_field("mime", raw_identifier_options(true));
    // The whole name without its extension, folded, as one term (see
    // `stem_key`): the exact name ranks first even when only a page of
    // candidates is read.
    sb.add_text_field("stem", raw_identifier_options(false));
    // The day the file last changed, for ranking recent files first among
    // equal matches. A day and not the second, so saving a file again the same
    // day leaves its name document alone (see `scan::name_doc_stale`).
    sb.add_u64_field("mtime_day", NumericOptions::default().set_fast());
    sb.build()
}

/// Build the content schema: `path` identity + full-text `body`.
fn build_content_schema() -> Schema {
    build_content_schema_for(content_record_option())
}

fn build_content_schema_for(record: IndexRecordOption) -> Schema {
    let mut sb = Schema::builder();
    sb.add_text_field("path", raw_identifier_options(true));
    let body_indexing = TextFieldIndexing::default()
        .set_tokenizer(BODY)
        .set_index_option(record);
    sb.add_text_field(
        "body",
        TextOptions::default().set_indexing_options(body_indexing),
    );
    sb.build()
}

fn raw_identifier_options(stored: bool) -> TextOptions {
    let indexing = TextFieldIndexing::default()
        .set_tokenizer("raw")
        .set_index_option(IndexRecordOption::Basic)
        .set_fieldnorms(false);
    let options = TextOptions::default().set_indexing_options(indexing);
    if stored {
        options.set_stored()
    } else {
        options
    }
}

/// Resolved field handles for the name index schema.
pub struct Fields {
    pub path: Field,
    pub name: Field,
    pub source: Field,
    pub dir: Field,
    pub ext: Field,
    pub mime: Field,
    pub stem: Field,
    pub mtime_day: Field,
}

/// Resolved field handles for the content index schema.
pub struct ContentFields {
    pub path: Field,
    pub body: Field,
}

/// The name index's field handles, looked up by name in `index`'s schema.
///
/// # Errors
///
/// Returns an error when the schema lacks a field this build expects.
pub fn fields(index: &Index) -> Result<Fields> {
    let schema = index.schema();
    Ok(Fields {
        path: schema.get_field("path").context("field path")?,
        name: schema.get_field("name").context("field name")?,
        source: schema.get_field("source").context("field source")?,
        dir: schema.get_field("dir").context("field dir")?,
        ext: schema.get_field("ext").context("field ext")?,
        mime: schema.get_field("mime").context("field mime")?,
        stem: schema.get_field("stem").context("field stem")?,
        mtime_day: schema.get_field("mtime_day").context("field mtime_day")?,
    })
}

pub(crate) fn content_fields(index: &Index) -> Result<ContentFields> {
    let schema = index.schema();
    Ok(ContentFields {
        path: schema.get_field("path").context("field path")?,
        body: schema.get_field("body").context("field body")?,
    })
}

/// Open an existing index without ever repairing it, for commands that only read.
///
/// [`open_or_create`] deletes and recreates on a schema mismatch or a damaged
/// index. That is right for the daemon, which owns the data, but wrong for a
/// query: `count`, `list` and the daemonless `search` fallback would silently
/// wipe the catalogue, and a query racing a daemon that holds the writer lock
/// but has not yet bound its socket would do it underneath the daemon. A read
/// command must fail instead.
///
/// # Errors
///
/// Returns an error when the index is missing or unreadable. An index of
/// another schema opens without its analyzers.
pub fn open_read_only(dir: &Path) -> Result<Index> {
    open_read_only_with(dir, crate::nosync_dir::NoFsyncDirectory::open)
}

/// [`open_read_only`] for searching: mapped for small random reads (see
/// `NoFsyncDirectory::open_for_queries`). Commands that walk every document
/// (`count`, `list`) keep [`open_read_only`] and the kernel's read-ahead.
///
/// # Errors
///
/// Returns an error when the index is missing or unreadable. An index of
/// another schema opens without its analyzers.
pub fn open_for_queries(dir: &Path) -> Result<Index> {
    open_read_only_with(dir, crate::nosync_dir::NoFsyncDirectory::open_for_queries)
}

/// A reader for answering queries on an index from [`open_for_queries`]: its
/// cache of decompressed store blocks holds 8 per segment instead of tantivy's
/// 100. A query reads only the documents of its page, a few blocks.
///
/// # Errors
///
/// Returns an error when the index cannot be read.
pub fn query_reader(index: &Index) -> Result<tantivy::IndexReader> {
    Ok(index
        .reader_builder()
        .doc_store_cache_num_blocks(8)
        .try_into()?)
}

/// A reader of what `index` holds when called, which later commits do not
/// change. One that follows them keeps a thread and an inotify watch until the
/// index is closed.
///
/// # Errors
///
/// Returns an error when the index cannot be read.
pub fn fixed_reader(index: &Index) -> Result<tantivy::IndexReader> {
    Ok(index
        .reader_builder()
        .reload_policy(tantivy::ReloadPolicy::Manual)
        .try_into()?)
}

fn open_read_only_with(
    dir: &Path,
    directory: fn(&Path) -> tantivy::Result<crate::nosync_dir::NoFsyncDirectory>,
) -> Result<Index> {
    let index = open_existing_with(dir, directory).with_context(|| {
        format!(
            "no usable index at {} (is the daemon running?)",
            dir.display()
        )
    })?;
    if index.schema() == build_name_schema() {
        register_name_tokenizer(&index);
    } else if content_record_of(&index.schema()).is_some() {
        // A read-only client must follow the stored schema. Its current RAM,
        // cgroup or configuration may differ from the writer's profile; that
        // changes future builds, not how an existing content index is queried.
        register_body_tokenizer(&index);
    }
    Ok(index)
}

/// Open the on-disk index, creating it on first use. Tokenizer is always registered.
///
/// # Errors
///
/// Returns an error when the directory cannot be created or the system fails the open,
/// which leaves the index as it is, or when a damaged index cannot be recreated.
pub fn open_or_create(dir: &Path) -> Result<Index> {
    let index = open_or_create_with_schema(dir, build_name_schema, |schema| {
        *schema == build_name_schema()
    })?;
    register_name_tokenizer(&index);
    Ok(index)
}

/// Open the on-disk content index, creating it on first use.
///
/// # Errors
///
/// Returns an error when the directory cannot be created or the system fails the open,
/// which leaves the index as it is, or when a damaged index cannot be recreated.
pub fn open_content_or_create(dir: &Path) -> Result<Index> {
    let index = open_or_create_with_schema(dir, build_content_schema, reusable_content_schema)?;
    register_body_tokenizer(&index);
    Ok(index)
}

/// Whether an existing content index of `schema` is kept. In `auto` mode either
/// posting detail is: the memory rule sizes by the caller's limit (the unit's
/// `MemoryHigh` for the service, the machine's RAM in a shell), so applying it at
/// every open would rebuild the index each time the two alternate.
fn reusable_content_schema(schema: &Schema) -> bool {
    match crate::settings::content_index_mode() {
        ContentIndexMode::Auto => content_record_of(schema).is_some(),
        ContentIndexMode::Basic | ContentIndexMode::Freqs => *schema == build_content_schema(),
    }
}

/// The posting detail of a content index of `schema`, `None` for any other schema.
fn content_record_of(schema: &Schema) -> Option<IndexRecordOption> {
    [IndexRecordOption::Basic, IndexRecordOption::WithFreqs]
        .into_iter()
        .find(|record| *schema == build_content_schema_for(*record))
}

/// The posting detail `index` holds, which in `auto` mode may differ from what
/// [`content_record_option`] resolves now; `None` when it is no content index.
pub fn stored_content_mode(index: &Index) -> Option<ResolvedContentIndexMode> {
    content_record_of(&index.schema()).map(|record| {
        if record == IndexRecordOption::Basic {
            ResolvedContentIndexMode::Basic
        } else {
            ResolvedContentIndexMode::Freqs
        }
    })
}

/// Test fixtures select posting detail explicitly rather than depending on RAM
/// or mutating process-wide environment while other tests are running.
#[cfg(test)]
pub(crate) fn create_content_fixture(dir: &Path, record: IndexRecordOption) -> Result<Index> {
    std::fs::create_dir_all(dir)?;
    let index = create_in(dir, build_content_schema_for(record))?;
    register_body_tokenizer(&index);
    Ok(index)
}

fn open_or_create_with_schema(
    dir: &Path,
    build_schema: fn() -> Schema,
    reusable: fn(&Schema) -> bool,
) -> Result<Index> {
    std::fs::create_dir_all(dir).with_context(|| format!("create index dir {}", dir.display()))?;
    match open_existing(dir) {
        Ok(index) if reusable(&index.schema()) => Ok(index),
        Ok(_) => {
            log::info!(
                "index at {} has another schema; rebuilding it",
                dir.display()
            );
            recreate(dir, build_schema)
        }
        Err(error) if is_passing_fault(&error) => {
            Err(error.context(format!("open the index at {}", dir.display())))
        }
        Err(error) if is_non_empty_dir(dir) => {
            log::warn!(
                "damaged index at {}; recreating it: {error:#}",
                dir.display()
            );
            recreate(dir, build_schema)
        }
        Err(_) => create_in(dir, build_schema()),
    }
}

/// Whether the system failed the open, which says nothing of the files. Tantivy
/// tells a truncated or foreign file by an I/O error too, one without a system
/// code. Whatever may last counts as damage, or the service would never start
/// again: a block whose checksum is wrong gives EIO at every read.
fn is_passing_fault(error: &anyhow::Error) -> bool {
    use tantivy::TantivyError;
    use tantivy::directory::error::{OpenDirectoryError, OpenReadError};
    match error.downcast_ref::<TantivyError>() {
        Some(TantivyError::LockFailure(..) | TantivyError::SystemError(_)) => true,
        Some(
            TantivyError::IoError(io_error)
            | TantivyError::OpenDirectoryError(OpenDirectoryError::IoError { io_error, .. })
            | TantivyError::OpenReadError(OpenReadError::IoError { io_error, .. }),
        ) => io_error
            .raw_os_error()
            .is_some_and(|code| code != libc::EIO),
        _ => false,
    }
}

/// Open the index and prove it is actually readable.
///
/// Writes skip `fsync` (see [`crate::nosync_dir`]), so a power cut can leave
/// `meta.json` naming segments whose bytes never landed. Building a searcher
/// opens every segment, turning that into an open error the caller recovers
/// from by recreating the index, instead of a failure on the first query.
fn open_existing(dir: &Path) -> Result<Index> {
    open_existing_with(dir, crate::nosync_dir::NoFsyncDirectory::open)
}

fn open_existing_with(
    dir: &Path,
    directory: fn(&Path) -> tantivy::Result<crate::nosync_dir::NoFsyncDirectory>,
) -> Result<Index> {
    let index = Index::open(directory(dir)?)?;
    fixed_reader(&index)
        .context("open index reader")?
        .searcher()
        .segment_readers();
    Ok(index)
}

fn create_in(dir: &Path, schema: Schema) -> Result<Index> {
    Index::create(
        crate::nosync_dir::NoFsyncDirectory::open(dir)?,
        schema,
        tantivy::IndexSettings::default(),
    )
    .context("create index")
}

fn is_non_empty_dir(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

/// Deletes the name index in `dir` and creates an empty one.
///
/// # Errors
///
/// Returns an error when the old index cannot be removed or the new one created.
pub fn recreate_on_disk(dir: &Path) -> Result<Index> {
    let index = recreate(dir, build_name_schema)?;
    register_name_tokenizer(&index);
    Ok(index)
}

/// Deletes the content index in `dir` and creates an empty one.
///
/// # Errors
///
/// Returns an error when the old index cannot be removed or the new one created.
pub fn recreate_content_on_disk(dir: &Path) -> Result<Index> {
    let index = recreate(dir, build_content_schema)?;
    register_body_tokenizer(&index);
    Ok(index)
}

pub fn is_content_state_synced(dir: &Path) -> bool {
    content_state_sync_marker(dir).exists()
}

/// Records that the content state matches the content index in `dir`.
///
/// # Errors
///
/// Returns an error when the marker file cannot be written.
pub fn mark_content_state_synced(dir: &Path) -> Result<()> {
    let marker = content_state_sync_marker(dir);
    if marker.exists() {
        return Ok(()); // already marked: avoid a disk write per backfill pass
    }
    std::fs::write(marker, b"1\n")
        .with_context(|| format!("write content sync marker {}", dir.display()))
}

fn content_state_sync_marker(dir: &Path) -> std::path::PathBuf {
    dir.join(".content-state-synced")
}

/// Whether the index has already been swept for documents no state row
/// references (the sweep walks every live document).
///
/// The marker is only trustworthy because exactly one thing creates such
/// documents ([`crate::content::clear_content_state`], which drops the rows
/// outside the folders it keeps and leaves the documents behind) and that
/// function clears this marker. A "done once" flag without that coupling would
/// suppress the repair precisely when it became necessary again.
pub fn is_unreferenced_pruned(dir: &Path) -> bool {
    unreferenced_prune_marker(dir).exists()
}

pub(crate) fn mark_unreferenced_pruned(dir: &Path) -> Result<()> {
    let marker = unreferenced_prune_marker(dir);
    if marker.exists() {
        return Ok(());
    }
    std::fs::write(marker, b"1\n")
        .with_context(|| format!("write unreferenced-prune marker {}", dir.display()))
}

/// Called when content state is cleared: the documents it abandons must be
/// swept again.
pub fn clear_unreferenced_pruned(dir: &Path) {
    let _ = std::fs::remove_file(unreferenced_prune_marker(dir));
}

fn unreferenced_prune_marker(dir: &Path) -> std::path::PathBuf {
    dir.join(".unreferenced-pruned")
}

fn recreate(dir: &Path, build_schema: fn() -> Schema) -> Result<Index> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    create_in(dir, build_schema()).context("recreate index")
}

/// A writer for the changes the watcher hears, and for the content index.
///
/// # Errors
///
/// Returns an error when the writer cannot be created, as when another process holds the
/// index lock.
pub fn background_writer(index: &Index) -> Result<IndexWriter<TantivyDocument>> {
    low_impact_writer(index, BACKGROUND_WRITER_BYTES)
}

/// A writer with the memory budget of a full walk.
///
/// # Errors
///
/// Returns an error when the writer cannot be created, as when another process holds the
/// index lock.
pub fn bulk_writer(index: &Index) -> Result<IndexWriter<TantivyDocument>> {
    let budget = if crate::settings::low_memory_machine() {
        LOW_MEMORY_BULK_WRITER_BYTES
    } else {
        BULK_WRITER_BYTES
    };
    low_impact_writer(index, budget)
}

/// Deletes every document of either index but those of the folders `kept` and
/// below, including those `writer` has not committed, which its own
/// `delete_all_documents` leaves.
///
/// # Errors
///
/// Returns an error when the writer refuses the deletion.
pub(crate) fn delete_all_except(
    writer: &IndexWriter<TantivyDocument>,
    path: Field,
    kept: &[PathBuf],
) -> Result<()> {
    use std::ops::Bound;
    use tantivy::query::{AllQuery, BooleanQuery, Occur, Query, RangeQuery, TermQuery};
    let term = |text: &str| tantivy::Term::from_field_text(path, text);
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, Box::new(AllQuery))];
    for folder in kept {
        let folder = folder.to_string_lossy();
        let itself = TermQuery::new(term(&folder), IndexRecordOption::Basic);
        clauses.push((Occur::MustNot, Box::new(itself)));
        let (low, high) = crate::sqlite::subtree_range(&folder);
        let below = RangeQuery::new(Bound::Included(term(&low)), Bound::Excluded(term(&high)));
        clauses.push((Occur::MustNot, Box::new(below)));
    }
    writer.delete_query(Box::new(BooleanQuery::new(clauses)))?;
    Ok(())
}

/// Merges every segment of the writer's index into one, then closes the
/// writer. `reindex` writes with [`tantivy::indexer::NoMergePolicy`] and ends
/// here whatever it wrote: tantivy's policy merges the small segments as they
/// appear and rewrites the same documents again in each larger merge, and one
/// merge at the end writes them once and leaves the single segment a cold
/// query reads fastest.
///
/// # Errors
///
/// Returns an error when the segments cannot be listed or a merge fails.
pub fn merge_into_one_segment(mut writer: IndexWriter<TantivyDocument>) -> Result<()> {
    let segments = writer.index().searchable_segment_ids()?;
    if segments.len() > 1 {
        writer.merge(&segments).wait().context("merge segments")?;
    }
    writer.wait_merging_threads().context("wait merges")
}

fn low_impact_writer(index: &Index, memory_budget: usize) -> Result<IndexWriter<TantivyDocument>> {
    let options = IndexWriterOptions::builder()
        .num_worker_threads(1)
        .num_merge_threads(1)
        .memory_budget_per_thread(memory_budget)
        .build();
    index
        .writer_with_options(options)
        .context("open low-impact index writer")
}

/// Whether merging every segment into one is worth what it costs, given each
/// segment's `(documents, deleted)`: when a tenth of the index has changed.
/// A new file lands outside the largest segment, a removed one is a deletion,
/// and an edit is both, so the larger of the two counts the changed files,
/// each once.
///
/// One segment answers a cold query with a fraction of the disk reads, and a
/// merged index is smaller. Deleted documents only leave a segment when it is
/// merged, and tantivy's merge policy never merges a large segment for its
/// deletes: the daemon's largest segments carry many dead documents. Each merge
/// rewrites the whole index, so it waits until a tenth has changed, which keeps
/// merge writes a small share of what the edits themselves write.
pub fn worth_compacting(segments: &[(u32, u32)]) -> bool {
    let total: u64 = segments.iter().map(|&(docs, _)| u64::from(docs)).sum();
    let Some(&(largest, _)) = segments.iter().max_by_key(|&&(docs, _)| docs) else {
        return false;
    };
    let outside = total - u64::from(largest);
    let deleted: u64 = segments
        .iter()
        .map(|&(_, deleted)| u64::from(deleted))
        .sum();
    let changed = outside.max(deleted);
    changed > 0 && changed * 10 >= total
}

pub fn document_count(reader: &tantivy::IndexReader) -> u64 {
    reader.searcher().num_docs()
}

/// Visit the `path` of every live document. Resolves the field by name rather
/// than through [`fields`] so it serves the content index too: that schema has
/// no `name`/`source`, and the orphan sweep has to walk it.
pub(crate) fn for_each_indexed_path(
    index: &Index,
    mut visit: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    let path_field = index.schema().get_field("path").context("field path")?;
    let searcher = fixed_reader(index)?.searcher();
    for segment in searcher.segment_readers() {
        let store = segment.get_store_reader(0)?;
        for doc in store.iter::<TantivyDocument>(segment.alive_bitset()) {
            let doc = doc?;
            let Some(path) = doc.get_first(path_field).and_then(|value| value.as_str()) else {
                continue;
            };
            visit(Path::new(path))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
