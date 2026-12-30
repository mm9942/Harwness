//! Shared immutable input and ready-record construction for a read-only
//! Intent Cycle. The calling admission boundary owns authorization.

use std::{io, path::PathBuf};

use harw_authority::WorkspaceBinding;
use harw_job_core::{Budget, Job, JobKind, JobRuntimeError, JobScope, RetryPolicy, StoredJob};
use harw_macros::HarwError;
use harw_types::{ApprovalActor, ContentDigest, TenantId, WorkId};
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
    /// Memory directory the cycle may learn into, when the admission allows
    /// learning. The worker checks it again against the project memory of the
    /// job's ledger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learning_root: Option<PathBuf>,
    /// Immutable commitment to a separately verified Personal UIA execution
    /// sidecar. Ordinary cycles omit this field and use the existing lane. The
    /// commitment also covers records that the Owner released for the cycle, and
    /// an older worker refuses a sidecar that names any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_execution: Option<ContentDigest>,
}

impl IntentCycleJobInput {
    fn execution_matches(&self, tokens: Option<u64>) -> bool {
        use crate::cycle_spec::Execution;
        match self.spec.execution {
            Execution::Adaptive => true,
            Execution::CompiledRead { .. } => self.personal_execution.is_none() && tokens.is_none(),
            Execution::ScoredAdaptive { token_budget, minimum_sources } => minimum_sources > 0 && self.personal_execution.is_none()
                && token_budget > 0 && Some(token_budget) == tokens,
        }
    }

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
            || input.intent_id != format!("intent-{}", record.job.id.as_str())
            || !input.execution_matches(record.job.budget.max_tokens)
            || (needs_personal_launcher(record) && input.personal_execution.is_none())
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

/// Only a typed Intent Cycle carrying this field is reserved for the
/// dedicated Personal UIA launcher. Even a malformed/null marker fails closed.
#[must_use]
pub fn needs_personal_launcher(record: &StoredJob) -> bool {
    is_intent_cycle_job(record)
        && record
            .input
            .as_object()
            .is_some_and(|input| input.contains_key("personal_execution"))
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
        || !input.execution_matches(token_budget)
        || input.intent_id != format!("intent-{}", work_id.as_str())
        || input.requested_by.trim().is_empty()
        || input
            .tenant
            .as_ref()
            .is_some_and(|tenant| tenant != binding.tenant())
        || input.workspace_root.as_deref() != Some(binding.canonical_root())
        || (input.personal_execution.is_some()
            && (input.learning_root.is_some() || input.tenant.as_ref() != Some(binding.tenant())))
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
        max_attempts: if input.personal_execution.is_some() {
            1
        } else {
            MAX_ATTEMPTS
        },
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
