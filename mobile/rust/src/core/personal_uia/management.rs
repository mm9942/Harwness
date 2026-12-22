//! Effective capabilities and separately approved pause/resume operations,
//! for the whole instance or only for its intake of new work.
//! The displayed capability list is intentionally not an authorization token.
use super::{MobilePersonalUiaSettingsStatus as Status, MobilePersonalUiaVisit};
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::PersonalUiaReader,
    harw_protocol::uia::{
        AssistantCapability, AssistantLifecycleAction, AssistantLifecycleReply,
        AssistantLifecycleRequest, AssistantPermissionsRequest,
    },
    std::sync::{Mutex, Weak},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaCapability {
    Discover,
    ReadConversation,
    SendMessage,
    Configure,
    ReadPersonaRevision,
    ObserveActivity,
    DelegateTasks,
    ManageLifecycle,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaPermissions {
    pub status: Status,
    pub grant_revision: Option<u64>,
    pub capabilities: Vec<MobilePersonalUiaCapability>,
    pub expires_at: Option<String>,
    pub valid_for_millis: u64,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaLifecycle {
    pub status: Status,
    pub config_revision: Option<u64>,
    pub grant_revision: Option<u64>,
    pub paused: Option<bool>,
    pub review: Option<Arc<MobilePersonalUiaLifecycleReview>>,
    /// Absent means the coordinator did not report it, never "not paused".
    #[uniffi(default = None)]
    pub work_paused: Option<bool>,
    /// Revision zero means the owner never changed the work state.
    #[uniffi(default = None)]
    pub work_revision: Option<u64>,
}

#[derive(uniffi::Object)]
pub struct MobilePersonalUiaLifecycleReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    saved: Mutex<Option<AssistantLifecycleReply>>,
}

#[cfg(feature = "onion")]
impl TryFrom<AssistantCapability> for MobilePersonalUiaCapability {
    type Error = ();
    fn try_from(capability: AssistantCapability) -> Result<Self, ()> {
        Ok(match capability {
            AssistantCapability::Discover => Self::Discover,
            AssistantCapability::ReadConversation => Self::ReadConversation,
            AssistantCapability::SendMessage => Self::SendMessage,
            AssistantCapability::Configure => Self::Configure,
            AssistantCapability::ReadPersonaRevision => Self::ReadPersonaRevision,
            AssistantCapability::ObserveActivity => Self::ObserveActivity,
            AssistantCapability::DelegateTasks => Self::DelegateTasks,
            AssistantCapability::ManageLifecycle => Self::ManageLifecycle,
            _ => return Err(()),
        })
    }
}

/// Match the request to what the coordinator reported, then bind it to the
/// exact reviewed state.
#[cfg(feature = "onion")]
fn reviewed_lifecycle(
    mut selection: AssistantLifecycleRequest,
    saved: &AssistantLifecycleReply,
    action: AssistantLifecycleAction,
) -> Result<AssistantLifecycleRequest, Status> {
    selection.include_work = saved.work_paused.is_some();
    if saved.validate_for(&selection).is_err() {
        return Err(Status::RefreshRequired);
    }
    if matches!(
        action,
        AssistantLifecycleAction::PauseWork | AssistantLifecycleAction::ResumeWork
    ) && saved.work_paused.is_none()
    {
        return Err(Status::Unsupported);
    }
    saved
        .change_request(action)
        .map_err(|_| Status::RefreshRequired)
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    fn lifecycle_request(&self, include_work: bool) -> AssistantLifecycleRequest {
        AssistantLifecycleRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            change: None,
            include_work,
        }
    }

    /// An older coordinator refuses the work state, which is visible here only
    /// as unavailable. Repeat this read, never a change, once without it.
    async fn read_lifecycle(&self) -> Result<AssistantLifecycleReply, Status> {
        match self
            .exchange_lifecycle(self.lifecycle_request(true), false)
            .await
        {
            Err(Status::Unavailable) => {
                self.exchange_lifecycle(self.lifecycle_request(false), false)
                    .await
            }
            result => result,
        }
    }

    /// Consume the review before any await and send its change exactly once.
    async fn change_reviewed(
        &self,
        review: Arc<MobilePersonalUiaLifecycleReview>,
        action: AssistantLifecycleAction,
    ) -> Status {
        if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) || !self.reader.current() {
            return Status::RefreshRequired;
        }
        let Some(saved) = review.saved.lock().ok().and_then(|mut slot| slot.take()) else {
            return Status::RefreshRequired;
        };
        let request = match reviewed_lifecycle(self.lifecycle_request(false), &saved, action) {
            Ok(request) => request,
            Err(status) => return status,
        };
        match self.exchange_lifecycle(request, true).await {
            Ok(_) => Status::Applied,
            Err(status) => status,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    pub async fn permissions(&self) -> MobilePersonalUiaPermissions {
        #[cfg(feature = "onion")]
        let status = match self
            .exchange_permissions(
                AssistantPermissionsRequest {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                },
                false,
            )
            .await
        {
            Err(status) => status,
            Ok(reply) => match reply
                .capabilities
                .into_iter()
                .map(MobilePersonalUiaCapability::try_from)
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(capabilities) => {
                    return MobilePersonalUiaPermissions {
                        status: Status::Ready,
                        grant_revision: Some(reply.grant_revision.get()),
                        capabilities,
                        expires_at: Some(reply.expires_at.to_string()),
                        valid_for_millis: super::valid_interval(reply.checked_at, reply.expires_at),
                    };
                }
                Err(()) => Status::Unavailable,
            },
        };
        #[cfg(not(feature = "onion"))]
        let status = Status::Unsupported;
        MobilePersonalUiaPermissions {
            status,
            grant_revision: None,
            capabilities: Vec::new(),
            expires_at: None,
            valid_for_millis: 0,
        }
    }

    pub async fn lifecycle(&self) -> MobilePersonalUiaLifecycle {
        #[cfg(feature = "onion")]
        let status = match self.read_lifecycle().await {
            Err(status) => status,
            Ok(reply) => {
                return MobilePersonalUiaLifecycle {
                    status: Status::Ready,
                    config_revision: Some(reply.config_revision.get()),
                    grant_revision: Some(reply.grant_revision.get()),
                    paused: Some(reply.paused),
                    work_paused: reply.work_paused,
                    work_revision: reply.work_revision,
                    review: Some(Arc::new(MobilePersonalUiaLifecycleReview {
                        reader: Arc::downgrade(&self.reader),
                        saved: Mutex::new(Some(reply)),
                    })),
                };
            }
        };
        #[cfg(not(feature = "onion"))]
        let status = Status::Unsupported;
        MobilePersonalUiaLifecycle {
            status,
            config_revision: None,
            grant_revision: None,
            paused: None,
            review: None,
            work_paused: None,
            work_revision: None,
        }
    }

    pub async fn apply_lifecycle(
        &self,
        review: Arc<MobilePersonalUiaLifecycleReview>,
        pause: bool,
    ) -> Status {
        #[cfg(feature = "onion")]
        {
            let action = if pause {
                AssistantLifecycleAction::Pause
            } else {
                AssistantLifecycleAction::Resume
            };
            self.change_reviewed(review, action).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (review, pause);
            Status::Unsupported
        }
    }

    /// Pause or resume only new work. Conversation and running work continue.
    /// The review is single-use and shared with `apply_lifecycle`. After an
    /// uncertain outcome, read the state again and never repeat the change.
    pub async fn apply_work_intake(
        &self,
        review: Arc<MobilePersonalUiaLifecycleReview>,
        pause: bool,
    ) -> Status {
        #[cfg(feature = "onion")]
        {
            let action = if pause {
                AssistantLifecycleAction::PauseWork
            } else {
                AssistantLifecycleAction::ResumeWork
            };
            self.change_reviewed(review, action).await
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (review, pause);
            Status::Unsupported
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    #[test]
    fn permission_projection_never_promotes_unnegotiated_actions() {
        for denied in [
            AssistantCapability::SteerTasks,
            AssistantCapability::CancelTasks,
            AssistantCapability::ManageMemory,
            AssistantCapability::ManageDevices,
            AssistantCapability::ManageTriggers,
        ] {
            assert!(MobilePersonalUiaCapability::try_from(denied).is_err());
        }
        assert_eq!(
            MobilePersonalUiaCapability::try_from(AssistantCapability::ManageLifecycle),
            Ok(MobilePersonalUiaCapability::ManageLifecycle)
        );
    }

    type Fixture = (AssistantLifecycleRequest, AssistantLifecycleReply);

    /// A plain selection and the matching reply of an older coordinator.
    fn fixture() -> Result<Fixture, serde_json::Error> {
        let selection = serde_json::json!({
            "instance": {
                "key": { "scope": {
                    "issuer": "gateway", "issuer_key_fingerprint": vec![1;32],
                    "tenant": "tenant", "user_id": "owner"
                }, "instance_id": "first" },
                "coordinator": { "node": "gateway", "key_fingerprint": vec![1;32], "epoch": 5 }
            },
            "config_revision": 7,
            "definition": { "id": "fixture", "revision": 3, "digest": "ab".repeat(32) }
        });
        let mut reply = selection.clone();
        reply["grant_revision"] = 4.into();
        reply["paused"] = false.into();
        Ok((
            serde_json::from_value(selection)?,
            serde_json::from_value(reply)?,
        ))
    }

    #[test]
    fn a_work_change_names_the_exact_reviewed_state() -> Result<(), Box<dyn std::error::Error>> {
        let (selection, mut saved) = fixture()?;
        saved.work_paused = Some(false);
        saved.work_revision = Some(6);
        let Ok(request) = reviewed_lifecycle(
            selection.clone(),
            &saved,
            AssistantLifecycleAction::PauseWork,
        ) else {
            return Err("reviewed work change refused".into());
        };
        assert!(request.include_work && request.config_revision == saved.config_revision);
        let change = request.change.ok_or("missing change")?;
        assert!(change.action == AssistantLifecycleAction::PauseWork);
        assert!(change.grant_revision == saved.grant_revision);
        assert_eq!(change.work_revision, Some(6));
        // Neither action may confirm a state that already holds.
        for action in [
            AssistantLifecycleAction::ResumeWork,
            AssistantLifecycleAction::Resume,
        ] {
            assert!(matches!(
                reviewed_lifecycle(selection.clone(), &saved, action),
                Err(Status::RefreshRequired)
            ));
        }
        Ok(())
    }

    #[test]
    fn an_unreported_work_state_is_not_open() -> Result<(), Box<dyn std::error::Error>> {
        let (selection, saved) = fixture()?;
        for action in [
            AssistantLifecycleAction::PauseWork,
            AssistantLifecycleAction::ResumeWork,
        ] {
            assert!(matches!(
                reviewed_lifecycle(selection.clone(), &saved, action),
                Err(Status::Unsupported)
            ));
        }
        let Ok(request) = reviewed_lifecycle(selection, &saved, AssistantLifecycleAction::Pause)
        else {
            return Err("ordinary pause refused".into());
        };
        assert!(!request.include_work);
        let change = request.change.ok_or("missing change")?;
        assert!(change.action == AssistantLifecycleAction::Pause);
        assert!(change.work_revision.is_none());
        Ok(())
    }

    #[test]
    fn a_stale_configuration_requires_a_fresh_review() -> Result<(), Box<dyn std::error::Error>> {
        let (mut selection, mut saved) = fixture()?;
        saved.work_paused = Some(false);
        saved.work_revision = Some(0);
        selection.config_revision = std::num::NonZeroU64::MIN;
        for action in [
            AssistantLifecycleAction::PauseWork,
            AssistantLifecycleAction::Pause,
        ] {
            assert!(matches!(
                reviewed_lifecycle(selection.clone(), &saved, action),
                Err(Status::RefreshRequired)
            ));
        }
        Ok(())
    }
}
