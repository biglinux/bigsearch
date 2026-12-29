//! Name search: ngram recall via Tantivy, then exact substring post-filter.
use super::{EntryKind, Filter, Hit, count_capped, file_name, stored_documents};
use crate::index::fields;
use anyhow::Result;
use std::collections::HashSet;
use tantivy::collector::TopDocs;
use tantivy::query::{BooleanQuery, ConstScoreQuery, Occur, Query, TermQuery};
use tantivy::schema::{IndexRecordOption, Value};
use tantivy::{IndexReader, TantivyDocument, Term};

/// Fewest candidates read at a time, against a run of names the grams found
/// and the letters turn away.
const MIN_READ: usize = 64;

/// Most candidates one search ranks.
const MAX_CANDIDATES: usize = 50_000;

/// How much larger the pool gets when the letters turned away too many of it.
const POOL_GROWTH: usize = 16;

/// Substring filename search. Returns up to `limit` paths whose file name contains
/// `q` (case-insensitive). A word of one or two letters matches only a whole word
/// of the name.
///
/// # Errors
///
/// Returns an error when the index cannot be read.
pub fn search(reader: &IndexReader, q: &str, filter: &Filter, limit: usize) -> Result<Vec<Hit>> {
    Ok(ranked_names(reader, q, filter, limit)?
        .into_iter()
        .map(|(_, hit)| hit)
        .collect())
}

/// The hits of [`search`], each with how its name answers the query.
pub(super) fn ranked_names(
    reader: &IndexReader,
    q: &str,
    filter: &Filter,
    limit: usize,
) -> Result<Vec<(NameMatch, Hit)>> {
    // A snapshot of the long-lived reader: a reader per query would re-open and
    // mmap every segment.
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

    // Over-fetch for the post-filter, but cap the candidate pool so a huge
    // `limit` (e.g. -a) doesn't allocate an enormous TopDocs heap.
    let mut candidate_limit = limit.saturating_mul(4).clamp(40, MAX_CANDIDATES);
    let mut ranked: Vec<(NameMatch, Hit)> = Vec::with_capacity(limit.min(1024));
    let mut seen_paths = HashSet::with_capacity(limit.min(1024));
    let mut read = 0;
    loop {
        // The order is total, so a larger pool starts with the smaller one.
        let candidates = newest_first_on_ties(&searcher, &query, candidate_limit)?;
        // As many at a time as are still missing: the first ones nearly always
        // fill the page, and a few turned away cost a few more.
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
    // Best match first; within one kind of match, the index's order (a
    // shorter name first) stays.
    ranked.sort_by_key(|(quality, _)| std::cmp::Reverse(*quality));
    Ok(ranked)
}

/// The hit `doc` stores and how its name answers `words`; `None` when it does
/// not: the grams only say the letters are there.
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

/// The top `limit` matches of `query`, each with its score and the day of
/// its last change.
///
/// The day breaks ties, and only ties: among equal matches (the hundreds of
/// "1.png") the newest first instead of the index's order. As a stronger
/// factor it moves known-item queries as often down as up.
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

/// The query for names holding every word in `words`, narrowed by the index
/// clauses of `filter`; `None` when no word gives the index anything to look
/// up (a single CJK character).
///
/// Each word is matched on its own, so a name holds all of them in any order
/// (`raio bruno` finds `Raio-X Bruno ….pdf`). The grams are cut from the same
/// text the field indexes (`analysis::name_text`), spaces at word edges included.
/// Should clauses rank, they never widen: an exact name, then words that
/// start or end where the query does, are lifted above the rest, so they are
/// among the candidates even when only a page of them is read.
fn name_query(f: &crate::index::Fields, words: &[String], filter: &Filter) -> Option<BooleanQuery> {
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    for word in words {
        let chars: Vec<char> = word.chars().collect();
        if is_whole_word_query(word) {
            // One or two letters stand for a name or a word that is exactly them:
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
        // Three-letter grams only: they imply the two-letter ones, whose
        // posting lists are the longest reads on a cold disk. One CJK
        // character is a gram of its own (`index::NameGrams`).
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
    // The folder and the extensions narrow the index's own answer: filtered
    // only afterwards, the candidate ceiling would be spent on whatever
    // matched the words, and `pr` would find no video among thousands of
    // other files.
    clauses.extend(filter_clauses(f, filter));
    Some(BooleanQuery::new(clauses))
}

/// How many names answer `q` under `filter`, up to `cap`, from the index
/// alone: the grams say a name holds the letters, so this can count a rare
/// name the post-filter turns away.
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

/// Score that lifts a name that is exactly the query (see [`name_query`]).
const WHOLE_NAME_SCORE: f32 = 100_000.0;

/// Score added for each query word whose start or end is a word edge in the
/// name, far above what the grams' own BM25 adds, so it orders kinds of match
/// before name length does.
const WORD_EDGE_SCORE: f32 = 1000.0;

/// Whether `word` (folded) stands for a whole word of a name: one or two
/// letters of a spaced script. Two CJK characters are a word on their own and
/// are searched inside names like any longer word.
fn is_whole_word_query(word: &str) -> bool {
    word.chars().count() <= 2 && !word.chars().any(crate::cjk_tokenizer::is_unspaced)
}

/// How a name answers the query: the whole name (without its extension) is
/// the query; then the sum, over the query words, of 3 for a word of the name,
/// 2 for the start of one, 1 for a part of one. Ordered best last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct NameMatch {
    whole_name: bool,
    words: u32,
}

/// `None` when the name does not hold every query word the way it must: a
/// short word as a word of its own, a longer one anywhere.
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
        // The key the index stores for the name, so a hit ranks as whole
        // exactly when the stem query would find it.
        whole_name: crate::analysis::stem_key(name) == words.join(" "),
        words: quality,
    })
}

/// The index clauses for `filter.under`, `filter.ext`, `filter.mime` and
/// `filter.kind`, none for a filter without them: the folder is one term of
/// the `dir` field, the extensions and types terms of their own fields, and a
/// folder is its type. `run_query` still checks them afterwards, for the
/// content modes that do not narrow by them.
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
    // A type or a `major/*` group: the document holds both as terms.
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

/// Documents whose `field` holds `text` as one term.
fn term(field: tantivy::schema::Field, text: &str) -> Box<dyn Query> {
    Box::new(TermQuery::new(
        Term::from_field_text(field, text),
        IndexRecordOption::Basic,
    ))
}

/// Documents whose `field` holds any of `texts`.
fn any_of(field: tantivy::schema::Field, texts: impl Iterator<Item = String>) -> Box<dyn Query> {
    let any: Vec<(Occur, Box<dyn Query>)> = texts
        .map(|text| (Occur::Should, term(field, &text)))
        .collect();
    Box::new(BooleanQuery::new(any))
}

/// The exact media type a name document stores; empty for none.
pub(super) fn stored_mime(doc: &TantivyDocument, f: &crate::index::Fields) -> String {
    doc.get_first(f.mime)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

/// The media type the name index holds for `path`, for a hit that came
/// through the content index; empty when it has none.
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
