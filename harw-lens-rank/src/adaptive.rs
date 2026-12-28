//! Pure bounded scoring for the experimental multilingual E5 residual metric.
//! No I/O, artifact loader, source access, candidate discovery, or authority.
//! The caller owns independently verified weights, profile/revision, query/
//! passage prefixes, provenance, admission and exact lexical feature extraction.
use crate::rerank_prefix;

pub const E5_WIDTH: usize = 384;
pub const RESIDUAL_RANK: usize = 16;
const MATRIX_LEN: usize = E5_WIDTH * RESIDUAL_RANK;

/// Already owner-verified, row-major [16,384] and [384,16] matrices.
pub struct ResidualMetric {
    down: Vec<f32>,
    up: Vec<f32>,
    alpha: f32,
}

fn bounded(value: f32) -> bool {
    value.is_finite() && value.abs() <= 100.0
}

impl ResidualMetric {
    /// Structural validation, not artifact authenticity or a deployment grant.
    #[must_use]
    pub fn new(down: Vec<f32>, up: Vec<f32>, alpha: f32) -> Option<Self> {
        if down.len() != MATRIX_LEN
            || up.len() != MATRIX_LEN
            || !down.iter().chain(&up).copied().all(bounded)
            || !(0.0..=1.0).contains(&alpha)
        {
            return None;
        }
        Some(Self { down, up, alpha })
    }

    /// Input must already come from the exact pinned, masked-mean normalized E5
    /// profile. Re-normalize the residual; invalid or nonfinite rows fail closed.
    #[must_use]
    pub fn transform(&self, input: &[f32]) -> Option<[f32; E5_WIDTH]> {
        if input.len() != E5_WIDTH || !input.iter().all(|v| v.is_finite()) {
            return None;
        }
        let norm = input.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
        if !(0.999..=1.001).contains(&norm) {
            return None;
        }
        let mut hidden = [0.0_f64; RESIDUAL_RANK];
        for (h, row) in hidden.iter_mut().zip(self.down.chunks_exact(E5_WIDTH)) {
            *h = row
                .iter()
                .zip(input)
                .map(|(&w, &x)| f64::from(w) * f64::from(x))
                .sum();
        }
        let mut out = [0.0_f64; E5_WIDTH];
        for ((o, &x), row) in out
            .iter_mut()
            .zip(input)
            .zip(self.up.chunks_exact(RESIDUAL_RANK))
        {
            let delta = row
                .iter()
                .zip(hidden)
                .map(|(&w, h)| f64::from(w) * h)
                .sum::<f64>();
            *o = f64::from(x) + f64::from(self.alpha) * delta;
        }
        let norm = out.iter().map(|x| x * x).sum::<f64>().sqrt();
        if !norm.is_finite() || norm <= 1e-12 {
            return None;
        }
        let result = out.map(|x| (x / norm) as f32);
        result.iter().all(|x| x.is_finite()).then_some(result)
    }
}

/// Three exact feature fractions: query word overlap in excerpt and path,
/// and query character-trigram overlap in excerpt. A trusted owner computes
/// these only over a forensically pinned, already released candidate prefix.
pub struct LexicalReranker {
    weights: [f32; 3],
    alpha: f32,
}
impl LexicalReranker {
    #[must_use]
    pub fn new(weights: [f32; 3], alpha: f32) -> Option<Self> {
        (weights.iter().copied().all(bounded) && (0.0..=1.0).contains(&alpha))
            .then_some(Self { weights, alpha })
    }
    #[must_use]
    pub fn score(&self, cosine: f32, features: [f32; 3]) -> Option<f32> {
        if !(-1.001..=1.001).contains(&cosine) || !features.iter().all(|x| (0.0..=1.0).contains(x))
        {
            return None;
        }
        let delta = self
            .weights
            .iter()
            .zip(features)
            .map(|(&w, f)| f64::from(w) * f64::from(f))
            .sum::<f64>();
        let score = (f64::from(cosine) + f64::from(self.alpha) * delta) as f32;
        score.is_finite().then_some(score)
    }

    /// Reorders only the supplied exact top-3 prefix; no permissions,
    /// candidate addition or suffix change. Reject invalid rows atomically.
    #[must_use]
    pub fn rerank<T>(&self, prefix: &mut [T], features: &[(f32, [f32; 3])]) -> bool {
        if !(2..=3).contains(&prefix.len()) || prefix.len() != features.len() {
            return false;
        }
        let scores = features
            .iter()
            .enumerate()
            .map(|(i, &(cosine, row))| self.score(cosine, row).map(|s| (i, s)))
            .collect::<Option<Vec<_>>>();
        scores.is_some_and(|s| rerank_prefix(prefix, &s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_residual_preserves_normalized_input_and_rejects_bad_shapes() {
        let metric = ResidualMetric::new(vec![0.; MATRIX_LEN], vec![0.; MATRIX_LEN], 0.1).unwrap();
        let mut input = [0.; E5_WIDTH];
        input[0] = 1.;
        assert_eq!(metric.transform(&input), Some(input));
        input[0] = f32::NAN;
        assert!(metric.transform(&input).is_none());
        assert!(ResidualMetric::new(vec![0.; 1], vec![0.; MATRIX_LEN], 0.1).is_none());
        assert!(
            ResidualMetric::new(vec![0.; MATRIX_LEN], vec![0.; MATRIX_LEN], f32::NAN).is_none()
        );
    }
    #[test]
    fn exact_residual_and_prefix_reorder_with_no_partial_mutation() {
        let mut down = vec![0.; MATRIX_LEN];
        down[0] = 1.;
        let mut up = vec![0.; MATRIX_LEN];
        up[RESIDUAL_RANK] = 1.;
        let metric = ResidualMetric::new(down, up, 1.).unwrap();
        let mut input = [0.; E5_WIDTH];
        input[0] = 1.;
        let output = metric.transform(&input).unwrap();
        assert!((output[0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
        assert_eq!(output[0], output[1]);
        let r = LexicalReranker::new([1., 0., 0.], 1.).unwrap();
        let mut prefix = [1, 2, 3];
        assert!(!r.rerank(
            &mut prefix,
            &[
                (0.8, [0.; 3]),
                (0.7, [f32::NAN, 0., 0.]),
                (0.6, [1., 0., 0.])
            ]
        ));
        assert_eq!(prefix, [1, 2, 3]);
        assert!(r.rerank(
            &mut prefix,
            &[(0.8, [0.; 3]), (0.7, [0.; 3]), (0.6, [1., 0., 0.])]
        ));
        assert_eq!(prefix, [3, 1, 2]);
        assert!(r.score(2., [0.; 3]).is_none());
    }
}
