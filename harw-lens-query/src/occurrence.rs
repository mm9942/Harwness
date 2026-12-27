//! Opt-in query over released revisions, before any top-k or digest collapse.
use crate::{IndexSelector, ReadScope};
use harw_lens_rank::{Bm25Params, bm25_scores, occurrence::rrf_fuse_occurrences};
use harw_lens_types::occurrence::{Occurrence, OccurrenceId, Revision, Scope};
use harw_lens_types::{ByteSpan, Ranked, SourceRef};
use std::collections::BTreeSet;

/// Immutable, already released bytes. The owner bounds reads before allocating.
pub struct Projection {
    pub revision: Revision,
    pub source: SourceRef,
    pub text: String,
    pub spans: Vec<ByteSpan>,
}

/// Implement on the existing trusted request owner. No implicit model or I/O.
/// Bind the scope to the selector, principal, query, purpose, time and generation.
/// Cancellation or any change invalidates the read, including during dispatch.
pub trait Owner {
    fn current(&self, scope: Scope, selector: &IndexSelector, question: &str) -> bool;

    /// Pure metadata decision in the pinned view. None aborts the whole read.
    fn eligible(&self, revision: Revision) -> Option<bool>;

    /// Recheck the native grant and resolve exactly this revision and its SourceRef.
    fn load(&self, revision: Revision) -> Option<Projection>;

    /// Optional additional authorized rankings, in stable order within each lane.
    /// Only vote for references from this pool. Recheck grants at every dispatch.
    fn extra_lanes<'a>(&self, _pool: &'a [Occurrence]) -> Option<Vec<Vec<&'a Occurrence>>> {
        Some(Vec::new())
    }
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn lexical<'a>(pool: &'a [Occurrence], question: &str) -> Vec<&'a Occurrence> {
    let tokens: Vec<_> = pool.iter().map(|row| words(&row.chunk().text)).collect();
    let docs: Vec<_> = tokens.iter().map(Vec::as_slice).collect();
    let scores = bm25_scores(&docs, &words(question), Bm25Params::default());
    let mut lane: Vec<_> = pool
        .iter()
        .zip(scores)
        .filter(|(_, score)| *score > 0.0 && score.is_finite())
        .collect();
    lane.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.id().cmp(&b.id())));
    lane.into_iter().map(|(row, _)| row).collect()
}

/// Return up to 20 internal hits. None is a hard rejection, including stale
/// authority or invalid provenance. Never retry on the legacy path. The owner
/// revalidates the snapshot and citation IDs atomically with publication.
#[must_use]
pub fn query_occurrences(
    owner: &impl Owner,
    selector: &IndexSelector,
    read: &ReadScope,
    scope: Scope,
    metadata: &[Revision],
    question: &str,
) -> Option<Vec<(OccurrenceId, Ranked)>> {
    if !read.allows(&selector.visibility)
        || metadata.len() > 2048
        || question.len() > 256
        || question.trim().is_empty()
        || metadata.iter().any(|r| r.scope != scope)
        || !owner.current(scope, selector, question)
    {
        return None;
    }
    let mut admitted = BTreeSet::new();
    for &rev in metadata {
        if owner.eligible(rev)? {
            admitted.insert(rev);
        }
    }
    let live = || {
        owner.current(scope, selector, question)
            && admitted.iter().all(|&r| owner.eligible(r) == Some(true))
    };
    let mut pool = Vec::new();
    let mut bytes = 0usize;
    for &rev in &admitted {
        if !owner.current(scope, selector, question) || !owner.eligible(rev)? {
            return None;
        }
        let doc = owner.load(rev)?;
        bytes = bytes.checked_add(doc.text.len())?;
        if doc.revision != rev
            || doc.text.len() > 65536
            || bytes > 4 * 1024 * 1024
            || doc.spans.len() > 1024 - pool.len()
        {
            return None;
        }
        for span in doc.spans {
            if span.end.checked_sub(span.start)? > 4096 {
                return None;
            }
            pool.push(Occurrence::from_span(rev, &doc.source, &doc.text, span)?);
        }
    }
    pool.sort_by_key(Occurrence::id);
    if !live() || pool.windows(2).any(|w| w[0].id() == w[1].id()) {
        return None;
    }
    if pool.is_empty() {
        return Some(Vec::new());
    }
    let first = lexical(&pool, question);
    if !live() {
        return None;
    }
    let mut lanes = owner.extra_lanes(&pool)?;
    if !live() || lanes.len() > 3 {
        return None;
    }
    lanes.push(first);
    let hits = rrf_fuse_occurrences(scope, &pool, &lanes)?
        .into_iter()
        .take(20)
        .map(|(row, score)| {
            let ranked = Ranked {
                chunk: row.chunk().clone(),
                score,
            };
            (row.id(), ranked)
        })
        .collect();
    live().then_some(hits)
}

#[cfg(test)]
mod tests;
