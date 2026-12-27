//! Stable reranking of a bounded, preauthorized candidate prefix.

/// Maximum number of candidates scored in one batch.
pub const MAX_RERANK_PREFIX: usize = 12;

/// Reorders the requested prefix by descending model score.
///
/// Pass the exact prefix from the original request in its original order.
/// Its length comes from the request, independently of the response.
/// Each score pairs a zero-based request slot with a finite value.
/// Ties retain request order, including signed zeros.
///
/// Returns `false` without modifying the input for lengths outside 2..=12,
/// missing, duplicate or out-of-bounds slots, or nonfinite scores. Returns
/// `true` for every valid batch, including an unchanged order.
///
/// Work on a local copy and keep the evidence for each row in that same
/// element. The caller must bind the response to the request and recheck
/// source revisions and authorization before using either ranking. This
/// function moves whole rows and preserves their original score fields.
///
/// # Examples
/// ```
/// use harw_lens_rank::rerank_prefix;
///
/// let mut order = [0, 1, 2, 3];
/// assert!(rerank_prefix(&mut order[..3], &[(2, 2.0), (0, 1.0), (1, 2.0)]));
/// assert_eq!(order, [1, 2, 0, 3]);
/// ```
#[must_use]
pub fn rerank_prefix<T>(prefix: &mut [T], scores: &[(usize, f32)]) -> bool {
    let n = prefix.len();
    if !(2..=MAX_RERANK_PREFIX).contains(&n) || scores.len() != n {
        return false;
    }

    let mut values = [0.0_f32; MAX_RERANK_PREFIX];
    let mut seen = [false; MAX_RERANK_PREFIX];
    for &(slot, score) in scores {
        if slot >= n || seen[slot] || !score.is_finite() {
            return false;
        }
        seen[slot] = true;
        values[slot] = score;
    }

    // Each slot now occurs exactly once. Stable insertion sort needs at most
    // 66 comparisons, and strict inequality keeps signed zeros in order.
    for i in 1..n {
        let mut j = i;
        while j > 0 && values[j - 1] < values[j] {
            values.swap(j - 1, j);
            prefix.swap(j - 1, j);
            j -= 1;
        }
    }
    true
}
