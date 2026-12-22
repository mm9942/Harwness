//! Shared authorization for isolated, one-shot owner review paths.
//! The grant only establishes who may reach the installed provider. Its own
//! field, source or plan policy is mandatory on execution and again on release.

use std::sync::Arc;

use harw_protocol::{
    ClientCaps, PortError,
    uia::{
        AssistantCapability as Cap, AssistantLearningReply, AssistantLearningRequest,
        AssistantMemoryReply, AssistantMemoryRequest, AssistantOutreachReply,
        AssistantOutreachRequest, AssistantPlanningReply, AssistantPlanningRequest,
        AssistantSchedulingReply, AssistantSchedulingRequest,
    },
};
use harw_types::PermissionTier;
use jiff::Timestamp;

use super::{
    AssistantDeliveryScope, AssistantNotebookDeliveryGuard, AssistantNotebookWitness,
    HostConnection, unavailable,
};
use crate::{AssistantAdmission, HostError, SessionHost, uia_catalog::PersonalUiaRecord};

struct ExpiringWitness {
    until: Timestamp,
    inner: Box<dyn AssistantNotebookWitness>,
}

impl AssistantNotebookWitness for ExpiringWitness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.inner.while_current(&mut || {
            if Timestamp::now() >= self.until {
                return Err(PortError::Revoked);
            }
            transmit()
        })
    }
}

macro_rules! review_path {
    ($field:ident, $provider:ident, $install:ident, $available:ident, $read:ident, $request:ty, $reply:ty) => {
        /// Invoked only under the ordered connection, member, device grant,
        /// coordinator and catalogue guards. A local policy and its delivery
        /// witness must be checked independently on this same device.
        pub trait $provider: Send + Sync {
            fn execute(
                &self,
                admission: &AssistantAdmission,
                record: &PersonalUiaRecord,
                request: &$request,
                attached: &dyn Fn() -> bool,
            ) -> Result<($reply, Box<dyn AssistantNotebookWitness>), HostError>;
        }

        impl SessionHost {
            pub fn $install(&self, provider: Arc<dyn $provider>) -> Result<(), HostError> {
                let authority = self.inner.persistent_uia.get().ok_or_else(unavailable)?;
                if self.is_draining() || authority.writer.get().is_none() {
                    return Err(unavailable());
                }
                authority.$field.set(provider).map_err(|_| unavailable())
            }

            #[must_use]
            pub fn $available(&self) -> bool {
                self.persistent_uia_history_available()
                    && self
                        .inner
                        .persistent_uia
                        .get()
                        .is_some_and(|authority| authority.$field.get().is_some())
            }
        }

        impl HostConnection {
            pub async fn $read(
                self: &Arc<Self>,
                request: $request,
            ) -> Result<($reply, AssistantNotebookDeliveryGuard), HostError> {
                request.validate().map_err(|_| unavailable())?;
                let expected = ClientCaps {
                    observe: true,
                    steer: true,
                    ..ClientCaps::NONE
                };
                if self.granted()? != expected
                    || self.identity.principal.tier() != PermissionTier::Owner
                    || !self.identity.caps.approve
                    || !self.identity.caps.steer
                    || self.persistent_uia_delivery.is_none()
                {
                    return Err(unavailable());
                }
                let admission = self
                    .admit_personal_read(
                        request.instance.key.instance_id.clone(),
                        Cap::ReadConversation,
                        true,
                    )
                    .await?;
                if admission.instance != request.instance
                    || !admission.member.matches(&self.identity)
                    || admission.grant_revision != request.grant_revision
                {
                    return Err(HostError::NotFound);
                }
                let provider = self
                    .persistent_uia_authority(Cap::ReadConversation)?
                    .$field
                    .get()
                    .cloned()
                    .ok_or(HostError::NotFound)?;
                static VISITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
                let permit = VISITS
                    .try_acquire()
                    .map_err(|_| HostError::Busy("Assistant review busy".into()))?;
                let live = Arc::new(());
                let attached = Arc::downgrade(&live);
                let ((reply, witness), guard) = self
                    .read_status_with_authority(
                        admission,
                        request.config_revision,
                        AssistantDeliveryScope::History,
                        permit,
                        move |bound, record| {
                            let current = || {
                                attached.strong_count() != 0 && Timestamp::now() < bound.expires_at
                            };
                            if !record.is_active()
                                || record.definition != request.definition
                                || !current()
                            {
                                return Err(HostError::Revoked);
                            }
                            let (reply, witness) =
                                provider.execute(bound, record, &request, &current)?;
                            reply
                                .validate_for(&request)
                                .map_err(|_| HostError::Revoked)?;
                            if !current()
                                || reply.expires_at > bound.expires_at
                                || Timestamp::now() >= reply.expires_at
                            {
                                return Err(HostError::Revoked);
                            }
                            Ok((reply, witness))
                        },
                    )
                    .await?;
                let witness = Box::new(ExpiringWitness {
                    until: reply.expires_at,
                    inner: witness,
                });
                Ok((reply, AssistantNotebookDeliveryGuard { guard, witness }))
            }
        }
    };
}

review_path!(
    learning,
    AssistantLearningProvider,
    install_persistent_uia_learning,
    persistent_uia_learning_available,
    persistent_uia_learning,
    AssistantLearningRequest,
    AssistantLearningReply
);
review_path!(
    memory,
    AssistantMemoryProvider,
    install_persistent_uia_memory,
    persistent_uia_memory_available,
    persistent_uia_memory,
    AssistantMemoryRequest,
    AssistantMemoryReply
);
review_path!(
    planning,
    AssistantPlanningProvider,
    install_persistent_uia_planning,
    persistent_uia_planning_available,
    persistent_uia_planning,
    AssistantPlanningRequest,
    AssistantPlanningReply
);
review_path!(
    outreach,
    AssistantOutreachProvider,
    install_persistent_uia_outreach,
    persistent_uia_outreach_available,
    persistent_uia_outreach,
    AssistantOutreachRequest,
    AssistantOutreachReply
);
review_path!(
    scheduling,
    AssistantSchedulingProvider,
    install_persistent_uia_scheduling,
    persistent_uia_scheduling_available,
    persistent_uia_scheduling,
    AssistantSchedulingRequest,
    AssistantSchedulingReply
);
