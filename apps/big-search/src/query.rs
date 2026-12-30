//! The query engine: a base search of names, content or both, then the filters, paging
//! and metadata a client sees.
//!
//! The words come from `analysis`. Reading requests off the socket belongs to `ipc`;
//! the wire types are `big-indexd-client`'s, shared so that the service and its clients
//! cannot drift.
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

pub use big_indexd_client::{EntryKind, Filter, Hit, MatchKind, Mode, Page, QueryOutcome};

use big_indexd_client::{CANDIDATE_CEILING, MAX_QUERY_CHARS};

pub struct QueryIndexes<'a> {
    pub name: &'a IndexReader,
    pub content: Option<&'a IndexReader>,
    /// Orders and counts the `list` and `largest` modes.
    pub catalogue: &'a crate::catalogue::CatalogueReader,
}

/// One page of the catalogue in `order`, its exact total and the page size. Each hit is
/// `stat`ed, so a page stays under [`CANDIDATE_CEILING`]; the client pages past it.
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
            source: crate::sources::name_of(Path::new(&path)),
            path,
            ..Default::default()
        })
        .collect();
    Ok((hits, total, limit))
}

/// The part of `q` that is searched for: whole words within [`MAX_QUERY_CHARS`], since
/// a word cut in two would be found nowhere. A single longer word is cut.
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

/// Answers one page of a query. The path filters run before the date and size filters,
/// which cost a `stat` per hit.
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
    // Holds the type of every hit, a content hit's included.
    let names = indexes.name.searcher();
    let name_fields = fields(names.index())?;

    // Only the catalogue orders by recorded mtime or size and counts exactly without a
    // `stat` per file. It knows neither types nor which entries are folders, so those
    // filters use the name index, unordered and capped.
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

    // Files gone since they were catalogued leave the page without renumbering, so the
    // next page still starts where this one ended. `total` counts them until the
    // watcher removes them.
    enrich_page(&mut hits, &names, &name_fields);
    if include_origin && let Some(origin_reader) = origin_reader {
        origin_reader.attach_summaries(&mut hits);
    }

    Ok(QueryOutcome {
        hits,
        total,
        next_offset,
        content_pending: 0, // the service fills it in
        truncated,
    })
}

/// The candidates that pass `filter` in rank order, how many match in all, and whether
/// the base search stopped at the ceiling.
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
    // `Both` counts what it merged, from candidates that stop at the ceiling.
    let merged = if mode == Mode::Both { counted } else { None };
    let truncated = merged.unwrap_or(base.len()) >= CANDIDATE_CEILING;
    let mut kept = keep_path_matches(base, filter);
    keep_type_matches(&mut kept, filter, names, name_fields);
    keep_stat_matches(&mut kept, filter);
    let total = counted.map_or(kept.len(), |counted| counted.max(kept.len()));
    Ok((kept, total, truncated))
}

/// The base search of `mode`, and the count of a paged query whose page did not read
/// every match.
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
        // Words are not required here, and the name search finds nothing without one.
        Mode::List | Mode::Largest => list_matching(indexes.name, filter, CANDIDATE_CEILING)?,
        Mode::Name => search(indexes.name, q, filter, fetch)?,
    };
    // Counted from the postings up to the ceiling, reading no document. Names are
    // counted before the exact-match filter, which can turn some away. Fewer candidates
    // than asked for means that every match was read, and their own count is exact.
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

/// Whether the query is paged, and how many candidates the base search reads: only the
/// page's when the index answers every filter, else all up to the ceiling. The date and
/// size filters need a `stat`, and the content index knows no folder, extension or
/// type.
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
        // Room for names the exact match turns away and files gone since. A page of no
        // hits still counts, and tantivy refuses to collect none.
        page.offset
            .saturating_add(page.limit.saturating_mul(2))
            .clamp(1, CANDIDATE_CEILING)
    } else {
        CANDIDATE_CEILING
    };
    (paged, fetch)
}

/// The documents at `addresses`, in that order, but read in the store's: it is
/// compressed in blocks, and reading by rank would decompress the same block again and
/// again.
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

/// These filters read only the path, so they run before any `stat`.
fn keep_path_matches(base: Vec<Hit>, filter: &Filter) -> Vec<Hit> {
    let under = filter.under.as_deref().map(|d| d.trim_end_matches('/'));
    let exts: Vec<String> = filter
        .ext
        .iter()
        .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
        .collect();
    base.into_iter()
        .filter(|h| under.is_none_or(|d| is_under(&h.path, d)))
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

/// The content index holds files alone, and no types.
fn keep_type_matches(
    kept: &mut Vec<Hit>,
    filter: &Filter,
    names: &tantivy::Searcher,
    name_fields: &crate::index::Fields,
) {
    if !filter.mime.is_empty() || filter.kind.is_some() {
        kept.retain_mut(|h| {
            let is_folder = h.mime == crate::mime::DIRECTORY;
            if filter
                .kind
                .is_some_and(|kind| is_folder != (kind == EntryKind::Folder))
            {
                return false;
            }
            if filter.mime.is_empty() {
                return true;
            }
            if h.mime.is_empty() && h.match_kind == MatchKind::Body {
                // Asked of up to the ceiling of hits, which the index answers one
                // stored document at a time.
                h.mime = crate::mime::of_name(Path::new(&h.path), None)
                    .unwrap_or_else(|| indexed_mime(names, name_fields, &h.path));
            }
            filter
                .mime
                .iter()
                .any(|wanted| crate::mime::matches(&h.mime, wanted))
        });
    }
}

fn keep_stat_matches(kept: &mut Vec<Hit>, filter: &Filter) {
    if filter.mtime.is_some() || filter.size.is_some() {
        kept.retain(|h| {
            let Some((mt, sz)) = crate::catalogue::meta(Path::new(&h.path)) else {
                return false; // gone since it was indexed
            };
            filter.mtime.is_none_or(|[lo, hi]| mt >= lo && mt <= hi)
                && filter.size.is_none_or(|[lo, hi]| sz >= lo && sz <= hi)
        });
    }
}

/// Fills in the extension, type and metadata of the page. A hit that cannot be read is
/// dropped as deleted, unless its source is kept while unplugged: only then may the
/// client show it as offline.
fn enrich_page(hits: &mut Vec<Hit>, names: &tantivy::Searcher, name_fields: &crate::index::Fields) {
    let mut offline_sources = OfflineSources::default();
    hits.retain_mut(|h| {
        h.ext = crate::extract::ext_of(Path::new(&h.path)).unwrap_or_default();
        let metadata = std::fs::symlink_metadata(&h.path).ok();
        if h.mime.is_empty() {
            // The index takes three reads on a cold disk, and the name nearly always
            // says the same.
            h.mime = metadata
                .as_ref()
                .and_then(|metadata| crate::mime::of_name(Path::new(&h.path), Some(metadata)))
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

/// Whether a path is on a source kept in the catalogue while it is unplugged, answered
/// once per source: [`crate::sources::Source::is_available`] reads a folder.
#[derive(Default)]
pub(crate) struct OfflineSources {
    /// Source id to whether it is kept while unplugged and is unplugged.
    answered: std::collections::HashMap<String, bool>,
}

impl OfflineSources {
    pub(crate) fn is_retained_offline(&mut self, path: &Path) -> bool {
        let Some(source) = crate::sources::configured().owner(path) else {
            return false;
        };
        self.keeps_unplugged(source)
    }

    /// Whether an unplugged source kept in the catalogue lies below `folder`. No other
    /// source is asked: a share whose server is gone may never answer.
    pub(crate) fn any_below(&mut self, folder: &Path) -> bool {
        crate::sources::configured()
            .all()
            .iter()
            .any(|source| source.path.starts_with(folder) && self.keeps_unplugged(source))
    }

    fn keeps_unplugged(&mut self, source: &crate::sources::Source) -> bool {
        // A file missing from any other source is a deleted one.
        source.retained_when_unavailable()
            && *self
                .answered
                .entry(source.id.clone())
                .or_insert_with(|| !source.is_available())
    }
}

/// Empty when `path` has no last component.
fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `dir` is not inside itself. An empty `dir`, the root with its slash trimmed, holds
/// everything.
fn is_under(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// The matches of `query`, counted up to `cap` by walking the postings.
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
