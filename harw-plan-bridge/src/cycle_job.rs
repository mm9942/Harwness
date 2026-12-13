//! Shared immutable input and ready-record construction for a read-only
//! Intent Cycle. The calling admission boundary owns authorization.

use std::{io, path::PathBuf};

use harw_authority::WorkspaceBinding;
use harw_job_core::{Budget, Job, JobKind, JobRuntimeError, JobScope, RetryPolicy, StoredJob};
use harw_macros::HarwError;
use harw_types::{ApprovalActor, TenantId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::{CycleSpecError, INTENT_CYCLE_JOB_KIND, ReadOnlyCycleSpec};

pub const INTENT_CYCLE_INPUT_SCHEMA_VERSION: u32 = 1;
const MAX_WALL: SignedDuration = SignedDuration::from_secs(30 * 60);
const MAX_ATTEMPTS: u32 = 2;

/// Typed immutable input used by the existing Intent Cycle worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentCycleJobInput {
    pub schema_version: u32,
    pub cycle_id: String,
    pub intent_id: String,
    pub spec: ReadOnlyCycleSpec,
    pub requested_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<TenantId>,
    /// Canonical workspace root resolved by the trusted admission boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<PathBuf>,
    /// Resolved project memory directory when the admission allows learning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learning_root: Option<PathBuf>,
}

impl IntentCycleJobInput {
    /// Decodes the established worker input for this exact stored job identity.
    pub fn from_job(record: &StoredJob) -> io::Result<Self> {
        if !is_intent_cycle_job(record) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "job {} is not an {INTENT_CYCLE_JOB_KIND} job",
                    record.job.id
                ),
            ));
        }
        let input: Self = serde_json::from_value(record.input.clone())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if input.schema_version != INTENT_CYCLE_INPUT_SCHEMA_VERSION
            || input.cycle_id != record.job.id.as_str()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "intent cycle input does not belong to this job",
            ));
        }
        Ok(input)
    }
}

#[must_use]
pub fn is_intent_cycle_job(record: &StoredJob) -> bool {
    matches!(&record.job.kind, JobKind::Custom(name) if name == INTENT_CYCLE_JOB_KIND)
}

#[derive(Debug, HarwError)]
pub enum CycleJobAdmissionError {
    #[from]
    Spec(CycleSpecError),
    #[from]
    Job(JobRuntimeError),
    #[from]
    Codec(serde_json::Error),
    #[msg("intent cycle input does not match the selected work and workspace")]
    Binding,
    #[msg("token_budget must be at least 1")]
    ZeroBudget,
}

/// Constructs the canonical record without authorizing or submitting it.
/// A durable consumer must first enforce its own approval and scope checks.
pub fn build_ready_cycle_job(
    binding: &WorkspaceBinding,
    work_id: WorkId,
    input: &IntentCycleJobInput,
    token_budget: Option<u64>,
    submitted_at: Timestamp,
    not_before: Timestamp,
) -> CycleJobAdmissionResult<StoredJob> {
    if input.schema_version != INTENT_CYCLE_INPUT_SCHEMA_VERSION
        || input.cycle_id != work_id.as_str()
        || input.intent_id != format!("intent-{}", work_id.as_str())
        || input.requested_by.trim().is_empty()
        || input
            .tenant
            .as_ref()
            .is_some_and(|tenant| tenant != binding.tenant())
        || input.workspace_root.as_deref() != Some(binding.canonical_root())
    {
        return Err(CycleJobAdmissionError::Binding);
    }
    if token_budget == Some(0) {
        return Err(CycleJobAdmissionError::ZeroBudget);
    }
    input.spec.plan(&input.intent_id)?;
    let budget = Budget {
        max_tokens: token_budget,
        max_wall: Some(MAX_WALL),
        max_tool_calls: None,
    };
    let retry = RetryPolicy {
        max_attempts: MAX_ATTEMPTS,
        base_delay: SignedDuration::from_secs(30),
        factor: 2.0,
        max_delay: SignedDuration::from_secs(300),
        jitter: 0.0,
    };
    let mut job = Job::new(
        work_id,
        JobKind::Custom(INTENT_CYCLE_JOB_KIND.to_owned()),
        budget,
        retry,
        submitted_at,
    );
    job.mark_ready(submitted_at)?;
    let scope = JobScope::new(
        binding.tenant().clone(),
        binding.workspace().clone(),
        ApprovalActor::Operator {
            id: input.requested_by.clone(),
        },
    );
    Ok(StoredJob {
        job,
        scope,
        input: serde_json::to_value(input)?,
        submitted_at,
        not_before,
        lease: None,
        lease_epoch: 0,
        completion: None,
        cancellation: None,
        revision: 0,
        trace: None,
    })
}
