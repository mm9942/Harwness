//! Effective capabilities and separately approved pause/resume operations.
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

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    fn lifecycle_request(&self) -> AssistantLifecycleRequest {
        AssistantLifecycleRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            change: None,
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
        let status = match self
            .exchange_lifecycle(self.lifecycle_request(), false)
            .await
        {
            Err(status) => status,
            Ok(reply) => {
                return MobilePersonalUiaLifecycle {
                    status: Status::Ready,
                    config_revision: Some(reply.config_revision.get()),
                    grant_revision: Some(reply.grant_revision.get()),
                    paused: Some(reply.paused),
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
        }
    }

    pub async fn apply_lifecycle(
        &self,
        review: Arc<MobilePersonalUiaLifecycleReview>,
        pause: bool,
    ) -> Status {
        #[cfg(feature = "onion")]
        {
            if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) || !self.reader.current() {
                return Status::RefreshRequired;
            }
            let Some(saved) = review.saved.lock().ok().and_then(|mut slot| slot.take()) else {
                return Status::RefreshRequired;
            };
            let action = if pause {
                AssistantLifecycleAction::Pause
            } else {
                AssistantLifecycleAction::Resume
            };
            if saved.validate_for(&self.lifecycle_request()).is_err() {
                return Status::RefreshRequired;
            }
            let Ok(request) = saved.change_request(action) else {
                return Status::RefreshRequired;
            };
            match self.exchange_lifecycle(request, true).await {
                Ok(_) => Status::Applied,
                Err(status) => status,
            }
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
}
