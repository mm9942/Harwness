//! Bounded experimental inference head for one exact multilingual-E5-small
//! embedding profile. No tool dispatch, permissions, model downloading or egress.
#![forbid(unsafe_code)]
use serde::Deserialize;
use sha2::{Digest, Sha256};
pub const WIDTH: usize = 384;
const MAX_JSON: usize = 128 * 1024;
const PROFILE_REPO: &str = "intfloat/multilingual-e5-small";
const PROFILE_REVISION: &str = "614241f622f53c4eeff9890bdc4f31cfecc418b3";
const LABELS: [&str; 4] = ["answer", "edit", "read", "search"];
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Artifact,
    Profile,
    Input,
    Disabled,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Answer,
    Edit,
    Read,
    Search,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Suggestion {
    pub intent: Intent,
    pub confidence: f64,
    pub admitted: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    repo: String,
    revision: String,
    license: String,
    width: usize,
    prefix: String,
    pool: String,
    max_tokens: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    schema: String,
    profile: Profile,
    labels: [String; 4],
    weight: Vec<Vec<f64>>,
    bias: [f64; 4],
    confidence_threshold: f64,
    enabled: bool,
    advisory_only: bool,
}
pub struct Head {
    weight: [[f64; WIDTH]; 4],
    bias: [f64; 4],
    threshold: f64,
}
impl Head {
    /// Caller must provide the independently approved private artifact digest.
    /// This does not enable configuration or supply execution authority.
    pub fn load_experiment(
        bytes: &[u8],
        expected_sha256: [u8; 32],
        explicit_experiment: bool,
    ) -> Result<Self, Error> {
        if !explicit_experiment {
            return Err(Error::Disabled);
        }
        if bytes.len() > MAX_JSON
            || expected_sha256 == [0; 32]
            || <[u8; 32]>::from(Sha256::digest(bytes)) != expected_sha256
        {
            return Err(Error::Artifact);
        }
        let w: Wire = serde_json::from_slice(bytes).map_err(|_| Error::Artifact)?;
        if w.schema != "harwness.specialist.intent.e5-head/v1"
            || w.labels.iter().map(String::as_str).ne(LABELS)
            || w.enabled
            || !w.advisory_only
        {
            return Err(Error::Artifact);
        }
        let p = w.profile;
        if p.repo != PROFILE_REPO
            || p.revision != PROFILE_REVISION
            || p.license != "mit"
            || p.width != WIDTH
            || p.prefix != "query: "
            || p.pool != "attention-mask mean then L2 normalization"
            || p.max_tokens != 512
        {
            return Err(Error::Profile);
        }
        if !w.confidence_threshold.is_finite()
            || !(0.0..=1.0).contains(&w.confidence_threshold)
            || w.bias.iter().any(|x| !x.is_finite() || x.abs() > 1e6)
            || w.weight.len() != 4
        {
            return Err(Error::Artifact);
        }
        let mut weight = [[0.0; WIDTH]; 4];
        for (dst, src) in weight.iter_mut().zip(w.weight) {
            if src.len() != WIDTH || src.iter().any(|x| !x.is_finite() || x.abs() > 1e6) {
                return Err(Error::Artifact);
            }
            dst.copy_from_slice(&src);
        }
        Ok(Self {
            weight,
            bias: w.bias,
            threshold: w.confidence_threshold,
        })
    }
    /// `embedding` must be the exact E5 query-prefixed masked-mean L2-normalized
    /// result from an independently checked local owner. This function cannot
    /// prove its provenance. Advisory classification never grants permissions.
    pub fn predict(&self, embedding: &[f32], source_revision: &str) -> Result<Suggestion, Error> {
        if source_revision != PROFILE_REVISION {
            return Err(Error::Profile);
        }
        if embedding.len() != WIDTH || embedding.iter().any(|x| !x.is_finite()) {
            return Err(Error::Input);
        }
        let norm = embedding.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>();
        if !(0.999..=1.001).contains(&norm) {
            return Err(Error::Input);
        }
        let z: [f64; 4] = std::array::from_fn(|i| {
            self.bias[i]
                + self.weight[i]
                    .iter()
                    .zip(embedding)
                    .map(|(w, x)| w * f64::from(*x))
                    .sum::<f64>()
        });
        if z.iter().any(|x| !x.is_finite()) {
            return Err(Error::Input);
        }
        let top = (1..4).fold(0, |best, i| if z[i] > z[best] { i } else { best });
        let score = 1.0 / z.iter().map(|x| (*x - z[top]).exp()).sum::<f64>();
        let intent = [Intent::Answer, Intent::Edit, Intent::Read, Intent::Search][top];
        Ok(Suggestion {
            intent,
            confidence: score,
            admitted: score >= self.threshold,
        })
    }
}
