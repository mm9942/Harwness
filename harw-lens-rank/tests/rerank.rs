//! Synthetic ranking and packing fixtures with no model or network access.

use harw_lens_rank::{MAX_RERANK_PREFIX, pack, rerank_prefix, rrf_fuse};
use harw_lens_types::{BudgetSpec, ByteSpan, BytesOverFour, Chunk, ChunkDigest, Ranked, SourceRef};
use harw_types::ContentDigest;

#[test]
fn invalid_response_is_atomic() {
    for scores in [
        vec![],
        vec![(0, 0.0)],
        vec![(0, 0.0), (1, 1.0)],
        vec![(0, 0.0), (1, 1.0), (2, 2.0), (3, 3.0)],
        vec![(0, 0.0), (1, 1.0), (1, 2.0)],
        vec![(0, 0.0), (1, 1.0), (3, 2.0)],
        vec![(0, 0.0), (1, 1.0), (usize::MAX, 2.0)],
        vec![(0, 0.0), (1, 1.0), (2, f32::NAN)],
        vec![(0, 0.0), (1, 1.0), (2, f32::INFINITY)],
        vec![(0, 0.0), (1, 1.0), (2, f32::NEG_INFINITY)],
    ] {
        let mut order = [0, 1, 2];
        assert!(!rerank_prefix(&mut order, &scores));
        assert_eq!(order, [0, 1, 2]);
    }
}

#[test]
fn length_limits_are_inclusive() {
    assert_eq!(MAX_RERANK_PREFIX, 12);
    for n in 0..=13 {
        let mut order: Vec<_> = (0..n).collect();
        let scores: Vec<_> = (0..n).rev().map(|i| (i, 1.0)).collect();
        assert_eq!(rerank_prefix(&mut order, &scores), (2..=12).contains(&n));
        assert_eq!(order, (0..n).collect::<Vec<_>>());
    }
}

#[test]
fn worst_case_and_signed_ties_keep_witnesses() {
    let mut order: Vec<usize> = (0..12).collect();
    let scores: Vec<_> = (0_u8..12).map(|i| (usize::from(i), f32::from(i))).collect();
    assert!(rerank_prefix(&mut order, &scores));
    assert_eq!(order, (0..12).rev().collect::<Vec<_>>());

    let mut rows = [(0, "a"), (1, "b"), (2, "c"), (3, "d")];
    let scores = [(3, -1.0), (1, 0.0), (2, 1.0), (0, -0.0)];
    assert!(rerank_prefix(&mut rows, &scores));
    assert_eq!(rows, [(2, "c"), (0, "a"), (1, "b"), (3, "d")]);
}

fn hit(text: &str) -> Ranked {
    Ranked {
        chunk: Chunk {
            digest: ChunkDigest(ContentDigest::of(text.as_bytes())),
            source: SourceRef::Artifact {
                id: text.to_owned(),
            },
            span: ByteSpan {
                start: 0,
                end: text.len(),
            },
            text: text.to_owned(),
        },
        score: 1.0,
    }
}

#[test]
fn fused_prefix_changes_selection_without_rewriting_scores() {
    let literal = vec![hit("aa"), hit("bb"), hit("cc"), hit("dd")];
    let dense = vec![hit("bb"), hit("aa"), hit("cc"), hit("dd")];
    let fused = rrf_fuse(&[literal, dense], 60.0);
    assert_eq!(fused.len(), 4);
    let mut local = fused.clone();
    let scores = [(1, -2.0), (2, -1.0), (0, -2.0)];
    assert!(rerank_prefix(&mut local[..3], &scores));
    for (row, slot) in local.iter().zip([2, 0, 1, 3]) {
        assert_eq!(row.chunk, fused[slot].chunk);
        assert_eq!(row.score.to_bits(), fused[slot].score.to_bits());
    }

    let budget = BudgetSpec { total: 1 };
    let packed = pack(&local, &BytesOverFour, &budget);
    assert_eq!(packed.selected.as_slice(), &fused[2..3]);
    assert_eq!(packed.dropped, 3);
    assert_eq!(packed.spent.0, 1);
    let baseline = pack(&fused, &BytesOverFour, &budget);
    assert_eq!(baseline.selected.as_slice(), &fused[..1]);
}

// Only for small, judged fixtures. Indices in grades are local evidence IDs.
// Reject unknown and duplicate hits. Evaluate abstention separately when
// a query has no relevant evidence.
fn metrics(grades: &[u8], order: &[usize], k: u16) -> Option<[f64; 4]> {
    if k == 0 || grades.iter().any(|&grade| grade > 3) {
        return None;
    }
    let relevant = u32::try_from(grades.iter().filter(|&&g| g >= 2).count()).ok()?;
    if relevant == 0 {
        return None;
    }
    let mut ranked = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for &slot in order.iter().take(usize::from(k)) {
        if !seen.insert(slot) {
            return None;
        }
        ranked.push(*grades.get(slot)?);
    }
    let mut ideal = grades.to_vec();
    ideal.sort_unstable_by(|a, b| b.cmp(a));
    let dcg = |items: &[u8]| -> f64 {
        (1..=k)
            .zip(items)
            .map(|(rank, &g)| f64::from((1_u32 << g) - 1) / (1.0 + f64::from(rank)).log2())
            .sum()
    };
    let mut hits = 0_u32;
    let mut reciprocal = 0.0;
    for (rank, grade) in (1..=k).zip(&ranked) {
        if *grade >= 2 {
            if hits == 0 {
                reciprocal = 1.0 / f64::from(rank);
            }
            hits += 1;
        }
    }
    Some([
        f64::from(hits) / f64::from(k),
        f64::from(hits) / f64::from(relevant),
        reciprocal,
        dcg(&ranked) / dcg(&ideal),
    ])
}

#[test]
fn judged_fixture_includes_missing_evidence_in_denominators() {
    let grades = [0, 2, 3, 1, 0, 2];
    let actual = metrics(&grades, &[0, 1, 2, 3, 4], 5);
    let discounted = 3.0 / 3.0_f64.log2() + 1.0 / 5.0_f64.log2();
    let expected = (discounted + 3.5) / (discounted + 8.5);
    assert!(actual.is_some_and(|[p, r, rr, ndcg]| {
        (p - 0.4).abs() < 1e-12
            && (r - 2.0 / 3.0).abs() < 1e-12
            && (rr - 0.5).abs() < 1e-12
            && (ndcg - expected).abs() < 1e-12
    }));
    assert!(metrics(&grades, &[2], 5).is_some_and(|v| (v[0] - 0.2).abs() < 1e-12));
    assert_eq!(metrics(&grades, &[], 5), Some([0.0; 4]));
    assert_eq!(metrics(&grades, &[2, 2], 5), None);
    assert_eq!(metrics(&grades, &[6], 5), None);
    assert_eq!(metrics(&grades, &[1], 0), None);
    assert_eq!(metrics(&[0, 1], &[1], 2), None);
    assert_eq!(metrics(&[4], &[0], 1), None);
}
