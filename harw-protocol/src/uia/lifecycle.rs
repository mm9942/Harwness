//! A separately negotiated Owner permission for exactly pause and resume of
//! the whole instance, and of its intake of new work. The work state has its
//! own revision and never changes the configuration revision.
//! No transfer, retirement, coordinator key or model state crosses this API.

use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantLifecycleAction {
    Pause,
    Resume,
    /// Admit no new work. Conversation and running work continue.
    PauseWork,
    ResumeWork,
}

impl AssistantLifecycleAction {
    fn changes_work(self) -> bool {
        matches!(self, Self::PauseWork | Self::ResumeWork)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLifecycleChange {
    pub grant_revision: NonZeroU64,
    pub action: AssistantLifecycleAction,
    /// The reviewed work state, present for exactly the two work actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_revision: Option<u64>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantLifecycleRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub change: Option<AssistantLifecycleChange>,
    /// Opt in to the work state, because an older client refuses unknown
    /// reply fields. An older host refuses this request.
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_work: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl AssistantLifecycleRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = self.change.as_ref().is_none_or(|change| {
            if change.action.changes_work() {
                self.include_work
                    && change
                        .work_revision
                        .is_some_and(|revision| revision.checked_add(1).is_some())
            } else {
                change.work_revision.is_none() && self.config_revision.checked_add(1).is_some()
            }
        });
        if !valid {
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
    /// Revision zero means the owner never changed the work state. An absent
    /// value means the host did not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_paused: Option<bool>,
}

impl AssistantLifecycleReply {
    pub fn validate_for(
        &self,
        request: &AssistantLifecycleRequest,
    ) -> Result<(), UiaProtocolError> {
        request.validate()?;
        let work_state = self.work_revision.is_some() == request.include_work
            && self.work_paused.is_some() == request.include_work
            && (self.work_revision, self.work_paused) != (Some(0), Some(true));
        let expected = match &request.change {
            None => self.config_revision == request.config_revision,
            Some(change) if change.action.changes_work() => {
                self.grant_revision == change.grant_revision
                    && self.config_revision == request.config_revision
                    && self.work_revision
                        == change
                            .work_revision
                            .and_then(|revision| revision.checked_add(1))
                    && self.work_paused
                        == Some(change.action == AssistantLifecycleAction::PauseWork)
            }
            Some(change) => {
                self.grant_revision == change.grant_revision
                    && request.config_revision.checked_add(1) == Some(self.config_revision)
                    && self.paused == (change.action == AssistantLifecycleAction::Pause)
            }
        };
        if !work_state
            || !expected
            || self.instance != request.instance
            || self.definition != request.definition
        {
            return Err(UiaProtocolError::Presentation);
        }
        Ok(())
    }

    pub fn change_request(
        &self,
        action: AssistantLifecycleAction,
    ) -> Result<AssistantLifecycleRequest, UiaProtocolError> {
        let unavailable = if action.changes_work() {
            self.work_paused
                .is_none_or(|paused| paused == (action == AssistantLifecycleAction::PauseWork))
        } else {
            self.paused == (action == AssistantLifecycleAction::Pause)
        };
        if unavailable {
            return Err(UiaProtocolError::Presentation);
        }
        let request = AssistantLifecycleRequest {
            instance: self.instance.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            change: Some(AssistantLifecycleChange {
                grant_revision: self.grant_revision,
                action,
                work_revision: self.work_revision.filter(|_| action.changes_work()),
            }),
            include_work: self.work_paused.is_some(),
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

    fn wire() -> serde_json::Value {
        json!({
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
        })
    }

    #[test]
    fn only_a_transition_at_the_reviewed_grant_and_epoch_is_valid() -> TestResult {
        let mut reply: AssistantLifecycleReply =
            serde_json::from_value(wire()).map_err(ctx("decode"))?;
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

    #[test]
    fn peers_without_the_work_state_keep_their_exact_wire_form() -> TestResult {
        let reply: AssistantLifecycleReply =
            serde_json::from_value(wire()).map_err(ctx("decode"))?;
        assert!(reply.work_revision.is_none() && reply.work_paused.is_none());
        assert_eq!(serde_json::to_value(&reply).map_err(ctx("reply"))?, wire());
        assert!(
            reply
                .change_request(AssistantLifecycleAction::PauseWork)
                .is_err()
        );
        let mut request = reply
            .change_request(AssistantLifecycleAction::Pause)
            .map_err(ctx("pause"))?;
        let value = serde_json::to_value(&request).map_err(ctx("request"))?;
        assert!(value.get("include_work").is_none());
        assert!(value["change"].get("work_revision").is_none());

        request.change = None;
        reply.validate_for(&request).map_err(ctx("plain read"))?;
        let mut reported = reply.clone();
        reported.work_revision = Some(0);
        reported.work_paused = Some(false);
        assert!(reported.validate_for(&request).is_err());
        request.include_work = true;
        assert!(reply.validate_for(&request).is_err());
        reported
            .validate_for(&request)
            .map_err(ctx("requested state"))?;
        reported.work_paused = None;
        assert!(reported.validate_for(&request).is_err());
        reported.work_paused = Some(true);
        assert!(reported.validate_for(&request).is_err());
        Ok(())
    }

    #[test]
    fn a_work_change_advances_only_the_reviewed_work_state() -> TestResult {
        let mut reviewed: AssistantLifecycleReply =
            serde_json::from_value(wire()).map_err(ctx("decode"))?;
        reviewed.work_revision = Some(4);
        reviewed.work_paused = Some(false);
        assert!(
            reviewed
                .change_request(AssistantLifecycleAction::ResumeWork)
                .is_err()
        );
        let request = reviewed
            .change_request(AssistantLifecycleAction::PauseWork)
            .map_err(ctx("pause work"))?;
        let value = serde_json::to_value(&request).map_err(ctx("encode"))?;
        assert_eq!(value["change"]["action"], "pause_work");
        assert_eq!(value["change"]["work_revision"], 4);
        assert_eq!(value["include_work"], true);
        let request: AssistantLifecycleRequest =
            serde_json::from_value(value).map_err(ctx("decode request"))?;
        assert!(reviewed.validate_for(&request).is_err());

        let mut reply = reviewed.clone();
        reply.work_revision = Some(5);
        reply.work_paused = Some(true);
        reply.validate_for(&request).map_err(ctx("correlated"))?;
        for altered in [
            AssistantLifecycleReply {
                work_revision: Some(6),
                ..reply.clone()
            },
            AssistantLifecycleReply {
                work_paused: Some(false),
                ..reply.clone()
            },
            AssistantLifecycleReply {
                config_revision: NonZeroU64::new(6).unwrap_or(NonZeroU64::MIN),
                ..reply.clone()
            },
            AssistantLifecycleReply {
                grant_revision: NonZeroU64::MIN,
                ..reply.clone()
            },
        ] {
            assert!(altered.validate_for(&request).is_err());
        }
        let resume = reply
            .change_request(AssistantLifecycleAction::ResumeWork)
            .map_err(ctx("resume work"))?;
        let value = serde_json::to_value(&resume).map_err(ctx("encode resume"))?;
        assert_eq!(value["change"]["action"], "resume_work");

        // A whole-instance change keeps its own revision and names no work state.
        let mut pause = reply
            .change_request(AssistantLifecycleAction::Pause)
            .map_err(ctx("pause instance"))?;
        assert!(pause.include_work);
        if let Some(change) = &mut pause.change {
            assert!(change.work_revision.is_none());
            change.work_revision = Some(5);
        }
        assert!(pause.validate().is_err());
        let mut invalid = request.clone();
        invalid.include_work = false;
        assert!(invalid.validate().is_err());
        for revision in [None, Some(u64::MAX)] {
            let mut invalid = request.clone();
            if let Some(change) = &mut invalid.change {
                change.work_revision = revision;
            }
            assert!(invalid.validate().is_err());
        }
        // The work state does not depend on an available configuration revision.
        let mut last = request;
        last.config_revision = NonZeroU64::MAX;
        last.validate().map_err(ctx("last configuration"))?;
        Ok(())
    }
}
