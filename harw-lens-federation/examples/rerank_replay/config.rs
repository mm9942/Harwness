//! Reproducible in-memory replay. No external inputs, RNG, model or provider.
use harw_lens_federation::rerank::Profile;

pub const RUN: &str = "harw.rerank.replay.v1";
pub const PROFILE: Profile = Profile::ReplayV1;
pub const QUERY: &str = "network timeout";
pub const SNAPSHOT: u64 = 1;
pub const RRF_K: f32 = 60.0;
pub const LIMIT: usize = 3;
pub const PACK_BUDGET: u32 = 10;
pub const QUERY_VECTOR: [f32; 2] = [1.0, 0.0];

pub struct Fixture {
    pub key: u64,
    pub id: &'static str,
    pub text: &'static str,
    pub vector: [f32; 2],
    pub score: f32,
    pub grade: u8,
}

pub const CASES: [Fixture; LIMIT] = [
    Fixture {
        key: 1,
        id: "fixture-network",
        text: "network timeout statistics",
        vector: [0.9, 0.1],
        score: 0.25,
        grade: 1,
    },
    Fixture {
        key: 2,
        id: "fixture-timeout",
        text: "timeout retry policy",
        vector: [0.7, 0.3],
        score: 0.95,
        grade: 3,
    },
    Fixture {
        key: 3,
        id: "fixture-unrelated",
        text: "keyboard layout",
        vector: [0.1, 0.9],
        score: 0.0,
        grade: 0,
    },
];
