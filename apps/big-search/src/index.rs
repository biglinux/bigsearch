//! The two tantivy indexes: names (one document per visible file) and content (`path`
//! and `body`). This file owns their schemas, how they are opened, recreated and
//! merged, and the markers kept beside them.
//!
//! The terms a field holds are cut in `analysis`; the documents are written by `scan`
//! and `content`.
use crate::analysis::{BODY, NGRAM, register_body_tokenizer, register_name_tokenizer};
use crate::settings::{ContentIndexMode, ResolvedContentIndexMode};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use tantivy::indexer::IndexWriterOptions;
use tantivy::postings::TermInfo;
use tantivy::schema::{
    Field, IndexRecordOption, NumericOptions, Schema, TextFieldIndexing, TextOptions, Value,
};
use tantivy::{Index, IndexWriter, TantivyDocument};

/// The least tantivy accepts.
const BACKGROUND_WRITER_BYTES: usize = 15 << 20;
const BULK_WRITER_BYTES: usize = 32 << 20;
const LOW_MEMORY_BULK_WRITER_BYTES: usize = 16 << 20;

/// The posting detail of a new content index. An explicit mode that differs from the
/// stored one recreates the index at the next open for writing; `auto` keeps what is
/// stored (see [`reusable_content_schema`]).
pub(crate) fn content_record_option() -> IndexRecordOption {
    match crate::settings::resolved_content_index_mode() {
        ResolvedContentIndexMode::Basic => IndexRecordOption::Basic,
        ResolvedContentIndexMode::Freqs => IndexRecordOption::WithFreqs,
    }
}

fn build_name_schema() -> Schema {
    let mut sb = Schema::builder();
    sb.add_text_field("path", raw_identifier_options(true));
    // Field norms rank the shorter of two names with the same grams first, which is
    // most often the one meant: "go" finds "GO.pdf".
    let name_indexing = TextFieldIndexing::default()
        .set_tokenizer(NGRAM)
        .set_index_option(IndexRecordOption::Basic);
    sb.add_text_field(
        "name",
        TextOptions::default().set_indexing_options(name_indexing),
    );
    // Kept so that a hit names its device while it is offline.
    sb.add_text_field("source", TextOptions::default().set_stored());
    // Every folder above the file, and its lowercase extension, one exact term each:
    // "under this folder" and "only this extension" are single posting lists.
    sb.add_text_field("dir", raw_identifier_options(false));
    sb.add_text_field("ext", raw_identifier_options(false));
    // The media type, then its `major/*` group: "every video" is one term.
    sb.add_text_field("mime", raw_identifier_options(true));
    // The whole name without its extension (`analysis::stem_key`), so the exact name
    // ranks first even when only a page of candidates is read.
    sb.add_text_field("stem", raw_identifier_options(false));
    // For ranking recent files first among equal matches. The day and not the second: a
    // file saved again the same day keeps its name document (`scan::name_doc_stale`).
    sb.add_u64_field("mtime_day", NumericOptions::default().set_fast());
    sb.build()
}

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

pub(crate) struct ContentFields {
    pub path: Field,
    pub body: Field,
}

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

/// Opens an existing index for a command that only reads, without ever repairing it:
/// [`open_or_create`] would delete an index of another schema under the service
/// that writes it.
pub fn open_read_only(dir: &Path) -> Result<Index> {
    open_read_only_with(dir, crate::nosync_dir::NoFsyncDirectory::open)
}

/// [`open_read_only`] for searching, mapped for small random reads (see
/// `NoFsyncDirectory::open_for_queries`). Commands that walk every document keep the
/// kernel's read-ahead.
pub fn open_for_queries(dir: &Path) -> Result<Index> {
    open_read_only_with(dir, crate::nosync_dir::NoFsyncDirectory::open_for_queries)
}

/// A reader for answering queries, which read only the few store blocks of their page:
/// it caches 8 decompressed blocks per segment instead of tantivy's 100.
pub fn query_reader(index: &Index) -> Result<tantivy::IndexReader> {
    Ok(index
        .reader_builder()
        .doc_store_cache_num_blocks(8)
        .try_into()?)
}

/// A reader of what `index` holds when called. One that follows later commits keeps a
/// thread and an inotify watch until the index is closed.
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
        // The stored schema decides: this process may resolve another mode from its own
        // memory limit than the writer did.
        register_body_tokenizer(&index);
    }
    Ok(index)
}

/// Opens the name index, creating it on first use and recreating it when it is damaged
/// or of another schema.
///
/// # Errors
///
/// When the directory cannot be created, when the system fails the open, which leaves
/// the index as it is, or when a damaged index cannot be recreated.
pub fn open_or_create(dir: &Path) -> Result<Index> {
    let index = open_or_create_with_schema(dir, build_name_schema, |schema| {
        *schema == build_name_schema()
    })?;
    register_name_tokenizer(&index);
    Ok(index)
}

/// [`open_or_create`] for the content index.
pub fn open_content_or_create(dir: &Path) -> Result<Index> {
    let index = open_or_create_with_schema(dir, build_content_schema, reusable_content_schema)?;
    register_body_tokenizer(&index);
    Ok(index)
}

/// Whether an existing content index of `schema` is kept. In `auto` mode either posting
/// detail is: the service resolves the mode by its `MemoryHigh` and a shell by the
/// machine's RAM, so applying it at every open would rebuild the index each time the
/// two alternate.
fn reusable_content_schema(schema: &Schema) -> bool {
    match crate::settings::content_index_mode() {
        ContentIndexMode::Auto => content_record_of(schema).is_some(),
        ContentIndexMode::Basic | ContentIndexMode::Freqs => *schema == build_content_schema(),
    }
}

/// `None` when `schema` is not a content index's.
fn content_record_of(schema: &Schema) -> Option<IndexRecordOption> {
    [IndexRecordOption::Basic, IndexRecordOption::WithFreqs]
        .into_iter()
        .find(|record| *schema == build_content_schema_for(*record))
}

/// The posting detail `index` holds, which in `auto` mode may differ from what the
/// settings resolve to; `None` when it is not a content index.
pub fn stored_content_mode(index: &Index) -> Option<ResolvedContentIndexMode> {
    content_record_of(&index.schema()).map(|record| {
        if record == IndexRecordOption::Basic {
            ResolvedContentIndexMode::Basic
        } else {
            ResolvedContentIndexMode::Freqs
        }
    })
}

/// Sets the posting detail without the environment, which other running tests share.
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

/// Whether the system failed the open, which says nothing of the files. Tantivy reports
/// a truncated or foreign file as an I/O error without a system code. EIO counts as
/// damage: a block with a wrong checksum gives it at every read, and the service would
/// never start again.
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

/// Opens the index and every segment of it. Writes skip `fsync` (see
/// [`crate::nosync_dir`]), so a power cut can leave `meta.json` naming segments that
/// never reached the disk: that has to fail here, where the caller recreates the index,
/// and not at the first query.
fn open_existing(dir: &Path) -> Result<Index> {
    open_existing_with(dir, crate::nosync_dir::NoFsyncDirectory::open)
}

fn open_existing_with(
    dir: &Path,
    directory: fn(&Path) -> tantivy::Result<crate::nosync_dir::NoFsyncDirectory>,
) -> Result<Index> {
    let index = Index::open(directory(dir)?)?;
    fixed_reader(&index).context("open index reader")?;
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

pub(crate) fn recreate_on_disk(dir: &Path) -> Result<Index> {
    let index = recreate(dir, build_name_schema)?;
    register_name_tokenizer(&index);
    Ok(index)
}

pub fn recreate_content_on_disk(dir: &Path) -> Result<Index> {
    let index = recreate(dir, build_content_schema)?;
    register_body_tokenizer(&index);
    Ok(index)
}

pub fn is_content_state_synced(dir: &Path) -> bool {
    content_state_sync_marker(dir).exists()
}

pub fn mark_content_state_synced(dir: &Path) -> Result<()> {
    let marker = content_state_sync_marker(dir);
    if marker.exists() {
        return Ok(()); // a pass ends here each time: spare the write
    }
    std::fs::write(marker, b"1\n")
        .with_context(|| format!("write content sync marker {}", dir.display()))
}

fn content_state_sync_marker(dir: &Path) -> std::path::PathBuf {
    dir.join(".content-state-synced")
}

/// Whether the index was swept for documents without a content row, which costs a walk
/// of every live document. Only [`crate::content::clear_content_state`] leaves such
/// documents, and it clears this marker.
pub(crate) fn is_unreferenced_pruned(dir: &Path) -> bool {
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

pub(crate) fn clear_unreferenced_pruned(dir: &Path) {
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

/// For the changes the watcher hears, and for the content index.
pub(crate) fn background_writer(index: &Index) -> Result<IndexWriter<TantivyDocument>> {
    low_impact_writer(index, BACKGROUND_WRITER_BYTES)
}

/// With the memory budget of a full walk.
pub fn bulk_writer(index: &Index) -> Result<IndexWriter<TantivyDocument>> {
    let budget = if crate::settings::low_memory_machine() {
        LOW_MEMORY_BULK_WRITER_BYTES
    } else {
        BULK_WRITER_BYTES
    };
    low_impact_writer(index, budget)
}

/// The indexed paths equal to `path` or below it.
pub(crate) fn indexed_tree(
    searcher: &tantivy::Searcher,
    field: tantivy::schema::Field,
    path: &str,
) -> Result<Vec<String>> {
    let (low, high) = crate::sqlite::subtree_range(path);
    let mut found = Vec::new();
    for segment in searcher.segment_readers() {
        let paths = segment.inverted_index(field)?;
        // The term of a deleted document stays until a merge.
        let indexed = |term: &TermInfo| -> Result<bool> {
            let Some(alive) = segment.alive_bitset() else {
                return Ok(true);
            };
            let documents = paths.read_postings_from_terminfo(term, IndexRecordOption::Basic)?;
            Ok(documents.doc_freq_given_deletes(alive) > 0)
        };
        if let Some(term) = paths.terms().get(path)?
            && indexed(&term)?
        {
            found.push(path.to_owned());
        }
        let mut below = paths.terms().range().ge(&low).lt(&high).into_stream()?;
        while below.advance() {
            if indexed(below.value())? {
                found.push(String::from_utf8_lossy(below.key()).into_owned());
            }
        }
    }
    Ok(found)
}

/// Deletes every document of either index, or those of the folder `within` and below,
/// except those of the folders `kept` and below. It includes what `writer` has not
/// committed, which `delete_all_documents` leaves.
pub(crate) fn delete_except(
    writer: &IndexWriter<TantivyDocument>,
    path: Field,
    within: Option<&Path>,
    kept: &[PathBuf],
) -> Result<()> {
    use std::ops::Bound;
    use tantivy::query::{AllQuery, BooleanQuery, Occur, Query, RangeQuery, TermQuery};
    let term = |text: &str| tantivy::Term::from_field_text(path, text);
    let in_tree = |folder: &Path| -> Box<dyn Query> {
        let folder = folder.to_string_lossy();
        let (low, high) = crate::sqlite::subtree_range(&folder);
        Box::new(BooleanQuery::union(vec![
            Box::new(TermQuery::new(term(&folder), IndexRecordOption::Basic)),
            Box::new(RangeQuery::new(
                Bound::Included(term(&low)),
                Bound::Excluded(term(&high)),
            )),
        ]))
    };
    let deleted = within.map_or_else(|| Box::new(AllQuery) as Box<dyn Query>, in_tree);
    let mut clauses = vec![(Occur::Must, deleted)];
    clauses.extend(kept.iter().map(|folder| (Occur::MustNot, in_tree(folder))));
    writer.delete_query(Box::new(BooleanQuery::new(clauses)))?;
    Ok(())
}

/// Merges every segment into one and closes the writer. `reindex` writes with
/// [`tantivy::indexer::NoMergePolicy`] and ends here: tantivy's own policy would
/// rewrite the same documents in each larger merge.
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

/// Whether to merge every segment into one: when a tenth of the index has changed,
/// since Tantivy never merges a large segment for its deletes. A new file lands outside
/// the largest segment, a removed one is a deletion and an edit is both, so the larger
/// of the two counts each changed file once.
pub(crate) fn worth_compacting(segments: &[(u32, u32)]) -> bool {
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

/// Visits the `path` of every live document of either index, so it cannot use
/// [`fields`].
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
