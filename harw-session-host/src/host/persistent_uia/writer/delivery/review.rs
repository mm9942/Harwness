//! Shared authorization for isolated, one-shot owner review paths.
//! The grant only establishes who may reach the installed provider. Its own
//! field, source or plan policy is mandatory on execution and again on release.

use std::{sync::Arc, task::Poll};

use harw_protocol::{
    ClientCaps, PortError,
    uia::{
        AssistantApprovalsReply, AssistantApprovalsRequest, AssistantAutomationReply,
        AssistantAutomationRequest, AssistantCapabilitiesReply, AssistantCapabilitiesRequest,
        AssistantCapability as Cap, AssistantChatSettingsReply, AssistantChatSettingsRequest,
        AssistantContactReply, AssistantContactRequest, AssistantCooperationReply,
        AssistantCooperationRequest, AssistantDefenseReply, AssistantDefenseRequest,
        AssistantDevicesReply, AssistantDevicesRequest, AssistantIntentsReply,
        AssistantIntentsRequest, AssistantLearningControlReply, AssistantLearningControlRequest,
        AssistantLearningReply, AssistantLearningRequest, AssistantMemoryReply,
        AssistantMemoryRequest, AssistantNotebook2Reply, AssistantNotebook2Request,
        AssistantNoticesReply, AssistantNoticesRequest, AssistantOutreachReply,
        AssistantOutreachRequest, AssistantPersonaEditorReply, AssistantPersonaEditorRequest,
        AssistantPlanningReply, AssistantPlanningRequest, AssistantPolicyReply,
        AssistantPolicyRequest, AssistantProjectReply, AssistantProjectRequest,
        AssistantProvisioningReply, AssistantProvisioningRequest, AssistantResultDecisionReply,
        AssistantResultDecisionRequest, AssistantSchedulingReply, AssistantSchedulingRequest,
        AssistantSessionReply, AssistantSessionRequest, AssistantThreadsReply,
        AssistantThreadsRequest, AssistantTopicsReply, AssistantTopicsRequest,
        AssistantWatchesReply, AssistantWatchesRequest, AssistantWorkControlReply,
        AssistantWorkControlRequest, AssistantWorkListReply, AssistantWorkListRequest,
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

impl ExpiringWitness {
    fn check_expiry(&self) -> Result<(), PortError> {
        if Timestamp::now() >= self.until {
            return Err(PortError::Revoked);
        }
        Ok(())
    }
}

impl AssistantNotebookWitness for ExpiringWitness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.inner.while_current(&mut || {
            self.check_expiry()?;
            transmit()
        })
    }

    fn poll_while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<Poll<()>, PortError> {
        let result = self.inner.poll_while_current(&mut || {
            self.check_expiry()?;
            transmit()
        })?;
        if result.is_pending() {
            self.check_expiry()?;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod witness_tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    struct Contended(AtomicBool);

    impl AssistantNotebookWitness for Contended {
        fn while_current(
            &self,
            transmit: &mut dyn FnMut() -> Result<(), PortError>,
        ) -> Result<(), PortError> {
            transmit()
        }

        fn poll_while_current(
            &self,
            transmit: &mut dyn FnMut() -> Result<(), PortError>,
        ) -> Result<Poll<()>, PortError> {
            if self.0.swap(false, Ordering::Relaxed) {
                return Ok(Poll::Pending);
            }
            self.while_current(transmit).map(Poll::Ready)
        }
    }

    #[test]
    fn a_deferred_review_rechecks_its_expiration_before_sending() {
        let live = ExpiringWitness {
            until: Timestamp::MAX,
            inner: Box::new(Contended(AtomicBool::new(true))),
        };
        let expired = ExpiringWitness {
            until: Timestamp::UNIX_EPOCH,
            inner: Box::new(Contended(AtomicBool::new(true))),
        };
        let calls = std::cell::Cell::new(0);
        let mut transmit = || {
            calls.set(calls.get() + 1);
            Ok(())
        };
        assert_eq!(live.poll_while_current(&mut transmit), Ok(Poll::Pending));
        assert_eq!(calls.get(), 0);
        assert_eq!(live.poll_while_current(&mut transmit), Ok(Poll::Ready(())));
        assert_eq!(calls.get(), 1);
        assert_eq!(
            expired.poll_while_current(&mut transmit),
            Err(PortError::Revoked)
        );
        assert_eq!(
            expired.poll_while_current(&mut transmit),
            Err(PortError::Revoked)
        );
        assert_eq!(calls.get(), 1);
        let transport_busy = PortError::Busy("transport is busy".into());
        assert_eq!(
            live.poll_while_current(&mut || Err(transport_busy.clone())),
            Err(transport_busy)
        );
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
review_path!(
    persona_editor,
    AssistantPersonaEditorProvider,
    install_persistent_uia_persona_editor,
    persistent_uia_persona_editor_available,
    persistent_uia_persona_editor,
    AssistantPersonaEditorRequest,
    AssistantPersonaEditorReply
);
review_path!(
    learning_control,
    AssistantLearningControlProvider,
    install_persistent_uia_learning_control,
    persistent_uia_learning_control_available,
    persistent_uia_learning_control,
    AssistantLearningControlRequest,
    AssistantLearningControlReply
);
review_path!(
    chat_settings,
    AssistantChatSettingsProvider,
    install_persistent_uia_chat_settings,
    persistent_uia_chat_settings_available,
    persistent_uia_chat_settings,
    AssistantChatSettingsRequest,
    AssistantChatSettingsReply
);
review_path!(
    threads,
    AssistantThreadsProvider,
    install_persistent_uia_threads,
    persistent_uia_threads_available,
    persistent_uia_threads,
    AssistantThreadsRequest,
    AssistantThreadsReply
);
review_path!(
    intents,
    AssistantIntentsProvider,
    install_persistent_uia_intents,
    persistent_uia_intents_available,
    persistent_uia_intents,
    AssistantIntentsRequest,
    AssistantIntentsReply
);
review_path!(
    capabilities,
    AssistantCapabilitiesProvider,
    install_persistent_uia_capabilities,
    persistent_uia_capabilities_available,
    persistent_uia_capabilities,
    AssistantCapabilitiesRequest,
    AssistantCapabilitiesReply
);
review_path!(
    provisioning,
    AssistantProvisioningProvider,
    install_persistent_uia_provisioning,
    persistent_uia_provisioning_available,
    persistent_uia_provisioning,
    AssistantProvisioningRequest,
    AssistantProvisioningReply
);
review_path!(
    notices,
    AssistantNoticesProvider,
    install_persistent_uia_notices,
    persistent_uia_notices_available,
    persistent_uia_notices,
    AssistantNoticesRequest,
    AssistantNoticesReply
);
review_path!(
    approvals,
    AssistantApprovalsProvider,
    install_persistent_uia_approvals,
    persistent_uia_approvals_available,
    persistent_uia_approvals,
    AssistantApprovalsRequest,
    AssistantApprovalsReply
);
review_path!(
    work_list,
    AssistantWorkListProvider,
    install_persistent_uia_work_list,
    persistent_uia_work_list_available,
    persistent_uia_work_list,
    AssistantWorkListRequest,
    AssistantWorkListReply
);
review_path!(
    work_control,
    AssistantWorkControlProvider,
    install_persistent_uia_work_control,
    persistent_uia_work_control_available,
    persistent_uia_work_control,
    AssistantWorkControlRequest,
    AssistantWorkControlReply
);
review_path!(
    watches,
    AssistantWatchesProvider,
    install_persistent_uia_watches,
    persistent_uia_watches_available,
    persistent_uia_watches,
    AssistantWatchesRequest,
    AssistantWatchesReply
);
review_path!(
    contact,
    AssistantContactProvider,
    install_persistent_uia_contact,
    persistent_uia_contact_available,
    persistent_uia_contact,
    AssistantContactRequest,
    AssistantContactReply
);
review_path!(
    policy,
    AssistantPolicyProvider,
    install_persistent_uia_policy,
    persistent_uia_policy_available,
    persistent_uia_policy,
    AssistantPolicyRequest,
    AssistantPolicyReply
);
review_path!(
    devices,
    AssistantDevicesProvider,
    install_persistent_uia_devices,
    persistent_uia_devices_available,
    persistent_uia_devices,
    AssistantDevicesRequest,
    AssistantDevicesReply
);
review_path!(
    notebook2,
    AssistantNotebook2Provider,
    install_persistent_uia_notebook2,
    persistent_uia_notebook2_available,
    persistent_uia_notebook2,
    AssistantNotebook2Request,
    AssistantNotebook2Reply
);
review_path!(
    automation,
    AssistantAutomationProvider,
    install_persistent_uia_automation,
    persistent_uia_automation_available,
    persistent_uia_automation,
    AssistantAutomationRequest,
    AssistantAutomationReply
);
review_path!(
    topics,
    AssistantTopicsProvider,
    install_persistent_uia_topics,
    persistent_uia_topics_available,
    persistent_uia_topics,
    AssistantTopicsRequest,
    AssistantTopicsReply
);
review_path!(
    result_decision,
    AssistantResultDecisionProvider,
    install_persistent_uia_result_decision,
    persistent_uia_result_decision_available,
    persistent_uia_result_decision,
    AssistantResultDecisionRequest,
    AssistantResultDecisionReply
);
review_path!(
    cooperation,
    AssistantCooperationProvider,
    install_persistent_uia_cooperation,
    persistent_uia_cooperation_available,
    persistent_uia_cooperation,
    AssistantCooperationRequest,
    AssistantCooperationReply
);
review_path!(
    defense,
    AssistantDefenseProvider,
    install_persistent_uia_defense,
    persistent_uia_defense_available,
    persistent_uia_defense,
    AssistantDefenseRequest,
    AssistantDefenseReply
);
review_path!(
    session_control,
    AssistantSessionControlProvider,
    install_persistent_uia_session_control,
    persistent_uia_session_control_available,
    persistent_uia_session_control,
    AssistantSessionRequest,
    AssistantSessionReply
);
review_path!(
    project,
    AssistantProjectProvider,
    install_persistent_uia_project,
    persistent_uia_project_available,
    persistent_uia_project,
    AssistantProjectRequest,
    AssistantProjectReply
);

/// The installed features that a confirmed proposal may use. It keeps no host
/// alive and looks a feature up at the moment of its use. It admits nobody:
/// every feature checks its own right again.
pub struct PersistentUiaReviewTargets(std::sync::Weak<crate::host::HostInner>);

macro_rules! review_target {
    ($field:ident, $provider:ident) => {
        #[must_use]
        pub fn $field(&self) -> Option<Arc<dyn $provider>> {
            let host = self.0.upgrade()?;
            let provider = host.persistent_uia.get()?.$field.get().cloned();
            provider
        }
    };
}

impl PersistentUiaReviewTargets {
    review_target!(persona_editor, AssistantPersonaEditorProvider);
    review_target!(learning_control, AssistantLearningControlProvider);
    review_target!(memory, AssistantMemoryProvider);
    review_target!(notebook2, AssistantNotebook2Provider);
    review_target!(automation, AssistantAutomationProvider);
    review_target!(scheduling, AssistantSchedulingProvider);
    review_target!(work_control, AssistantWorkControlProvider);
    review_target!(watches, AssistantWatchesProvider);
}

impl SessionHost {
    /// Only for the provider of the proposals, which runs under the guards of
    /// its own request.
    #[must_use]
    pub fn persistent_uia_review_targets(&self) -> PersistentUiaReviewTargets {
        PersistentUiaReviewTargets(Arc::downgrade(&self.inner))
    }

    /// Whether any scoped review kind can be negotiated. The listener sizes
    /// its Assistant carrier from this. It admits nobody to a review.
    #[must_use]
    pub fn persistent_uia_review_available(&self) -> bool {
        self.persistent_uia_learning_available()
            || self.persistent_uia_memory_available()
            || self.persistent_uia_planning_available()
            || self.persistent_uia_outreach_available()
            || self.persistent_uia_scheduling_available()
            || self.persistent_uia_persona_editor_available()
            || self.persistent_uia_learning_control_available()
            || self.persistent_uia_chat_settings_available()
            || self.persistent_uia_threads_available()
            || self.persistent_uia_intents_available()
            || self.persistent_uia_capabilities_available()
            || self.persistent_uia_provisioning_available()
            || self.persistent_uia_notices_available()
            || self.persistent_uia_approvals_available()
            || self.persistent_uia_work_list_available()
            || self.persistent_uia_work_control_available()
            || self.persistent_uia_watches_available()
            || self.persistent_uia_contact_available()
            || self.persistent_uia_policy_available()
            || self.persistent_uia_devices_available()
            || self.persistent_uia_notebook2_available()
            || self.persistent_uia_automation_available()
            || self.persistent_uia_topics_available()
            || self.persistent_uia_result_decision_available()
            || self.persistent_uia_cooperation_available()
            || self.persistent_uia_defense_available()
            || self.persistent_uia_session_control_available()
            || self.persistent_uia_project_available()
    }
}
