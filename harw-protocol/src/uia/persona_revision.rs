//! Read the effective name and revision of one selected personal assistant.

use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError, is_safe_display_name};

/// The exact selection to check. The server verifies membership and grants
/// independently on the authenticated connection.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaRevisionRequest {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    pub definition: DefinitionRef,
}

impl AssistantPersonaRevisionRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()
    }
}

/// A point-in-time read of the effective name and its owner revision.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPersonaRevisionReply {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
    pub definition: DefinitionRef,
    pub display_name: String,
    /// Zero identifies the installed base persona.
    pub persona_revision: u64,
}

impl AssistantPersonaRevisionReply {
    pub fn validate_for(
        &self,
        request: &AssistantPersonaRevisionRequest,
    ) -> Result<(), UiaProtocolError> {
        request.validate()?;
        if self.instance != request.instance
            || self.config_revision != request.config_revision
            || self.definition != request.definition
            || !is_safe_display_name(&self.display_name)
        {
            return Err(UiaProtocolError::Presentation);
        }
        Ok(())
    }
}
