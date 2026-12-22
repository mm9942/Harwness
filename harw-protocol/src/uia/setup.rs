//! Owner-approved setup evidence and an optional next step for one Personal UIA.
//! The wire vocabulary has no text fields for local paths, credentials,
//! receipt IDs, model choices, notebook contents or service URLs.

use std::num::NonZeroU64;

use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    /// Old readers only receive historical observations.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_proposal: bool,
}

/// An exact comparison with a new local plan. The selected instance's
/// definition is the only destination. There is no confirm or apply verb.
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSetupProposal {
    SelectUia {
        reference: ContentDigest,
        expires_at: Timestamp,
        replaces_selection: bool,
        personal_context_on_next_start: bool,
    },
}

impl AssistantSetupProposal {
    #[must_use]
    pub fn expires_at(self) -> Timestamp {
        let Self::SelectUia { expires_at, .. } = self;
        expires_at
    }

    /// Non-authorizing input for the operator's independent setup plan.
    #[must_use]
    pub fn review_key(self) -> String {
        let Self::SelectUia {
            reference,
            expires_at,
            ..
        } = self;
        format!("{}.{reference}", expires_at.as_second())
    }
}

impl AssistantSetupRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()
    }
}

/// A completed local observation. None of the flags implies a live network
/// connection, access to credentials, or authority to make changes.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupHealth {
    pub observed_at: Timestamp,
    pub local_configuration_valid: bool,
    pub auth_file_private: bool,
    pub local_storage_ready: bool,
    pub configured_model_available: bool,
    pub configured_uia_installed: bool,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupHandoff {
    pub handed_off_at: Timestamp,
    pub health: Option<AssistantSetupHealth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<AssistantSetupProposal>,
}

/// Only the latest intact setup handoff. Each optional observation or
/// proposal needs approval under this device's exact notebook enrollment.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub handoff: Option<AssistantSetupHandoff>,
}

impl AssistantSetupReply {
    pub fn validate_for(&self, request: &AssistantSetupRequest) -> Result<(), UiaProtocolError> {
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.expires_at <= self.checked_at
            || self.handoff.as_ref().is_some_and(|handoff| {
                handoff.handed_off_at > self.checked_at
                    || handoff.proposal.is_some_and(|proposal| {
                        let expiry = proposal.expires_at();
                        !request.include_proposal
                            || expiry.subsec_nanosecond() != 0
                            || expiry.as_second() <= 0
                            || expiry.as_second() > self.checked_at.as_second().saturating_add(600)
                            || self.expires_at > expiry
                    })
                    || handoff.health.as_ref().is_some_and(|health| {
                        health.observed_at < handoff.handed_off_at
                            || health.observed_at > self.checked_at
                    })
            })
        {
            return Err(UiaProtocolError::Capabilities);
        }
        Ok(())
    }
}
