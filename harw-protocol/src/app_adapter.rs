//! Paired app jobs. The caller may name a server-issued work ID only.
//! No execution claims, model credentials or plaintext payload travel here.
use harw_types::WorkId;
use serde::{Deserialize, Serialize};

pub mod companion;
pub mod page;
pub mod series;

pub const METHOD: &str = "app_adapter.job.v1";

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Submit { job: WorkId },
    Status { job: WorkId },
    Result { job: WorkId },
    Pause { job: WorkId, revision: u64 },
    Resume { job: WorkId, revision: u64 },
    Cancel { job: WorkId, revision: u64 },
    Resolve { job: WorkId, epoch: u64, digest: [u8; 32] },
}

impl Request {
    #[must_use]
    pub fn job(&self) -> &WorkId {
        match self {
            Self::Submit { job } | Self::Status { job } | Self::Result { job }
            | Self::Pause { job, .. } | Self::Resume { job, .. }
            | Self::Cancel { job, .. } | Self::Resolve { job, .. } => job,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Ready,
    Running,
    Completed,
    Blocked,
    Failed,
    Cancelled,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Status { state: Status, revision: u64 },
    Result { receipt: SealedReceipt },
    Encrypted { receipt: SealedReceipt, envelope: Vec<u8> },
}

/// Commitment to an encrypted receipt. Never a bearer capability.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedReceipt {
    pub job: WorkId,
    pub binding: [u8; 32],
    pub epoch: u64,
    pub digest: [u8; 32],
}
