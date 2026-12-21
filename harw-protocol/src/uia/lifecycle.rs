//! A separately negotiated Owner permission for exactly pause and resume.
//! No transfer, retirement, coordinator key or model state crosses this API.

use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLifecycleAction {
    Pause,
    Resume,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLifecycleChange {
    pub grant_revision: NonZeroU64,
    pub action: AssistantLifecycleAction,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLifecycleRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub change: Option<AssistantLifecycleChange>,
}

impl AssistantLifecycleRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()?;
        if self.change.is_some() && self.config_revision.checked_add(1).is_none() {
            return Err(UiaProtocolError::Presentation);
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLifecycleReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub paused: bool,
}

impl AssistantLifecycleReply {
    pub fn validate_for(
        &self,
        request: &AssistantLifecycleRequest,
    ) -> Result<(), UiaProtocolError> {
        request.validate()?;
        let expected = match &request.change {
            None => self.config_revision == request.config_revision,
            Some(change) => {
                self.grant_revision == change.grant_revision
                    && request.config_revision.checked_add(1) == Some(self.config_revision)
                    && self.paused == (change.action == AssistantLifecycleAction::Pause)
            }
        };
        if !expected || self.instance != request.instance || self.definition != request.definition {
            return Err(UiaProtocolError::Presentation);
        }
        Ok(())
    }

    pub fn change_request(
        &self,
        action: AssistantLifecycleAction,
    ) -> Result<AssistantLifecycleRequest, UiaProtocolError> {
        if self.paused == (action == AssistantLifecycleAction::Pause) {
            return Err(UiaProtocolError::Presentation);
        }
        let request = AssistantLifecycleRequest {
            instance: self.instance.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            change: Some(AssistantLifecycleChange {
                grant_revision: self.grant_revision,
                action,
            }),
        };
        request.validate()?;
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use serde_json::json;

    #[test]
    fn only_a_transition_at_the_reviewed_grant_and_epoch_is_valid() -> TestResult {
        let wire = json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":9, "paused":false
        });
        let mut reply: AssistantLifecycleReply =
            serde_json::from_value(wire).map_err(ctx("decode"))?;
        assert!(
            reply
                .change_request(AssistantLifecycleAction::Resume)
                .is_err()
        );
        let request = reply
            .change_request(AssistantLifecycleAction::Pause)
            .map_err(ctx("pause"))?;
        assert!(reply.validate_for(&request).is_err());
        reply.config_revision = NonZeroU64::new(6).unwrap_or(NonZeroU64::MIN);
        assert!(reply.validate_for(&request).is_err());
        reply.paused = true;
        reply.validate_for(&request).map_err(ctx("correlated"))?;
        reply.grant_revision = NonZeroU64::MIN;
        assert!(reply.validate_for(&request).is_err());
        let mut value = serde_json::to_value(request).map_err(ctx("encode"))?;
        value["change"]["action"] = json!("retire");
        assert!(serde_json::from_value::<AssistantLifecycleRequest>(value.clone()).is_err());
        value["change"]["action"] = json!("resume");
        value["change"]["recipient"] = json!("another-host");
        assert!(serde_json::from_value::<AssistantLifecycleRequest>(value).is_err());
        Ok(())
    }
}
