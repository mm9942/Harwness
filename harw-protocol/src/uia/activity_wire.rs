//! Redacted read-only status for one explicitly identified trigger occurrence.

use std::num::{NonZeroU32, NonZeroU64};

use harw_types::WorkId;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, UiaProtocolError, activity_work_id, scope_id};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantJobStatusRequest {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    pub trigger_id: WorkId,
    pub work_id: WorkId,
}

impl AssistantJobStatusRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        if !scope_id(self.trigger_id.as_str()) || !activity_work_id(self.work_id.as_str()) {
            return Err(UiaProtocolError::Activity);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantJobState {
    Pending,
    Ready,
    Running,
    /// The observed attempt has no current lease and no confirmed outcome.
    OutcomeUnknown,
    Blocked,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
}

/// Redacted evidence of the final attempt of a read-only cycle. A completed
/// cycle proposes completion. It cannot itself mark the owner's goal achieved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantCycleResult {
    pub attempt_epoch: NonZeroU64,
    pub sequence: NonZeroU64,
    pub verified_criteria: NonZeroU32,
    pub requires_owner_acceptance: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantJobStatusReply {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    pub trigger_id: WorkId,
    pub work_id: WorkId,
    pub job_revision: u64,
    pub state: AssistantJobState,
    pub updated_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<AssistantCycleResult>,
}

impl AssistantJobStatusReply {
    /// Compare two independently authorized observations of the same work.
    /// Caller must also validate each reply against its current selection.
    /// The coordinator epoch can advance on explicit reselection. Lease expiry
    /// is the only allowed state change without a new durable job revision.
    #[must_use]
    pub fn follows(&self, previous: &Self) -> bool {
        if self.instance.key != previous.instance.key
            || self.instance.coordinator.node != previous.instance.coordinator.node
            || self.instance.coordinator.key_fingerprint
                != previous.instance.coordinator.key_fingerprint
            || self.instance.coordinator.epoch < previous.instance.coordinator.epoch
            || self.config_revision != previous.config_revision
            || self.trigger_id != previous.trigger_id
            || self.work_id != previous.work_id
        {
            return false;
        }
        // A successful job cannot be requeued. A new coordinator or row
        // revision cannot replace the observed attempt and final checkpoint.
        if previous.state == AssistantJobState::Completed && self.state != previous.state {
            return false;
        }
        // A verified checkpoint also fixes the criteria count and review
        // requirement shown to the observer after reauthorization.
        if previous.result.is_some() && self.result != previous.result {
            return false;
        }
        let expired = previous.state == AssistantJobState::Running
            && self.state == AssistantJobState::OutcomeUnknown;
        self.job_revision > previous.job_revision
            || (self.job_revision == previous.job_revision
                && (self.state == previous.state || expired)
                && self.updated_at == previous.updated_at
                && self.result == previous.result)
    }

    /// Validate that the response describes the exact request on this visit.
    pub fn validate_for(
        &self,
        request: &AssistantJobStatusRequest,
    ) -> Result<(), UiaProtocolError> {
        request.validate()?;
        if self.instance != request.instance
            || self.config_revision != request.config_revision
            || self.trigger_id != request.trigger_id
            || self.work_id != request.work_id
            || (self.state == AssistantJobState::OutcomeUnknown && self.job_revision == 0)
            || self.result.is_some_and(|result| {
                self.state != AssistantJobState::Completed
                    || !result.requires_owner_acceptance
                    || result.verified_criteria.get() > 32
                    || self.job_revision == 0
            })
        {
            return Err(UiaProtocolError::Activity);
        }
        Ok(())
    }
}
