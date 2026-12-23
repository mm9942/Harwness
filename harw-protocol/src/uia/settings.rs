//! One separately negotiated, owner-constrained personal configuration.
//! A choice contains identifiers only. No endpoint, credentials, general
//! profile mutation, permission or disclosure policy crosses this boundary.

use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError, safe_text};

/// Limits the complete settings reply on the 8 KiB presentation carrier.
pub const MAX_ASSISTANT_MODEL_CHOICES: usize = 8;

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantModelChoice {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl AssistantModelChoice {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        if [&self.provider, &self.model]
            .iter()
            .any(|id| id.len() > 256 || !safe_text(id, 256))
            || self.effort.as_deref().is_some_and(|label| {
                !label
                    .parse::<harw_types::ReasoningEffort>()
                    .is_ok_and(|value| value.to_string() == label)
            })
        {
            return Err(UiaProtocolError::Presentation);
        }
        Ok(())
    }
}

/// A change is valid for exactly the device grant and catalog revision
/// observed on the independent read. Only an offered choice is selectable.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSettingsChange {
    pub grant_revision: NonZeroU64,
    pub choice: AssistantModelChoice,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSettingsRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<AssistantSettingsChange>,
}

impl AssistantSettingsRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()?;
        if let Some(change) = &self.change {
            change.choice.validate()?;
            self.config_revision
                .checked_add(1)
                .ok_or(UiaProtocolError::Presentation)?;
        }
        Ok(())
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSettingsReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub current: Option<AssistantModelChoice>,
    /// Empty for a fixed route or a profile managed on the owner host.
    pub choices: Vec<AssistantModelChoice>,
}

impl AssistantSettingsReply {
    pub fn validate_for(&self, request: &AssistantSettingsRequest) -> Result<(), UiaProtocolError> {
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.choices.len() > MAX_ASSISTANT_MODEL_CHOICES
            || self
                .choices
                .iter()
                .enumerate()
                .any(|(i, choice)| choice.validate().is_err() || self.choices[..i].contains(choice))
            || self
                .current
                .as_ref()
                .is_some_and(|choice| choice.validate().is_err())
            || (!self.choices.is_empty()
                && !self
                    .current
                    .as_ref()
                    .is_some_and(|choice| self.choices.contains(choice)))
        {
            return Err(UiaProtocolError::Presentation);
        }
        let matches = match &request.change {
            None => self.config_revision == request.config_revision,
            Some(change) => {
                request.config_revision.checked_add(1) == Some(self.config_revision)
                    && self.grant_revision == change.grant_revision
                    && self.current.as_ref() == Some(&change.choice)
                    && self.choices.contains(&change.choice)
            }
        };
        if !matches {
            return Err(UiaProtocolError::Presentation);
        }
        Ok(())
    }

    /// Build a CAS only from an exact reviewed, non-current option.
    pub fn change_request(
        &self,
        choice: &AssistantModelChoice,
    ) -> Result<AssistantSettingsRequest, UiaProtocolError> {
        let mut request = AssistantSettingsRequest {
            instance: self.instance.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            change: None,
        };
        self.validate_for(&request)?;
        if self.current.as_ref() == Some(choice) || !self.choices.contains(choice) {
            return Err(UiaProtocolError::Presentation);
        }
        request.change = Some(AssistantSettingsChange {
            choice: choice.clone(),
            grant_revision: self.grant_revision,
        });
        request.validate()?;
        Ok(request)
    }
}
