//! Independently negotiated grants for an explicitly selected instance.
//! Old presentation and directory clients never receive new enum variants.

use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use super::{
    AssistantCapability, AssistantInstanceRef, DefinitionRef, UiaProtocolError,
    deserialize_capabilities,
};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPermissionsRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
}

impl AssistantPermissionsRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPermissionsReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Coordinator time of the authenticated check. A local projection
    /// must account for transit time and remains a snapshot only.
    pub checked_at: jiff::Timestamp,
    pub expires_at: jiff::Timestamp,
    #[serde(deserialize_with = "deserialize_capabilities")]
    pub capabilities: Vec<AssistantCapability>,
}

impl AssistantPermissionsReply {
    pub fn validate_for(
        &self,
        request: &AssistantPermissionsRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantCapability::*;
        request.validate()?;
        let rows = &self.capabilities;
        if self.expires_at <= self.checked_at
            || self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || !rows.contains(&Discover)
            || rows.iter().enumerate().any(|(i, cap)| {
                rows[..i].contains(cap)
                    || !matches!(
                        cap,
                        Discover
                            | ReadConversation
                            | SendMessage
                            | ObserveActivity
                            | Configure
                            | DelegateTasks
                            | ReadPersonaRevision
                            | ManageLifecycle
                    )
            })
            || rows.contains(&SendMessage) && !rows.contains(&ReadConversation)
            || rows.contains(&Configure) && !rows.contains(&SendMessage)
            || rows.contains(&DelegateTasks)
                && (!rows.contains(&SendMessage) || !rows.contains(&ObserveActivity))
        {
            return Err(UiaProtocolError::Capabilities);
        }
        Ok(())
    }
}
