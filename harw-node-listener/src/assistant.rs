//! Discover authorized personal UIAs and read an exact selection through an authenticated carrier.

mod cycle;
mod parts;

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock},
};

use harw_protocol::{
    PortError, PortFuture,
    uia::{
        AssistantCapability, AssistantCyclePreview, AssistantCycleStartReply,
        AssistantHistoryMessage, AssistantHistoryPage, AssistantHistoryPart,
        AssistantHistoryPartRequest, AssistantHistoryRequest, AssistantHistoryRole,
        AssistantHistoryToken, AssistantHistoryV2Message, AssistantHistoryV2Page,
        AssistantHistoryV2Request, AssistantInboxReply, AssistantInboxRequest, AssistantInstanceId,
        AssistantJobStatusReply, AssistantJobStatusRequest, AssistantLearningReply,
        AssistantLearningRequest, AssistantLifecycleReply, AssistantLifecycleRequest,
        AssistantMemoryReply, AssistantMemoryRequest, AssistantOutreachReply,
        AssistantOutreachRequest, AssistantOwnerWorkReference, AssistantPermissionsReply,
        AssistantPermissionsRequest, AssistantPersonaRevisionReply,
        AssistantPersonaRevisionRequest, AssistantPlanningReply, AssistantPlanningRequest,
        AssistantPresentationSnapshot, AssistantSchedulingReply, AssistantSchedulingRequest,
        AssistantSettingsReply, AssistantSettingsRequest, AssistantSetupReply,
        AssistantSetupRequest, AssistantSubmitCancelReply, AssistantSubmitCancelRequest,
        AssistantSubmitOutcome, AssistantSubmitProof, AssistantSubmitRequest,
        AssistantSubmitStatusReply, AssistantSubmitStatusRequest, AssistantSubmitV2Outcome,
        AssistantSubmitV2Request, AssistantWorkDriverStatusReply, AssistantWorkDriverStatusRequest,
        AssistantWorkbenchReply, AssistantWorkbenchRequest, DiscoveryPage, DiscoveryRequest,
    },
};
use harw_session_host::{
    AssistantDeliveryScope, AssistantHistoryCursor, AssistantHistoryPage as HostHistoryPage,
    AssistantHistoryPartCursor, AssistantHistoryRequest as HostHistoryRequest,
    AssistantHistoryRole as HostHistoryRole, AssistantHistoryV2Query, AssistantHistoryV2Read,
    HostConnection, HostError, SessionHost,
};
use harw_session_ws::{
    dispatch::{
        AssistantPresentationPort, AssistantSubmissionResponse, AssistantSubmissionV2Response,
        CarrierDecisionGate,
    },
    response_guard::{PrivateResponse, PrivateResponseGuard},
};
use harw_types::{ContentDigest, ThreadId};

use crate::assistant_submission::{Mount, StopSlot, SubmitProofSlot};

const MAX_HISTORY_CURSORS: usize = 2;

type IssuedCursor = (
    AssistantHistoryToken,
    Option<ThreadId>,
    AssistantHistoryCursor,
);

pub(super) struct Reader {
    connection: Arc<HostConnection>,
    host: Arc<SessionHost>,
    /// Each continuation belongs to the exact conversation it was issued for.
    /// No thread is the canonical one.
    cursors: Mutex<VecDeque<IssuedCursor>>,
    parts: parts::Window<AssistantHistoryPartCursor>,
    submission: Option<Mount>,
    delivery: Option<Arc<OnceLock<CarrierDecisionGate>>>,
    submit_proof: SubmitProofSlot,
    stops: StopSlot,
    cycle_proof: cycle::ProofSlot,
    endpoint: Option<crate::endpoint::Binding>,
}

impl Reader {
    pub(super) fn new(
        connection: Arc<HostConnection>,
        host: Arc<SessionHost>,
        submission: Option<Mount>,
        delivery: Option<Arc<OnceLock<CarrierDecisionGate>>>,
    ) -> Self {
        Self {
            connection,
            host,
            cursors: Mutex::new(VecDeque::with_capacity(MAX_HISTORY_CURSORS)),
            parts: parts::Window::default(),
            submission,
            delivery,
            submit_proof: SubmitProofSlot::default(),
            stops: StopSlot::default(),
            cycle_proof: cycle::ProofSlot::default(),
            endpoint: None,
        }
    }

    pub(super) fn with_endpoint(mut self, endpoint: Option<crate::endpoint::Binding>) -> Self {
        self.endpoint = endpoint;
        self
    }

    fn resolve_cursor(
        &self,
        token: AssistantHistoryToken,
        thread: Option<&ThreadId>,
    ) -> Result<AssistantHistoryCursor, PortError> {
        self.cursors
            .lock()
            .map_err(|_| unavailable())?
            .iter()
            .find_map(|(id, issued, cursor)| {
                (*id == token && issued.as_ref() == thread).then(|| cursor.clone())
            })
            .ok_or(PortError::Revoked)
    }

    fn retain_cursor(
        &self,
        token: AssistantHistoryToken,
        thread: Option<ThreadId>,
        cursor: AssistantHistoryCursor,
    ) -> Result<(), PortError> {
        let mut cursors = self.cursors.lock().map_err(|_| unavailable())?;
        if cursors.iter().any(|(current, ..)| *current == token) {
            return Err(unavailable());
        }
        // Keep the immediate predecessor so one lost read reply can be retried.
        if cursors.len() == MAX_HISTORY_CURSORS {
            cursors.pop_front();
        }
        cursors.push_back((token, thread, cursor));
        Ok(())
    }

    /// Keep the host's continuation here and issue its opaque token.
    fn issue_next(
        &self,
        page: &mut HostHistoryPage,
        thread: Option<&ThreadId>,
    ) -> Result<Option<AssistantHistoryToken>, PortError> {
        let Some(cursor) = page.next.take() else {
            return Ok(None);
        };
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|_| unavailable())?;
        let token = AssistantHistoryToken::from_opaque_digest(ContentDigest::of(&nonce));
        self.retain_cursor(token, thread.cloned(), cursor)?;
        Ok(Some(token))
    }

    /// A proof of the newest page for a device that may also send. Without the
    /// send right the page stays readable and simply carries none.
    async fn issue_proof(
        &self,
        page: &HostHistoryPage,
        thread: Option<&ThreadId>,
    ) -> Option<AssistantSubmitProof> {
        let admitted = self
            .connection
            .admit_persistent_uia(
                page.instance.key.instance_id.clone(),
                AssistantCapability::SendMessage,
            )
            .await
            .ok()?;
        if admitted.instance() != &page.instance {
            return None;
        }
        self.submit_proof
            .issue(
                page.instance.clone(),
                page.config_revision,
                thread.cloned(),
                page.submit_horizon(),
            )
            .ok()
    }

    /// The carrier's ordered delivery gate is bound and its device enrolled.
    fn delivery_ready(&self) -> bool {
        self.delivery
            .as_ref()
            .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }
}

/// Port pairs of the further review kinds, each under its own provider, device
/// grant and delivery witness.
macro_rules! review_operations {
    ($($available:ident, $review:ident: $request:ident => $reply:ident
        via $mounted:ident, $visit:ident;)+) => {$(
        fn $available(&self) -> bool {
            self.host.$mounted() && self.delivery_ready()
        }

        fn $review(
            &self,
            request: harw_protocol::uia::$request,
        ) -> PortFuture<'_, PrivateResponse<harw_protocol::uia::$reply>> {
            Box::pin(async move {
                if !self.$available() {
                    return Err(PortError::Revoked);
                }
                let (value, held) = self
                    .connection
                    .$visit(request)
                    .await
                    .map_err(read_error)?;
                Ok(PrivateResponse {
                    value,
                    guard: PrivateResponseGuard::new_polling(move |transmit| {
                        held.try_release(transmit)
                    }),
                })
            })
        }
    )+};
}

/// The live view and the files of a conversation. The host returns only
/// neutral errors here, and no gate or slot spans a waiting provider.
macro_rules! conversation_operations {
    ($($available:ident, $operation:ident: $request:ident => $reply:ident
        via $mounted:ident, $visit:ident;)+) => {$(
        fn $available(&self) -> bool {
            self.host.$mounted() && self.delivery_ready()
        }

        fn $operation(
            &self,
            request: harw_protocol::uia::$request,
        ) -> PortFuture<'_, PrivateResponse<harw_protocol::uia::$reply>> {
            Box::pin(async move {
                if !self.$available() {
                    return Err(PortError::Revoked);
                }
                let (value, visit) = self.connection.$visit(request).await?;
                Ok(PrivateResponse {
                    value,
                    guard: PrivateResponseGuard::new_polling(move |transmit| {
                        visit.while_current(transmit)
                    }),
                })
            })
        }
    )+};
}

impl AssistantPresentationPort for Reader {
    fn presentation_available(&self) -> bool {
        self.endpoint.is_none() && self.host.persistent_uia_presentation_available()
    }

    fn endpoint_available(&self) -> bool {
        self.endpoint
            .as_ref()
            .is_some_and(crate::endpoint::Binding::available)
    }

    fn session_context_available(&self) -> bool {
        self.endpoint
            .as_ref()
            .is_some_and(crate::endpoint::Binding::context_available)
    }

    fn session_context(
        &self,
        request: harw_protocol::endpoint::context::Request,
    ) -> PortFuture<'_, PrivateResponse<harw_protocol::endpoint::context::Reply>> {
        Box::pin(async move {
            self.endpoint
                .as_ref()
                .ok_or(PortError::NotFound)?
                .session_context(request)
        })
    }

    fn endpoint(
        &self,
        request: harw_protocol::endpoint::EndpointRequest,
    ) -> PortFuture<'_, PrivateResponse<harw_protocol::endpoint::EndpointResponse>> {
        Box::pin(async move {
            self.endpoint
                .as_ref()
                .ok_or(PortError::NotFound)?
                .exchange(request)
                .await
        })
    }

    fn cycle_start_available(&self) -> bool {
        self.connection.identity_is_current()
            && cycle::eligible(self.connection.identity())
            && self.job_status_available()
            && self
                .submission
                .as_ref()
                .is_some_and(|mount| mount.port.cycle_start_available())
    }

    fn cycle_preview(
        &self,
        source: AssistantOwnerWorkReference,
    ) -> PortFuture<'_, PrivateResponse<AssistantCyclePreview>> {
        Box::pin(async move {
            // Invalidate even if authorization or this lookup subsequently fails.
            let visit = self.cycle_proof.begin()?;
            source.validate().map_err(|_| PortError::Revoked)?;
            let mount = self
                .submission
                .as_ref()
                .filter(|_| self.cycle_start_available())
                .ok_or(PortError::Revoked)?;
            let (offer, held) = mount
                .port
                .cycle_preview(self.connection.clone(), source.clone())
                .await?;
            visit.reply(&source, offer, held)
        })
    }

    fn cycle_start(
        &self,
        preview: AssistantCyclePreview,
    ) -> PortFuture<'_, PrivateResponse<AssistantCycleStartReply>> {
        Box::pin(async move {
            // A mismatch, denial, cancellation or uncertain commit cannot be retried.
            let offer = self.cycle_proof.consume(&preview)?;
            let mount = self
                .submission
                .as_ref()
                .filter(|_| self.cycle_start_available())
                .ok_or(PortError::Revoked)?;
            let (value, held) = mount
                .port
                .cycle_start(self.connection.clone(), offer)
                .await?;
            value
                .validate_for(&preview)
                .map_err(|_| PortError::Revoked)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn settings_available(&self) -> bool {
        self.host.persistent_uia_settings_available()
            && cycle::eligible(self.connection.identity())
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn settings(
        &self,
        request: AssistantSettingsRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantSettingsReply>> {
        Box::pin(async move {
            if !self.settings_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .persistent_uia_settings(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn lifecycle_available(&self) -> bool {
        self.host.persistent_uia_lifecycle_available()
            && cycle::eligible(self.connection.identity())
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn lifecycle(
        &self,
        request: AssistantLifecycleRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantLifecycleReply>> {
        Box::pin(async move {
            if !self.lifecycle_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .persistent_uia_lifecycle(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn inbox_available(&self) -> bool {
        self.host.persistent_uia_history_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn inbox(
        &self,
        request: AssistantInboxRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantInboxReply>> {
        Box::pin(async move {
            if !self.inbox_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .persistent_uia_inbox(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn permissions_available(&self) -> bool {
        self.host.persistent_uia_history_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn permissions(
        &self,
        request: AssistantPermissionsRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantPermissionsReply>> {
        Box::pin(async move {
            if !self.permissions_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .persistent_uia_permissions(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn setup_available(&self) -> bool {
        self.host.persistent_uia_setup_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn setup(
        &self,
        request: AssistantSetupRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantSetupReply>> {
        Box::pin(async move {
            if !self.setup_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .persistent_uia_setup(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn workbench_available(&self) -> bool {
        self.host.persistent_uia_workbench_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn workbench(
        &self,
        request: AssistantWorkbenchRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantWorkbenchReply>> {
        Box::pin(async move {
            if !self.workbench_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .persistent_uia_workbench(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn learning_available(&self) -> bool {
        self.host.persistent_uia_learning_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn learning(
        &self,
        request: AssistantLearningRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantLearningReply>> {
        Box::pin(async move {
            if !self.learning_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .persistent_uia_learning(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn memory_available(&self) -> bool {
        self.host.persistent_uia_memory_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn memory(
        &self,
        request: AssistantMemoryRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantMemoryReply>> {
        Box::pin(async move {
            if !self.memory_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .persistent_uia_memory(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn planning_available(&self) -> bool {
        self.host.persistent_uia_planning_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn planning(
        &self,
        request: AssistantPlanningRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantPlanningReply>> {
        Box::pin(async move {
            if !self.planning_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .persistent_uia_planning(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn outreach_available(&self) -> bool {
        self.host.persistent_uia_outreach_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn outreach(
        &self,
        request: AssistantOutreachRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantOutreachReply>> {
        Box::pin(async move {
            if !self.outreach_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .persistent_uia_outreach(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn scheduling_available(&self) -> bool {
        self.host.persistent_uia_scheduling_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn scheduling(
        &self,
        request: AssistantSchedulingRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantSchedulingReply>> {
        Box::pin(async move {
            if !self.scheduling_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .persistent_uia_scheduling(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    review_operations! {
        persona_editor_available, persona_editor:
            AssistantPersonaEditorRequest => AssistantPersonaEditorReply
            via persistent_uia_persona_editor_available, persistent_uia_persona_editor;
        learning_control_available, learning_control:
            AssistantLearningControlRequest => AssistantLearningControlReply
            via persistent_uia_learning_control_available, persistent_uia_learning_control;
        chat_settings_available, chat_settings:
            AssistantChatSettingsRequest => AssistantChatSettingsReply
            via persistent_uia_chat_settings_available, persistent_uia_chat_settings;
        threads_available, threads: AssistantThreadsRequest => AssistantThreadsReply
            via persistent_uia_threads_available, persistent_uia_threads;
        intents_available, intents: AssistantIntentsRequest => AssistantIntentsReply
            via persistent_uia_intents_available, persistent_uia_intents;
        capabilities_available, capabilities:
            AssistantCapabilitiesRequest => AssistantCapabilitiesReply
            via persistent_uia_capabilities_available, persistent_uia_capabilities;
        provisioning_available, provisioning:
            AssistantProvisioningRequest => AssistantProvisioningReply
            via persistent_uia_provisioning_available, persistent_uia_provisioning;
        notices_available, notices: AssistantNoticesRequest => AssistantNoticesReply
            via persistent_uia_notices_available, persistent_uia_notices;
        approvals_available, approvals: AssistantApprovalsRequest => AssistantApprovalsReply
            via persistent_uia_approvals_available, persistent_uia_approvals;
        work_list_available, work_list: AssistantWorkListRequest => AssistantWorkListReply
            via persistent_uia_work_list_available, persistent_uia_work_list;
        work_control_available, work_control:
            AssistantWorkControlRequest => AssistantWorkControlReply
            via persistent_uia_work_control_available, persistent_uia_work_control;
        watches_available, watches: AssistantWatchesRequest => AssistantWatchesReply
            via persistent_uia_watches_available, persistent_uia_watches;
        contact_available, contact: AssistantContactRequest => AssistantContactReply
            via persistent_uia_contact_available, persistent_uia_contact;
        policy_available, policy: AssistantPolicyRequest => AssistantPolicyReply
            via persistent_uia_policy_available, persistent_uia_policy;
        devices_available, devices: AssistantDevicesRequest => AssistantDevicesReply
            via persistent_uia_devices_available, persistent_uia_devices;
        notebook2_available, notebook2: AssistantNotebook2Request => AssistantNotebook2Reply
            via persistent_uia_notebook2_available, persistent_uia_notebook2;
        automation_available, automation: AssistantAutomationRequest => AssistantAutomationReply
            via persistent_uia_automation_available, persistent_uia_automation;
        topics_available, topics: AssistantTopicsRequest => AssistantTopicsReply
            via persistent_uia_topics_available, persistent_uia_topics;
        result_decision_available, result_decision:
            AssistantResultDecisionRequest => AssistantResultDecisionReply
            via persistent_uia_result_decision_available, persistent_uia_result_decision;
        cooperation_available, cooperation: AssistantCooperationRequest => AssistantCooperationReply
            via persistent_uia_cooperation_available, persistent_uia_cooperation;
        defense_available, defense: AssistantDefenseRequest => AssistantDefenseReply
            via persistent_uia_defense_available, persistent_uia_defense;
        session_control_available, session_control: AssistantSessionRequest => AssistantSessionReply
            via persistent_uia_session_control_available, persistent_uia_session_control;
        project_available, project: AssistantProjectRequest => AssistantProjectReply
            via persistent_uia_project_available, persistent_uia_project;
    }

    conversation_operations! {
        turn_live_available, turn_live: AssistantLiveRequest => AssistantLiveReply
            via persistent_uia_turn_live_available, persistent_uia_turn_live;
        attachment_put_available, attachment_put:
            AssistantAttachmentPutRequest => AssistantAttachmentPutReply
            via persistent_uia_attachment_put_available, persistent_uia_attachment_put;
        attachment_read_available, attachment_read:
            AssistantAttachmentReadRequest => AssistantAttachmentReadReply
            via persistent_uia_attachment_read_available, persistent_uia_attachment_read;
        attachment_capability_available, attachment_capability:
            AssistantAttachmentCapabilityRequest => AssistantAttachmentCapabilityReply
            via persistent_uia_attachment_capability_available,
                persistent_uia_attachment_capability;
    }

    fn persona_revision_available(&self) -> bool {
        self.host.persistent_uia_persona_revision_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
            && self.connection.identity_is_current()
    }

    fn persona_revision(
        &self,
        request: AssistantPersonaRevisionRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantPersonaRevisionReply>> {
        Box::pin(async move {
            if !self.persona_revision_available() {
                return Err(PortError::Revoked);
            }
            let (value, held) = self
                .connection
                .read_persistent_uia_persona_revision(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn work_driver_status_available(&self) -> bool {
        self.host.persistent_uia_work_driver_status_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
    }

    fn work_driver_status(
        &self,
        request: AssistantWorkDriverStatusRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantWorkDriverStatusReply>> {
        Box::pin(async move {
            let (value, held) = self
                .connection
                .read_persistent_uia_work_driver_status(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn job_status_available(&self) -> bool {
        self.host.persistent_uia_job_status_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
    }

    fn job_status(
        &self,
        request: AssistantJobStatusRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantJobStatusReply>> {
        Box::pin(async move {
            let (value, held) = self
                .connection
                .read_persistent_uia_job_status(request)
                .await
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    fn presentation(
        &self,
        instance: AssistantInstanceId,
    ) -> PortFuture<'_, AssistantPresentationSnapshot> {
        Box::pin(async move {
            self.connection
                .read_persistent_uia_presentation(instance)
                .await
                .map_err(read_error)
        })
    }

    fn discovery_available(&self) -> bool {
        self.host.persistent_uia_discovery_available()
    }

    fn discover(&self, request: DiscoveryRequest) -> PortFuture<'_, DiscoveryPage> {
        Box::pin(async move {
            self.connection
                .discover_persistent_uias(request)
                .await
                .map_err(read_error)
        })
    }

    fn history_available(&self) -> bool {
        self.host.persistent_uia_history_available()
            && self
                .delivery
                .as_ref()
                .is_some_and(|gate| gate.get().is_some())
    }

    fn history(
        &self,
        request: AssistantHistoryRequest,
        include_submit_proof: bool,
    ) -> PortFuture<'_, PrivateResponse<AssistantHistoryPage>> {
        Box::pin(async move {
            let PrivateResponse { value, guard } =
                self.observed_history(request, include_submit_proof).await?;
            Ok(PrivateResponse {
                value: value.page,
                guard,
            })
        })
    }

    fn observed_history_available(&self) -> bool {
        self.history_part_available()
    }

    fn observed_history(
        &self,
        request: AssistantHistoryRequest,
        include_submit_proof: bool,
    ) -> PortFuture<'_, PrivateResponse<harw_protocol::uia::AssistantObservedHistoryPage>> {
        Box::pin(async move {
            let mut parts = self.parts.begin()?;
            let newest = request.before.is_none();
            let before = request
                .before
                .map(|token| self.resolve_cursor(token, None))
                .transpose()?;
            let mut page = self
                .connection
                .read_persistent_uia_history(HostHistoryRequest {
                    instance_id: request.instance_id,
                    config_revision: request.config_revision,
                    before,
                    limit: request.limit,
                })
                .await
                .map_err(read_error)?;
            if newest {
                self.submit_proof.invalidate();
            }
            let submit_proof = if newest && include_submit_proof && self.submit_available() {
                self.issue_proof(&page, None).await
            } else {
                None
            };
            parts.staged = page.part_cursors();
            let messages = std::mem::take(&mut page.messages)
                .into_iter()
                .map(|message| AssistantHistoryMessage {
                    id: message.id,
                    role: match message.role {
                        HostHistoryRole::User => AssistantHistoryRole::User,
                        HostHistoryRole::Assistant => AssistantHistoryRole::Assistant,
                    },
                    text: message.text,
                    truncated: message.truncated,
                })
                .collect();
            let next = self.issue_next(&mut page, None)?;
            let response = AssistantHistoryPage {
                instance: page.instance.clone(),
                config_revision: page.config_revision,
                messages,
                next,
                submit_proof,
            };
            if page.recorded_at().len() != response.messages.len() {
                return Err(unavailable());
            }
            let observations = response
                .messages
                .iter()
                .zip(page.recorded_at())
                .map(
                    |(message, &recorded_at)| harw_protocol::uia::AssistantRecordedItem {
                        id: message.id.clone(),
                        recorded_at,
                    },
                )
                .collect();
            let response = harw_protocol::uia::AssistantObservedHistoryPage {
                page: response,
                observations,
            };
            response
                .validate()
                .map_err(|_| PortError::Protocol("invalid Assistant history page".into()))?;
            self.connection
                .revalidate_persistent_uia_history(&page)
                .await
                .map_err(read_error)?;
            let held = self
                .connection
                .persistent_uia_delivery_guard(
                    page.submit_horizon(),
                    AssistantDeliveryScope::History,
                )
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value: response,
                guard: parts.guard(held),
            })
        })
    }

    fn history_v2_available(&self) -> bool {
        self.host.persistent_uia_history_v2_available() && self.history_available()
    }

    fn history_v2(
        &self,
        request: AssistantHistoryV2Request,
        include_submit_proof: bool,
    ) -> PortFuture<'_, PrivateResponse<AssistantHistoryV2Page>> {
        Box::pin(async move {
            if !self.history_v2_available() {
                return Err(PortError::Revoked);
            }
            let mut parts = self.parts.begin()?;
            let AssistantHistoryV2Request {
                instance_id,
                config_revision,
                thread_id,
                before,
                limit,
                include_tools,
            } = request;
            let newest = before.is_none();
            let before = before
                .map(|token| self.resolve_cursor(token, thread_id.as_ref()))
                .transpose()?;
            let AssistantHistoryV2Read { mut page, details } = self
                .connection
                .persistent_uia_history_v2(AssistantHistoryV2Query {
                    instance_id,
                    config_revision,
                    thread_id: thread_id.clone(),
                    before,
                    limit,
                })
                .await?;
            // A newer page replaces the proof of any conversation, so a sent
            // message can never refer to a page the user has left.
            if newest {
                self.submit_proof.invalidate();
            }
            if page.recorded_at().len() != page.messages.len()
                || details.len() != page.messages.len()
            {
                return Err(unavailable());
            }
            let submit_proof = if newest && include_submit_proof && self.submit_available() {
                self.issue_proof(&page, thread_id.as_ref()).await
            } else {
                None
            };
            parts.staged = page.part_cursors();
            let recorded = page.recorded_at().to_vec();
            let messages = std::mem::take(&mut page.messages)
                .into_iter()
                .zip(details)
                .zip(recorded)
                .map(
                    |((message, details), recorded_at)| AssistantHistoryV2Message {
                        id: message.id,
                        role: match message.role {
                            HostHistoryRole::User => AssistantHistoryRole::User,
                            HostHistoryRole::Assistant => AssistantHistoryRole::Assistant,
                        },
                        text: message.text,
                        truncated: message.truncated,
                        recorded_at: Some(recorded_at),
                        turn: details.turn,
                        tools: details.tools.filter(|_| include_tools),
                        attachment_count: details.attachment_count,
                        attachments: details.attachments,
                    },
                )
                .collect();
            let next = self.issue_next(&mut page, thread_id.as_ref())?;
            let value = AssistantHistoryV2Page {
                instance: page.instance.clone(),
                config_revision: page.config_revision,
                thread_id,
                messages,
                next,
                submit_proof,
            };
            value
                .validate()
                .map_err(|_| PortError::Protocol("invalid Assistant history page".into()))?;
            self.connection
                .revalidate_persistent_uia_history(&page)
                .await
                .map_err(read_error)?;
            let held = self
                .connection
                .persistent_uia_delivery_guard(
                    page.submit_horizon(),
                    AssistantDeliveryScope::History,
                )
                .map_err(read_error)?;
            Ok(PrivateResponse {
                value,
                guard: parts.guard(held),
            })
        })
    }

    fn history_part_available(&self) -> bool {
        self.history_available()
    }

    fn history_part(
        &self,
        request: AssistantHistoryPartRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantHistoryPart>> {
        Box::pin(async move {
            if !self.history_part_available() {
                return Err(PortError::Revoked);
            }
            let mut parts = self.parts.begin()?;
            let cursor = parts.select(|cursor| cursor.matches(&request))?;
            let page = self
                .connection
                .read_persistent_uia_history_part(&cursor)
                .await
                .map_err(read_error)?;
            let part = &page.part;
            if part.validate().is_err()
                || !part.matches(&request)
                || part.has_more != page.next.is_some()
            {
                return Err(PortError::Revoked);
            }
            if let Some(next) = &page.next {
                let offset = parts::end_offset(part.offset, &part.text)?;
                if !next.matches(&AssistantHistoryPartRequest { offset, ..request }) {
                    return Err(PortError::Revoked);
                }
            }
            self.connection
                .revalidate_persistent_uia_history_part(&page)
                .await
                .map_err(read_error)?;
            let held = self
                .connection
                .persistent_uia_delivery_guard(
                    page.submit_horizon(),
                    AssistantDeliveryScope::History,
                )
                .map_err(read_error)?;
            parts.staged.extend(page.next);
            Ok(PrivateResponse {
                value: page.part,
                guard: parts.guard(held),
            })
        })
    }

    fn submit_status_available(&self) -> bool {
        self.history_available()
    }

    fn historical_receipt_available(&self) -> bool {
        self.submit_status_available()
    }

    fn submit_status(
        &self,
        request: AssistantSubmitStatusRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantSubmitStatusReply>> {
        Box::pin(async move {
            if !self.submit_status_available() {
                return Err(PortError::Revoked);
            }
            super::assistant_receipt::read(&self.connection, request).await
        })
    }

    fn submit_available(&self) -> bool {
        self.history_available() && self.submission.is_some()
    }

    fn submit(
        &self,
        request: AssistantSubmitRequest,
    ) -> PortFuture<'_, AssistantSubmissionResponse> {
        Box::pin(async move {
            let mount = self
                .submission
                .as_ref()
                .filter(|_| self.submit_available())
                .ok_or(PortError::Revoked)?;
            // Register first: a busy slot must not spend the proof.
            let running = self.stops.register(&request)?;
            let horizon = self.submit_proof.consume(&request)?;
            self.connection.note_user_message();
            // After consumption even an error can represent a partial durable
            // outcome. This path never invokes the composer a second time.
            let outcome = mount
                .port
                .submit_with_cancel(
                    self.connection.clone(),
                    horizon.clone(),
                    request,
                    running.token().clone(),
                )
                .await;
            // Only a stopped turn that ended without a reply confirms the stop.
            let stopped = running.token().is_cancelled()
                && matches!(outcome, Ok(AssistantSubmitOutcome::RefreshRequired));
            running.finish(stopped);
            let Ok(AssistantSubmitOutcome::Completed {
                user_message,
                assistant_message,
            }) = outcome
            else {
                return Ok(AssistantSubmissionResponse::RefreshRequired);
            };
            let Ok(held) = self
                .connection
                .persistent_uia_delivery_guard(horizon, AssistantDeliveryScope::TurnConfirmation)
            else {
                return Ok(AssistantSubmissionResponse::RefreshRequired);
            };
            Ok(AssistantSubmissionResponse::Completed {
                user_message,
                assistant_message,
                guard: PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                }),
            })
        })
    }

    // The mounted first version is required too, because only it binds the
    // carrier's ordered send gate.
    fn submit_v2_available(&self) -> bool {
        self.submit_available() && self.host.persistent_uia_submit_v2_available()
    }

    fn submit_v2(
        &self,
        request: AssistantSubmitV2Request,
    ) -> PortFuture<'_, AssistantSubmissionV2Response> {
        Box::pin(async move {
            if !self.submit_v2_available() {
                return Err(PortError::Revoked);
            }
            // Register first: a busy slot must not spend the proof.
            let running = self.stops.register_turn(
                &request.instance_id,
                request.config_revision,
                &request.request_id,
            )?;
            let horizon = self.submit_proof.consume_v2(&request)?;
            self.connection.note_user_message();
            // After consumption even an error can represent a partial durable
            // outcome. This path never hands the message over a second time.
            let outcome = self
                .connection
                .persistent_uia_submit_v2(horizon.clone(), request, running.token().clone())
                .await;
            // Only these outcomes promise that no reply was committed. A lost
            // connection never cancels the token.
            let stopped = running.token().is_cancelled()
                && matches!(
                    outcome,
                    Ok(AssistantSubmitV2Outcome::Stopped { .. }
                        | AssistantSubmitV2Outcome::Withdrawn)
                );
            running.finish(stopped);
            let refresh = AssistantSubmissionV2Response {
                outcome: AssistantSubmitV2Outcome::RefreshRequired,
                guard: None,
            };
            let outcome = match outcome {
                Ok(AssistantSubmitV2Outcome::RefreshRequired) | Err(_) => return Ok(refresh),
                Ok(outcome) => outcome,
            };
            let Ok(held) = self
                .connection
                .persistent_uia_delivery_guard(horizon, AssistantDeliveryScope::TurnConfirmation)
            else {
                return Ok(refresh);
            };
            Ok(AssistantSubmissionV2Response {
                outcome,
                guard: Some(PrivateResponseGuard::new_polling(move |transmit| {
                    held.try_release(transmit)
                })),
            })
        })
    }

    fn submit_cancel_available(&self) -> bool {
        self.submit_available() && self.connection.identity_is_current()
    }

    fn submit_cancel(
        &self,
        request: AssistantSubmitCancelRequest,
    ) -> PortFuture<'_, AssistantSubmitCancelReply> {
        Box::pin(async move {
            if !self.submit_cancel_available() {
                return Err(PortError::Revoked);
            }
            Ok(AssistantSubmitCancelReply {
                stopped: self.stops.stop(&request).await,
                request_id: request.request_id,
            })
        })
    }
}

pub(super) fn read_error(error: HostError) -> PortError {
    match error {
        HostError::NotFound | HostError::Denied(_) => PortError::NotFound,
        HostError::Revoked => PortError::Revoked,
        HostError::Busy(_) => PortError::Busy("Assistant read is busy".into()),
        _ => unavailable(),
    }
}

fn unavailable() -> PortError {
    PortError::Transport("Assistant read unavailable".into())
}
