//! Name search: the grams of the name index find candidates, and the letters of each
//! name confirm them. Whole names rank first, then names holding the words, then parts
//! of words.
use super::{EntryKind, Filter, Hit, count_capped, file_name, stored_documents};
use crate::index::fields;
use anyhow::Result;
use std::collections::HashSet;
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, ConstScoreQuery, Occur, Query, TermQuery};
use tantivy::schema::{IndexRecordOption, Value};
use tantivy::{IndexReader, TantivyDocument, Term};

/// Fewest candidates read at a time, against a run of names that the grams found and
/// the letters turn away.
const MIN_READ: usize = 64;

/// Bounds the candidates one search ranks.
const MAX_CANDIDATES: usize = 50_000;

/// How much larger the pool gets when the letters turned away too many of it.
const POOL_GROWTH: usize = 16;

/// At most `limit` files whose name contains every word of `q`, in any case and
/// accents. A word of one or two letters matches only a whole word of the name.
pub fn search(reader: &IndexReader, q: &str, filter: &Filter, limit: usize) -> Result<Vec<Hit>> {
    Ok(ranked_names(reader, q, filter, limit)?
        .into_iter()
        .map(|(_, hit)| hit)
        .collect())
}

/// [`search`] with how each name answers the query.
pub(super) fn ranked_names(
    reader: &IndexReader,
    q: &str,
    filter: &Filter,
    limit: usize,
) -> Result<Vec<(NameMatch, Hit)>> {
    // A snapshot of the long-lived reader: one reader per query would open and map
    // every segment again.
    let searcher = reader.searcher();
    let index = searcher.index();
    let f = fields(index)?;
    let words = crate::analysis::name_words(q);
    if words.is_empty() {
        return Ok(Vec::new());
    }

    let Some(query) = name_query(&f, &words, filter) else {
        return Ok(Vec::new());
    };

    // Room for the names turned away, within a bound on the heap of `TopDocs`.
    let mut candidate_limit = limit.saturating_mul(4).clamp(40, MAX_CANDIDATES);
    let mut ranked: Vec<(NameMatch, Hit)> = Vec::with_capacity(limit.min(1024));
    let mut seen_paths = HashSet::with_capacity(limit.min(1024));
    let mut read = 0;
    loop {
        // The order is total, so a larger pool starts with the smaller one.
        let candidates = newest_first_on_ties(&searcher, &query, candidate_limit)?;
        // As many at a time as are missing: the first ones nearly always fill the page.
        while ranked.len() < limit && read < candidates.len() {
            let missing = (limit - ranked.len()).max(MIN_READ);
            let batch = &candidates[read..candidates.len().min(read + missing)];
            read += batch.len();
            let addresses: Vec<_> = batch.iter().map(|(_, addr)| *addr).collect();
            for (((score, _), _), doc) in batch.iter().zip(stored_documents(&searcher, &addresses))
            {
                let Some((quality, hit)) = name_hit(&doc?, &f, &words, *score) else {
                    continue;
                };
                if seen_paths.insert(hit.path.clone()) {
                    ranked.push((quality, hit));
                }
                if ranked.len() >= limit {
                    break;
                }
            }
        }
        let every_match_read = candidates.len() < candidate_limit;
        if ranked.len() >= limit || every_match_read || candidate_limit == MAX_CANDIDATES {
            break;
        }
        candidate_limit = candidate_limit
            .saturating_mul(POOL_GROWTH)
            .min(MAX_CANDIDATES);
    }
    // A stable sort: within one kind of match, the index's order (shorter names first)
    // stays.
    ranked.sort_by_key(|(quality, _)| std::cmp::Reverse(*quality));
    Ok(ranked)
}

/// `None` when the name does not answer `words`: the grams only say that the letters
/// are there.
fn name_hit(
    doc: &TantivyDocument,
    f: &crate::index::Fields,
    words: &[String],
    score: tantivy::Score,
) -> Option<(NameMatch, Hit)> {
    let stored = |field| doc.get_first(field).and_then(|value| value.as_str());
    let path = stored(f.path)?;
    let name = file_name(path);
    let quality = name_match(&name, words)?;
    let hit = Hit {
        path: path.to_string(),
        name,
        score,
        source: stored(f.source).unwrap_or_default().to_string(),
        mime: stored_mime(doc, f),
        ..Default::default()
    };
    Some((quality, hit))
}

/// The top `limit` matches of `query`, each with its score and the day of its last
/// change, which only breaks ties: as a stronger factor it moves known-item queries as
/// often down as up.
fn newest_first_on_ties(
    searcher: &tantivy::Searcher,
    query: &BooleanQuery,
    limit: usize,
) -> Result<Vec<((tantivy::Score, u64), tantivy::DocAddress)>> {
    Ok(searcher.search(
        query,
        &TopDocs::with_limit(limit).tweak_score(move |segment: &tantivy::SegmentReader| {
            let days = segment
                .fast_fields()
                .u64("mtime_day")
                .ok()
                .map(|column| column.first_or_default_col(0));
            move |doc: tantivy::DocId, score: tantivy::Score| {
                (score, days.as_ref().map_or(0, |days| days.get_val(doc)))
            }
        }),
    )?)
}

/// The names holding every word in any order, narrowed by `filter`; `None` when no word
/// gives the index anything to look up. Its grams are cut from the text the field
/// indexes, spaces at word edges included.
///
/// The `Should` clauses rank and never widen: they lift an exact name, then words that
/// start or end where the query's do, into the candidates a page reads.
fn name_query(f: &crate::index::Fields, words: &[String], filter: &Filter) -> Option<BooleanQuery> {
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    for word in words {
        let chars: Vec<char> = word.chars().collect();
        if is_whole_word_query(word) {
            // "go" is "GO.pdf" or "Contrato GO.pdf", not "Google.pdf".
            let grams = if chars.len() == 1 {
                vec![format!(" {word} ")]
            } else {
                vec![format!(" {word}"), format!("{word} ")]
            };
            for gram in grams {
                clauses.push((Occur::Must, term(f.name, &gram)));
            }
            continue;
        }
        // Three-letter grams imply the two-letter ones, whose posting lists are the
        // longest reads on a cold disk. One CJK character is a gram of its own
        // (`analysis::NameGrams`).
        let mut grams: Vec<String> = if chars.len() < 3 {
            vec![word.clone()]
        } else {
            chars.windows(3).map(|w| w.iter().collect()).collect()
        };
        grams.sort_unstable();
        grams.dedup();
        for gram in &grams {
            clauses.push((Occur::Must, term(f.name, gram)));
        }
        if chars.len() >= 2 {
            let start: String = chars[..2].iter().collect();
            let end: String = chars[chars.len() - 2..].iter().collect();
            for edge in [format!(" {start}"), format!("{end} ")] {
                clauses.push((
                    Occur::Should,
                    Box::new(ConstScoreQuery::new(term(f.name, &edge), WORD_EDGE_SCORE)),
                ));
            }
        }
    }
    if !clauses.iter().any(|(occur, _)| *occur == Occur::Must) {
        return None;
    }
    clauses.push((
        Occur::Should,
        Box::new(ConstScoreQuery::new(
            term(f.stem, &words.join(" ")),
            WHOLE_NAME_SCORE,
        )),
    ));
    // Filtering afterwards would spend the candidate ceiling on names outside the
    // filter.
    clauses.extend(filter_clauses(f, filter));
    Some(BooleanQuery::new(clauses))
}

/// How many names answer `q` under `filter`, up to `cap`, from the grams alone: it can
/// count a rare name whose letters would turn it away.
pub(super) fn count_names(
    reader: &IndexReader,
    q: &str,
    filter: &Filter,
    cap: usize,
) -> Result<usize> {
    let searcher = reader.searcher();
    let f = fields(searcher.index())?;
    match name_query(&f, &crate::analysis::name_words(q), filter) {
        Some(query) => count_capped(&searcher, &query, cap),
        None => Ok(0),
    }
}

/// Lifts a name that is exactly the query (see [`name_query`]).
const WHOLE_NAME_SCORE: f32 = 100_000.0;

/// Added for each query word whose start or end is a word edge in the name. It is far
/// above the grams' own BM25, so the kind of match orders names before their length
/// does.
const WORD_EDGE_SCORE: f32 = 1000.0;

/// One or two letters stand for a whole word of a name. Two CJK characters are searched
/// inside names like a longer word.
fn is_whole_word_query(word: &str) -> bool {
    word.chars().count() <= 2 && !word.chars().any(crate::cjk_tokenizer::is_unspaced)
}

/// How a name answers the query, best last: whether it is the whole name without its
/// extension, then the sum over the query's words of 3 for a word of the name, 2 for
/// the start of one and 1 for a part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct NameMatch {
    whole_name: bool,
    words: u32,
}

/// `None` when a query word is missing: a short one must be a word of its own, a longer
/// one may stand anywhere.
pub(super) fn name_match(name: &str, words: &[String]) -> Option<NameMatch> {
    let text = crate::analysis::name_text(name);
    let name_words: Vec<&str> = text.split(' ').filter(|w| !w.is_empty()).collect();
    let mut quality = 0;
    for word in words {
        quality += if name_words.iter().any(|w| w == word) {
            3
        } else if is_whole_word_query(word) {
            return None;
        } else if name_words.iter().any(|w| w.starts_with(word.as_str())) {
            2
        } else if text.contains(word.as_str()) {
            1
        } else {
            return None;
        };
    }
    Some(NameMatch {
        // The key the index stores, so a hit ranks as whole exactly when the stem query
        // finds it.
        whole_name: crate::analysis::stem_key(name) == words.join(" "),
        words: quality,
    })
}

/// The index clauses of `filter`, none for a filter that asks nothing of the index.
/// [`run_query`](super::run_query) checks the filters again, for the content modes that
/// cannot narrow by them.
pub(super) fn filter_clauses(
    f: &crate::index::Fields,
    filter: &Filter,
) -> Vec<(Occur, Box<dyn Query>)> {
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    // The root holds everything and has no term of its own.
    if let Some(dir) = filter.under.as_deref().map(|d| d.trim_end_matches('/'))
        && !dir.is_empty()
    {
        clauses.push((Occur::Must, term(f.dir, dir)));
    }
    if !filter.ext.is_empty() {
        let exts = filter
            .ext
            .iter()
            .map(|ext| ext.trim_start_matches('.').to_lowercase());
        clauses.push((Occur::Must, any_of(f.ext, exts)));
    }
    // The document holds both its type and its `major/*` group.
    if !filter.mime.is_empty() {
        clauses.push((Occur::Must, any_of(f.mime, filter.mime.iter().cloned())));
    }
    if let Some(kind) = filter.kind {
        let occur = match kind {
            EntryKind::Folder => Occur::Must,
            EntryKind::File => Occur::MustNot,
        };
        clauses.push((occur, term(f.mime, crate::mime::DIRECTORY)));
    }
    clauses
}

fn term(field: tantivy::schema::Field, text: &str) -> Box<dyn Query> {
    Box::new(TermQuery::new(
        Term::from_field_text(field, text),
        IndexRecordOption::Basic,
    ))
}

fn any_of(field: tantivy::schema::Field, texts: impl Iterator<Item = String>) -> Box<dyn Query> {
    let any: Vec<(Occur, Box<dyn Query>)> = texts
        .map(|text| (Occur::Should, term(field, &text)))
        .collect();
    Box::new(BooleanQuery::new(any))
}

/// Empty when the document stores no type.
pub(super) fn stored_mime(doc: &TantivyDocument, f: &crate::index::Fields) -> String {
    doc.get_first(f.mime)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

/// The media type the name index holds for `path`; empty when it has none.
pub(super) fn indexed_mime(
    searcher: &tantivy::Searcher,
    f: &crate::index::Fields,
    path: &str,
) -> String {
    let query = TermQuery::new(
        Term::from_field_text(f.path, path),
        IndexRecordOption::Basic,
    );
    searcher
        .search(&query, &TopDocs::with_limit(1).order_by_score())
        .ok()
        .and_then(|top| top.first().map(|(_, addr)| *addr))
        .and_then(|addr| searcher.doc::<TantivyDocument>(addr).ok())
        .map(|doc| stored_mime(&doc, f))
        .unwrap_or_default()
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
