//! A two-step request to admit one exact, independently reviewed read-only
//! cycle. The first call presents an AssistantOwnerWorkReference. Neither
//! call transports a filesystem path, a task description or new authority.

use std::num::{NonZeroU32, NonZeroU64};

use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{AssistantJobStatusRequest, AssistantOwnerWorkReference, UiaProtocolError};

/// Redacted view of an approval held by the local coordinator. The source
/// identifies the user's original message. The digest covers the entire
/// approved workload, including all details withheld from the client.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantCycleOffer {
    pub source: AssistantOwnerWorkReference,
    pub activity: AssistantJobStatusRequest,
    pub approval_digest: ContentDigest,
    pub due_at: Timestamp,
    pub expires_at: Timestamp,
    pub token_budget: NonZeroU64,
    pub read_targets: NonZeroU32,
    pub checks: NonZeroU32,
}

impl AssistantCycleOffer {
    /// Structural validation. The server independently checks the current
    /// receipt, membership, grants, expiry and immutable approval payload.
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.source.validate()?;
        self.activity.validate()?;
        if self.source.instance != self.activity.instance
            || self.source.config_revision != self.activity.config_revision
            || self.due_at >= self.expires_at
            || self.read_targets.get() > 64
        {
            return Err(UiaProtocolError::Activity);
        }
        Ok(())
    }

    /// Check the exact source even if the operation has the same Work ID.
    pub fn validate_for(
        &self,
        source: &AssistantOwnerWorkReference,
    ) -> Result<(), UiaProtocolError> {
        self.validate()?;
        if source != &self.source {
            return Err(UiaProtocolError::OwnerWorkReference);
        }
        Ok(())
    }
}

/// Issued on one carrier and echoed unchanged only on explicit confirmation.
/// The random challenge is single-use, short-lived and never a persisted grant.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantCyclePreview {
    pub offer: AssistantCycleOffer,
    pub proof: ContentDigest,
}

impl AssistantCyclePreview {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.offer.validate()
    }
}

/// Admission is separate from launch and completion. An existing row must
/// never issue a replacement worker ticket through this protocol.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantCycleStartState {
    Admitted,
    AlreadyAdmitted,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantCycleStartReply {
    pub offer: AssistantCycleOffer,
    pub state: AssistantCycleStartState,
}

impl AssistantCycleStartReply {
    pub fn validate_for(&self, preview: &AssistantCyclePreview) -> Result<(), UiaProtocolError> {
        self.offer.validate()?;
        if self.offer != preview.offer {
            return Err(UiaProtocolError::Activity);
        }
        Ok(())
    }
}
