//! Historical, owner-approved setup evidence for one selected Personal UIA.
//! The wire vocabulary has no text fields for local paths, credentials,
//! receipt IDs, model choices, notebook contents or service URLs.

use std::num::NonZeroU64;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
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
}

/// Only the latest intact setup handoff, with an optional local observation
/// approved under the requesting device's exact notebook enrollment.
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
