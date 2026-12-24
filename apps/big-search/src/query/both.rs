//! The `both` mode: name and content matches merged into ranked bands.
use super::content::{content_hits, top_documents};
use super::names::{NameMatch, ranked_names};
use super::{Filter, Hit, MatchKind};
use crate::index::content_fields;
use anyhow::Result;
use std::collections::HashMap;
use tantivy::schema::IndexRecordOption;
use tantivy::{DocAddress, DocSet, IndexReader, Score, TERMINATED, Term};

/// A name match, with the score its body has when the content search found the
/// file too. BM25 over different indexes and fields is not one scale, so the
/// two are never blended: the hit reports its name score.
struct Candidate {
    hit: Hit,
    name_match: NameMatch,
    body_score: Option<Score>,
}

/// Filename ∪ content matches, ranked by band and then by relevance within it:
/// files matching in both name and content rank highest, then name-only,
/// then content-only. Returns the first `read` of them and how many there are;
/// each index gives at most `limit` candidates, and so does the merge.
///
/// The order depends on `limit`, never on `read`, and is total: the same on
/// every run for the same input. Within `Both`, the filename score leads and
/// the content score is secondary evidence.
///
/// The final tie-break is the path, raw rather than folded: determinism is all
/// it has to provide, and folding would allocate a second string per candidate.
/// That tie-break carries more weight than it looks: the name field is indexed
/// as ngrams with [`tantivy::schema::IndexRecordOption::Basic`], which stores no term
/// frequencies, so BM25 over it gives every document matching the same grams
/// the same score (`alpha.md` and `alpha_alpha.md` tie for `alpha`). The name
/// band is therefore mostly one big tie, and the path is what actually orders
/// it. The content band does rank, because the body field keeps frequencies.
pub(crate) fn search_both(
    reader: &IndexReader,
    content_reader: &IndexReader,
    q: &str,
    filter: &Filter,
    limit: usize,
    read: usize,
) -> Result<(Vec<Hit>, usize)> {
    // The content index knows no folder or type, but the name index does:
    // narrowed there, the names spend the limit on files the filter keeps.
    let names = ranked_names(reader, q, filter, limit)?;
    let bodies = content_reader.searcher();
    let mut body_only = top_documents(&bodies, q, limit)?;

    let mut candidates = join_bodies(names, &bodies, &mut body_only)?;
    candidates.sort_by(|a, b| {
        // A name the content search found too comes first.
        b.body_score
            .is_some()
            .cmp(&a.body_score.is_some())
            .then_with(|| b.name_match.cmp(&a.name_match))
            .then_with(|| b.hit.score.total_cmp(&a.hit.score))
            .then_with(|| {
                let score_of = |candidate: &Candidate| candidate.body_score.unwrap_or_default();
                score_of(b).total_cmp(&score_of(a))
            })
            .then_with(|| a.hit.path.cmp(&b.hit.path))
    });
    let total = (candidates.len() + body_only.len()).min(limit);
    let read = read.min(total);
    let mut hits: Vec<Hit> = candidates
        .into_iter()
        .take(read)
        .map(|candidate| candidate.hit)
        .collect();
    let missing = read - hits.len();
    hits.extend(best_bodies(&bodies, &body_only, missing)?);
    Ok((hits, total))
}

/// Gives each name its body score, and takes the bodies found that way out of
/// `body_only`.
///
/// The names are looked up in the content index rather than its documents
/// read: a lookup costs a fraction of a stored document, and there are as many
/// as names, not as many as files that hold a common word.
fn join_bodies(
    names: Vec<(NameMatch, Hit)>,
    bodies: &tantivy::Searcher,
    body_only: &mut Vec<(Score, DocAddress)>,
) -> Result<Vec<Candidate>> {
    let path = content_fields(bodies.index())?.path;
    let mut body_scores: HashMap<DocAddress, Score> = body_only
        .iter()
        .map(|&(score, address)| (address, score))
        .collect();
    let mut candidates: Vec<Candidate> = names
        .into_iter()
        .map(|(name_match, hit)| Candidate {
            hit,
            name_match,
            body_score: None,
        })
        .collect();
    if body_scores.is_empty() {
        return Ok(candidates);
    }
    // The order of the term dictionary: neighbors share its pages.
    candidates.sort_unstable_by(|a, b| a.hit.path.cmp(&b.hit.path));
    for (segment, ordinal) in bodies.segment_readers().iter().zip(0..) {
        let inverted = segment.inverted_index(path)?;
        for candidate in &mut candidates {
            let term = Term::from_field_text(path, &candidate.hit.path);
            let Some(mut postings) = inverted.read_postings(&term, IndexRecordOption::Basic)?
            else {
                continue;
            };
            // Postings keep the replaced versions of a file until a merge; the
            // search returned only live ones.
            while postings.doc() != TERMINATED {
                let address = DocAddress::new(ordinal, postings.doc());
                if let Some(score) = body_scores.remove(&address) {
                    candidate.body_score = Some(score);
                    candidate.hit.match_kind = MatchKind::Both;
                }
                postings.advance();
            }
        }
    }
    body_only.retain(|(_, address)| body_scores.contains_key(address));
    Ok(candidates)
}

/// The first `count` of `ranked`, which is best first, with equal scores
/// ordered by path.
fn best_bodies(
    bodies: &tantivy::Searcher,
    ranked: &[(Score, DocAddress)],
    count: usize,
) -> Result<Vec<Hit>> {
    let Some(&(last_score, _)) = count.checked_sub(1).and_then(|last| ranked.get(last)) else {
        return Ok(Vec::new());
    };
    // Every tie of the last one is read: the path that orders them is stored.
    let end = ranked.partition_point(|(score, _)| *score >= last_score);
    let mut hits = content_hits(bodies, &ranked[..end])?;
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.path.cmp(&b.path))
    });
    hits.truncate(count);
    Ok(hits)
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
