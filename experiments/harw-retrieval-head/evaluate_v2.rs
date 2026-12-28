//! Offline, in-memory evaluation of one previously authorized Lens candidate pool.
//! The host binds vectors, tokenization and query-dependent features to each
//! citation. No encoder, file access, output sink or authorization lives here.

use harw_lens_rank::adaptive::{E5_WIDTH, LexicalReranker, ResidualMetric};
use harw_lens_rank::occurrence::rrf_fuse_occurrences;
use harw_lens_rank::{Bm25Params, bm25_scores};
use harw_lens_types::occurrence::{Occurrence, OccurrenceId, Scope};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Read {
    pub owner: u128,
    pub vault: u128,
    pub scope: Scope,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Citation {
    pub read: Read,
    pub id: OccurrenceId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Judgment {
    Relevant,
    HardNegative,
    Other,
}

/// One sidecar per canonical occurrence, in the same order as the pool.
pub struct Signals {
    pub citation: Citation,
    pub terms: Vec<String>,
    pub vector: [f32; E5_WIDTH],
    pub coverage: [f32; 3],
    pub judgment: Judgment,
}

pub struct Case {
    pub read: Read,
    pub terms: Vec<String>,
    pub vector: [f32; E5_WIDTH],
    pub pool: Vec<Occurrence>,
    pub signals: Vec<Signals>,
}

#[derive(Debug)]
pub struct Lane {
    pub order: Vec<Citation>,
    pub reciprocal_rank: f64,
    pub recall_at_3: f64,
    pub ndcg_at_3: f64,
    pub hard_negative_first: bool,
}

pub struct Report {
    pub lexical: Lane,
    pub frozen: Lane,
    pub hybrid: Lane,
    pub residual: Lane,
    pub reranked: Lane,
}

fn cosine(a: &[f32; E5_WIDTH], b: &[f32; E5_WIDTH]) -> f32 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| f64::from(x) * f64::from(y))
        .sum::<f64>() as f32
}

fn ranked(values: &[f32], pool: &[Occurrence], positive_only: bool) -> Vec<usize> {
    let mut order: Vec<_> = (0..pool.len())
        .filter(|&i| !positive_only || values[i] > 0.0)
        .collect();
    order.sort_by(|&i, &j| {
        values[j]
            .total_cmp(&values[i])
            .then_with(|| pool[i].id().cmp(&pool[j].id()))
    });
    order
}

struct Scores {
    lexical: Vec<usize>,
    dense: Vec<usize>,
    residual: Vec<usize>,
    adapted: Vec<f32>,
    index: BTreeMap<OccurrenceId, usize>,
}

fn score(case: &Case, metric: &ResidualMetric) -> Option<Scores> {
    let rows = &case.signals;
    if !(2..=1024).contains(&rows.len())
        || rows.len() != case.pool.len()
        || case.terms.is_empty()
        || !rows.iter().any(|r| r.judgment == Judgment::Relevant)
        || !rows.iter().any(|r| r.judgment == Judgment::HardNegative)
    {
        return None;
    }
    let mut index = BTreeMap::new();
    for (i, (row, item)) in rows.iter().zip(&case.pool).enumerate() {
        if row.citation.read != case.read
            || item.revision().scope != case.read.scope
            || row.citation.id != item.id()
            || index.insert(item.id(), i).is_some()
            || !row.coverage.iter().all(|x| (0.0..=1.0).contains(x))
        {
            return None;
        }
    }

    // transform also validates the frozen vectors before either lane uses them.
    let query = metric.transform(&case.vector)?;
    let mut frozen = Vec::new();
    let mut adapted = Vec::new();
    for row in rows {
        let passage = metric.transform(&row.vector)?;
        frozen.push(cosine(&case.vector, &row.vector));
        adapted.push(cosine(&query, &passage));
    }
    let docs: Vec<_> = rows.iter().map(|r| r.terms.as_slice()).collect();
    let bm25 = bm25_scores(&docs, &case.terms, Bm25Params::default());
    Some(Scores {
        lexical: ranked(&bm25, &case.pool, true),
        dense: ranked(&frozen, &case.pool, false),
        residual: ranked(&adapted, &case.pool, false),
        adapted,
        index,
    })
}

fn measure(rows: &[Signals], order: &[usize]) -> Lane {
    let relevant = |i: usize| rows[i].judgment == Judgment::Relevant;
    let count = rows
        .iter()
        .filter(|r| r.judgment == Judgment::Relevant)
        .count();
    let discount = |i: usize| 1.0 / ((i + 2) as f64).log2();
    let ideal: f64 = (0..count.min(3)).map(discount).sum();
    let mut hits = 0;
    let mut dcg = 0.0;
    for (rank, &i) in order.iter().take(3).enumerate() {
        if relevant(i) {
            hits += 1;
            dcg += discount(rank);
        }
    }
    Lane {
        order: order.iter().map(|&i| rows[i].citation).collect(),
        reciprocal_rank: order
            .iter()
            .position(|&i| relevant(i))
            .map_or(0.0, |i| 1.0 / (i + 1) as f64),
        recall_at_3: f64::from(hits) / count as f64,
        ndcg_at_3: dcg / ideal,
        hard_negative_first: order
            .first()
            .is_some_and(|&i| rows[i].judgment == Judgment::HardNegative),
    }
}

/// Hybrid is the independent frozen dense + positive BM25 RRF baseline.
/// Reranking follows the trained residual lane and can only permute its prefix.
pub fn evaluate(case: &Case, metric: &ResidualMetric, rr: &LexicalReranker) -> Option<Report> {
    let scores = score(case, metric)?;
    let lane = |ids: &[usize]| ids.iter().map(|&i| &case.pool[i]).collect::<Vec<_>>();
    let fused = rrf_fuse_occurrences(
        case.read.scope,
        &case.pool,
        &[lane(&scores.lexical), lane(&scores.dense)],
    )?;
    let hybrid = fused
        .iter()
        .map(|(row, _)| scores.index.get(&row.id()).copied())
        .collect::<Option<Vec<_>>>()?;
    let mut order = scores.residual.clone();
    let k = order.len().min(3);
    let features: Vec<_> = order[..k]
        .iter()
        .map(|&i| (scores.adapted[i], case.signals[i].coverage))
        .collect();
    if !rr.rerank(&mut order[..k], &features) {
        return None;
    }
    let report = |ids: &[usize]| measure(&case.signals, ids);
    Some(Report {
        lexical: report(&scores.lexical),
        frozen: report(&scores.dense),
        hybrid: report(&hybrid),
        residual: report(&scores.residual),
        reranked: report(&order),
    })
}

/// Fit three lexical coefficients on the training split alone. Each pair is
/// inside one actual residual prefix. Never inject an absent positive.
/// Returns None when no usable positive / hard-negative pair was retrieved.
pub fn fit_reranker(train: &[Case], metric: &ResidualMetric) -> Option<LexicalReranker> {
    let mut pairs = Vec::new();
    for case in train {
        let scores = score(case, metric)?;
        let prefix = &scores.residual[..scores.residual.len().min(3)];
        for &p in prefix {
            for &n in prefix {
                let pos = &case.signals[p];
                let neg = &case.signals[n];
                if pos.judgment == Judgment::Relevant && neg.judgment == Judgment::HardNegative {
                    let delta: [f32; 3] =
                        std::array::from_fn(|i| pos.coverage[i] - neg.coverage[i]);
                    pairs.push((scores.adapted[p] - scores.adapted[n], delta));
                }
            }
        }
    }
    if pairs.is_empty() {
        return None;
    }
    // Full-batch descent on softplus(-(positive - negative) / temperature).
    let mut weights = [0.0_f32; 3];
    for _ in 0..40 {
        let mut gradient = [0.0_f32; 3];
        for &(base, delta) in &pairs {
            let gap = base + weights.iter().zip(delta).map(|(w, d)| *w * d).sum::<f32>();
            let factor = 1.0 / (0.05 * (1.0 + (gap / 0.05).exp()));
            for i in 0..3 {
                gradient[i] += delta[i] * factor;
            }
        }
        for i in 0..3 {
            weights[i] += 0.005 * gradient[i] / pairs.len() as f32;
        }
    }
    LexicalReranker::new(weights, 1.0)
}

/// Small supervised rank-16 initialization for a preselected training support
/// set. One column per query moves toward its mean positive and away from its
/// mean hard negative. Averaging bounds the update even for repeated queries.
/// The same learned transform is applied to queries and passages.
pub fn fit_metric(train: &[Case], alpha: f32) -> Option<ResidualMetric> {
    use harw_lens_rank::adaptive::RESIDUAL_RANK;
    if !(1..=RESIDUAL_RANK).contains(&train.len()) {
        return None;
    }
    let mut down = vec![0.0; RESIDUAL_RANK * E5_WIDTH];
    let mut up = down.clone();
    let identity = ResidualMetric::new(down.clone(), up.clone(), 0.0)?;
    for (column, case) in train.iter().enumerate() {
        score(case, &identity)?;
        down[column * E5_WIDTH..(column + 1) * E5_WIDTH].copy_from_slice(&case.vector);
        for (label, sign) in [(Judgment::Relevant, 1.0), (Judgment::HardNegative, -1.0)] {
            let selected = case.signals.iter().filter(|r| r.judgment == label);
            let scale = sign / (selected.clone().count() * train.len()) as f32;
            for row in selected {
                for (i, &x) in row.vector.iter().enumerate() {
                    up[i * RESIDUAL_RANK + column] += scale * x;
                }
            }
        }
    }
    ResidualMetric::new(down, up, alpha)
}
