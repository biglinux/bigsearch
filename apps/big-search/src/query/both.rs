//! The `both` mode: name and content matches merged into ranked bands, files found by
//! both first, then by name, then by content.
use super::content::{content_hits, top_documents};
use super::names::{NameMatch, ranked_names};
use super::{Filter, Hit, MatchKind};
use crate::index::content_fields;
use anyhow::Result;
use std::collections::HashMap;
use tantivy::schema::IndexRecordOption;
use tantivy::{DocAddress, DocSet, IndexReader, Score, TERMINATED, Term};

/// A name match, with the score of its body when the content search found the file too.
/// BM25 over two indexes is not one scale, so the two are never blended: the hit
/// reports its name score.
struct Candidate {
    hit: Hit,
    name_match: NameMatch,
    body_score: Option<Score>,
}

/// The first `read` files of the merge and how many there are. Each index gives at most
/// `limit` candidates, and so does the merge.
///
/// The order is total and depends on `limit`, never on `read`: the band, how the name
/// matches, the name score, the body score, then the path, which only makes ties the
/// same on every run.
pub(crate) fn search_both(
    reader: &IndexReader,
    content_reader: &IndexReader,
    q: &str,
    filter: &Filter,
    limit: usize,
    read: usize,
) -> Result<(Vec<Hit>, usize)> {
    // Narrowed by the filter here: the content index knows no folder or type.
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

/// Gives each name its body score and takes those bodies out of `body_only`. A lookup
/// by path costs a fraction of reading a stored document.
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
            // Postings keep the replaced versions of a file until a merge; the search
            // returned only live ones.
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

/// The first `count` of `ranked`, which is best first, with equal scores ordered by
/// path.
fn best_bodies(
    bodies: &tantivy::Searcher,
    ranked: &[(Score, DocAddress)],
    count: usize,
) -> Result<Vec<Hit>> {
    let Some(&(last_score, _)) = count.checked_sub(1).and_then(|last| ranked.get(last)) else {
        return Ok(Vec::new());
    };
    // Every tie of the last one is read: the path that orders them is stored in the
    // document.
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
