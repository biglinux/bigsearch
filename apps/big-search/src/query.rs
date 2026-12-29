//! Query engine: name, content and combined searches, then the filters,
//! paging and metadata a client sees.
use crate::catalogue::ListOrder;
use crate::index::fields;
use anyhow::{Context, Result};
use std::path::Path;
use tantivy::IndexReader;
use tantivy::query::Query;

mod both;
mod content;
mod listing;
mod names;
#[cfg(test)]
#[cfg(not(miri))]
mod tests;

pub(crate) use both::search_both;
use content::count_content;
pub(crate) use content::search_content;
pub(crate) use listing::list_matching;
pub use listing::{count, list_paths};
pub use names::search;
use names::{count_names, indexed_mime};

// Wire types (Hit/Filter/Page/QueryOutcome) live in the shared `big-indexd-client`
// crate so the daemon and its GUI clients cannot drift; the daemon adds the engine.
pub use big_indexd_client::{EntryKind, Filter, Hit, MatchKind, Mode, Page, QueryOutcome};

/// Ceiling on candidates pulled from the index before filtering/paging. Bounds the
/// daemon's work (and `stat` count) per request regardless of how broad the query is.
/// Shared with clients: it caps `QueryOutcome::total`, so they can tell an exact
/// count from a floor.
use big_indexd_client::{CANDIDATE_CEILING, MAX_QUERY_CHARS};

pub struct QueryIndexes<'a> {
    pub name: &'a IndexReader,
    pub content: Option<&'a IndexReader>,
    /// The recorded `(mtime, size)` of every catalogued path, which orders and
    /// counts the `list` and `largest` modes.
    pub catalogue: &'a crate::catalogue::CatalogueReader,
}

/// One page of the catalogue in `order`, its exact total and the page size.
/// The page is what gets `stat`ed, so it stays under the same ceiling as the
/// candidates of the other modes; the client pages past it.
fn catalogue_page(
    indexes: &QueryIndexes<'_>,
    filter: &Filter,
    order: ListOrder,
    page: &Page,
) -> Result<(Vec<Hit>, usize, usize)> {
    let limit = page.limit.min(CANDIDATE_CEILING);
    let (total, paths) = indexes.catalogue.list(filter, order, page.offset, limit)?;
    let hits = paths
        .into_iter()
        .map(|path| Hit {
            name: file_name(&path),
            source: crate::settings::source_name(Path::new(&path)),
            path,
            ..Default::default()
        })
        .collect();
    Ok((hits, total, limit))
}

/// The part of `q` that is searched for: whole words within
/// [`MAX_QUERY_CHARS`]. Every word becomes terms to look up, and a word cut in
/// two would be found nowhere; one word longer than that is cut.
fn searched_words(q: &str) -> &str {
    let Some((end, next)) = q.char_indices().nth(MAX_QUERY_CHARS) else {
        return q;
    };
    let head = &q[..end];
    if next.is_whitespace() {
        return head;
    }
    head.rsplit_once(char::is_whitespace)
        .map_or(head, |(words, _)| words)
}

/// Run a full query: base search → cheap path filters → `stat`-based date/size
/// filters → page → metadata enrichment. Everything the GUI would otherwise do
/// (and leak over) happens here, server-side and bounded.
///
/// The `list` and `largest` modes instead read the catalogue, newest or
/// largest first, with an exact `total`; see
/// [`crate::catalogue::CatalogueReader::list`].
///
/// # Errors
///
/// Returns an error when an index or the catalogue cannot be read, or a content mode runs
/// without a content index.
pub fn run_query(
    indexes: QueryIndexes<'_>,
    q: &str,
    mode: Mode,
    filter: &Filter,
    page: &Page,
    include_origin: bool,
    origin_reader: Option<&crate::origin::OriginReader>,
) -> Result<QueryOutcome> {
    let q = searched_words(q);
    // The name index holds the type of every hit, a content hit's included.
    let names = indexes.name.searcher();
    let name_fields = fields(names.index())?;

    // "Every picture under my home folder" wants the newest ones and how many
    // there are, and "large and old" the largest: only the catalogue's recorded
    // mtimes and sizes answer that without a `stat` per file. A type filter
    // needs the name index, which knows the type of a file whose name does not
    // tell it, and which entries are folders, so those filters keep the
    // unordered, ceiling-capped index listing.
    let order = match mode {
        Mode::List => Some(ListOrder::Newest),
        Mode::Largest => Some(ListOrder::Largest),
        Mode::Name | Mode::Content | Mode::Both => None,
    };
    let (mut hits, total, limit, truncated) = if let Some(order) = order
        && filter.mime.is_empty()
        && filter.kind.is_none()
    {
        let (hits, total, limit) = catalogue_page(&indexes, filter, order, page)?;
        (hits, total, limit, false)
    } else {
        let (kept, total, truncated) =
            ranked(&indexes, q, mode, filter, page, &names, &name_fields)?;
        let hits = kept
            .into_iter()
            .skip(page.offset)
            .take(page.limit)
            .collect();
        (hits, total, page.limit, truncated)
    };
    let end = page.offset.saturating_add(limit);
    let next_offset = (end < total).then_some(end);

    // Paths that vanished since they were catalogued are dropped from the page
    // without renumbering: the next page still starts where this one ended, so
    // nothing is skipped, and `total` overcounts them until the watcher removes
    // them.
    enrich_page(&mut hits, &names, &name_fields);
    if include_origin && let Some(origin_reader) = origin_reader {
        origin_reader.attach_summaries(&mut hits);
    }

    Ok(QueryOutcome {
        hits,
        total,
        next_offset,
        content_pending: 0, // the daemon overwrites this from its live gauge
        truncated,
    })
}

/// Every candidate of the index-backed modes that passes `filter`, in rank
/// order, how many match in all, and whether the base search stopped at the
/// ceiling.
fn ranked(
    indexes: &QueryIndexes<'_>,
    q: &str,
    mode: Mode,
    filter: &Filter,
    page: &Page,
    names: &tantivy::Searcher,
    name_fields: &crate::index::Fields,
) -> Result<(Vec<Hit>, usize, bool)> {
    let (paged, fetch) = candidates_to_read(mode, filter, page);
    let (base, counted) = search_by_mode(indexes, q, mode, filter, paged, fetch)?;
    // `Both` counts what it merged, from candidates it stopped at the ceiling.
    let merged = if mode == Mode::Both { counted } else { None };
    let truncated = merged.unwrap_or(base.len()) >= CANDIDATE_CEILING;
    let mut kept = keep_path_matches(base, filter);
    keep_type_matches(&mut kept, filter, names, name_fields);
    keep_stat_matches(&mut kept, filter);
    let total = counted.map_or(kept.len(), |counted| counted.max(kept.len()));
    Ok((kept, total, truncated))
}

/// The base search of `mode`, and the count of a paged query whose page did
/// not read every match.
fn search_by_mode(
    indexes: &QueryIndexes<'_>,
    q: &str,
    mode: Mode,
    filter: &Filter,
    paged: bool,
    fetch: usize,
) -> Result<(Vec<Hit>, Option<usize>)> {
    let content_reader = || {
        indexes
            .content
            .context("content index required for content search")
    };
    let base = match mode {
        Mode::Content => search_content(content_reader()?, q, fetch)?,
        Mode::Both => {
            let (hits, total) = search_both(
                indexes.name,
                content_reader()?,
                q,
                filter,
                CANDIDATE_CEILING,
                fetch,
            )?;
            return Ok((hits, paged.then_some(total)));
        }
        // Everything the index holds, for a caller that is narrowing by
        // filter rather than by words: "every PDF under my home folder" has
        // no text to search for, and the name search finds nothing without a
        // word.
        Mode::List | Mode::Largest => list_matching(indexes.name, filter, CANDIDATE_CEILING)?,
        Mode::Name => search(indexes.name, q, filter, fetch)?,
    };
    // The count of a paged query comes from the postings, up to the ceiling,
    // without reading documents. Names are counted before the exact-match
    // post-filter, so it can run over what paging reaches. A search that
    // returned fewer candidates than it asked for has read every match, and
    // its own count is exact.
    let counted = if paged && base.len() >= fetch {
        Some(match mode {
            Mode::Content => count_content(content_reader()?, q, CANDIDATE_CEILING)?,
            _ => count_names(indexes.name, q, filter, CANDIDATE_CEILING)?,
        })
    } else {
        None
    };
    Ok((base, counted))
}

/// Whether the query is paged, and how many candidates the base search reads.
///
/// Only what the page needs is read when the index can answer every filter
/// itself: the date and size filters need a `stat` of each candidate, and the
/// content index, which `Both` reads too, knows no folder, extension or type.
/// Otherwise every candidate up to the ceiling is read. Reading every stored
/// candidate for one page would be most of a query's cost, and on a cold disk
/// thousands of scattered reads.
fn candidates_to_read(mode: Mode, filter: &Filter, page: &Page) -> (bool, usize) {
    let stat_filters = filter.mtime.is_some() || filter.size.is_some();
    let path_filters = filter.under.is_some()
        || !filter.ext.is_empty()
        || !filter.mime.is_empty()
        || filter.kind.is_some();
    let paged = !matches!(mode, Mode::List | Mode::Largest)
        && !stat_filters
        && !(matches!(mode, Mode::Content | Mode::Both) && path_filters);
    let fetch = if paged {
        // Room for names the post-filter turns away and files gone since. A
        // page of no hits still counts, and Tantivy refuses to collect none.
        page.offset
            .saturating_add(page.limit.saturating_mul(2))
            .clamp(1, CANDIDATE_CEILING)
    } else {
        CANDIDATE_CEILING
    };
    (paged, fetch)
}

/// The stored documents at `addresses`, in that order, read in the store's
/// own: the store is compressed in blocks, and thousands of hits read by rank
/// would decompress the same block again and again, or seek for it.
fn stored_documents(
    searcher: &tantivy::Searcher,
    addresses: &[tantivy::DocAddress],
) -> Vec<tantivy::Result<tantivy::TantivyDocument>> {
    let mut by_address: Vec<usize> = (0..addresses.len()).collect();
    by_address.sort_unstable_by_key(|&rank| addresses[rank]);
    let mut read: Vec<_> = by_address
        .into_iter()
        .map(|rank| (rank, searcher.doc(addresses[rank])))
        .collect();
    read.sort_unstable_by_key(|(rank, _)| *rank);
    read.into_iter().map(|(_, document)| document).collect()
}

/// The hits inside `filter.under` with one of `filter.ext`. Cheap, path-only
/// filters run first: they shrink the set before any `stat`.
fn keep_path_matches(base: Vec<Hit>, filter: &Filter) -> Vec<Hit> {
    let under = filter.under.as_deref().map(|d| d.trim_end_matches('/'));
    let exts: Vec<String> = filter
        .ext
        .iter()
        .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
        .collect();
    base.into_iter()
        .filter(|h| under.is_none_or(|d| is_under(&h.path, d)))
        // Borrow the extension once per candidate instead of building a
        // lowercase `String` per wanted extension.
        .filter(|h| {
            exts.is_empty() || {
                let ext = Path::new(&h.path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or_default();
                exts.iter().any(|wanted| wanted.eq_ignore_ascii_case(ext))
            }
        })
        .collect()
}

/// The hits of one of `filter.mime` and of `filter.kind`, typed from the name
/// index when the hit carries no type.
fn keep_type_matches(
    kept: &mut Vec<Hit>,
    filter: &Filter,
    names: &tantivy::Searcher,
    name_fields: &crate::index::Fields,
) {
    if !filter.mime.is_empty() || filter.kind.is_some() {
        kept.retain_mut(|h| {
            if h.mime.is_empty() {
                h.mime = indexed_mime(names, name_fields, &h.path);
            }
            let folder = h.mime == crate::mime::DIRECTORY;
            (filter.mime.is_empty()
                || filter
                    .mime
                    .iter()
                    .any(|wanted| crate::mime::matches(&h.mime, wanted)))
                && filter
                    .kind
                    .is_none_or(|kind| folder == (kind == EntryKind::Folder))
        });
    }
}

/// Expensive filters (date/size) need metadata: stat each survivor once.
fn keep_stat_matches(kept: &mut Vec<Hit>, filter: &Filter) {
    if filter.mtime.is_some() || filter.size.is_some() {
        kept.retain(|h| {
            let Some((mt, sz)) = crate::catalogue::meta(Path::new(&h.path)) else {
                return false; // vanished between index and query
            };
            filter.mtime.is_none_or(|[lo, hi]| mt >= lo && mt <= hi)
                && filter.size.is_none_or(|[lo, hi]| sz >= lo && sz <= hi)
        });
    }
}

/// Fills in the extension, type and metadata of the visible page.
///
/// A hit that will not stat is one of two very different things, and the
/// caller renders `available == false` as "offline · on `device`". Deciding
/// that by existence alone would announce every *deleted* file as living on
/// an unplugged disk named after the user's home directory. Only a source
/// that is kept while unreachable (removable/network) may claim it; anything
/// else is simply gone and is dropped from the results.
fn enrich_page(hits: &mut Vec<Hit>, names: &tantivy::Searcher, name_fields: &crate::index::Fields) {
    let mut offline_sources = OfflineSources::default();
    hits.retain_mut(|h| {
        h.ext = crate::extract::ext_of(Path::new(&h.path)).unwrap_or_default();
        let metadata = std::fs::symlink_metadata(&h.path).ok();
        if h.mime.is_empty() {
            // The index takes three reads on a cold disk; the name nearly
            // always says the same.
            h.mime = metadata
                .as_ref()
                .and_then(|metadata| crate::mime::of_name(Path::new(&h.path), metadata))
                .unwrap_or_else(|| indexed_mime(names, name_fields, &h.path));
        }
        if let Some(metadata) = metadata {
            (h.mtime, h.size) = crate::catalogue::meta_pair(&metadata);
            h.available = true;
            return true;
        }
        offline_sources.is_retained_offline(Path::new(&h.path))
    });
}

/// Answers "is this path on a source we keep catalogued while it is unreachable?"
/// once per source instead of once per hit.
///
/// [`crate::settings::is_available`] reads the source directory, so asking per result
/// would mean a `read_dir` for every missing file in a page.
#[derive(Default)]
pub(crate) struct OfflineSources {
    /// Source id → whether it is retained *and* currently unreachable.
    answered: std::collections::HashMap<String, bool>,
}

impl OfflineSources {
    pub(crate) fn is_retained_offline(&mut self, path: &Path) -> bool {
        let Some(source) = crate::settings::sources().owner(path) else {
            return false; // no configured owner → nothing claims it
        };
        if !source.retained_when_unavailable() {
            return false; // a normal source: a missing file is a deleted file
        }
        *self
            .answered
            .entry(source.id.clone())
            .or_insert_with(|| !crate::settings::is_available(source))
    }
}

/// The last component of `path`; empty for none.
fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Whether `path` is inside directory `dir`, which is not inside itself. An
/// empty `dir`, the root with its slash trimmed, holds everything.
fn is_under(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Matches of `query` in the index, counted up to `cap`: the posting lists
/// are walked, nothing is scored and no document is read.
fn count_capped(searcher: &tantivy::Searcher, query: &dyn Query, cap: usize) -> Result<usize> {
    let weight = query.weight(tantivy::query::EnableScoring::disabled_from_searcher(
        searcher,
    ))?;
    let mut total = 0usize;
    for segment in searcher.segment_readers() {
        total += weight.count(segment)? as usize;
        if total >= cap {
            return Ok(cap);
        }
    }
    Ok(total)
}
