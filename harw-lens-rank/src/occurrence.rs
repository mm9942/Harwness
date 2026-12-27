//! Opt-in RRF over canonical rows. Legacy digest fusion remains separate.
use harw_lens_types::occurrence::{Occurrence, Scope};
use std::collections::{BTreeMap, BTreeSet};

/// Fuse at k = 60. Each lane votes once per occurrence, without consuming
/// ranks for repetitions. The host supplies a single pre-authorized pool.
/// Return None for foreign references, mixed scopes, duplicate pool keys or
/// exceeded limits. Some(empty) means a valid query with no votes.
#[must_use]
pub fn rrf_fuse_occurrences<'a>(
    scope: Scope,
    pool: &'a [Occurrence],
    lanes: &[Vec<&Occurrence>],
) -> Option<Vec<(&'a Occurrence, f32)>> {
    if pool.len() > 1024 || lanes.len() > 4 {
        return None;
    }
    let mut votes = BTreeMap::new();
    for row in pool {
        if row.revision().scope != scope
            || votes.insert(row.id(), (row, Vec::<f32>::new())).is_some()
        {
            return None;
        }
    }
    for lane in lanes {
        if lane.len() > 1024 {
            return None;
        }
        let mut seen = BTreeSet::new();
        for &row in lane {
            let id = row.id();
            let (canonical, terms) = votes.get_mut(&id)?;
            // Even an identical row from another snapshot or allocation is foreign.
            if !std::ptr::eq(*canonical, row) {
                return None;
            }
            if seen.insert(id) {
                terms.push(1.0 / (60.0 + seen.len() as f32));
            }
        }
    }
    let mut result: Vec<_> = votes
        .into_values()
        .filter(|(_, terms)| !terms.is_empty())
        .map(|(row, mut terms)| {
            terms.sort_by(f32::total_cmp);
            (row, terms.into_iter().sum::<f32>())
        })
        .collect();
    result.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.id().cmp(&b.id())));
    Some(result)
}
