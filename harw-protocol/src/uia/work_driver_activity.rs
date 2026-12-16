//! Read-only projection of an independently authorized personal WorkDriver job.

use std::num::NonZeroU64;

use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, AssistantJobState, UiaProtocolError, activity_work_id};

pub const MAX_ASSISTANT_WORK_DRIVER_REFERENCE_BYTES: usize = 4096;

/// The exact Owner-exported WorkDriver selector. It grants no permissions.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkDriverStatusRequest {
    pub version: u8,
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    pub work_id: WorkId,
    pub admission: ContentDigest,
}

impl AssistantWorkDriverStatusRequest {
    pub const VERSION: u8 = 1;

    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        if self.version != Self::VERSION
            || !activity_work_id(self.work_id.as_str())
            || self.admission.as_bytes() == &[0; 32]
        {
            return Err(UiaProtocolError::Activity);
        }
        Ok(())
    }

    pub fn encode_document(&self) -> Result<Vec<u8>, UiaProtocolError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|_| UiaProtocolError::Activity)?;
        if bytes.len() > MAX_ASSISTANT_WORK_DRIVER_REFERENCE_BYTES {
            return Err(UiaProtocolError::Activity);
        }
        Ok(bytes)
    }

    pub fn decode_document(bytes: &[u8]) -> Result<Self, UiaProtocolError> {
        if bytes.is_empty() || bytes.len() > MAX_ASSISTANT_WORK_DRIVER_REFERENCE_BYTES {
            return Err(UiaProtocolError::Activity);
        }
        let request: Self =
            serde_json::from_slice(bytes).map_err(|_| UiaProtocolError::Activity)?;
        request.validate()?;
        Ok(request)
    }
}

/// A lifecycle read contains no task text, workspace, worker log or output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkDriverStatusReply {
    pub request: AssistantWorkDriverStatusRequest,
    pub job_revision: u64,
    pub attempt_epoch: u64,
    pub state: AssistantJobState,
    pub updated_at: Timestamp,
}

impl AssistantWorkDriverStatusReply {
    pub fn validate_for(
        &self,
        request: &AssistantWorkDriverStatusRequest,
    ) -> Result<(), UiaProtocolError> {
        request.validate()?;
        if &self.request != request
            || self.attempt_epoch > 1
            || (self.attempt_epoch == 0
                && matches!(
                    self.state,
                    AssistantJobState::Running
                        | AssistantJobState::OutcomeUnknown
                        | AssistantJobState::Completed
                ))
        {
            return Err(UiaProtocolError::Activity);
        }
        Ok(())
    }

    /// Compare reads of the same admitted work after an independently
    /// authorized coordinator epoch change. Lease expiry can change a running
    /// status to an unknown outcome at the same durable job revision.
    #[must_use]
    pub fn follows(&self, previous: &Self) -> bool {
        let current = &self.request;
        let prior = &previous.request;
        if current.version != prior.version
            || current.instance.key != prior.instance.key
            || current.instance.coordinator.node != prior.instance.coordinator.node
            || current.instance.coordinator.key_fingerprint
                != prior.instance.coordinator.key_fingerprint
            || current.instance.coordinator.epoch < prior.instance.coordinator.epoch
            || current.config_revision != prior.config_revision
            || current.work_id != prior.work_id
            || current.admission != prior.admission
            || self.attempt_epoch < previous.attempt_epoch
        {
            return false;
        }
        let terminal = |state| {
            matches!(
                state,
                AssistantJobState::Completed
                    | AssistantJobState::Cancelled
                    | AssistantJobState::Failed
                    | AssistantJobState::TimedOut
            )
        };
        if terminal(previous.state)
            && (self.state != previous.state || self.attempt_epoch != previous.attempt_epoch)
        {
            return false;
        }
        if previous.state == AssistantJobState::OutcomeUnknown
            && !terminal(self.state)
            && self.state != AssistantJobState::OutcomeUnknown
        {
            return false;
        }
        self.job_revision > previous.job_revision
            || (self.job_revision == previous.job_revision
                && self.attempt_epoch == previous.attempt_epoch
                && self.updated_at == previous.updated_at
                && (self.state == previous.state
                    || (previous.state == AssistantJobState::Running
                        && self.state == AssistantJobState::OutcomeUnknown)))
    }
}
