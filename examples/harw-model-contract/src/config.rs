//! Immutable, source-level configuration. Every edit requires a new recipe revision.
use crate::profiles::{Encoder, Model, QWEN_RERANK};

pub const LENS_REVISION: &str = "6b3f31c645a2a1b15dd1f1fe2124ce1a93d11f0c";
pub const FIXTURE_BLOB: &str = "c189403d9a97c0603b69dfbe7b45e8fe9ff0db69";
pub const METRICS_BLOB: &str = "6eae0e336e1455ce624a9a9918f7791c83d28c82";
pub const FROZEN_K: usize = 20;
pub const MAX_PARTITION: usize = 40;
pub const EMBED_LIMIT: usize = 512;
pub const PAIR_LIMIT: usize = 8192;
pub const PAIR_INSTRUCTION: &str = "Retrieve the relevant passage for the given query.";
pub const RECIPE_VERSION: &str = "harw-local-score-v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trial {
    pub encoder: Encoder,
    pub reranker: Option<Model>,
}

pub const TRIALS: [Trial; 6] = [
    Trial { encoder: Encoder::E5Small, reranker: None },
    Trial { encoder: Encoder::E5Small, reranker: Some(QWEN_RERANK) },
    Trial { encoder: Encoder::Qwen06At512, reranker: None },
    Trial { encoder: Encoder::Qwen06At512, reranker: Some(QWEN_RERANK) },
    Trial { encoder: Encoder::Qwen06Full, reranker: None },
    Trial { encoder: Encoder::Qwen06Full, reranker: Some(QWEN_RERANK) },
];

/// Model execution remains disabled in the delivered configuration.
/// A caller must still enforce current scope, isolation and artifact identity.
pub const LIVE_EXECUTION: bool = false;
pub const EXTERNAL_EGRESS: bool = false;
pub const MAX_PAID_MICRO_USD: u64 = 0;
