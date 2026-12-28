//! Closed method tables (W00 D5, R18 §2.1): one wire request → one typed
//! port call.
//!
//! There is no generic dispatcher here. Minor 4 adds typed, allow-listed
//! operation execution (`command.run`, W00 D5 amendment): the line is
//! resolved against the server's remote allow-list in the host, never here.
//! Every method of `MANAGE_METHODS` / `STEPUP_METHODS` maps to one
//! [`SessionPort`] call. Every method of
//! [`harw_protocol::methods::SESSION_METHODS`] maps to exactly one
//! [`SessionPort`] call, every method of
//! [`harw_protocol::methods::TOOL_METHODS`] to one [`ToolPort`] call and
//! every method of [`harw_protocol::methods::GATEWAY_READ_METHODS`] /
//! [`harw_protocol::methods::GATEWAY_ADMIN_METHODS`] to one [`GatewayPort`]
//! call, with strictly decoded parameters; anything else is
//! `METHOD_NOT_FOUND`. Parameters that fail to decode never reach a port.
//!
//! R18 methods pass a cap gate first ([`required_cap`]): the caps the host
//! granted at hello must contain `tool_call`, `gateway_read` or
//! `gateway_admin`, else `DENIED` without calling the port. The gate is
//! defense in depth; the host admits every call again against the
//! connection's identity. A connection without a tool or gateway port
//! answers those methods `METHOD_NOT_FOUND`.

use std::sync::Arc;

use harw_protocol::agent_tools::{self, AgentToolPort, BoundToolCall};
use harw_protocol::channel::{
    ASSISTANT_ACTIVITY_FEATURE, ASSISTANT_ATTACHMENT_CAPABILITY_FEATURE,
    ASSISTANT_ATTACHMENT_PUT_FEATURE, ASSISTANT_ATTACHMENT_READ_FEATURE,
    ASSISTANT_CYCLE_START_FEATURE, ASSISTANT_DISCOVERY_FEATURE,
    ASSISTANT_HISTORICAL_RECEIPT_FEATURE, ASSISTANT_HISTORY_FEATURE,
    ASSISTANT_HISTORY_OBSERVATION_FEATURE, ASSISTANT_HISTORY_PART_FEATURE,
    ASSISTANT_HISTORY_V2_FEATURE, ASSISTANT_INBOX_FEATURE, ASSISTANT_LIFECYCLE_FEATURE,
    ASSISTANT_PERMISSIONS_FEATURE, ASSISTANT_PERSONA_REVISION_FEATURE,
    ASSISTANT_PRESENTATION_FEATURE, ASSISTANT_SETTINGS_FEATURE, ASSISTANT_SETUP_FEATURE,
    ASSISTANT_SUBMIT_CANCEL_FEATURE, ASSISTANT_SUBMIT_FEATURE, ASSISTANT_SUBMIT_STATUS_FEATURE,
    ASSISTANT_SUBMIT_V2_FEATURE, ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE,
    ASSISTANT_WORKBENCH_FEATURE, AssistantPresentationRequest,
    MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES, MAX_ASSISTANT_WORKBENCH_MESSAGE_BYTES,
};
use harw_protocol::methods::{
    GATEWAY_ADMIN_METHODS, GATEWAY_READ_METHODS, METHOD_APPROVAL_RESP,
    METHOD_GATEWAY_CONNECTIONS_LIST, METHOD_GATEWAY_CONNECTIONS_REVOKE, METHOD_GATEWAY_DRAIN,
    METHOD_GATEWAY_LISTENERS_LIST, METHOD_GATEWAY_LISTENERS_SET, METHOD_GATEWAY_SESSIONS_LIST,
    METHOD_GATEWAY_STATUS, METHOD_GATEWAY_TOOLS_GRANT, METHOD_GATEWAY_TOOLS_LIST,
    METHOD_GATEWAY_TOOLS_NARROW, METHOD_SESSION_ATTACH, METHOD_SESSION_CLOSE,
    METHOD_SESSION_CREATE, METHOD_SESSION_DETACH, METHOD_SESSION_HELLO, METHOD_SESSION_HISTORY,
    METHOD_SESSION_LIST, METHOD_SESSION_RESUME, METHOD_SESSION_SET_EFFORT, METHOD_SESSION_SET_MODE,
    METHOD_SESSION_SET_MODEL, METHOD_TOOL_CALL, METHOD_TOOL_CANCEL, METHOD_TOOL_LIST,
    METHOD_TURN_INTERRUPT, METHOD_TURN_SUBMIT, TOOL_METHODS,
};
use harw_protocol::methods::{
    METHOD_AGENTS_LIST, METHOD_AGENTS_SELECT, METHOD_AGENTS_STOP, METHOD_JOBS_CANCEL,
    METHOD_JOBS_GET, METHOD_JOBS_LIST, METHOD_JOBS_RETRY,
};
use harw_protocol::methods::{
    METHOD_ASSISTANT_CYCLE_PREVIEW, METHOD_ASSISTANT_CYCLE_START, METHOD_ASSISTANT_DISCOVERY,
    METHOD_ASSISTANT_HISTORY, METHOD_ASSISTANT_HISTORY_PART, METHOD_ASSISTANT_INBOX,
    METHOD_ASSISTANT_JOB_STATUS, METHOD_ASSISTANT_LIFECYCLE, METHOD_ASSISTANT_PERMISSIONS,
    METHOD_ASSISTANT_PERSONA_REVISION, METHOD_ASSISTANT_PRESENTATION, METHOD_ASSISTANT_SETTINGS,
    METHOD_ASSISTANT_SETUP, METHOD_ASSISTANT_SUBMIT, METHOD_ASSISTANT_SUBMIT_CANCEL,
    METHOD_ASSISTANT_SUBMIT_STATUS, METHOD_ASSISTANT_WORK_DRIVER_STATUS,
    METHOD_ASSISTANT_WORKBENCH,
};
use harw_protocol::methods::{
    METHOD_CATALOG_GET, METHOD_COMMAND_RUN, METHOD_COMMANDS_LIST, METHOD_CONFIG_GET,
    METHOD_CONFIG_RESET, METHOD_CONFIG_SET, METHOD_MEDIA_GET, METHOD_SECRET_PUT,
    METHOD_STEPUP_CANCEL, METHOD_STEPUP_CONFIRM,
};
use harw_protocol::methods::{
    METHOD_SESSION_ADOPT, METHOD_SESSION_ARCHIVE, METHOD_SESSION_CREATE_IN, METHOD_SESSION_PAGE,
    METHOD_SESSION_PROJECTS, METHOD_SESSION_RENAME, METHOD_SESSION_SET_PROJECT,
};
use harw_protocol::session_wire::{
    AgentSelectParams, AgentStopParams, AgentsListParams, JobTargetParams, JobsListParams,
};
use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachParams, CreateParams, GatewayDrainParams,
    GatewayListenerSetParams, GatewayRevokeParams, GatewayToolRightsParams, HelloParams,
    HistoryParams, HistoryResult, InterruptParams, ListResult, SessionRef, SetEffortParams,
    SetModeParams, SetModelParams, SubmitParams, ToolCallParams, ToolCancelParams, ToolListParams,
    error_codes,
};
use harw_protocol::session_wire::{
    ArchiveParams, CreateInParams, MediaGetParams, PageParams, ProjectsParams, RenameParams,
    SetProjectParams,
};
use harw_protocol::session_wire::{
    CatalogGetParams, CommandRunParams, CommandsListParams, ConfigGetParams, ConfigResetParams,
    ConfigSetParams, SecretPutParams, StepUpCancelParams, StepUpConfirmParams,
};
use harw_protocol::uia::{
    AssistantCapability, AssistantCyclePreview, AssistantCycleStartReply, AssistantHistoryPage,
    AssistantHistoryPart, AssistantHistoryPartRequest, AssistantHistoryRequest,
    AssistantInboxReply, AssistantInboxRequest, AssistantInstanceId, AssistantJobStatusReply,
    AssistantJobStatusRequest, AssistantLearningReply, AssistantLearningRequest,
    AssistantLifecycleReply, AssistantLifecycleRequest, AssistantMemoryReply,
    AssistantMemoryRequest, AssistantObservedHistoryPage, AssistantOutreachReply,
    AssistantOutreachRequest, AssistantOwnerWorkReference, AssistantPermissionsReply,
    AssistantPermissionsRequest, AssistantPersonaRevisionReply, AssistantPersonaRevisionRequest,
    AssistantPlanningReply, AssistantPlanningRequest, AssistantPresentationSnapshot,
    AssistantSchedulingReply, AssistantSchedulingRequest, AssistantSettingsReply,
    AssistantSettingsRequest, AssistantSetupReply, AssistantSetupRequest,
    AssistantSubmitCancelReply, AssistantSubmitCancelRequest, AssistantSubmitOutcome,
    AssistantSubmitReply, AssistantSubmitRequest, AssistantSubmitStatusReply,
    AssistantSubmitStatusRequest, AssistantWorkDriverStatusReply, AssistantWorkDriverStatusRequest,
    AssistantWorkbenchReply, AssistantWorkbenchRequest, DiscoveryPage, DiscoveryRequest,
};
use harw_protocol::{
    ClientCaps, FrameSource, GatewayPort, PortError, RequestEnvelope, ResponseEnvelope,
    SessionPort, ToolPort,
};
use harw_types::{ItemId, SessionId};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::codec::{error_response, ok_response};
use crate::response_guard::{PrivateResponse, PrivateResponseGuard};

mod assistant_v2;
mod cycle;
mod endpoint;
mod inbox;
mod permissions;
mod persona_revision;
mod project_memory;
mod review;
mod settings;
mod setup;
pub(crate) mod wake;
mod workbench;

/// Outcome of one dispatched request.
pub enum Dispatched {
    /// One bounded pull. Only successful file-byte responses use binary frames.
    FileChunk(harw_protocol::cloud_files::FileChunk),
    /// Plain response.
    Response(ResponseEnvelope),
    /// An exact private reply that must retain authority until each write poll.
    GuardedResponse {
        response: ResponseEnvelope,
        guard: PrivateResponseGuard,
    },
    /// `session.attach` succeeded: send the response, then start pumping
    /// `source`.
    Attached {
        response: ResponseEnvelope,
        session_id: SessionId,
        source: Box<dyn FrameSource>,
    },
    /// `session.detach` succeeded: stop pumping `session_id` after sending
    /// the response.
    Detached {
        response: ResponseEnvelope,
        session_id: SessionId,
    },
}

/// True for the only method allowed before hello.
#[must_use]
pub fn is_hello(method: &str) -> bool {
    method == METHOD_SESSION_HELLO
}

/// The ports one connection serves: the session port always, the R18 tool
/// and gateway ports when the host offers them to this connection.
#[derive(Clone)]
pub struct Ports {
    pub session: Arc<dyn SessionPort>,
    pub tools: Option<Arc<dyn ToolPort>>,
    pub gateway: Option<Arc<dyn GatewayPort>>,
    pub agent_tools: Option<Arc<dyn AgentToolPort>>,
    pub assistant_presentation: Option<Arc<AssistantCarrier>>,
    pub dod_carrier: Option<Arc<dyn Fn(CarrierDecisionGate) + Send + Sync>>,
}

/// Optional operations that a port without them reports as unavailable.
macro_rules! optional_operations {
    ($($available:ident, $operation:ident: $request:ident => $reply:ident;)+) => {$(
        fn $available(&self) -> bool {
            false
        }

        fn $operation(
            &self,
            _request: harw_protocol::uia::$request,
        ) -> harw_protocol::PortFuture<'_, PrivateResponse<harw_protocol::uia::$reply>> {
            Box::pin(async { Err(PortError::NotFound) })
        }
    )+};
}

/// Application operations on an authenticated dedicated Assistant carrier.
pub trait AssistantPresentationPort: Send + Sync {
    fn presentation_available(&self) -> bool {
        true
    }

    /// The endpoint feature negotiates a mutually exclusive, observation-only
    /// visit. No Assistant request or grant is available on that visit.
    fn endpoint_available(&self) -> bool {
        false
    }

    /// Independent issuer approval and exact creator session. No endpoint
    /// directory or other operation can be combined with this feature.
    fn session_context_available(&self) -> bool {
        false
    }

    fn session_context(
        &self,
        _request: harw_protocol::endpoint::context::Request,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<harw_protocol::endpoint::context::Reply>>
    {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn endpoint(
        &self,
        _request: harw_protocol::endpoint::EndpointRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<harw_protocol::endpoint::EndpointResponse>>
    {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn presentation(
        &self,
        instance: AssistantInstanceId,
    ) -> harw_protocol::PortFuture<'_, AssistantPresentationSnapshot>;

    fn discovery_available(&self) -> bool {
        false
    }

    fn discover(&self, _request: DiscoveryRequest) -> harw_protocol::PortFuture<'_, DiscoveryPage> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn history_available(&self) -> bool {
        false
    }

    fn history(
        &self,
        _request: AssistantHistoryRequest,
        _include_submit_proof: bool,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantHistoryPage>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// Same guarded read, with capture times from the visible transcript rows.
    fn observed_history_available(&self) -> bool {
        false
    }

    fn observed_history(
        &self,
        _request: AssistantHistoryRequest,
        _include_submit_proof: bool,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantObservedHistoryPage>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// Optional continuation of a previously truncated history message.
    fn history_part_available(&self) -> bool {
        false
    }

    /// Read one exact segment under a fresh delivery guard. This operation
    /// does not issue or replace the newest page's submit proof.
    fn history_part(
        &self,
        _request: AssistantHistoryPartRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantHistoryPart>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn submit_status_available(&self) -> bool {
        false
    }

    fn historical_receipt_available(&self) -> bool {
        false
    }

    /// One preview and confirmation on a dedicated, ordered Assistant carrier.
    fn cycle_start_available(&self) -> bool {
        false
    }

    fn cycle_preview(
        &self,
        _source: AssistantOwnerWorkReference,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantCyclePreview>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn cycle_start(
        &self,
        _preview: AssistantCyclePreview,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantCycleStartReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn job_status_available(&self) -> bool {
        false
    }

    fn job_status(
        &self,
        _request: AssistantJobStatusRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantJobStatusReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// One inbox query or explicit acknowledgement for a selected device.
    fn inbox_available(&self) -> bool {
        false
    }

    fn inbox(
        &self,
        _request: AssistantInboxRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantInboxReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// One independent permission projection for a selected device.
    fn permissions_available(&self) -> bool {
        false
    }

    fn permissions(
        &self,
        _request: AssistantPermissionsRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantPermissionsReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// One independent historical setup projection for a selected device.
    fn setup_available(&self) -> bool {
        false
    }

    fn setup(
        &self,
        _request: AssistantSetupRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantSetupReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// One independent notebook query or edit for a selected device.
    fn workbench_available(&self) -> bool {
        false
    }

    fn workbench(
        &self,
        _request: AssistantWorkbenchRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantWorkbenchReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// One independent learning query or edit for a selected device.
    fn learning_available(&self) -> bool {
        false
    }

    fn learning(
        &self,
        _request: AssistantLearningRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantLearningReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// One independent memory query or edit for a selected device.
    fn memory_available(&self) -> bool {
        false
    }

    fn memory(
        &self,
        _request: AssistantMemoryRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantMemoryReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// One independent planning query or edit for a selected device.
    fn planning_available(&self) -> bool {
        false
    }

    fn planning(
        &self,
        _request: AssistantPlanningRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantPlanningReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// One independent outreach query or edit for a selected device.
    fn outreach_available(&self) -> bool {
        false
    }

    fn outreach(
        &self,
        _request: AssistantOutreachRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantOutreachReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// One independent scheduling query or edit for a selected device.
    fn scheduling_available(&self) -> bool {
        false
    }

    fn scheduling(
        &self,
        _request: AssistantSchedulingRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantSchedulingReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    // One independent query or edit of each further review kind.
    optional_operations! {
        persona_editor_available, persona_editor:
            AssistantPersonaEditorRequest => AssistantPersonaEditorReply;
        learning_control_available, learning_control:
            AssistantLearningControlRequest => AssistantLearningControlReply;
        chat_settings_available, chat_settings:
            AssistantChatSettingsRequest => AssistantChatSettingsReply;
        threads_available, threads: AssistantThreadsRequest => AssistantThreadsReply;
        intents_available, intents: AssistantIntentsRequest => AssistantIntentsReply;
        capabilities_available, capabilities:
            AssistantCapabilitiesRequest => AssistantCapabilitiesReply;
        provisioning_available, provisioning:
            AssistantProvisioningRequest => AssistantProvisioningReply;
        notices_available, notices: AssistantNoticesRequest => AssistantNoticesReply;
        approvals_available, approvals: AssistantApprovalsRequest => AssistantApprovalsReply;
        work_list_available, work_list: AssistantWorkListRequest => AssistantWorkListReply;
        work_control_available, work_control:
            AssistantWorkControlRequest => AssistantWorkControlReply;
        watches_available, watches: AssistantWatchesRequest => AssistantWatchesReply;
        contact_available, contact: AssistantContactRequest => AssistantContactReply;
        policy_available, policy: AssistantPolicyRequest => AssistantPolicyReply;
        devices_available, devices: AssistantDevicesRequest => AssistantDevicesReply;
        notebook2_available, notebook2: AssistantNotebook2Request => AssistantNotebook2Reply;
        automation_available, automation: AssistantAutomationRequest => AssistantAutomationReply;
        topics_available, topics: AssistantTopicsRequest => AssistantTopicsReply;
        result_decision_available, result_decision:
            AssistantResultDecisionRequest => AssistantResultDecisionReply;
        cooperation_available, cooperation:
            AssistantCooperationRequest => AssistantCooperationReply;
        defense_available, defense: AssistantDefenseRequest => AssistantDefenseReply;
        session_control_available, session_control:
            AssistantSessionRequest => AssistantSessionReply;
        project_available, project: AssistantProjectRequest => AssistantProjectReply;
    }

    // The live view on its own carrier, and the files of a conversation. None
    // of them opens a turn.
    optional_operations! {
        turn_live_available, turn_live: AssistantLiveRequest => AssistantLiveReply;
        attachment_put_available, attachment_put:
            AssistantAttachmentPutRequest => AssistantAttachmentPutReply;
        attachment_read_available, attachment_read:
            AssistantAttachmentReadRequest => AssistantAttachmentReadReply;
        attachment_capability_available, attachment_capability:
            AssistantAttachmentCapabilityRequest => AssistantAttachmentCapabilityReply;
    }

    /// Second history version, with the thread, purposes and files.
    fn history_v2_available(&self) -> bool {
        false
    }

    fn history_v2(
        &self,
        _request: harw_protocol::uia::AssistantHistoryV2Request,
        _include_submit_proof: bool,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<harw_protocol::uia::AssistantHistoryV2Page>>
    {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// Second submit version. Its stop is the unchanged `submit_cancel`.
    fn submit_v2_available(&self) -> bool {
        false
    }

    /// An error promises that no turn was started. Every uncertain outcome is
    /// `RefreshRequired`.
    fn submit_v2(
        &self,
        _request: harw_protocol::uia::AssistantSubmitV2Request,
    ) -> harw_protocol::PortFuture<'_, AssistantSubmissionV2Response> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// One guarded read of an exact personal UIA on a dedicated carrier.
    fn persona_revision_available(&self) -> bool {
        false
    }

    fn persona_revision(
        &self,
        _request: AssistantPersonaRevisionRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantPersonaRevisionReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// One exact read or CAS on a separately negotiated configuration visit.
    fn settings_available(&self) -> bool {
        false
    }

    fn settings(
        &self,
        _request: AssistantSettingsRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantSettingsReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// Optional Owner-only lifecycle carrier. Settings support is independent.
    fn lifecycle_available(&self) -> bool {
        false
    }

    fn lifecycle(
        &self,
        _request: AssistantLifecycleRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantLifecycleReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn work_driver_status_available(&self) -> bool {
        false
    }

    fn work_driver_status(
        &self,
        _request: AssistantWorkDriverStatusRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantWorkDriverStatusReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn submit_status(
        &self,
        _request: AssistantSubmitStatusRequest,
    ) -> harw_protocol::PortFuture<'_, PrivateResponse<AssistantSubmitStatusReply>> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn submit_available(&self) -> bool {
        false
    }

    fn submit(
        &self,
        _request: AssistantSubmitRequest,
    ) -> harw_protocol::PortFuture<'_, AssistantSubmissionResponse> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    /// Stop the exact submission running on this same connection.
    fn submit_cancel_available(&self) -> bool {
        false
    }

    fn submit_cancel(
        &self,
        _request: AssistantSubmitCancelRequest,
    ) -> harw_protocol::PortFuture<'_, AssistantSubmitCancelReply> {
        Box::pin(async { Err(PortError::NotFound) })
    }
}

/// Result of an Assistant submit operation with delivery custody.
pub enum AssistantSubmissionResponse {
    Completed {
        user_message: ItemId,
        assistant_message: ItemId,
        guard: PrivateResponseGuard,
    },
    RefreshRequired,
}

/// Result of a second-version submit. Only `RefreshRequired` has no guard.
pub struct AssistantSubmissionV2Response {
    pub outcome: harw_protocol::uia::AssistantSubmitV2Outcome,
    pub guard: Option<PrivateResponseGuard>,
}

#[doc(hidden)]
pub struct AssistantCarrier {
    reader: Arc<dyn AssistantPresentationPort>,
    features: std::sync::OnceLock<AssistantFeatures>,
    cycle: cycle::Visit,
    persona_read: std::sync::OnceLock<()>,
    context_read: std::sync::OnceLock<()>,
    inbox_read: std::sync::OnceLock<()>,
    permissions_read: std::sync::OnceLock<()>,
    setup_read: std::sync::OnceLock<()>,
    workbench_read: std::sync::OnceLock<()>,
    review_used: std::sync::OnceLock<()>,
    settings_used: std::sync::OnceLock<()>,
    /// Lets only a stop run beside another request on a visit with cancel, the
    /// second conversation version or the live view.
    exclusive: tokio::sync::Mutex<()>,
    bind_gate: Option<Arc<CarrierBinder>>,
}

#[derive(Clone, Copy, Default)]
struct AssistantFeatures {
    endpoint: bool,
    endpoint_v2: bool,
    session_context: bool,
    presentation: bool,
    discovery: bool,
    history: bool,
    history_part: bool,
    history_observation: bool,
    submit_status: bool,
    historical_receipt: bool,
    job_status: bool,
    work_driver_status: bool,
    persona_revision: bool,
    inbox: bool,
    permissions: bool,
    setup: bool,
    setup_proposal: bool,
    setup_steps: bool,
    workbench: bool,
    review: Option<harw_protocol::channel::AssistantReview>,
    memory_spaces: bool,
    memory_release: bool,
    memory_rescan: bool,
    settings: bool,
    lifecycle: bool,
    cycle_start: bool,
    submit: bool,
    submit_cancel: bool,
    history_v2: bool,
    submit_v2: bool,
    turn_live: bool,
    attachment_put: bool,
    attachment_read: bool,
    attachment_capability: bool,
}

impl AssistantFeatures {
    /// Any part of the second conversation version, without the live view.
    const fn conversation_v2(self) -> bool {
        self.history_v2
            || self.submit_v2
            || self.attachment_put
            || self.attachment_read
            || self.attachment_capability
    }

    /// Operations that need the send right of this carrier.
    const fn sends(self) -> bool {
        self.submit || self.submit_v2 || self.attachment_put || self.attachment_capability
    }

    /// Whether a conversation hello negotiated anything at all.
    const fn any_conversation(self) -> bool {
        self.presentation
            || self.history
            || self.submit_status
            || self.job_status
            || self.work_driver_status
            || self.conversation_v2()
    }
}

pub(crate) type CarrierBinder = dyn Fn(CarrierDecisionGate) + Send + Sync;

const ASSISTANT_SUBMIT_CAPS: ClientCaps = ClientCaps {
    observe: true,
    steer: true,
    ..ClientCaps::NONE
};

/// A short synchronous decision ordered against this WebSocket's retirement.
pub type CarrierDecisionGate = Arc<
    dyn Fn(
            &mut dyn FnMut() -> Result<(), harw_protocol::PortError>,
        ) -> Result<(), harw_protocol::PortError>
        + Send
        + Sync,
>;

impl std::fmt::Debug for Ports {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ports")
            .field("tools", &self.tools.is_some())
            .field("gateway", &self.gateway.is_some())
            .finish_non_exhaustive()
    }
}

impl Ports {
    /// Session methods only (W00): `tool.*` and `gateway.*` answer
    /// `METHOD_NOT_FOUND`.
    #[must_use]
    pub fn session_only(session: Arc<dyn SessionPort>) -> Self {
        Self {
            session,
            tools: None,
            gateway: None,
            agent_tools: None,
            assistant_presentation: None,
            dod_carrier: None,
        }
    }

    /// The closed agent route. Only the versioned hello and bound R18
    /// methods are dispatched. Session and gateway management stay closed.
    #[must_use]
    pub fn agent_only(session: Arc<dyn SessionPort>, agent_tools: Arc<dyn AgentToolPort>) -> Self {
        Self {
            session,
            tools: None,
            gateway: None,
            agent_tools: Some(agent_tools),
            assistant_presentation: None,
            dod_carrier: None,
        }
    }

    /// One port object serving all three tables (the host's connection).
    #[must_use]
    pub fn all<P>(port: Arc<P>) -> Self
    where
        P: SessionPort + ToolPort + GatewayPort + 'static,
    {
        Self {
            session: Arc::clone(&port) as Arc<dyn SessionPort>,
            tools: Some(Arc::clone(&port) as Arc<dyn ToolPort>),
            gateway: Some(port as Arc<dyn GatewayPort>),
            agent_tools: None,
            assistant_presentation: None,
            dod_carrier: None,
        }
    }

    /// Create a new dedicated Assistant read carrier with its own hello state.
    #[must_use]
    pub fn assistant_only(
        session: Arc<dyn SessionPort>,
        presentation: Arc<dyn AssistantPresentationPort>,
    ) -> Self {
        Self::assistant_carrier(session, presentation, None)
    }

    /// Create an Assistant carrier that can bind private replies and
    /// optional writes to the actual socket's ordered decision gate.
    #[must_use]
    pub fn assistant_with_carrier_gate(
        session: Arc<dyn SessionPort>,
        presentation: Arc<dyn AssistantPresentationPort>,
        bind: impl Fn(CarrierDecisionGate) + Send + Sync + 'static,
    ) -> Self {
        Self::assistant_carrier(session, presentation, Some(Arc::new(bind)))
    }

    fn assistant_carrier(
        session: Arc<dyn SessionPort>,
        presentation: Arc<dyn AssistantPresentationPort>,
        bind_gate: Option<Arc<CarrierBinder>>,
    ) -> Self {
        Self {
            assistant_presentation: Some(Arc::new(AssistantCarrier {
                reader: presentation,
                features: std::sync::OnceLock::new(),
                cycle: cycle::Visit::default(),
                persona_read: std::sync::OnceLock::new(),
                context_read: std::sync::OnceLock::new(),
                inbox_read: std::sync::OnceLock::new(),
                permissions_read: std::sync::OnceLock::new(),
                setup_read: std::sync::OnceLock::new(),
                workbench_read: std::sync::OnceLock::new(),
                review_used: std::sync::OnceLock::new(),
                settings_used: std::sync::OnceLock::new(),
                exclusive: tokio::sync::Mutex::new(()),
                bind_gate,
            })),
            ..Self::session_only(session)
        }
    }

    pub(crate) fn carrier_binder(&self) -> Option<&CarrierBinder> {
        if let Some(assistant) = &self.assistant_presentation {
            return assistant.bind_gate.as_deref();
        }
        self.dod_carrier.as_deref()
    }

    /// Bind DoD's durable decision only after taking custody of the carrier.
    #[must_use]
    pub fn with_dod_carrier(
        mut self,
        bind: impl Fn(CarrierDecisionGate) + Send + Sync + 'static,
    ) -> Self {
        self.dod_carrier = Some(Arc::new(bind));
        self
    }

    /// Share the ordered socket lifetime gate with another dedicated client
    /// domain. Each visit can own only one application policy.
    #[must_use]
    pub fn with_client_carrier(
        self,
        bind: impl Fn(CarrierDecisionGate) + Send + Sync + 'static,
    ) -> Self {
        self.with_dod_carrier(bind)
    }
}

/// The R18 cap a method needs at the dispatcher, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequiredCap {
    ToolCall,
    GatewayRead,
    GatewayAdmin,
}

impl RequiredCap {
    const fn name(self) -> &'static str {
        match self {
            Self::ToolCall => "tool_call",
            Self::GatewayRead => "gateway_read",
            Self::GatewayAdmin => "gateway_admin",
        }
    }

    const fn is_granted(self, caps: ClientCaps) -> bool {
        match self {
            Self::ToolCall => caps.tool_call,
            Self::GatewayRead => caps.gateway_read,
            Self::GatewayAdmin => caps.gateway_admin,
        }
    }
}

/// Cap gate of an R18 method; `None` for session methods and unknown names.
#[must_use]
pub fn required_cap(method: &str) -> Option<RequiredCap> {
    if TOOL_METHODS.contains(&method) {
        Some(RequiredCap::ToolCall)
    } else if GATEWAY_READ_METHODS.contains(&method) {
        Some(RequiredCap::GatewayRead)
    } else if GATEWAY_ADMIN_METHODS.contains(&method) {
        Some(RequiredCap::GatewayAdmin)
    } else {
        None
    }
}

/// Route one request to the session, tool or gateway port. `granted` are
/// the caps from the successful hello (`ClientCaps::NONE` before it).
pub async fn dispatch_ports(
    ports: &Ports,
    granted: ClientCaps,
    request: RequestEnvelope,
) -> Dispatched {
    dispatch_ports_with_background_results(ports, granted, false, request).await
}

pub(crate) async fn dispatch_ports_with_background_results(
    ports: &Ports,
    granted: ClientCaps,
    background_results: bool,
    request: RequestEnvelope,
) -> Dispatched {
    if let Some(assistant) = &ports.assistant_presentation {
        return dispatch_assistant(ports.session.as_ref(), assistant, granted, request).await;
    }
    if let Some(agent_tools) = &ports.agent_tools {
        return Dispatched::Response(
            dispatch_agent_tools(agent_tools.as_ref(), granted, request).await,
        );
    }
    if request.method == harw_protocol::methods::METHOD_DOD_OVERVIEW {
        let started = std::time::Instant::now();
        let port = Arc::clone(&ports.session);
        let response = decoded_call(
            request.id,
            request.params,
            |query: harw_protocol::dod::OverviewRequest| port.dod_overview(query),
        )
        .await;
        if response.error.is_some() {
            return Dispatched::Response(response);
        }
        return Dispatched::GuardedResponse {
            response,
            guard: PrivateResponseGuard::new(move |write| {
                if started.elapsed() >= std::time::Duration::from_secs(30) {
                    return Err(PortError::Revoked);
                }
                port.while_dod_overview_current(write)
            }),
        };
    }
    let Some(cap) = required_cap(&request.method) else {
        return dispatch_with_background_results(
            ports.session.as_ref(),
            request,
            background_results,
        )
        .await;
    };
    let RequestEnvelope {
        id, method, params, ..
    } = request;
    let served = match cap {
        RequiredCap::ToolCall => ports.tools.is_some(),
        RequiredCap::GatewayRead | RequiredCap::GatewayAdmin => ports.gateway.is_some(),
    };
    if !served {
        return Dispatched::Response(error_response(
            id,
            error_codes::METHOD_NOT_FOUND,
            format!("unknown method {method:?}"),
        ));
    }
    if !cap.is_granted(granted) {
        return Dispatched::Response(error_response(
            id,
            error_codes::DENIED,
            format!("capability `{}` not granted", cap.name()),
        ));
    }
    let response = match (&ports.tools, &ports.gateway, cap) {
        (Some(tools), _, RequiredCap::ToolCall) => {
            dispatch_tool(tools.as_ref(), id, &method, params).await
        }
        (_, Some(gateway), RequiredCap::GatewayRead | RequiredCap::GatewayAdmin) => {
            dispatch_gateway(gateway.as_ref(), id, &method, params).await
        }
        _ => error_response(
            id,
            error_codes::METHOD_NOT_FOUND,
            format!("unknown method {method:?}"),
        ),
    };
    Dispatched::Response(response)
}

async fn dispatch_assistant(
    session: &dyn SessionPort,
    carrier: &AssistantCarrier,
    granted: ClientCaps,
    request: RequestEnvelope,
) -> Dispatched {
    let RequestEnvelope {
        id, method, params, ..
    } = request;
    let rejected = |id, code, message| Dispatched::Response(error_response(id, code, message));
    let negotiated = carrier.features.get().copied().unwrap_or_default();
    // These visits admit two requests at once so that a stop can pass. Every
    // other pair still runs one after the other.
    let stop = method == METHOD_ASSISTANT_SUBMIT_CANCEL
        || (negotiated.turn_live && assistant_v2::is_live_control(&method, &params));
    let one_by_one =
        negotiated.submit_cancel || negotiated.turn_live || negotiated.conversation_v2();
    let _exclusive = if one_by_one && !stop {
        match carrier.exclusive.try_lock() {
            Ok(guard) => Some(guard),
            Err(_) => {
                return Dispatched::Response(port_error(
                    id,
                    &PortError::Busy("Assistant request already running".into()),
                ));
            }
        }
    } else {
        None
    };
    // A scoped review visit admits exactly one attempt. A foreign method,
    // a malformed request or a second hello spends it as well.
    if negotiated.review.is_some() {
        return review::execute(carrier, id, method.as_str(), params, granted).await;
    }
    match method.as_str() {
        METHOD_SESSION_HELLO => Dispatched::Response(
            decoded_call(id, params, |mut params: HelloParams| async move {
                let requested = |feature| params.features.iter().any(|offered| offered == feature);
                if let Some(kind) = review::offered(&params) {
                    if !carrier.reader.presentation_available() {
                        return Err(PortError::NotFound);
                    }
                    return review::hello(session, carrier, params, kind).await;
                }
                if endpoint::offered(&params) {
                    return endpoint::hello(session, carrier, params).await;
                }
                if !carrier.reader.presentation_available() {
                    return Err(PortError::NotFound);
                }
                if assistant_v2::offered(&params) {
                    return assistant_v2::hello(session, carrier, params).await;
                }
                if settings::offered(&params) {
                    return settings::hello(session, carrier, params).await;
                }
                if requested(ASSISTANT_INBOX_FEATURE) {
                    return inbox::hello(session, carrier, params).await;
                }
                if requested(ASSISTANT_PERMISSIONS_FEATURE) {
                    return permissions::hello(session, carrier, params).await;
                }
                if requested(ASSISTANT_SETUP_FEATURE) {
                    return setup::hello(session, carrier, params).await;
                }
                if requested(ASSISTANT_WORKBENCH_FEATURE) {
                    return workbench::hello(session, carrier, params).await;
                }
                if requested(ASSISTANT_PERSONA_REVISION_FEATURE) {
                    return persona_revision::hello(session, carrier, params).await;
                }
                if requested(ASSISTANT_CYCLE_START_FEATURE) {
                    return cycle::hello(session, carrier, params).await;
                }
                let discovery = requested(ASSISTANT_DISCOVERY_FEATURE);
                if discovery
                    && (params.features.len() != 2
                        || !requested(ASSISTANT_PRESENTATION_FEATURE)
                        || params
                            .requested_caps
                            .is_some_and(|caps| caps != ClientCaps::OBSERVE))
                {
                    return Err(PortError::Denied("Assistant feature unavailable".into()));
                }
                let work_driver_status = requested(ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE);
                if work_driver_status
                    && (params.features.len() != 1
                        || params
                            .requested_caps
                            .is_some_and(|caps| caps != ClientCaps::OBSERVE)
                        || carrier.bind_gate.is_none()
                        || !carrier.reader.work_driver_status_available())
                {
                    return Err(PortError::Denied("Assistant feature unavailable".into()));
                }
                let history =
                    requested(ASSISTANT_HISTORY_FEATURE) && carrier.reader.history_available();
                // The second version is optional beside the first, so one hello
                // serves old and new hosts. Unavailable parts stay unanswered.
                let bound = carrier.bind_gate.is_some();
                let steer = params
                    .requested_caps
                    .is_some_and(|caps| caps.observe && caps.steer);
                let history_v2 = bound
                    && requested(ASSISTANT_HISTORY_V2_FEATURE)
                    && carrier.reader.history_v2_available();
                let history_part = (history || history_v2)
                    && requested(ASSISTANT_HISTORY_PART_FEATURE)
                    && carrier.reader.history_part_available();
                let mut features = AssistantFeatures {
                    endpoint: false,
                    endpoint_v2: false,
                    session_context: false,
                    presentation: requested(ASSISTANT_PRESENTATION_FEATURE),
                    discovery: discovery && carrier.reader.discovery_available(),
                    history,
                    history_part,
                    history_observation: history
                        && history_part
                        && requested(ASSISTANT_HISTORY_OBSERVATION_FEATURE)
                        && carrier.reader.observed_history_available(),
                    submit_status: requested(ASSISTANT_SUBMIT_STATUS_FEATURE)
                        && carrier.bind_gate.is_some()
                        && carrier.reader.submit_status_available(),
                    job_status: requested(ASSISTANT_ACTIVITY_FEATURE)
                        && carrier.bind_gate.is_some()
                        && carrier.reader.job_status_available(),
                    work_driver_status,
                    cycle_start: false,
                    persona_revision: false,
                    inbox: false,
                    permissions: false,
                    setup: false,
                    setup_proposal: false,
                    setup_steps: false,
                    workbench: false,
                    review: None,
                    memory_spaces: false,
                    memory_release: false,
                    memory_rescan: false,
                    settings: false,
                    lifecycle: false,
                    historical_receipt: false,
                    submit: false,
                    submit_cancel: false,
                    history_v2,
                    submit_v2: history_v2
                        && steer
                        && requested(ASSISTANT_SUBMIT_V2_FEATURE)
                        && carrier.reader.submit_v2_available(),
                    turn_live: false,
                    attachment_put: bound
                        && steer
                        && requested(ASSISTANT_ATTACHMENT_PUT_FEATURE)
                        && carrier.reader.attachment_put_available(),
                    attachment_read: bound
                        && requested(ASSISTANT_ATTACHMENT_READ_FEATURE)
                        && carrier.reader.attachment_read_available(),
                    attachment_capability: bound
                        && steer
                        && requested(ASSISTANT_ATTACHMENT_CAPABILITY_FEATURE)
                        && carrier.reader.attachment_capability_available(),
                };
                if !features.any_conversation()
                    || params.requested_caps.is_some_and(|caps| !caps.observe)
                {
                    return Err(PortError::Denied("Assistant feature unavailable".into()));
                }
                features.submit = features.history
                    && requested(ASSISTANT_SUBMIT_FEATURE)
                    && steer
                    && bound
                    && carrier.reader.submit_available();
                features.submit_cancel = (features.submit || features.submit_v2)
                    && requested(ASSISTANT_SUBMIT_CANCEL_FEATURE)
                    && carrier.reader.submit_cancel_available();
                params.requested_caps = Some(if features.sends() {
                    ASSISTANT_SUBMIT_CAPS
                } else {
                    ClientCaps::OBSERVE
                });
                features.historical_receipt = features.submit_status
                    && requested(ASSISTANT_HISTORICAL_RECEIPT_FEATURE)
                    && carrier.reader.historical_receipt_available();
                params.features.clear();
                let mut ack = session.hello(params).await?;
                if ack.granted != ClientCaps::OBSERVE
                    && !(features.sends() && ack.granted == ASSISTANT_SUBMIT_CAPS)
                {
                    return Err(PortError::Denied("Assistant channel unavailable".into()));
                }
                if ack.granted != ASSISTANT_SUBMIT_CAPS {
                    features.submit = false;
                    features.submit_v2 = false;
                    features.attachment_put = false;
                    features.attachment_capability = false;
                    features.submit_cancel = false;
                    // A visit that offered only sending has nothing left.
                    if !features.any_conversation() {
                        return Err(PortError::Denied("Assistant channel unavailable".into()));
                    }
                }
                carrier
                    .features
                    .set(features)
                    .map_err(|_| PortError::Protocol("Assistant hello already completed".into()))?;
                ack.features = [
                    (features.presentation, ASSISTANT_PRESENTATION_FEATURE),
                    (features.discovery, ASSISTANT_DISCOVERY_FEATURE),
                    (features.history, ASSISTANT_HISTORY_FEATURE),
                    (features.submit_status, ASSISTANT_SUBMIT_STATUS_FEATURE),
                    (
                        features.historical_receipt,
                        ASSISTANT_HISTORICAL_RECEIPT_FEATURE,
                    ),
                    (features.job_status, ASSISTANT_ACTIVITY_FEATURE),
                    (
                        features.work_driver_status,
                        ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE,
                    ),
                    (features.submit, ASSISTANT_SUBMIT_FEATURE),
                    (features.history_part, ASSISTANT_HISTORY_PART_FEATURE),
                    (
                        features.history_observation,
                        ASSISTANT_HISTORY_OBSERVATION_FEATURE,
                    ),
                    (features.history_v2, ASSISTANT_HISTORY_V2_FEATURE),
                    (features.submit_v2, ASSISTANT_SUBMIT_V2_FEATURE),
                    (features.attachment_put, ASSISTANT_ATTACHMENT_PUT_FEATURE),
                    (features.attachment_read, ASSISTANT_ATTACHMENT_READ_FEATURE),
                    (
                        features.attachment_capability,
                        ASSISTANT_ATTACHMENT_CAPABILITY_FEATURE,
                    ),
                    // Clients compare the exact order. This stays the last entry.
                    (features.submit_cancel, ASSISTANT_SUBMIT_CANCEL_FEATURE),
                ]
                .into_iter()
                .filter(|(enabled, _)| *enabled)
                .map(|(_, name)| name.into())
                .collect();
                Ok(ack)
            })
            .await,
        ),
        harw_protocol::endpoint::context::METHOD
            if negotiated.session_context && granted == ClientCaps::OBSERVE =>
        {
            endpoint::read_context(carrier, id, params).await
        }
        harw_protocol::endpoint::METHOD
            if negotiated.endpoint && granted == ClientCaps::OBSERVE =>
        {
            endpoint::execute(carrier, id, params).await
        }
        METHOD_ASSISTANT_LIFECYCLE if negotiated.lifecycle && granted == ASSISTANT_SUBMIT_CAPS => {
            settings::lifecycle(carrier, id, params).await
        }
        METHOD_ASSISTANT_SETTINGS if negotiated.settings && granted == ASSISTANT_SUBMIT_CAPS => {
            settings::execute(carrier, id, params).await
        }
        METHOD_ASSISTANT_INBOX if negotiated.inbox && granted == ClientCaps::OBSERVE => {
            inbox::read(carrier, id, params).await
        }
        METHOD_ASSISTANT_PERMISSIONS
            if negotiated.permissions && granted == ClientCaps::OBSERVE =>
        {
            permissions::read(carrier, id, params).await
        }
        METHOD_ASSISTANT_SETUP if negotiated.setup && granted == ClientCaps::OBSERVE => {
            setup::read(carrier, id, params).await
        }
        METHOD_ASSISTANT_WORKBENCH if negotiated.workbench && granted == ASSISTANT_SUBMIT_CAPS => {
            workbench::execute(carrier, id, params).await
        }
        METHOD_ASSISTANT_PERSONA_REVISION
            if negotiated.persona_revision && granted == ClientCaps::OBSERVE =>
        {
            persona_revision::read(carrier, id, params).await
        }
        METHOD_ASSISTANT_CYCLE_PREVIEW | METHOD_ASSISTANT_CYCLE_START
            if negotiated.cycle_start && granted == ASSISTANT_SUBMIT_CAPS =>
        {
            carrier
                .cycle
                .dispatch(carrier.reader.as_ref(), id, &method, params)
                .await
        }
        METHOD_ASSISTANT_DISCOVERY
            if granted == ClientCaps::OBSERVE
                && negotiated.discovery
                && carrier.reader.discovery_available() =>
        {
            Dispatched::Response(discover_assistants(carrier.reader.as_ref(), id, params).await)
        }
        METHOD_ASSISTANT_PRESENTATION if granted.observe && negotiated.presentation => {
            let Ok(params) = serde_json::from_value::<AssistantPresentationRequest>(params) else {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant presentation request",
                );
            };
            let requested = params.instance_id;
            let response = carrier
                .reader
                .presentation(requested.clone())
                .await
                .and_then(|mut snapshot| {
                    if snapshot.instance.key.instance_id != requested {
                        return Err(PortError::NotFound);
                    }
                    let history_current = (negotiated.history
                        && carrier.reader.history_available())
                        || (negotiated.history_v2 && carrier.reader.history_v2_available());
                    let can_read = history_current
                        && snapshot
                            .capabilities
                            .contains(&AssistantCapability::ReadConversation);
                    let submit_current = (negotiated.submit && carrier.reader.submit_available())
                        || (negotiated.submit_v2 && carrier.reader.submit_v2_available());
                    let can_submit = can_read && submit_current;
                    snapshot.capabilities.retain(|capability| {
                        *capability == AssistantCapability::Discover
                            || (can_read && *capability == AssistantCapability::ReadConversation)
                            || (can_submit && *capability == AssistantCapability::SendMessage)
                    });
                    if !snapshot
                        .capabilities
                        .contains(&AssistantCapability::ReadConversation)
                    {
                        snapshot.unread_count = None;
                    }
                    snapshot.avatar = None;
                    snapshot.validate().map_err(|_| {
                        PortError::Protocol("invalid Assistant presentation".into())
                    })?;
                    Ok(snapshot)
                });
            Dispatched::Response(encode(id, response))
        }
        METHOD_ASSISTANT_HISTORY
            if granted.observe && negotiated.history && carrier.reader.history_available() =>
        {
            let Ok(request) = serde_json::from_value::<AssistantHistoryRequest>(params) else {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant history request",
                );
            };
            if request.validate().is_err() {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant history request",
                );
            }
            let instance_id = request.instance_id.clone();
            let revision = request.config_revision;
            let limit = usize::from(request.limit.get());
            let issue_proof =
                request.before.is_none() && negotiated.submit && carrier.reader.submit_available();
            let response = if negotiated.history_observation {
                if !carrier.reader.observed_history_available()
                    || !carrier.reader.history_part_available()
                {
                    return Dispatched::Response(port_error(id, &PortError::NotFound));
                }
                carrier.reader.observed_history(request, issue_proof).await
            } else {
                carrier
                    .reader
                    .history(request, issue_proof)
                    .await
                    .map(|private| PrivateResponse {
                        value: AssistantObservedHistoryPage {
                            page: private.value,
                            observations: Vec::new(),
                        },
                        guard: private.guard,
                    })
            }
            .and_then(|mut private| {
                let page = &mut private.value.page;
                if page.instance.key.instance_id != instance_id || page.config_revision != revision
                {
                    return Err(PortError::NotFound);
                }
                if page.messages.len() > limit
                    || (page.next.is_some() && page.messages.len() != limit)
                {
                    return Err(PortError::Protocol("invalid Assistant history page".into()));
                }
                if !issue_proof {
                    page.submit_proof = None;
                }
                let valid = if negotiated.history_observation {
                    private.value.validate()
                } else {
                    page.validate()
                };
                valid.map_err(|_| PortError::Protocol("invalid Assistant history page".into()))?;
                Ok(private)
            });
            match response {
                Ok(PrivateResponse { value, guard }) => Dispatched::GuardedResponse {
                    response: if negotiated.history_observation {
                        encode(id, Ok(value))
                    } else {
                        encode(id, Ok(value.page))
                    },
                    guard,
                },
                Err(error) => Dispatched::Response(port_error(id, &error)),
            }
        }
        METHOD_ASSISTANT_HISTORY_PART
            if granted.observe
                && negotiated.history_part
                && ((negotiated.history && carrier.reader.history_available())
                    || (negotiated.history_v2 && carrier.reader.history_v2_available()))
                && carrier.reader.history_part_available() =>
        {
            let Ok(request) = serde_json::from_value::<AssistantHistoryPartRequest>(params) else {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant history part",
                );
            };
            if request.validate().is_err() {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant history part",
                );
            }
            let expected = request.clone();
            match carrier.reader.history_part(request).await {
                Ok(PrivateResponse { value, guard })
                    if value.validate().is_ok() && value.matches(&expected) =>
                {
                    Dispatched::GuardedResponse {
                        response: encode(id, Ok(value)),
                        guard,
                    }
                }
                Ok(_) => Dispatched::Response(port_error(id, &PortError::NotFound)),
                Err(error) => Dispatched::Response(port_error(id, &error)),
            }
        }
        METHOD_ASSISTANT_WORK_DRIVER_STATUS
            if granted == ClientCaps::OBSERVE
                && negotiated.work_driver_status
                && carrier.reader.work_driver_status_available() =>
        {
            let Ok(request) = serde_json::from_value::<AssistantWorkDriverStatusRequest>(params)
            else {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid WorkDriver activity request",
                );
            };
            if request.validate().is_err() {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid WorkDriver activity request",
                );
            }
            let expected = request.clone();
            match carrier.reader.work_driver_status(request).await {
                Ok(PrivateResponse { value, guard }) if value.validate_for(&expected).is_ok() => {
                    Dispatched::GuardedResponse {
                        response: encode(id, Ok(value)),
                        guard,
                    }
                }
                Ok(_) => Dispatched::Response(port_error(id, &PortError::NotFound)),
                Err(error) => Dispatched::Response(port_error(id, &error)),
            }
        }
        METHOD_ASSISTANT_JOB_STATUS
            if granted.observe
                && negotiated.job_status
                && carrier.reader.job_status_available() =>
        {
            let Ok(request) = serde_json::from_value::<AssistantJobStatusRequest>(params) else {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant activity request",
                );
            };
            if request.validate().is_err() {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant activity request",
                );
            }
            let expected = request.clone();
            let response = carrier
                .reader
                .job_status(request)
                .await
                .and_then(|private| {
                    private
                        .value
                        .validate_for(&expected)
                        .map_err(|_| PortError::NotFound)?;
                    Ok(private)
                });
            match response {
                Ok(PrivateResponse { value, guard }) => Dispatched::GuardedResponse {
                    response: encode(id, Ok(value)),
                    guard,
                },
                Err(error) => Dispatched::Response(port_error(id, &error)),
            }
        }
        METHOD_ASSISTANT_SUBMIT_STATUS
            if granted.observe
                && negotiated.submit_status
                && carrier.reader.submit_status_available() =>
        {
            let Ok(request) = serde_json::from_value::<AssistantSubmitStatusRequest>(params) else {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant status request",
                );
            };
            if request.validate().is_err()
                || (request.historical.is_some() && !negotiated.historical_receipt)
            {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant status request",
                );
            }
            let expected = request.clone();
            let response = carrier
                .reader
                .submit_status(request)
                .await
                .and_then(|private| {
                    let reply = &private.value;
                    if reply.instance != expected.instance
                        || reply.config_revision != expected.config_revision
                        || reply.request_id != expected.request_id
                    {
                        return Err(PortError::NotFound);
                    }
                    reply.validate().map_err(|_| {
                        PortError::Protocol("invalid Assistant status reply".into())
                    })?;
                    Ok(private)
                });
            match response {
                Ok(PrivateResponse { value, guard }) => Dispatched::GuardedResponse {
                    response: encode(id, Ok(value)),
                    guard,
                },
                Err(error) => Dispatched::Response(port_error(id, &error)),
            }
        }
        METHOD_ASSISTANT_SUBMIT
            if granted == ASSISTANT_SUBMIT_CAPS
                && negotiated.submit
                && carrier.reader.submit_available() =>
        {
            let Ok(request) = serde_json::from_value::<AssistantSubmitRequest>(params) else {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant submit request",
                );
            };
            if request.validate().is_err() {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant submit request",
                );
            }
            let request_id = request.request_id.clone();
            match carrier.reader.submit(request).await {
                Ok(AssistantSubmissionResponse::Completed {
                    user_message,
                    assistant_message,
                    guard,
                }) => {
                    let reply = AssistantSubmitReply {
                        request_id,
                        outcome: AssistantSubmitOutcome::Completed {
                            user_message,
                            assistant_message,
                        },
                    };
                    if reply.validate().is_err() {
                        return Dispatched::Response(port_error(
                            id,
                            &PortError::Protocol("invalid Assistant submit reply".into()),
                        ));
                    }
                    Dispatched::GuardedResponse {
                        response: encode(id, Ok(reply)),
                        guard,
                    }
                }
                Ok(AssistantSubmissionResponse::RefreshRequired) => Dispatched::Response(encode(
                    id,
                    Ok(AssistantSubmitReply {
                        request_id,
                        outcome: AssistantSubmitOutcome::RefreshRequired,
                    }),
                )),
                Err(error) => Dispatched::Response(port_error(id, &error)),
            }
        }
        METHOD_ASSISTANT_SUBMIT_CANCEL
            if granted == ASSISTANT_SUBMIT_CAPS
                && negotiated.submit_cancel
                && carrier.reader.submit_cancel_available() =>
        {
            let request = serde_json::from_value::<AssistantSubmitCancelRequest>(params)
                .ok()
                .filter(|request| request.validate().is_ok());
            let Some(request) = request else {
                return rejected(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Assistant cancel request",
                );
            };
            let reply = carrier
                .reader
                .submit_cancel(request.clone())
                .await
                .and_then(|reply| {
                    reply.validate_for(&request).map_err(|_| {
                        PortError::Protocol("invalid Assistant cancel reply".into())
                    })?;
                    Ok(reply)
                });
            Dispatched::Response(encode(id, reply))
        }
        harw_protocol::methods::METHOD_ASSISTANT_HISTORY_V2
            if granted.observe && negotiated.history_v2 =>
        {
            assistant_v2::history(carrier, id, params, negotiated).await
        }
        harw_protocol::methods::METHOD_ASSISTANT_SUBMIT_V2
            if granted == ASSISTANT_SUBMIT_CAPS && negotiated.submit_v2 =>
        {
            assistant_v2::submit(carrier, id, params).await
        }
        harw_protocol::methods::METHOD_ASSISTANT_TURN_LIVE
            if granted.observe && negotiated.turn_live =>
        {
            assistant_v2::live(carrier, id, params, granted).await
        }
        harw_protocol::methods::METHOD_ASSISTANT_ATTACHMENT_PUT
            if granted == ASSISTANT_SUBMIT_CAPS && negotiated.attachment_put =>
        {
            assistant_v2::attachment_put(carrier, id, params).await
        }
        harw_protocol::methods::METHOD_ASSISTANT_ATTACHMENT_READ
            if granted.observe && negotiated.attachment_read =>
        {
            assistant_v2::attachment_read(carrier, id, params).await
        }
        harw_protocol::methods::METHOD_ASSISTANT_ATTACHMENT_CAPABILITY
            if granted == ASSISTANT_SUBMIT_CAPS && negotiated.attachment_capability =>
        {
            assistant_v2::attachment_capability(carrier, id, params).await
        }
        METHOD_ASSISTANT_CYCLE_PREVIEW
        | METHOD_ASSISTANT_CYCLE_START
        | harw_protocol::endpoint::METHOD
        | harw_protocol::endpoint::context::METHOD
        | METHOD_ASSISTANT_PERSONA_REVISION
        | METHOD_ASSISTANT_INBOX
        | METHOD_ASSISTANT_PERMISSIONS
        | METHOD_ASSISTANT_SETUP
        | METHOD_ASSISTANT_WORKBENCH
        | harw_protocol::methods::METHOD_ASSISTANT_LEARNING
        | harw_protocol::methods::METHOD_ASSISTANT_MEMORY
        | harw_protocol::methods::METHOD_ASSISTANT_PLANNING
        | harw_protocol::methods::METHOD_ASSISTANT_OUTREACH
        | harw_protocol::methods::METHOD_ASSISTANT_SCHEDULING
        | harw_protocol::methods::METHOD_ASSISTANT_SUBMIT_V2
        | harw_protocol::methods::METHOD_ASSISTANT_HISTORY_V2
        | harw_protocol::methods::METHOD_ASSISTANT_TURN_LIVE
        | harw_protocol::methods::METHOD_ASSISTANT_ATTACHMENT_PUT
        | harw_protocol::methods::METHOD_ASSISTANT_ATTACHMENT_READ
        | harw_protocol::methods::METHOD_ASSISTANT_ATTACHMENT_CAPABILITY
        | harw_protocol::methods::METHOD_ASSISTANT_PERSONA_EDITOR
        | harw_protocol::methods::METHOD_ASSISTANT_LEARNING_CONTROL
        | harw_protocol::methods::METHOD_ASSISTANT_CHAT_SETTINGS
        | harw_protocol::methods::METHOD_ASSISTANT_THREADS
        | harw_protocol::methods::METHOD_ASSISTANT_INTENTS
        | harw_protocol::methods::METHOD_ASSISTANT_CAPABILITIES
        | harw_protocol::methods::METHOD_ASSISTANT_PROVISIONING
        | harw_protocol::methods::METHOD_ASSISTANT_NOTICES
        | harw_protocol::methods::METHOD_ASSISTANT_APPROVALS
        | harw_protocol::methods::METHOD_ASSISTANT_WORK_LIST
        | harw_protocol::methods::METHOD_ASSISTANT_WORK_CONTROL
        | harw_protocol::methods::METHOD_ASSISTANT_WATCHES
        | harw_protocol::methods::METHOD_ASSISTANT_CONTACT
        | harw_protocol::methods::METHOD_ASSISTANT_POLICY
        | harw_protocol::methods::METHOD_ASSISTANT_DEVICES
        | harw_protocol::methods::METHOD_ASSISTANT_NOTEBOOK
        | harw_protocol::methods::METHOD_ASSISTANT_AUTOMATION
        | harw_protocol::methods::METHOD_ASSISTANT_TOPICS
        | harw_protocol::methods::METHOD_ASSISTANT_RESULT_DECISION
        | harw_protocol::methods::METHOD_ASSISTANT_COOPERATION
        | harw_protocol::methods::METHOD_ASSISTANT_DEFENSE
        | harw_protocol::methods::METHOD_ASSISTANT_SESSION_CONTROL
        | harw_protocol::methods::METHOD_ASSISTANT_PROJECT
        | METHOD_ASSISTANT_SETTINGS
        | METHOD_ASSISTANT_LIFECYCLE
        | METHOD_ASSISTANT_DISCOVERY
        | METHOD_ASSISTANT_PRESENTATION
        | METHOD_ASSISTANT_HISTORY
        | METHOD_ASSISTANT_HISTORY_PART
        | METHOD_ASSISTANT_SUBMIT
        | METHOD_ASSISTANT_SUBMIT_CANCEL
        | METHOD_ASSISTANT_SUBMIT_STATUS
        | METHOD_ASSISTANT_JOB_STATUS
        | METHOD_ASSISTANT_WORK_DRIVER_STATUS => {
            rejected(id, error_codes::DENIED, "Assistant method unavailable")
        }
        _ => rejected(
            id,
            error_codes::METHOD_NOT_FOUND,
            "method not admitted on this channel",
        ),
    }
}

async fn discover_assistants(
    reader: &dyn AssistantPresentationPort,
    id: String,
    params: Value,
) -> ResponseEnvelope {
    let Ok(request) = serde_json::from_value::<DiscoveryRequest>(params) else {
        return error_response(
            id,
            error_codes::INVALID_PARAMS,
            "invalid Assistant discovery request",
        );
    };
    let result = reader.discover(request.clone()).await.and_then(|mut page| {
        if !reader.discovery_available() {
            return Err(PortError::Revoked);
        }
        page.validate_for(&request)
            .map_err(|_| PortError::Protocol("invalid Assistant discovery page".into()))?;
        for entry in &mut page.entries {
            entry
                .capabilities
                .retain(|cap| *cap == AssistantCapability::Discover);
            entry.unread_count = None;
            entry.avatar = None;
            entry.description = None;
        }
        Ok(page)
    });
    let response = encode(id, result);
    // Include the correlation ID and JSON envelope. Never truncate a page or
    // manufacture a continuation cursor at the transport boundary.
    if crate::codec::encode_response(&response)
        .is_ok_and(|message| message.len() <= MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES)
    {
        response
    } else {
        error_response(
            response.id,
            error_codes::INTERNAL,
            "Assistant discovery page too large",
        )
    }
}

async fn dispatch_agent_tools(
    port: &dyn AgentToolPort,
    granted: ClientCaps,
    request: RequestEnvelope,
) -> ResponseEnvelope {
    let RequestEnvelope {
        id, method, params, ..
    } = request;
    if method == METHOD_SESSION_HELLO {
        return match decode::<HelloParams>(&id, params) {
            Ok(params) if endpoint::offered(&params) => endpoint::unavailable(id),
            Ok(params) if assistant_v2::offered(&params) => assistant_v2::unavailable(id),
            Ok(params) if cycle::offered(&params) => cycle::unavailable(id),
            Ok(params) if settings::offered(&params) => settings::unavailable(id),
            Ok(params) if inbox::offered(&params) => inbox::unavailable(id),
            Ok(params) if permissions::offered(&params) => permissions::unavailable(id),
            Ok(params) if setup::offered(&params) => setup::unavailable(id),
            Ok(params) if workbench::offered(&params) => workbench::unavailable(id),
            Ok(params) if review::offered(&params).is_some() => review::unavailable(id),
            Ok(params) if persona_revision::offered(&params) => persona_revision::unavailable(id),
            Ok(params) => encode(id, port.hello_agent_tools(params).await),
            Err(response) => *response,
        };
    }
    if !matches!(
        method.as_str(),
        agent_tools::LIST | agent_tools::CALL | agent_tools::CANCEL
    ) {
        return error_response(
            id,
            error_codes::METHOD_NOT_FOUND,
            "unknown agent tool method",
        );
    }
    if !granted.tool_call {
        return error_response(id, error_codes::DENIED, "agent tool capability not granted");
    }
    match method.as_str() {
        agent_tools::LIST if params.is_null() => encode(id, port.list_scoped_tools().await),
        agent_tools::CALL => match decode::<BoundToolCall>(&id, params) {
            Ok(params) => encode(id, port.call_bound_tool(params).await),
            Err(response) => *response,
        },
        agent_tools::CANCEL => match decode::<ToolCancelParams>(&id, params) {
            Ok(params) => encode(id, port.cancel_bound_tool(params).await),
            Err(response) => *response,
        },
        _ => error_response(
            id,
            error_codes::INVALID_PARAMS,
            "agent tool list takes no parameters",
        ),
    }
}

/// `tool.*` (R18 D-A).
async fn dispatch_tool(
    port: &dyn ToolPort,
    id: String,
    method: &str,
    params: Value,
) -> ResponseEnvelope {
    match method {
        METHOD_TOOL_LIST => match decode::<ToolListParams>(&id, params) {
            Ok(params) => encode(id, port.list_tools(params).await),
            Err(response) => *response,
        },
        METHOD_TOOL_CALL => match decode::<ToolCallParams>(&id, params) {
            Ok(params) => encode(id, port.call_tool(params).await),
            Err(response) => *response,
        },
        METHOD_TOOL_CANCEL => match decode::<ToolCancelParams>(&id, params) {
            Ok(params) => encode(id, port.cancel_tool(params).await),
            Err(response) => *response,
        },
        _ => error_response(
            id,
            error_codes::METHOD_NOT_FOUND,
            format!("unknown method {method:?}"),
        ),
    }
}

/// `gateway.*` (R18 D-B).
async fn dispatch_gateway(
    port: &dyn GatewayPort,
    id: String,
    method: &str,
    params: Value,
) -> ResponseEnvelope {
    let parameterless = matches!(
        method,
        METHOD_GATEWAY_STATUS
            | METHOD_GATEWAY_CONNECTIONS_LIST
            | METHOD_GATEWAY_SESSIONS_LIST
            | METHOD_GATEWAY_LISTENERS_LIST
            | METHOD_GATEWAY_TOOLS_LIST
    );
    if parameterless && !is_empty_params(&params) {
        return error_response(
            id,
            error_codes::INVALID_PARAMS,
            format!("{method} takes no params"),
        );
    }
    match method {
        METHOD_GATEWAY_STATUS => encode(id, port.status().await),
        METHOD_GATEWAY_CONNECTIONS_LIST => encode(id, port.connections().await),
        METHOD_GATEWAY_SESSIONS_LIST => encode(id, port.sessions().await),
        METHOD_GATEWAY_LISTENERS_LIST => encode(id, port.listeners().await),
        METHOD_GATEWAY_TOOLS_LIST => encode(id, port.tools().await),
        METHOD_GATEWAY_CONNECTIONS_REVOKE => match decode::<GatewayRevokeParams>(&id, params) {
            Ok(params) => encode(id, port.revoke_connection(params).await),
            Err(response) => *response,
        },
        METHOD_GATEWAY_DRAIN => match decode::<GatewayDrainParams>(&id, params) {
            Ok(params) => encode(id, port.drain(params).await),
            Err(response) => *response,
        },
        METHOD_GATEWAY_LISTENERS_SET => match decode::<GatewayListenerSetParams>(&id, params) {
            Ok(params) => encode(id, port.set_listener(params).await),
            Err(response) => *response,
        },
        METHOD_GATEWAY_TOOLS_GRANT => match decode::<GatewayToolRightsParams>(&id, params) {
            Ok(params) => encode(id, port.grant_tools(params).await),
            Err(response) => *response,
        },
        METHOD_GATEWAY_TOOLS_NARROW => match decode::<GatewayToolRightsParams>(&id, params) {
            Ok(params) => encode(id, port.narrow_tools(params).await),
            Err(response) => *response,
        },
        _ => error_response(
            id,
            error_codes::METHOD_NOT_FOUND,
            format!("unknown method {method:?}"),
        ),
    }
}

async fn decoded_call<T, R, F>(
    id: String,
    params: Value,
    call: impl FnOnce(T) -> F,
) -> ResponseEnvelope
where
    T: DeserializeOwned,
    R: Serialize,
    F: std::future::Future<Output = Result<R, PortError>>,
{
    match decode(&id, params) {
        Ok(payload) => encode(id, call(payload).await),
        Err(response) => *response,
    }
}

/// Decode the params, call the port and encode the result.
///
/// Decode errors answer `INVALID_PARAMS` without calling the port, an
/// unencodable result answers `INTERNAL`, an unknown method answers
/// `METHOD_NOT_FOUND` and a port error answers with [`PortError::code`].
pub async fn dispatch(port: &dyn SessionPort, request: RequestEnvelope) -> Dispatched {
    dispatch_with_background_results(port, request, false).await
}

async fn dispatch_with_background_results(
    port: &dyn SessionPort,
    request: RequestEnvelope,
    background_results: bool,
) -> Dispatched {
    let RequestEnvelope {
        id, method, params, ..
    } = request;
    let response = match method.as_str() {
        METHOD_SESSION_HELLO => {
            match decode::<HelloParams>(&id, params) {
                // Wake negotiation is reachable only from the authenticated
                // DoD socket driver, never through an ordinary dispatch call.
                Ok(params) if wake::requested(&params.features) => {
                    error_response(id, error_codes::DENIED, "DoD wake registration unavailable")
                }
                Ok(params) if endpoint::offered(&params) => endpoint::unavailable(id),
                Ok(params) if assistant_v2::offered(&params) => assistant_v2::unavailable(id),
                Ok(params) if cycle::offered(&params) => cycle::unavailable(id),
                Ok(params) if settings::offered(&params) => settings::unavailable(id),
                Ok(params) if inbox::offered(&params) => inbox::unavailable(id),
                Ok(params) if permissions::offered(&params) => permissions::unavailable(id),
                Ok(params) if setup::offered(&params) => setup::unavailable(id),
                Ok(params) if workbench::offered(&params) => workbench::unavailable(id),
                Ok(params) if review::offered(&params).is_some() => review::unavailable(id),
                Ok(params) if persona_revision::offered(&params) => {
                    persona_revision::unavailable(id)
                }
                Ok(params) => encode(id, port.hello(params).await),
                Err(response) => *response,
            }
        }
        harw_protocol::methods::METHOD_RESERVE_OWNER_OBSERVATION
        | harw_protocol::methods::METHOD_DIRECT_OWNER_STATUS_FENCED
        | harw_protocol::methods::METHOD_DIRECT_OWNER_STATUS => {
            dispatch_owner_observation(port, &method, id, params).await
        }
        harw_protocol::methods::METHOD_CLOUD_ASSISTANT_STATUS
        | harw_protocol::methods::METHOD_CLOUD_ASSISTANT_PROVISION
        | harw_protocol::methods::METHOD_CLOUD_ASSISTANT_REVOKE
        | harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SUBMIT
        | harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SUBMIT_WITH_RECALL
        | harw_protocol::methods::METHOD_CLOUD_ASSISTANT_MODELS
        | harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SUBMIT_MODEL
        | harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SHARED
        | harw_protocol::methods::METHOD_CLOUD_ASSISTANT_CANCEL => {
            dispatch_cloud_assistant(port, &method, id, params).await
        }
        harw_protocol::app_adapter::page::offer_transport::METHOD => {
            match serde_json::from_value::<harw_protocol::app_adapter::page::offer_transport::OfferCall>(params) {
                Ok(call)=>encode(id,port.app_browser_offer(call).await),
                Err(_)=>error_response(id,error_codes::INVALID_PARAMS,"invalid encrypted browser offer"),
            }
        }
        harw_protocol::app_adapter::METHOD if params.get("attribution").is_some() => {
            match serde_json::from_value::<harw_protocol::app_adapter::companion::Call>(params) {
                Ok(call) => encode(id, port.app_adapter_companion(call).await),
                Err(_) => error_response(id, error_codes::INVALID_PARAMS, "invalid app attribution"),
            }
        }
        harw_protocol::app_adapter::METHOD => {
            match serde_json::from_value::<harw_protocol::app_adapter::Request>(params) {
                Ok(request) => encode(id, port.app_adapter_job(request).await),
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid app job request",
                ),
            }
        }
        harw_protocol::device_access::METHOD => {
            match serde_json::from_value::<harw_protocol::device_access::Command>(params) {
                Ok(command) => encode(id, port.device_access(command).await),
                // Never echo the rejected request, it can carry a public key.
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid device access request",
                ),
            }
        }
        harw_protocol::methods::METHOD_PROJECT_CREATE
        | harw_protocol::methods::METHOD_PROJECT_MEMORY_GET
        | harw_protocol::methods::METHOD_PROJECT_MEMORY_UPDATE
        | harw_protocol::methods::METHOD_PROJECT_MEMORY_SOURCES
        | harw_protocol::methods::METHOD_PROJECT_MEMORY_RELINK
        | harw_protocol::methods::METHOD_PROJECT_MEMORY_DELETE => {
            project_memory::dispatch(port, &method, id, params).await
        }
        METHOD_SESSION_LIST => {
            if is_empty_params(&params) {
                encode(
                    id,
                    port.list().await.map(|sessions| ListResult { sessions }),
                )
            } else {
                error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "session.list takes no params",
                )
            }
        }
        METHOD_SESSION_CREATE => {
            decoded_call(id, params, |params: CreateParams| port.create(params)).await
        }
        METHOD_SESSION_ATTACH => return attach(port, id, params).await,
        METHOD_SESSION_DETACH => return detach(port, id, params).await,
        METHOD_SESSION_HISTORY => match decode::<HistoryParams>(&id, params) {
            Ok(params) => encode(
                id,
                port.history(params).await.map(|mut frames| {
                    for frame in &mut frames {
                        crate::codec::project_background_result(frame, background_results);
                    }
                    HistoryResult { frames }
                }),
            ),
            Err(response) => *response,
        },
        harw_protocol::methods::METHOD_ARCHIVE_CHECKPOINT_ISSUE => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::session_wire::ArchiveCheckpointIssueV1| {
                    port.archive_checkpoint_issue(params)
                },
            )
            .await
        }
        harw_protocol::methods::METHOD_ARCHIVE_CHECKPOINT_DESCRIBE => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::session_wire::ArchiveCheckpointDescribeV1| {
                    port.archive_checkpoint_describe(params)
                },
            )
            .await
        }
        harw_protocol::methods::METHOD_ARCHIVE_CHECKPOINT_PREVIOUS => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::session_wire::ArchiveCheckpointPreviousV1| {
                    port.archive_checkpoint_previous(params)
                },
            )
            .await
        }
        harw_protocol::methods::METHOD_ARCHIVE_CHECKPOINT_PAGE => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::session_wire::ArchiveCheckpointPageV1| {
                    port.archive_checkpoint_page(params)
                },
            )
            .await
        }
        harw_protocol::methods::METHOD_MANUAL_CLOUD_WORK => {
            decoded_call(
                id,
                params,
                |command: harw_protocol::session_wire::ManualCloudWorkCommandV1| {
                    port.manual_cloud_work(command)
                },
            )
            .await
        }
        harw_protocol::methods::METHOD_DOD_SNAPSHOT => {
            decoded_call(
                id,
                params,
                |request: harw_protocol::dod::SnapshotRequest| port.dod_snapshot(request),
            )
            .await
        }
        harw_protocol::methods::METHOD_DOD_ASK_ANSWER => {
            decoded_call(id, params, |request: harw_protocol::dod::AnswerRequest| {
                port.dod_answer(request)
            })
            .await
        }
        harw_protocol::methods::METHOD_DOD_ASK_RECEIPT => {
            decoded_call(id, params, |request: harw_protocol::dod::AnswerRequest| {
                port.dod_answer_receipt(request)
            })
            .await
        }
        harw_protocol::methods::METHOD_CLOUD_FILES => match serde_json::from_value(params) {
            Ok(command) => encode(id, port.cloud_files(command).await),
            Err(_) => error_response(
                id,
                error_codes::INVALID_PARAMS,
                "invalid Cloud Files command",
            ),
        },
        harw_protocol::methods::METHOD_CLOUD_FILE_CHUNK => match serde_json::from_value(params) {
            Ok(request) if !id.is_empty() && id.len() <= crate::file_chunk::MAX_ID => {
                match port.cloud_file_chunk(request).await {
                    Ok(chunk) => return Dispatched::FileChunk(chunk),
                    Err(PortError::Protocol(code)) => {
                        error_response(id, error_codes::INVALID_PARAMS, code)
                    }
                    Err(error) => port_error(id, &error),
                }
            }
            _ => error_response(id, error_codes::INVALID_PARAMS, "invalid Cloud Files pull"),
        },
        harw_protocol::methods::METHOD_CLOUD_LIBRARY => {
            decoded_call(
                id,
                params,
                |command: harw_protocol::cloud_library::CloudLibraryCommandV1| {
                    port.cloud_library(command)
                },
            )
            .await
        }
        harw_protocol::methods::METHOD_FORK_INCLUSIVE => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::session_wire::ForkInclusiveV1| port.fork_inclusive(params),
            )
            .await
        }
        METHOD_TURN_SUBMIT => {
            decoded_call(id, params, |params: SubmitParams| port.submit(params)).await
        }
        harw_protocol::fleet_turn::METHOD => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::fleet_turn::FleetTurnRequest| {
                    port.submit_fleet_turn(params)
                },
            )
            .await
        }
        harw_protocol::fleet_turn::RECEIPT_METHOD => {
            decoded_call(
                id,
                params,
                |prior: harw_protocol::fleet_turn::FleetTurnReceiptRef| {
                    port.fleet_turn_receipt(prior)
                },
            )
            .await
        }
        METHOD_TURN_INTERRUPT => {
            decoded_call(id, params, |params: InterruptParams| port.interrupt(params)).await
        }
        METHOD_SESSION_RESUME => {
            decoded_call(id, params, |target: SessionRef| {
                port.resume(target.session_id)
            })
            .await
        }
        METHOD_SESSION_CLOSE => {
            decoded_call(id, params, |target: SessionRef| {
                port.close(target.session_id)
            })
            .await
        }
        METHOD_APPROVAL_RESP => {
            decoded_call(id, params, |params: ApprovalRespondParams| {
                port.respond(params)
            })
            .await
        }
        METHOD_SESSION_SET_MODEL => {
            decoded_call(id, params, |params: SetModelParams| port.set_model(params)).await
        }
        METHOD_SESSION_SET_MODE => {
            decoded_call(id, params, |params: SetModeParams| port.set_mode(params)).await
        }
        METHOD_SESSION_SET_EFFORT => {
            decoded_call(id, params, |params: SetEffortParams| {
                port.set_effort(params)
            })
            .await
        }
        METHOD_SESSION_PROJECTS => {
            decoded_call(id, null_to_object(params), |params: ProjectsParams| {
                port.projects(params)
            })
            .await
        }
        harw_protocol::methods::METHOD_FILE_BEGIN => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::session_wire::FileBeginParams| port.file_begin(params),
            )
            .await
        }
        harw_protocol::methods::METHOD_FILE_CHUNK => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::session_wire::FileChunkParams| port.file_chunk(params),
            )
            .await
        }
        harw_protocol::methods::METHOD_FILE_FINISH => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::session_wire::FileFinishParams| port.file_finish(params),
            )
            .await
        }
        harw_protocol::channel::METHOD_ATTACHMENT_READ => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::channel::AttachmentRead| port.attachment_read(params),
            )
            .await
        }
        harw_protocol::methods::METHOD_FILE_READ => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::session_wire::FileReadParams| port.file_read(params),
            )
            .await
        }
        harw_protocol::methods::METHOD_SESSION_MEDIA_PREVIEW => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::session_wire::SessionMediaPreviewV1| {
                    port.session_media_preview(params)
                },
            )
            .await
        }
        METHOD_MEDIA_GET => {
            decoded_call(id, params, |params: MediaGetParams| port.media_get(params)).await
        }
        METHOD_SESSION_PAGE => {
            decoded_call(id, null_to_object(params), |params: PageParams| {
                port.page(params)
            })
            .await
        }
        METHOD_SESSION_ADOPT => {
            decoded_call(id, params, |target: SessionRef| {
                port.adopt(target.session_id)
            })
            .await
        }
        METHOD_SESSION_CREATE_IN => {
            decoded_call(id, params, |params: CreateInParams| port.create_in(params)).await
        }
        METHOD_SESSION_SET_PROJECT => {
            decoded_call(id, params, |params: SetProjectParams| {
                port.set_project(params)
            })
            .await
        }
        harw_protocol::methods::METHOD_SESSION_SET_EXISTING_PROJECT => {
            match serde_json::from_value::<SetProjectParams>(params) {
                Ok(params) => encode(id, port.set_existing_project(params).await),
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid existing project assignment",
                ),
            }
        }
        harw_protocol::methods::METHOD_AUTO_TITLE_PROBE => {
            match serde_json::from_value::<harw_protocol::session_wire::AutoTitleSession>(params) {
                Ok(scope) => encode(id, port.auto_title_probe(scope).await),
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid automatic title scope",
                ),
            }
        }
        harw_protocol::methods::METHOD_AUTO_TITLE_SEED => {
            match serde_json::from_value::<harw_protocol::session_wire::AutoTitleSession>(params) {
                Ok(scope) => encode(id, port.auto_title_seed(scope).await),
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid automatic title scope",
                ),
            }
        }
        harw_protocol::methods::METHOD_AUTO_TITLE_PUBLISH => {
            match serde_json::from_value::<harw_protocol::session_wire::AutoTitlePublish>(params) {
                Ok(params) => encode(id, port.auto_title_publish(params).await),
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid automatic title request",
                ),
            }
        }
        METHOD_SESSION_RENAME => {
            decoded_call(id, params, |params: RenameParams| port.rename(params)).await
        }
        METHOD_SESSION_ARCHIVE => {
            decoded_call(id, params, |params: ArchiveParams| port.archive(params)).await
        }
        METHOD_COMMANDS_LIST => {
            decoded_call(id, null_to_object(params), |params: CommandsListParams| {
                port.commands_list(params)
            })
            .await
        }
        METHOD_COMMAND_RUN => {
            decoded_call(id, params, |params: CommandRunParams| {
                port.command_run(params)
            })
            .await
        }
        METHOD_CATALOG_GET => {
            decoded_call(id, null_to_object(params), |params: CatalogGetParams| {
                port.catalog_get(params)
            })
            .await
        }
        METHOD_CONFIG_GET => {
            decoded_call(id, null_to_object(params), |params: ConfigGetParams| {
                port.config_get(params)
            })
            .await
        }
        METHOD_CONFIG_SET => {
            decoded_call(id, params, |params: ConfigSetParams| {
                port.config_set(params)
            })
            .await
        }
        METHOD_CONFIG_RESET => {
            decoded_call(id, params, |params: ConfigResetParams| {
                port.config_reset(params)
            })
            .await
        }
        METHOD_SECRET_PUT => match decode_secret_put(&id, params) {
            Ok(params) => encode(id, port.secret_put(params).await),
            Err(response) => *response,
        },
        METHOD_STEPUP_CONFIRM => {
            decoded_call(id, params, |params: StepUpConfirmParams| {
                port.stepup_confirm(params)
            })
            .await
        }
        METHOD_STEPUP_CANCEL => {
            decoded_call(id, params, |params: StepUpCancelParams| {
                port.stepup_cancel(params)
            })
            .await
        }
        harw_protocol::channel::METHOD_JOB_TABLE => {
            decoded_call(id, params, |params: JobsListParams| port.job_table(params)).await
        }
        harw_protocol::channel::METHOD_JOB_EVENTS => {
            decoded_call(id, params, |params: harw_protocol::channel::JobEvents| {
                port.job_events(params)
            })
            .await
        }
        harw_protocol::channel::METHOD_JOB_CONTROL => {
            decoded_call(id, params, |params: harw_protocol::channel::JobControl| {
                port.job_control(params)
            })
            .await
        }
        METHOD_JOBS_LIST => {
            decoded_call(id, null_to_object(params), |params: JobsListParams| {
                port.jobs_list(params)
            })
            .await
        }
        METHOD_JOBS_GET => {
            decoded_call(id, params, |params: JobTargetParams| port.jobs_get(params)).await
        }
        METHOD_JOBS_CANCEL => {
            decoded_call(id, params, |params: JobTargetParams| {
                port.jobs_cancel(params)
            })
            .await
        }
        METHOD_JOBS_RETRY => {
            decoded_call(id, params, |params: JobTargetParams| {
                port.jobs_retry(params)
            })
            .await
        }
        METHOD_AGENTS_LIST => {
            decoded_call(id, null_to_object(params), |params: AgentsListParams| {
                port.agents_list(params)
            })
            .await
        }
        harw_protocol::agent_tree::METHOD_AGENT_GRAPH => {
            decoded_call(
                id,
                params,
                |params: harw_protocol::agent_tree::AgentGraphParams| port.agent_graph(params),
            )
            .await
        }
        METHOD_AGENTS_STOP => {
            decoded_call(id, params, |params: AgentStopParams| {
                port.agents_stop(params)
            })
            .await
        }
        METHOD_AGENTS_SELECT => {
            decoded_call(id, params, |params: AgentSelectParams| {
                port.agents_select(params)
            })
            .await
        }
        _ => error_response(
            id,
            error_codes::METHOD_NOT_FOUND,
            format!("unknown method {method:?}"),
        ),
    };
    Dispatched::Response(response)
}

async fn dispatch_owner_observation(
    port: &dyn SessionPort,
    method: &str,
    id: String,
    params: Value,
) -> ResponseEnvelope {
    match method {
        harw_protocol::methods::METHOD_RESERVE_OWNER_OBSERVATION => {
            match serde_json::from_value::<SessionRef>(params) {
                Ok(params) => encode(id, port.reserve_owner_observation(params.session_id).await),
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid observation reservation request",
                ),
            }
        }
        harw_protocol::methods::METHOD_DIRECT_OWNER_STATUS_FENCED => {
            match serde_json::from_value::<harw_protocol::owner_placement::FencedDirectOwnerStatus>(
                params,
            ) {
                Ok(params) => encode(id, port.fenced_direct_owner_status(params).await),
                // The selectors and rejected fields are never echoed.
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid fenced owner status request",
                ),
            }
        }
        harw_protocol::methods::METHOD_DIRECT_OWNER_STATUS => {
            match serde_json::from_value::<SessionRef>(params) {
                Ok(params) => encode(id, port.direct_owner_status(params.session_id).await),
                // Do not echo a rejected selector or unexpected fields.
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid owner status request",
                ),
            }
        }
        _ => error_response(
            id,
            error_codes::METHOD_NOT_FOUND,
            format!("unknown method {method:?}"),
        ),
    }
}

async fn dispatch_cloud_assistant(
    port: &dyn SessionPort,
    method: &str,
    id: String,
    params: Value,
) -> ResponseEnvelope {
    match method {
        harw_protocol::methods::METHOD_CLOUD_ASSISTANT_STATUS
        | harw_protocol::methods::METHOD_CLOUD_ASSISTANT_PROVISION
        | harw_protocol::methods::METHOD_CLOUD_ASSISTANT_REVOKE => {
            if !is_empty_params(&params) {
                error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "Cloud Assistant takes no selector",
                )
            } else {
                let result = match method {
                    harw_protocol::methods::METHOD_CLOUD_ASSISTANT_STATUS => {
                        port.cloud_assistant_status().await
                    }
                    harw_protocol::methods::METHOD_CLOUD_ASSISTANT_PROVISION => {
                        port.cloud_assistant_provision().await
                    }
                    _ => port.cloud_assistant_revoke().await,
                };
                encode(id, result)
            }
        }
        harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SUBMIT => {
            match serde_json::from_value::<harw_protocol::session_wire::CloudAssistantSubmit>(
                params,
            ) {
                Ok(params) => encode(id, port.cloud_assistant_submit(params).await),
                // Never echo invalid fields or request text in a wire error.
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Cloud Assistant message",
                ),
            }
        }
        harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SUBMIT_WITH_RECALL => {
            match serde_json::from_value::<harw_protocol::session_wire::CloudAssistantRecallSubmit>(
                params,
            ) {
                Ok(params) => encode(id, port.cloud_assistant_submit_with_recall(params).await),
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Cloud Assistant recall request",
                ),
            }
        }
        harw_protocol::methods::METHOD_CLOUD_ASSISTANT_MODELS => {
            if !is_empty_params(&params) {
                error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "Cloud Assistant model catalog takes no selector",
                )
            } else {
                encode(id, port.cloud_assistant_models().await)
            }
        }
        harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SUBMIT_MODEL => {
            match serde_json::from_value::<harw_protocol::session_wire::CloudAssistantModelSubmitV1>(
                params,
            ) {
                Ok(params) => encode(id, port.cloud_assistant_submit_model(params).await),
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Cloud Assistant model request",
                ),
            }
        }
        harw_protocol::methods::METHOD_CLOUD_ASSISTANT_SHARED => {
            match serde_json::from_value::<harw_protocol::session_wire::CloudAssistantSharedCommandV1>(
                params,
            ) {
                Ok(input) => encode(id, port.cloud_assistant_shared(input).await),
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid shared Cloud Assistant operation",
                ),
            }
        }
        harw_protocol::methods::METHOD_CLOUD_ASSISTANT_CANCEL => {
            match serde_json::from_value::<harw_protocol::session_wire::CloudAssistantCancelV1>(
                params,
            ) {
                Ok(params) => encode(id, port.cloud_assistant_cancel(params).await),
                // Never echo the rejected selector.
                Err(_) => error_response(
                    id,
                    error_codes::INVALID_PARAMS,
                    "invalid Cloud Assistant cancel request",
                ),
            }
        }
        _ => error_response(
            id,
            error_codes::METHOD_NOT_FOUND,
            format!("unknown method {method:?}"),
        ),
    }
}

/// `session.attach`: on success the caller starts pumping the frame source.
async fn attach(port: &dyn SessionPort, id: String, params: Value) -> Dispatched {
    let params = match decode::<AttachParams>(&id, params) {
        Ok(params) => params,
        Err(response) => return Dispatched::Response(*response),
    };
    let session_id = params.session_id.clone();
    match port.attach(params).await {
        Ok((ack, source)) => match serde_json::to_value(&ack) {
            Ok(result) => Dispatched::Attached {
                response: ok_response(id, result),
                session_id,
                source,
            },
            // The source is dropped: an attachment the client never learned
            // about must not start streaming.
            Err(error) => Dispatched::Response(internal(id, &error)),
        },
        Err(error) => Dispatched::Response(port_error(id, &error)),
    }
}

/// `session.detach`: on success the caller stops pumping `session_id`.
async fn detach(port: &dyn SessionPort, id: String, params: Value) -> Dispatched {
    let target = match decode::<SessionRef>(&id, params) {
        Ok(target) => target,
        Err(response) => return Dispatched::Response(*response),
    };
    let session_id = target.session_id;
    match port.detach(session_id.clone()).await {
        Ok(()) => Dispatched::Detached {
            response: ok_response(id, Value::Null),
            session_id,
        },
        Err(error) => Dispatched::Response(port_error(id, &error)),
    }
}

/// Strictly decode method params; a failure is the finished error response.
fn decode<P: DeserializeOwned>(id: &str, params: Value) -> Result<P, Box<ResponseEnvelope>> {
    serde_json::from_value(params).map_err(|error| {
        Box::new(error_response(
            id.to_owned(),
            error_codes::INVALID_PARAMS,
            format!("invalid params: {error}"),
        ))
    })
}

/// Decodes `secret.put` without echoing any input: a serde error message can
/// quote a string value, so the detail is replaced by a fixed text.
fn decode_secret_put(id: &str, params: Value) -> Result<SecretPutParams, Box<ResponseEnvelope>> {
    serde_json::from_value::<SecretPutParams>(params).map_err(|_| {
        Box::new(error_response(
            id.to_owned(),
            error_codes::INVALID_PARAMS,
            "invalid secret.put params",
        ))
    })
}

/// `null` params become an empty object, so all-optional param structs decode.
fn null_to_object(params: Value) -> Value {
    if params.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        params
    }
}

/// `null` or `{}`: the only params a parameterless method accepts.
fn is_empty_params(params: &Value) -> bool {
    match params {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

/// Encode a port result; `()` becomes a `null` result.
fn encode<T: Serialize>(id: String, result: Result<T, PortError>) -> ResponseEnvelope {
    match result {
        Ok(value) => match serde_json::to_value(&value) {
            Ok(result) => ok_response(id, result),
            Err(error) => internal(id, &error),
        },
        Err(error) => port_error(id, &error),
    }
}

/// Error response for a port error. A tool refusal carries its bare
/// `detail` as the message, so `PortError::from_code` on the client restores
/// the same value without double wrapping (R18 §10.3 P1).
fn port_error(id: String, error: &PortError) -> ResponseEnvelope {
    match error {
        PortError::ToolRefused { detail, .. } => error_response(id, error.code(), detail.clone()),
        PortError::Busy(detail) => error_response(id, error.code(), detail.clone()),
        _ => error_response(id, error.code(), error.to_string()),
    }
}

/// One sealed file frame: the binary answer, or a JSON error response with the
/// same id. The driver admits the frame, no JSON request reaches this call.
pub(crate) async fn file_frame(
    port: &dyn SessionPort,
    id: &str,
    frame: harw_protocol::cloud_files_v2::SealedFileFrame,
) -> Result<crate::Message, crate::codec::CodecError> {
    match port.cloud_files_frame(frame).await {
        Ok(reply) => crate::file_chunk::encode_sealed(id, &reply),
        Err(error) => crate::codec::encode_response(&port_error(id.to_owned(), &error)),
    }
}

fn internal(id: String, error: &serde_json::Error) -> ResponseEnvelope {
    error_response(
        id,
        error_codes::INTERNAL,
        format!("result encoding failed: {error}"),
    )
}

#[cfg(test)]
mod tests {
    mod history_part;
    mod session_context;

    use std::sync::Mutex;

    use harw_protocol::methods::{MANAGE_METHODS, STEPUP_METHODS};
    use harw_protocol::session_wire::{
        AgentRole, AttachAck, Cursor, FrameEnvelope, GatewayConnectionsResult, GatewayListenerInfo,
        GatewayListenersResult, GatewayRevokeResult, GatewayStatus, GatewayToolRights,
        GatewayToolsResult, HelloAck, ListenerKind, RespondResult, SessionSummary, SubmitResult,
        ToolCallResultFrame, ToolListResult,
    };
    use harw_protocol::session_wire::{
        CatalogLive, CatalogResult, CommandsListResult, ConfigGetResult,
    };
    use harw_protocol::session_wire::{PageResult, ProjectsResult, ShareInfo, ShareMode};
    use harw_protocol::{
        PortFuture, ProtocolVersion, ResultTrust, ToolCallResult, ToolPlacement, ToolRefusal,
    };
    use harw_types::PermissionTier;
    use serde_json::json;

    use super::*;

    type TestResult<T = ()> = Result<T, String>;

    fn ctx<T, E: std::fmt::Display>(result: Result<T, E>, context: &str) -> TestResult<T> {
        result.map_err(|error| format!("{context}: {error}"))
    }

    fn request(method: &str, params: Value) -> RequestEnvelope {
        RequestEnvelope {
            jsonrpc: "2.0".to_owned(),
            id: "r-1".to_owned(),
            method: method.to_owned(),
            params,
            protocol: ProtocolVersion::default(),
        }
    }

    fn summary(session_id: &str) -> TestResult<SessionSummary> {
        ctx(
            serde_json::from_value(json!({
                "session_id": session_id,
                "title": null,
                "tenant": null,
                "state": { "state": "idle" },
                "attached": 1,
                "updated_at": "2026-01-01T00:00:00Z",
                "model": null,
            })),
            "summary",
        )
    }

    struct EmptySource;

    impl FrameSource for EmptySource {
        fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
            Box::pin(async { Ok(None) })
        }
    }

    /// Records every port call; `deny` makes every call fail with `Denied`,
    /// `refusal` makes `tool.call` fail with that tool refusal.
    struct FakePort {
        calls: Mutex<Vec<&'static str>>,
        deny: bool,
        refusal: Option<ToolRefusal>,
        summary: SessionSummary,
    }

    impl FakePort {
        fn new(deny: bool) -> TestResult<Self> {
            Ok(Self {
                calls: Mutex::new(Vec::new()),
                deny,
                refusal: None,
                summary: summary("s-1")?,
            })
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls
                .lock()
                .map(|calls| calls.clone())
                .unwrap_or_default()
        }

        fn answer<T: Send + 'static>(&self, name: &'static str, value: T) -> PortFuture<'_, T> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(name);
            }
            let deny = self.deny;
            Box::pin(async move {
                if deny {
                    Err(PortError::Denied("caps".into()))
                } else {
                    Ok(value)
                }
            })
        }
    }

    impl SessionPort for FakePort {
        fn hello(&self, params: HelloParams) -> PortFuture<'_, HelloAck> {
            self.answer(
                "hello",
                HelloAck {
                    wire_minor: params.wire_minor,
                    features: params.features,
                    host_epoch: 7,
                    granted: params.requested_caps.unwrap_or(ClientCaps::OBSERVE),
                },
            )
        }
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            self.answer("list", vec![self.summary.clone()])
        }
        fn create(&self, _params: CreateParams) -> PortFuture<'_, SessionSummary> {
            self.answer("create", self.summary.clone())
        }
        fn attach(
            &self,
            _params: AttachParams,
        ) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
            let ack = AttachAck {
                session: self.summary.clone(),
                granted: ClientCaps::OBSERVE,
                head: Cursor::default(),
                replay_from: Cursor::default(),
                host_epoch: 7,
            };
            let source: Box<dyn FrameSource> = Box::new(EmptySource);
            self.answer("attach", (ack, source))
        }
        fn detach(&self, _session: SessionId) -> PortFuture<'_, ()> {
            self.answer("detach", ())
        }
        fn history(&self, _params: HistoryParams) -> PortFuture<'_, Vec<FrameEnvelope>> {
            self.answer("history", Vec::new())
        }
        fn submit(&self, _params: SubmitParams) -> PortFuture<'_, SubmitResult> {
            self.answer("submit", SubmitResult::Accepted { position: 0 })
        }
        fn interrupt(&self, _params: InterruptParams) -> PortFuture<'_, ()> {
            self.answer("interrupt", ())
        }
        fn resume(&self, _session: SessionId) -> PortFuture<'_, ()> {
            self.answer("resume", ())
        }
        fn close(&self, _session: SessionId) -> PortFuture<'_, ()> {
            self.answer("close", ())
        }
        fn respond(&self, _params: ApprovalRespondParams) -> PortFuture<'_, RespondResult> {
            self.answer("respond", RespondResult::Resolved)
        }
        fn set_model(&self, _params: SetModelParams) -> PortFuture<'_, ()> {
            self.answer("set_model", ())
        }
        fn set_mode(&self, _params: SetModeParams) -> PortFuture<'_, ()> {
            self.answer("set_mode", ())
        }
        fn projects(&self, _params: ProjectsParams) -> PortFuture<'_, ProjectsResult> {
            let share = ShareInfo {
                mode: ShareMode::Read,
                tier: PermissionTier::Observer,
            };
            self.answer(
                "projects",
                ProjectsResult {
                    projects: Vec::new(),
                    next_cursor: None,
                    share,
                },
            )
        }
        fn page(&self, params: PageParams) -> PortFuture<'_, PageResult> {
            if params.query.as_deref() == Some("busy") {
                return Box::pin(std::future::ready(Err(PortError::Busy(
                    "running in the TUI".into(),
                ))));
            }
            self.answer(
                "page",
                PageResult {
                    sessions: Vec::new(),
                    next_cursor: None,
                },
            )
        }
        fn commands_list(&self, _params: CommandsListParams) -> PortFuture<'_, CommandsListResult> {
            self.answer(
                "commands_list",
                CommandsListResult {
                    commands: Vec::new(),
                    rev: "0000000000000000".to_owned(),
                },
            )
        }
        fn catalog_get(&self, _params: CatalogGetParams) -> PortFuture<'_, CatalogResult> {
            self.answer(
                "catalog_get",
                CatalogResult {
                    providers: Vec::new(),
                    models: Vec::new(),
                    roles: Vec::new(),
                    live: CatalogLive::default(),
                    note: String::new(),
                },
            )
        }
        fn config_get(&self, _params: ConfigGetParams) -> PortFuture<'_, ConfigGetResult> {
            self.answer(
                "config_get",
                ConfigGetResult {
                    entries: Vec::new(),
                },
            )
        }
        fn adopt(&self, _session: SessionId) -> PortFuture<'_, SessionSummary> {
            self.answer("adopt", self.summary.clone())
        }
        fn create_in(&self, _params: CreateInParams) -> PortFuture<'_, SessionSummary> {
            self.answer("create_in", self.summary.clone())
        }
        fn set_effort(&self, _params: SetEffortParams) -> PortFuture<'_, ()> {
            self.answer("set_effort", ())
        }
        fn cloud_assistant_cancel(
            &self,
            params: harw_protocol::session_wire::CloudAssistantCancelV1,
        ) -> PortFuture<'_, bool> {
            self.answer("cloud_assistant_cancel", params.shared)
        }
        fn cloud_files_frame(
            &self,
            frame: harw_protocol::cloud_files_v2::SealedFileFrame,
        ) -> PortFuture<'_, harw_protocol::cloud_files_v2::SealedFileFrame> {
            self.answer("cloud_files_frame", frame)
        }
        fn project_create(
            &self,
            _params: harw_protocol::project_memory::ProjectCreateParams,
        ) -> PortFuture<'_, harw_protocol::project_memory::ProjectCreateResult> {
            self.answer(
                "project_create",
                harw_protocol::project_memory::ProjectCreateResult::Unknown,
            )
        }
        fn project_memory(
            &self,
            params: harw_protocol::project_memory::ProjectMemoryTarget,
        ) -> PortFuture<'_, harw_protocol::project_memory::ProjectMemoryView> {
            self.answer(
                "project_memory",
                harw_protocol::project_memory::ProjectMemoryView {
                    project_key: params.project_key,
                    label: "Garden".into(),
                    instance_id: None,
                    project_id: None,
                    part_id: None,
                    revision: 0,
                    state: harw_protocol::project_memory::ProjectMemoryState::Ordinary,
                    settings: None,
                    selected: Vec::new(),
                    unknown_origin_entries: None,
                },
            )
        }
        fn project_memory_update(
            &self,
            _params: harw_protocol::project_memory::ProjectMemoryUpdateParams,
        ) -> PortFuture<'_, harw_protocol::project_memory::ProjectMemoryChange> {
            self.answer(
                "project_memory_update",
                harw_protocol::project_memory::ProjectMemoryChange::Unavailable,
            )
        }
        fn project_memory_sources(
            &self,
            _params: harw_protocol::project_memory::ProjectMemoryTarget,
        ) -> PortFuture<'_, harw_protocol::project_memory::ProjectMemorySourcesResult> {
            self.answer(
                "project_memory_sources",
                harw_protocol::project_memory::ProjectMemorySourcesResult {
                    sources: Vec::new(),
                },
            )
        }
        fn project_memory_relink(
            &self,
            _params: harw_protocol::project_memory::ProjectMemoryRelinkParams,
        ) -> PortFuture<'_, harw_protocol::project_memory::ProjectMemoryChange> {
            self.answer(
                "project_memory_relink",
                harw_protocol::project_memory::ProjectMemoryChange::Unavailable,
            )
        }
        fn project_memory_delete(
            &self,
            _params: harw_protocol::project_memory::ProjectMemoryDeleteParams,
        ) -> PortFuture<'_, harw_protocol::project_memory::ProjectMemoryChange> {
            self.answer(
                "project_memory_delete",
                harw_protocol::project_memory::ProjectMemoryChange::Unavailable,
            )
        }
    }

    fn status() -> GatewayStatus {
        GatewayStatus {
            host_epoch: 7,
            node: None,
            draining: false,
            connections: 1,
            sessions: 1,
            running_turns: 0,
            listeners: 0,
            tools: 0,
            sandbox_available: false,
        }
    }

    fn rights() -> GatewayToolRights {
        GatewayToolRights {
            agent: "agent:uia".into(),
            role: AgentRole::UserInterface,
            tools: vec![],
        }
    }

    impl ToolPort for FakePort {
        fn list_tools(&self, _params: ToolListParams) -> PortFuture<'_, ToolListResult> {
            self.answer("list_tools", ToolListResult { tools: vec![] })
        }
        fn call_tool(&self, params: ToolCallParams) -> PortFuture<'_, ToolCallResultFrame> {
            if let Some(refusal) = self.refusal {
                if let Ok(mut calls) = self.calls.lock() {
                    calls.push("call_tool");
                }
                let detail = params.tool_name;
                return Box::pin(async move { Err(PortError::ToolRefused { refusal, detail }) });
            }
            self.answer(
                "call_tool",
                ToolCallResultFrame {
                    call_id: params.call_id,
                    result: ToolCallResult::success(json!("ok")),
                    placement: ToolPlacement::Gateway { node: None },
                    duration_ms: 1,
                    trust: ResultTrust::Untrusted,
                },
            )
        }
        fn cancel_tool(&self, _params: ToolCancelParams) -> PortFuture<'_, ()> {
            self.answer("cancel_tool", ())
        }
    }

    impl GatewayPort for FakePort {
        fn status(&self) -> PortFuture<'_, GatewayStatus> {
            self.answer("status", status())
        }
        fn connections(&self) -> PortFuture<'_, GatewayConnectionsResult> {
            self.answer(
                "connections",
                GatewayConnectionsResult {
                    connections: vec![],
                },
            )
        }
        fn sessions(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            self.answer("sessions", vec![self.summary.clone()])
        }
        fn listeners(&self) -> PortFuture<'_, GatewayListenersResult> {
            self.answer("listeners", GatewayListenersResult { listeners: vec![] })
        }
        fn tools(&self) -> PortFuture<'_, GatewayToolsResult> {
            self.answer(
                "tools",
                GatewayToolsResult {
                    tools: vec![],
                    grants: vec![],
                },
            )
        }
        fn revoke_connection(
            &self,
            _params: GatewayRevokeParams,
        ) -> PortFuture<'_, GatewayRevokeResult> {
            self.answer("revoke_connection", GatewayRevokeResult { revoked: true })
        }
        fn drain(&self, _params: GatewayDrainParams) -> PortFuture<'_, GatewayStatus> {
            self.answer("drain", status())
        }
        fn set_listener(
            &self,
            params: GatewayListenerSetParams,
        ) -> PortFuture<'_, GatewayListenerInfo> {
            self.answer(
                "set_listener",
                GatewayListenerInfo {
                    name: params.name,
                    kind: ListenerKind::LocalUds,
                    address: "/run/harw.sock".into(),
                    enabled: params.enabled,
                },
            )
        }
        fn grant_tools(
            &self,
            _params: GatewayToolRightsParams,
        ) -> PortFuture<'_, GatewayToolRights> {
            self.answer("grant_tools", rights())
        }
        fn narrow_tools(
            &self,
            _params: GatewayToolRightsParams,
        ) -> PortFuture<'_, GatewayToolRights> {
            self.answer("narrow_tools", rights())
        }
    }

    fn plain(dispatched: Dispatched) -> TestResult<ResponseEnvelope> {
        match dispatched {
            Dispatched::Response(response) => Ok(response),
            Dispatched::GuardedResponse { .. } => Err("unexpected guarded reply".into()),
            Dispatched::Attached { .. } => Err("unexpected Attached".into()),
            Dispatched::Detached { .. } => Err("unexpected Detached".into()),
            Dispatched::FileChunk(_) => Err("unexpected file chunk".into()),
        }
    }

    fn error_code(response: &ResponseEnvelope) -> Option<i32> {
        response.error.as_ref().map(|error| error.code)
    }

    #[test]
    fn only_hello_is_hello() {
        assert!(is_hello(METHOD_SESSION_HELLO));
        assert!(!is_hello(METHOD_SESSION_LIST));
        assert!(!is_hello("session.hello "));
    }

    #[tokio::test]
    async fn project_memory_methods_are_exact_and_never_echo_a_rejected_request() -> TestResult {
        use harw_protocol::methods::{
            METHOD_PROJECT_CREATE, METHOD_PROJECT_MEMORY_DELETE, METHOD_PROJECT_MEMORY_GET,
            METHOD_PROJECT_MEMORY_RELINK, METHOD_PROJECT_MEMORY_SOURCES,
            METHOD_PROJECT_MEMORY_UPDATE,
        };

        let target = json!({"project_key": "garden-0123456789ab"});
        let project = "1".repeat(32);
        // Method, port method, valid params, a field and a value that make them invalid.
        let cases = [
            (
                METHOD_PROJECT_CREATE,
                "project_create",
                json!({"request_id": "r-1", "name": "Garden", "memory": "isolated"}),
                ("name", json!("secret\nname")),
            ),
            (
                METHOD_PROJECT_MEMORY_GET,
                "project_memory",
                target.clone(),
                ("project_key", json!("secret\nname")),
            ),
            (
                METHOD_PROJECT_MEMORY_SOURCES,
                "project_memory_sources",
                target.clone(),
                ("project_key", json!("secret\nname")),
            ),
            (
                METHOD_PROJECT_MEMORY_UPDATE,
                "project_memory_update",
                json!({
                    "target": target,
                    "project_id": project,
                    "expected_revision": 1,
                    "read_general": true,
                }),
                ("project_id", json!("secret name")),
            ),
            (
                METHOD_PROJECT_MEMORY_RELINK,
                "project_memory_relink",
                json!({
                    "project_key": "garden-0123456789ab",
                    "project_id": project,
                    "expected_revision": 1,
                    "decision": "moved",
                }),
                ("decision", json!("secret name")),
            ),
            (
                METHOD_PROJECT_MEMORY_DELETE,
                "project_memory_delete",
                json!({
                    "target": target,
                    "project_id": project,
                    "part_id": "2".repeat(64),
                    "expected_revision": 1,
                    "name": "Garden",
                }),
                ("name", json!("secret\nname")),
            ),
        ];
        for (method, called, valid, (field, value)) in cases {
            let port = FakePort::new(false)?;
            let reply = plain(dispatch(&port, request(method, valid.clone())).await)?;
            assert_eq!(error_code(&reply), None, "{method}");
            assert_eq!(port.calls(), [called], "{method}");

            let port = FakePort::new(false)?;
            for (field, value) in [(field, value), ("surprise", json!("secret name"))] {
                let mut wrong = valid.clone();
                wrong[field] = value;
                let reply = plain(dispatch(&port, request(method, wrong)).await)?;
                assert_eq!(error_code(&reply), Some(error_codes::INVALID_PARAMS));
                let text = reply.error.map(|error| error.message).unwrap_or_default();
                assert_eq!(text, "invalid project memory request", "{method}");
            }
            assert!(port.calls().is_empty(), "{method}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn assistant_dispatch_is_exact_and_presentation_only() -> TestResult {
        use std::{
            num::NonZeroU64,
            sync::atomic::{AtomicUsize, Ordering},
        };

        use harw_protocol::uia::{
            AssistantAvailability, AssistantInstanceKey, AssistantInstanceRef, AssistantScope,
            CoordinatorRef, DefinitionRef,
        };
        use harw_types::{ContentDigest, NodeId, TenantId, WorkId};

        struct Reader {
            snapshot: AssistantPresentationSnapshot,
            calls: AtomicUsize,
            history_calls: AtomicUsize,
        }

        impl AssistantPresentationPort for Reader {
            fn presentation(
                &self,
                _: AssistantInstanceId,
            ) -> PortFuture<'_, AssistantPresentationSnapshot> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Ok(self.snapshot.clone()) })
            }

            fn history_available(&self) -> bool {
                true
            }

            fn submit_status_available(&self) -> bool {
                true
            }

            fn work_driver_status_available(&self) -> bool {
                true
            }

            fn work_driver_status(
                &self,
                request: AssistantWorkDriverStatusRequest,
            ) -> PortFuture<'_, PrivateResponse<AssistantWorkDriverStatusReply>> {
                Box::pin(async move {
                    Ok(PrivateResponse {
                        value: AssistantWorkDriverStatusReply {
                            request,
                            job_revision: 2,
                            attempt_epoch: 1,
                            state: harw_protocol::uia::AssistantJobState::Running,
                            updated_at: jiff::Timestamp::UNIX_EPOCH,
                        },
                        guard: PrivateResponseGuard::new(|transmit| transmit()),
                    })
                })
            }

            fn job_status_available(&self) -> bool {
                true
            }

            fn job_status(
                &self,
                request: AssistantJobStatusRequest,
            ) -> PortFuture<'_, PrivateResponse<AssistantJobStatusReply>> {
                Box::pin(async move {
                    Ok(PrivateResponse {
                        value: AssistantJobStatusReply {
                            instance: self.snapshot.instance.clone(),
                            config_revision: self.snapshot.config_revision,
                            trigger_id: request.trigger_id,
                            work_id: request.work_id,
                            job_revision: 2,
                            state: harw_protocol::uia::AssistantJobState::Running,
                            updated_at: jiff::Timestamp::UNIX_EPOCH,
                            result: None,
                        },
                        guard: PrivateResponseGuard::new(|transmit| transmit()),
                    })
                })
            }

            fn submit_status(
                &self,
                request: AssistantSubmitStatusRequest,
            ) -> PortFuture<'_, PrivateResponse<AssistantSubmitStatusReply>> {
                Box::pin(async move {
                    Ok(PrivateResponse {
                        value: AssistantSubmitStatusReply {
                            instance: self.snapshot.instance.clone(),
                            config_revision: self.snapshot.config_revision,
                            request_id: request.request_id,
                            status: harw_protocol::uia::AssistantSubmitStatus::Unknown,
                        },
                        guard: PrivateResponseGuard::new(|transmit| transmit()),
                    })
                })
            }

            fn history(
                &self,
                _: AssistantHistoryRequest,
                _: bool,
            ) -> PortFuture<'_, PrivateResponse<AssistantHistoryPage>> {
                self.history_calls.fetch_add(1, Ordering::Relaxed);
                Box::pin(async {
                    Ok(PrivateResponse {
                        value: AssistantHistoryPage {
                            instance: self.snapshot.instance.clone(),
                            config_revision: self.snapshot.config_revision,
                            messages: Vec::new(),
                            next: None,
                            submit_proof: None,
                        },
                        guard: PrivateResponseGuard::new(|transmit| transmit()),
                    })
                })
            }
        }

        let session = Arc::new(FakePort::new(false)?);
        let reader = Arc::new(Reader {
            calls: AtomicUsize::new(0),
            history_calls: AtomicUsize::new(0),
            snapshot: AssistantPresentationSnapshot {
                instance: AssistantInstanceRef {
                    key: AssistantInstanceKey {
                        scope: AssistantScope {
                            issuer: ctx(NodeId::try_from_str("owner-hub"), "issuer")?,
                            issuer_key_fingerprint: [1; 32],
                            tenant: ctx(TenantId::try_from_str("tenant"), "tenant")?,
                            user_id: "member-1".into(),
                        },
                        instance_id: ctx(AssistantInstanceId::parse("uia-1"), "instance")?,
                    },
                    coordinator: CoordinatorRef {
                        node: ctx(NodeId::try_from_str("coordinator"), "coordinator")?,
                        key_fingerprint: [2; 32],
                        epoch: NonZeroU64::MIN,
                    },
                },
                display_name: "Mira".into(),
                description: None,
                avatar: None,
                definition: DefinitionRef {
                    id: "persona".into(),
                    revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"definition"),
                },
                config_revision: NonZeroU64::MIN,
                availability: AssistantAvailability::Available,
                last_verified_unix: NonZeroU64::MIN,
                capabilities: vec![
                    AssistantCapability::Discover,
                    AssistantCapability::ReadConversation,
                    AssistantCapability::SendMessage,
                ],
                unread_count: Some(5),
            },
        });
        let regular = Ports::session_only(session.clone());
        let selected = Ports::assistant_only(session.clone(), reader.clone());
        let call = |method, params| request(method, params);
        let presentation = || {
            call(
                METHOD_ASSISTANT_PRESENTATION,
                json!({"instance_id": "uia-1"}),
            )
        };

        let reply = plain(dispatch_ports(&regular, ClientCaps::OBSERVE, presentation()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::METHOD_NOT_FOUND));
        let reply = plain(dispatch_ports(&selected, ClientCaps::NONE, presentation()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));
        for method in [METHOD_SESSION_LIST, METHOD_TURN_SUBMIT] {
            let reply = plain(
                dispatch_ports(&selected, ClientCaps::OBSERVE, call(method, json!({}))).await,
            )?;
            assert_eq!(error_code(&reply), Some(error_codes::METHOD_NOT_FOUND));
        }
        // Known kinds without a negotiated feature are refused, not unknown.
        let conversation = [
            harw_protocol::methods::METHOD_ASSISTANT_SUBMIT_V2,
            harw_protocol::methods::METHOD_ASSISTANT_HISTORY_V2,
            harw_protocol::methods::METHOD_ASSISTANT_TURN_LIVE,
            harw_protocol::methods::METHOD_ASSISTANT_ATTACHMENT_PUT,
            harw_protocol::methods::METHOD_ASSISTANT_ATTACHMENT_READ,
            harw_protocol::methods::METHOD_ASSISTANT_ATTACHMENT_CAPABILITY,
        ];
        let kinds = harw_protocol::channel::AssistantReview::ALL;
        let reviews = kinds.map(|kind| kind.method());
        for method in conversation.into_iter().chain(reviews) {
            let reply = plain(
                dispatch_ports(&selected, ClientCaps::OBSERVE, call(method, json!({}))).await,
            )?;
            assert_eq!(error_code(&reply), Some(error_codes::DENIED), "{method}");
        }
        // This reader has no review provider, so no kind can be negotiated.
        for kind in kinds {
            let fresh = Arc::new(FakePort::new(false)?);
            let ports = Ports::assistant_with_carrier_gate(fresh.clone(), reader.clone(), |_| {});
            let offer = call(
                METHOD_SESSION_HELLO,
                json!({
                    "client_label": "fixture", "wire_minor": 1,
                    "requested_caps": ASSISTANT_SUBMIT_CAPS,
                    "features": [kind.feature()],
                }),
            );
            let reply = plain(dispatch_ports(&ports, ClientCaps::NONE, offer).await)?;
            assert_eq!(error_code(&reply), Some(error_codes::DENIED));
            assert!(fresh.calls().is_empty());
        }
        assert_eq!(reader.calls.load(Ordering::Relaxed), 0);
        assert!(session.calls().is_empty());

        let hello = call(
            METHOD_SESSION_HELLO,
            json!({
                "client_label": "fixture", "wire_minor": 1,
                "features": [ASSISTANT_PRESENTATION_FEATURE, "other"],
            }),
        );
        let reply = plain(dispatch_ports(&selected, ClientCaps::NONE, hello).await)?;
        let ack: HelloAck = ctx(
            serde_json::from_value(reply.result.ok_or("missing hello")?),
            "hello",
        )?;
        assert_eq!(ack.features, vec![ASSISTANT_PRESENTATION_FEATURE]);
        assert_eq!(ack.granted, ClientCaps::OBSERVE);

        let invalid = call(
            METHOD_ASSISTANT_PRESENTATION,
            json!({"instance_id": "uia-1", "owner": "other"}),
        );
        let reply = plain(dispatch_ports(&selected, ack.granted, invalid).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::INVALID_PARAMS));
        let mismatch = call(
            METHOD_ASSISTANT_PRESENTATION,
            json!({"instance_id": "uia-2"}),
        );
        let reply = plain(dispatch_ports(&selected, ack.granted, mismatch).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::NOT_FOUND));
        let reply = plain(dispatch_ports(&selected, ack.granted, presentation()).await)?;
        let snapshot: AssistantPresentationSnapshot = ctx(
            serde_json::from_value(reply.result.ok_or("missing presentation")?),
            "presentation",
        )?;
        assert_eq!(snapshot.capabilities, vec![AssistantCapability::Discover]);
        assert!(snapshot.unread_count.is_none());
        assert_eq!(reader.calls.load(Ordering::Relaxed), 2);
        assert_eq!(session.calls(), vec!["hello"]);

        let history = || {
            call(
                METHOD_ASSISTANT_HISTORY,
                json!({
                    "instance_id": "uia-1", "config_revision": 1, "limit": 8,
                }),
            )
        };
        let reply = plain(dispatch_ports(&regular, ClientCaps::OBSERVE, history()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::METHOD_NOT_FOUND));
        let reply = plain(dispatch_ports(&selected, ack.granted, history()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));
        assert_eq!(reader.history_calls.load(Ordering::Relaxed), 0);

        let history_carrier =
            Ports::assistant_only(Arc::new(FakePort::new(false)?), reader.clone());
        let hello = call(
            METHOD_SESSION_HELLO,
            json!({
                "client_label": "fixture", "wire_minor": 1, "features": [ASSISTANT_HISTORY_FEATURE],
            }),
        );
        let reply = plain(dispatch_ports(&history_carrier, ClientCaps::NONE, hello).await)?;
        let ack: HelloAck = ctx(
            serde_json::from_value(reply.result.ok_or("missing hello")?),
            "hello",
        )?;
        assert_eq!(ack.features, vec![ASSISTANT_HISTORY_FEATURE]);
        let reply = plain(dispatch_ports(&history_carrier, ack.granted, presentation()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));
        let invalid = call(
            METHOD_ASSISTANT_HISTORY,
            json!({
                "instance_id": "uia-1", "config_revision": 1, "limit": 9,
            }),
        );
        let reply = plain(dispatch_ports(&history_carrier, ack.granted, invalid).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::INVALID_PARAMS));
        let mismatch = call(
            METHOD_ASSISTANT_HISTORY,
            json!({
                "instance_id": "uia-1", "config_revision": 2, "limit": 8,
            }),
        );
        let reply = plain(dispatch_ports(&history_carrier, ack.granted, mismatch).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::NOT_FOUND));
        let dispatched = dispatch_ports(&history_carrier, ack.granted, history()).await;
        assert!(
            matches!(dispatched, Dispatched::GuardedResponse { response, .. } if response.error.is_none())
        );
        assert_eq!(reader.history_calls.load(Ordering::Relaxed), 2);

        let status_request = AssistantSubmitStatusRequest {
            instance: reader.snapshot.instance.clone(),
            config_revision: NonZeroU64::MIN,
            request_id: "original-user-request".into(),
            historical: None,
        };
        let request_value = ctx(
            serde_json::to_value(&status_request),
            "encode receipt query",
        )?;
        let reply = plain(
            dispatch_ports(
                &regular,
                ClientCaps::OBSERVE,
                call(METHOD_ASSISTANT_SUBMIT_STATUS, request_value.clone()),
            )
            .await,
        )?;
        assert_eq!(error_code(&reply), Some(error_codes::METHOD_NOT_FOUND));
        let reply = plain(
            dispatch_ports(
                &history_carrier,
                ack.granted,
                call(METHOD_ASSISTANT_SUBMIT_STATUS, request_value.clone()),
            )
            .await,
        )?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));

        let receipt_carrier = Ports::assistant_with_carrier_gate(
            Arc::new(FakePort::new(false)?),
            reader.clone(),
            |_| {},
        );
        let hello = call(
            METHOD_SESSION_HELLO,
            json!({
                "client_label": "fixture", "wire_minor": 1, "features": [ASSISTANT_SUBMIT_STATUS_FEATURE],
            }),
        );
        let reply = plain(dispatch_ports(&receipt_carrier, ClientCaps::NONE, hello).await)?;
        let ack: HelloAck = ctx(
            serde_json::from_value(reply.result.ok_or("missing hello")?),
            "hello",
        )?;
        assert_eq!(ack.features, vec![ASSISTANT_SUBMIT_STATUS_FEATURE]);
        assert_eq!(ack.granted, ClientCaps::OBSERVE);
        let dispatched = dispatch_ports(
            &receipt_carrier,
            ack.granted,
            call(METHOD_ASSISTANT_SUBMIT_STATUS, request_value),
        )
        .await;
        let Dispatched::GuardedResponse { response, .. } = dispatched else {
            return Err("status reply must remain private".into());
        };
        let reply: AssistantSubmitStatusReply = ctx(
            serde_json::from_value(response.result.ok_or("missing status")?),
            "decode receipt reply",
        )?;
        assert_eq!(reply.request_id, status_request.request_id);
        assert!(matches!(
            reply.status,
            harw_protocol::uia::AssistantSubmitStatus::Unknown
        ));

        let activity_request = AssistantJobStatusRequest {
            instance: reader.snapshot.instance.clone(),
            config_revision: NonZeroU64::MIN,
            trigger_id: ctx(WorkId::try_from_str("trigger-one"), "trigger ID")?,
            work_id: ctx(WorkId::try_from_str("occurrence-one"), "work ID")?,
        };
        let activity_query = |request: &AssistantJobStatusRequest| -> TestResult<RequestEnvelope> {
            let value = ctx(serde_json::to_value(request), "encode activity query")?;
            Ok(call(METHOD_ASSISTANT_JOB_STATUS, value))
        };
        let reply = plain(
            dispatch_ports(
                &regular,
                ClientCaps::OBSERVE,
                activity_query(&activity_request)?,
            )
            .await,
        )?;
        assert_eq!(error_code(&reply), Some(error_codes::METHOD_NOT_FOUND));
        let reply = plain(
            dispatch_ports(
                &receipt_carrier,
                ack.granted,
                activity_query(&activity_request)?,
            )
            .await,
        )?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));

        let activity_carrier = Ports::assistant_with_carrier_gate(
            Arc::new(FakePort::new(false)?),
            reader.clone(),
            |_| {},
        );
        let hello = call(
            METHOD_SESSION_HELLO,
            json!({
                "client_label": "fixture", "wire_minor": 1, "features": [ASSISTANT_ACTIVITY_FEATURE],
            }),
        );
        let reply = plain(dispatch_ports(&activity_carrier, ClientCaps::NONE, hello).await)?;
        let ack: HelloAck = ctx(
            serde_json::from_value(reply.result.ok_or("missing hello")?),
            "hello",
        )?;
        assert_eq!(ack.features, vec![ASSISTANT_ACTIVITY_FEATURE]);
        assert_eq!(ack.granted, ClientCaps::OBSERVE);
        let mut wrong = activity_request.clone();
        wrong.config_revision = NonZeroU64::MIN
            .checked_add(1)
            .ok_or("missing next revision")?;
        let reply =
            plain(dispatch_ports(&activity_carrier, ack.granted, activity_query(&wrong)?).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::NOT_FOUND));
        let dispatched = dispatch_ports(
            &activity_carrier,
            ack.granted,
            activity_query(&activity_request)?,
        )
        .await;
        let Dispatched::GuardedResponse { response, .. } = dispatched else {
            return Err("activity reply must remain private".into());
        };
        let reply: AssistantJobStatusReply = ctx(
            serde_json::from_value(response.result.ok_or("missing activity reply")?),
            "decode activity reply",
        )?;
        ctx(
            reply.validate_for(&activity_request),
            "validate exact activity reply",
        )?;

        let work_request = AssistantWorkDriverStatusRequest {
            version: AssistantWorkDriverStatusRequest::VERSION,
            instance: reader.snapshot.instance.clone(),
            config_revision: reader.snapshot.config_revision,
            work_id: activity_request.work_id.clone(),
            admission: harw_types::ContentDigest::of(b"exact approved work"),
        };
        let work_call = || call(METHOD_ASSISTANT_WORK_DRIVER_STATUS, json!(work_request));
        let wrong_channel =
            plain(dispatch_ports(&regular, ClientCaps::OBSERVE, work_call()).await)?;
        assert_eq!(
            error_code(&wrong_channel),
            Some(error_codes::METHOD_NOT_FOUND)
        );
        let legacy =
            plain(dispatch_ports(&activity_carrier, ClientCaps::OBSERVE, work_call()).await)?;
        assert_eq!(error_code(&legacy), Some(error_codes::DENIED));
        let work_carrier = Ports::assistant_with_carrier_gate(
            Arc::new(FakePort::new(false)?),
            reader.clone(),
            |_| {},
        );
        let mixed_hello = call(
            METHOD_SESSION_HELLO,
            json!({
                "client_label": "fixture", "wire_minor": 1,
                "features": [ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE, ASSISTANT_SUBMIT_FEATURE],
            }),
        );
        let refused = plain(dispatch_ports(&work_carrier, ClientCaps::NONE, mixed_hello).await)?;
        assert_eq!(error_code(&refused), Some(error_codes::DENIED));
        let hello = call(
            METHOD_SESSION_HELLO,
            json!({
                "client_label": "fixture", "wire_minor": 1, "features": [ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE],
            }),
        );
        let reply = plain(dispatch_ports(&work_carrier, ClientCaps::NONE, hello).await)?;
        let ack: HelloAck = ctx(
            serde_json::from_value(reply.result.ok_or("missing WorkDriver hello")?),
            "WorkDriver hello",
        )?;
        assert_eq!(ack.features, vec![ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE]);
        assert_eq!(ack.granted, ClientCaps::OBSERVE);
        let bare = call(
            METHOD_ASSISTANT_WORK_DRIVER_STATUS,
            json!({"work_id": work_request.work_id}),
        );
        let bare = plain(dispatch_ports(&work_carrier, ack.granted, bare).await)?;
        assert_eq!(error_code(&bare), Some(error_codes::INVALID_PARAMS));
        let Dispatched::GuardedResponse { response, .. } =
            dispatch_ports(&work_carrier, ack.granted, work_call()).await
        else {
            return Err("WorkDriver activity reply must remain private".into());
        };
        let reply: AssistantWorkDriverStatusReply = ctx(
            serde_json::from_value(response.result.ok_or("missing WorkDriver reply")?),
            "decode WorkDriver reply",
        )?;
        ctx(
            reply.validate_for(&work_request),
            "validate exact WorkDriver reply",
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn assistant_submit_requires_armed_carrier_and_explicit_offer() -> TestResult {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        #[derive(Default)]
        struct Reader {
            armed: AtomicBool,
            calls: AtomicUsize,
        }

        impl AssistantPresentationPort for Reader {
            fn presentation(
                &self,
                _: AssistantInstanceId,
            ) -> PortFuture<'_, AssistantPresentationSnapshot> {
                Box::pin(async { Err(PortError::NotFound) })
            }

            fn history_available(&self) -> bool {
                true
            }

            fn submit_available(&self) -> bool {
                self.armed.load(Ordering::Acquire)
            }

            fn submit(
                &self,
                _: AssistantSubmitRequest,
            ) -> PortFuture<'_, AssistantSubmissionResponse> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Ok(AssistantSubmissionResponse::RefreshRequired) })
            }
        }

        let reader = Arc::new(Reader::default());
        let selected = || -> TestResult<Ports> {
            let current = reader.clone();
            Ok(Ports::assistant_with_carrier_gate(
                Arc::new(FakePort::new(false)?),
                reader.clone(),
                move |_| current.armed.store(true, Ordering::Release),
            ))
        };
        let hello = || {
            request(
                METHOD_SESSION_HELLO,
                json!({
                    "client_label": "fixture", "wire_minor": 1,
                    "features": [ASSISTANT_HISTORY_FEATURE, ASSISTANT_SUBMIT_FEATURE],
                    "requested_caps": ASSISTANT_SUBMIT_CAPS,
                }),
            )
        };
        let submit = || {
            request(
                METHOD_ASSISTANT_SUBMIT,
                json!({
                    "instance_id": "uia-1", "config_revision": 2, "request_id": "request-1",
                    "proof": harw_types::ContentDigest::of(b"opaque proof"), "text": "hello",
                }),
            )
        };

        let read_only = selected()?;
        let reply = plain(dispatch_ports(&read_only, ClientCaps::NONE, hello()).await)?;
        let ack: HelloAck = ctx(
            serde_json::from_value(reply.result.ok_or("missing hello")?),
            "hello",
        )?;
        assert_eq!(ack.features, vec![ASSISTANT_HISTORY_FEATURE]);
        assert_eq!(ack.granted, ClientCaps::OBSERVE);
        let reply = plain(dispatch_ports(&read_only, ack.granted, submit()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));
        assert_eq!(reader.calls.load(Ordering::Relaxed), 0);

        let interactive = selected()?;
        interactive.carrier_binder().ok_or("missing binder")?(Arc::new(|write| write()));
        let reply = plain(dispatch_ports(&interactive, ClientCaps::NONE, hello()).await)?;
        let ack: HelloAck = ctx(
            serde_json::from_value(reply.result.ok_or("missing hello")?),
            "hello",
        )?;
        assert_eq!(ack.granted, ASSISTANT_SUBMIT_CAPS);
        assert_eq!(
            ack.features,
            vec![ASSISTANT_HISTORY_FEATURE, ASSISTANT_SUBMIT_FEATURE]
        );
        let reply = plain(dispatch_ports(&interactive, ack.granted, submit()).await)?;
        let result: AssistantSubmitReply = ctx(
            serde_json::from_value(reply.result.ok_or("missing outcome")?),
            "submit",
        )?;
        assert_eq!(result.request_id, "request-1");
        assert!(matches!(
            result.outcome,
            AssistantSubmitOutcome::RefreshRequired
        ));
        assert_eq!(reader.calls.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn assistant_cancel_alone_runs_beside_a_pending_submit() -> TestResult {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::Notify;

        #[derive(Default)]
        struct Reader {
            armed: AtomicBool,
            started: Notify,
            stop: Notify,
        }

        impl AssistantPresentationPort for Reader {
            fn presentation(
                &self,
                _: AssistantInstanceId,
            ) -> PortFuture<'_, AssistantPresentationSnapshot> {
                Box::pin(async { Err(PortError::NotFound) })
            }

            fn history_available(&self) -> bool {
                true
            }

            fn submit_available(&self) -> bool {
                self.armed.load(Ordering::Acquire)
            }

            fn submit(
                &self,
                _: AssistantSubmitRequest,
            ) -> PortFuture<'_, AssistantSubmissionResponse> {
                Box::pin(async {
                    self.started.notify_one();
                    self.stop.notified().await;
                    Ok(AssistantSubmissionResponse::RefreshRequired)
                })
            }

            fn submit_cancel_available(&self) -> bool {
                true
            }

            fn submit_cancel(
                &self,
                request: AssistantSubmitCancelRequest,
            ) -> PortFuture<'_, AssistantSubmitCancelReply> {
                Box::pin(async move {
                    self.stop.notify_one();
                    Ok(AssistantSubmitCancelReply {
                        request_id: request.request_id,
                        stopped: true,
                    })
                })
            }
        }

        let reader = Arc::new(Reader::default());
        let visit = || -> TestResult<Ports> {
            Ok(Ports::assistant_with_carrier_gate(
                Arc::new(FakePort::new(false)?),
                reader.clone(),
                |_| {},
            ))
        };
        let hello = |features: &[&str]| {
            request(
                METHOD_SESSION_HELLO,
                json!({
                    "client_label": "fixture", "wire_minor": 1, "features": features,
                    "requested_caps": ASSISTANT_SUBMIT_CAPS,
                }),
            )
        };
        let submit = || {
            request(
                METHOD_ASSISTANT_SUBMIT,
                json!({
                    "instance_id": "uia-1", "config_revision": 2, "request_id": "request-1",
                    "proof": harw_types::ContentDigest::of(b"opaque proof"), "text": "hello",
                }),
            )
        };
        let cancel = |request_id: &str| {
            request(
                METHOD_ASSISTANT_SUBMIT_CANCEL,
                json!({"instance_id": "uia-1", "config_revision": 2, "request_id": request_id}),
            )
        };
        let greet = async |ports: &Ports, features: &[&str]| -> TestResult<HelloAck> {
            let reply = plain(dispatch_ports(ports, ClientCaps::NONE, hello(features)).await)?;
            ctx(
                serde_json::from_value(reply.result.ok_or("missing hello")?),
                "hello",
            )
        };

        // Without a granted submit the cancel is never acknowledged.
        let unarmed = visit()?;
        let ack = greet(
            &unarmed,
            &[
                ASSISTANT_SUBMIT_CANCEL_FEATURE,
                ASSISTANT_HISTORY_FEATURE,
                ASSISTANT_SUBMIT_FEATURE,
            ],
        )
        .await?;
        assert_eq!(ack.features, vec![ASSISTANT_HISTORY_FEATURE]);
        reader.armed.store(true, Ordering::Release);

        // A client that does not offer it gets the unchanged acknowledgement.
        let older = visit()?;
        let ack = greet(
            &older,
            &[ASSISTANT_HISTORY_FEATURE, ASSISTANT_SUBMIT_FEATURE],
        )
        .await?;
        assert_eq!(
            ack.features,
            vec![ASSISTANT_HISTORY_FEATURE, ASSISTANT_SUBMIT_FEATURE]
        );
        let reply = plain(dispatch_ports(&older, ack.granted, cancel("request-1")).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));

        let ports = visit()?;
        let ack = greet(
            &ports,
            &[
                ASSISTANT_SUBMIT_CANCEL_FEATURE,
                ASSISTANT_HISTORY_FEATURE,
                ASSISTANT_SUBMIT_FEATURE,
            ],
        )
        .await?;
        assert_eq!(
            ack.features,
            vec![
                ASSISTANT_HISTORY_FEATURE,
                ASSISTANT_SUBMIT_FEATURE,
                ASSISTANT_SUBMIT_CANCEL_FEATURE,
            ]
        );
        let pending = dispatch_ports(&ports, ack.granted, submit());
        tokio::pin!(pending);
        tokio::select! {
            _ = &mut pending => return Err("submit must stay pending".into()),
            () = reader.started.notified() => {}
        }
        let history = request(
            METHOD_ASSISTANT_HISTORY,
            json!({"instance_id": "uia-1", "config_revision": 2, "limit": 8}),
        );
        for refused in [submit(), history] {
            let reply = plain(dispatch_ports(&ports, ack.granted, refused).await)?;
            assert_eq!(error_code(&reply), Some(error_codes::BUSY));
        }
        let private = "private selector";
        let reply = plain(dispatch_ports(&ports, ack.granted, cancel(private)).await)?;
        let error = reply.error.ok_or("invalid cancel must be refused")?;
        assert_eq!(error.code, error_codes::INVALID_PARAMS);
        assert!(!error.message.contains(private));

        let reply = plain(dispatch_ports(&ports, ack.granted, cancel("request-1")).await)?;
        let reply: AssistantSubmitCancelReply = ctx(
            serde_json::from_value(reply.result.ok_or("missing cancel reply")?),
            "cancel",
        )?;
        assert!(reply.stopped && reply.request_id == "request-1");
        let reply = plain(pending.await)?;
        let reply: AssistantSubmitReply = ctx(
            serde_json::from_value(reply.result.ok_or("missing outcome")?),
            "submit",
        )?;
        assert!(matches!(
            reply.outcome,
            AssistantSubmitOutcome::RefreshRequired
        ));
        Ok(())
    }

    /// Every operation of the second conversation version, the live view and
    /// one review kind. A waiting call ends only through `stop`.
    #[derive(Default)]
    struct ConversationReader {
        gone: std::sync::atomic::AtomicBool,
        calls: std::sync::atomic::AtomicUsize,
        outcome: Mutex<Option<harw_protocol::uia::AssistantSubmitV2Outcome>>,
        unguarded: std::sync::atomic::AtomicBool,
        started: tokio::sync::Notify,
        stop: tokio::sync::Notify,
    }

    impl ConversationReader {
        fn mounted(&self) -> bool {
            !self.gone.load(std::sync::atomic::Ordering::Acquire)
        }

        fn called(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::Acquire)
        }

        fn count(&self) {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    fn assistant_instance() -> Value {
        json!({
            "key": {
                "scope": {"issuer": "hub", "issuer_key_fingerprint": vec![1u8; 32],
                          "tenant": "tenant", "user_id": "member"},
                "instance_id": "uia-1"
            },
            "coordinator": {"node": "host", "key_fingerprint": vec![2u8; 32], "epoch": 1}
        })
    }

    fn decoded_fixture<T: DeserializeOwned>(value: Value) -> Result<PrivateResponse<T>, PortError> {
        Ok(PrivateResponse {
            value: serde_json::from_value(value)
                .map_err(|error| PortError::Protocol(error.to_string()))?,
            guard: PrivateResponseGuard::new(|transmit| transmit()),
        })
    }

    impl AssistantPresentationPort for ConversationReader {
        fn presentation(
            &self,
            _: AssistantInstanceId,
        ) -> PortFuture<'_, AssistantPresentationSnapshot> {
            Box::pin(async { Err(PortError::NotFound) })
        }

        fn history_available(&self) -> bool {
            true
        }

        fn submit_available(&self) -> bool {
            true
        }

        fn submit_cancel_available(&self) -> bool {
            true
        }

        fn submit_cancel(
            &self,
            request: AssistantSubmitCancelRequest,
        ) -> PortFuture<'_, AssistantSubmitCancelReply> {
            Box::pin(async move {
                self.stop.notify_one();
                Ok(AssistantSubmitCancelReply {
                    request_id: request.request_id,
                    stopped: true,
                })
            })
        }

        fn history_v2_available(&self) -> bool {
            self.mounted()
        }

        fn submit_v2_available(&self) -> bool {
            self.mounted()
        }

        fn submit_v2(
            &self,
            _: harw_protocol::uia::AssistantSubmitV2Request,
        ) -> PortFuture<'_, AssistantSubmissionV2Response> {
            Box::pin(async {
                self.count();
                let outcome = self.outcome.lock().map_err(|_| PortError::NotFound)?.take();
                let outcome = match outcome {
                    Some(outcome) => outcome,
                    None => {
                        self.started.notify_one();
                        self.stop.notified().await;
                        harw_protocol::uia::AssistantSubmitV2Outcome::Stopped { user_message: None }
                    }
                };
                let guarded = !self.unguarded.load(std::sync::atomic::Ordering::Acquire);
                Ok(AssistantSubmissionV2Response {
                    outcome,
                    guard: guarded.then(|| PrivateResponseGuard::new(|transmit| transmit())),
                })
            })
        }

        fn attachment_put_available(&self) -> bool {
            self.mounted()
        }

        fn attachment_read_available(&self) -> bool {
            self.mounted()
        }

        fn attachment_capability_available(&self) -> bool {
            self.mounted()
        }

        fn turn_live_available(&self) -> bool {
            self.mounted()
        }

        fn turn_live(
            &self,
            request: harw_protocol::uia::AssistantLiveRequest,
        ) -> PortFuture<'_, PrivateResponse<harw_protocol::uia::AssistantLiveReply>> {
            use harw_protocol::uia::AssistantLiveAction as Action;
            Box::pin(async move {
                self.count();
                let result = match request.action {
                    Action::Next { .. } => {
                        self.started.notify_one();
                        self.stop.notified().await;
                        json!({
                            "kind": "frames",
                            "cursor": {
                                "stream": harw_types::ContentDigest::of(b"stream"), "sequence": 1,
                            },
                            "events": [{"sequence": 1, "frame": {"kind": "snapshot"}}],
                        })
                    }
                    Action::Stop { request_id } => {
                        self.stop.notify_one();
                        json!({
                            "kind": "stop", "request_id": request_id,
                            "outcome": {"status": "stopped_before_commit"},
                        })
                    }
                    Action::Queue | Action::Withdraw { .. } => return Err(PortError::NotFound),
                };
                decoded_fixture(json!({
                    "instance": assistant_instance(), "config_revision": 2, "result": result,
                }))
            })
        }

        fn capabilities_available(&self) -> bool {
            self.mounted()
        }

        fn capabilities(
            &self,
            request: harw_protocol::uia::AssistantCapabilitiesRequest,
        ) -> PortFuture<'_, PrivateResponse<harw_protocol::uia::AssistantCapabilitiesReply>>
        {
            Box::pin(async move {
                self.count();
                decoded_fixture(json!({
                    "instance": request.instance, "definition": request.definition,
                    "config_revision": request.config_revision,
                    "grant_revision": request.grant_revision,
                    "checked_at": "2026-01-02T10:00:00Z", "expires_at": "2026-01-02T10:01:30Z",
                    "result": {
                        "kind": "view", "surface": "work", "rows": [],
                        "inventory": harw_types::ContentDigest::of(b"inventory"),
                    },
                }))
            })
        }
    }

    fn conversation_ports(reader: &Arc<ConversationReader>) -> TestResult<Ports> {
        Ok(Ports::assistant_with_carrier_gate(
            Arc::new(FakePort::new(false)?),
            reader.clone(),
            |_| {},
        ))
    }

    async fn conversation_hello(
        ports: &Ports,
        features: &[&str],
        caps: ClientCaps,
    ) -> TestResult<ResponseEnvelope> {
        let hello = request(
            METHOD_SESSION_HELLO,
            json!({
                "client_label": "fixture", "wire_minor": 1, "features": features,
                "requested_caps": caps,
            }),
        );
        plain(dispatch_ports(ports, ClientCaps::NONE, hello).await)
    }

    fn acknowledged(response: ResponseEnvelope) -> TestResult<Vec<String>> {
        let ack: HelloAck = ctx(
            serde_json::from_value(response.result.ok_or("missing hello")?),
            "hello",
        )?;
        Ok(ack.features)
    }

    fn released(dispatched: Dispatched) -> TestResult<Value> {
        match dispatched {
            Dispatched::GuardedResponse { response, .. } => response
                .result
                .ok_or_else(|| "missing guarded result".into()),
            _ => Err("expected a guarded reply".into()),
        }
    }

    #[tokio::test]
    async fn second_conversation_version_extends_the_exact_acknowledgement() -> TestResult {
        let reader = Arc::new(ConversationReader::default());
        let offer = [
            ASSISTANT_SUBMIT_CANCEL_FEATURE,
            ASSISTANT_ATTACHMENT_CAPABILITY_FEATURE,
            ASSISTANT_ATTACHMENT_READ_FEATURE,
            ASSISTANT_ATTACHMENT_PUT_FEATURE,
            ASSISTANT_SUBMIT_V2_FEATURE,
            ASSISTANT_HISTORY_V2_FEATURE,
            ASSISTANT_SUBMIT_FEATURE,
            ASSISTANT_HISTORY_FEATURE,
        ];
        let first = [
            ASSISTANT_HISTORY_FEATURE,
            ASSISTANT_SUBMIT_FEATURE,
            ASSISTANT_SUBMIT_CANCEL_FEATURE,
        ];

        // An older client sees no trace of the second version.
        let ports = conversation_ports(&reader)?;
        let reply = conversation_hello(&ports, &first, ASSISTANT_SUBMIT_CAPS).await?;
        assert_eq!(acknowledged(reply)?, first);

        let ports = conversation_ports(&reader)?;
        let reply = conversation_hello(&ports, &offer, ASSISTANT_SUBMIT_CAPS).await?;
        assert_eq!(
            acknowledged(reply)?,
            [
                ASSISTANT_HISTORY_FEATURE,
                ASSISTANT_SUBMIT_FEATURE,
                ASSISTANT_HISTORY_V2_FEATURE,
                ASSISTANT_SUBMIT_V2_FEATURE,
                ASSISTANT_ATTACHMENT_PUT_FEATURE,
                ASSISTANT_ATTACHMENT_READ_FEATURE,
                ASSISTANT_ATTACHMENT_CAPABILITY_FEATURE,
                ASSISTANT_SUBMIT_CANCEL_FEATURE,
            ]
        );

        // Watching alone never negotiates anything that sends.
        let ports = conversation_ports(&reader)?;
        let reply = conversation_hello(&ports, &offer, ClientCaps::OBSERVE).await?;
        assert_eq!(
            acknowledged(reply)?,
            [
                ASSISTANT_HISTORY_FEATURE,
                ASSISTANT_HISTORY_V2_FEATURE,
                ASSISTANT_ATTACHMENT_READ_FEATURE,
            ]
        );

        // A host without the second version leaves its parts unanswered.
        reader
            .gone
            .store(true, std::sync::atomic::Ordering::Release);
        let ports = conversation_ports(&reader)?;
        let reply = conversation_hello(&ports, &offer, ASSISTANT_SUBMIT_CAPS).await?;
        assert_eq!(acknowledged(reply)?, first);
        let ports = conversation_ports(&reader)?;
        let reply = conversation_hello(
            &ports,
            &[ASSISTANT_ATTACHMENT_PUT_FEATURE],
            ASSISTANT_SUBMIT_CAPS,
        )
        .await?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));
        Ok(())
    }

    #[tokio::test]
    async fn live_stop_passes_a_waiting_poll_and_needs_the_send_right() -> TestResult {
        let reader = Arc::new(ConversationReader::default());
        let live = |action: Value| {
            request(
                harw_protocol::methods::METHOD_ASSISTANT_TURN_LIVE,
                json!({"instance_id": "uia-1", "config_revision": 2, "action": action}),
            )
        };
        let next = || live(json!({"kind": "next", "wait_ms": 1000}));
        let stop = || live(json!({"kind": "stop", "request_id": "request-1"}));
        let feature = harw_protocol::channel::ASSISTANT_TURN_LIVE_FEATURE;

        // The live view never shares a visit.
        let mixed = conversation_ports(&reader)?;
        let reply = conversation_hello(
            &mixed,
            &[ASSISTANT_HISTORY_FEATURE, feature],
            ASSISTANT_SUBMIT_CAPS,
        )
        .await?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));

        let watching = conversation_ports(&reader)?;
        let reply = conversation_hello(&watching, &[feature], ClientCaps::OBSERVE).await?;
        assert_eq!(acknowledged(reply)?, [feature]);
        let reply = plain(dispatch_ports(&watching, ClientCaps::OBSERVE, stop()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));
        assert_eq!(reader.called(), 0);

        let ports = conversation_ports(&reader)?;
        let reply = conversation_hello(&ports, &[feature], ASSISTANT_SUBMIT_CAPS).await?;
        assert_eq!(acknowledged(reply)?, [feature]);
        let pending = dispatch_ports(&ports, ASSISTANT_SUBMIT_CAPS, next());
        tokio::pin!(pending);
        tokio::select! {
            _ = &mut pending => return Err("the poll must stay pending".into()),
            () = reader.started.notified() => {}
        }
        // Neither a second poll nor an unreadable action passes the first one.
        for waiting in [next(), live(json!({"request_id": "request-1"}))] {
            let reply = plain(dispatch_ports(&ports, ASSISTANT_SUBMIT_CAPS, waiting).await)?;
            assert_eq!(error_code(&reply), Some(error_codes::BUSY));
        }
        let reply = released(dispatch_ports(&ports, ASSISTANT_SUBMIT_CAPS, stop()).await)?;
        assert_eq!(
            reply["result"]["outcome"]["status"],
            "stopped_before_commit"
        );
        let reply = released(pending.await)?;
        assert_eq!(reply["result"]["kind"], "frames");
        assert_eq!(reader.called(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn submit_v2_can_be_stopped_and_reports_doubt_as_refresh() -> TestResult {
        use harw_protocol::uia::AssistantSubmitV2Outcome as Outcome;
        use std::sync::atomic::Ordering;

        let reader = Arc::new(ConversationReader::default());
        let ports = conversation_ports(&reader)?;
        conversation_hello(
            &ports,
            &[
                ASSISTANT_HISTORY_V2_FEATURE,
                ASSISTANT_SUBMIT_V2_FEATURE,
                ASSISTANT_SUBMIT_CANCEL_FEATURE,
            ],
            ASSISTANT_SUBMIT_CAPS,
        )
        .await?;
        let submit = || {
            request(
                harw_protocol::methods::METHOD_ASSISTANT_SUBMIT_V2,
                json!({
                    "instance_id": "uia-1", "config_revision": 2, "request_id": "request-1",
                    "proof": harw_types::ContentDigest::of(b"opaque proof"), "text": "hello",
                    "thread_id": "thread-1",
                }),
            )
        };
        let pending = dispatch_ports(&ports, ASSISTANT_SUBMIT_CAPS, submit());
        tokio::pin!(pending);
        tokio::select! {
            _ = &mut pending => return Err("submit must stay pending".into()),
            () = reader.started.notified() => {}
        }
        let reply = plain(dispatch_ports(&ports, ASSISTANT_SUBMIT_CAPS, submit()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::BUSY));
        let cancel = request(
            METHOD_ASSISTANT_SUBMIT_CANCEL,
            json!({"instance_id": "uia-1", "config_revision": 2, "request_id": "request-1"}),
        );
        let reply = plain(dispatch_ports(&ports, ASSISTANT_SUBMIT_CAPS, cancel).await)?;
        assert!(reply.error.is_none());
        let reply = released(pending.await)?;
        assert_eq!(reply["outcome"]["status"], "stopped");
        assert_eq!(reply["thread_id"], "thread-1");
        assert_eq!(reader.called(), 1);

        // Not queued, so the first outcome contradicts the request. The second
        // one is plausible but nothing may release it.
        for (outcome, unguarded) in [
            (Outcome::QueueFull, false),
            (Outcome::Stopped { user_message: None }, true),
        ] {
            *ctx(reader.outcome.lock(), "outcome")? = Some(outcome);
            reader.unguarded.store(unguarded, Ordering::Release);
            let before = reader.called();
            let reply = plain(dispatch_ports(&ports, ASSISTANT_SUBMIT_CAPS, submit()).await)?;
            let reply = reply.result.ok_or("missing outcome")?;
            assert_eq!(reply["outcome"]["status"], "refresh_required");
            assert_eq!(reply["request_id"], "request-1");
            assert_eq!(reader.called(), before + 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_review_kind_reaches_its_provider_exactly_once() -> TestResult {
        let reader = Arc::new(ConversationReader::default());
        let feature = harw_protocol::channel::ASSISTANT_CAPABILITIES_FEATURE;
        let review = || {
            request(
                harw_protocol::methods::METHOD_ASSISTANT_CAPABILITIES,
                json!({
                    "instance": assistant_instance(),
                    "definition": {
                        "id": "personal", "revision": 1,
                        "digest": harw_types::ContentDigest::of(b"definition"),
                    },
                    "config_revision": 2, "grant_revision": 1,
                    "action": {"kind": "inspect", "surface": "work", "offset": 0},
                }),
            )
        };
        let ports = conversation_ports(&reader)?;
        let reply = conversation_hello(&ports, &[feature], ASSISTANT_SUBMIT_CAPS).await?;
        assert_eq!(acknowledged(reply)?, [feature]);
        let reply = released(dispatch_ports(&ports, ASSISTANT_SUBMIT_CAPS, review()).await)?;
        assert_eq!(reply["result"]["kind"], "view");
        let reply = plain(dispatch_ports(&ports, ASSISTANT_SUBMIT_CAPS, review()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));
        assert_eq!(reader.called(), 1);

        // The provider may leave between hello and the one request.
        let ports = conversation_ports(&reader)?;
        conversation_hello(&ports, &[feature], ASSISTANT_SUBMIT_CAPS).await?;
        reader
            .gone
            .store(true, std::sync::atomic::Ordering::Release);
        let reply = plain(dispatch_ports(&ports, ASSISTANT_SUBMIT_CAPS, review()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));
        assert_eq!(reader.called(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn cloud_assistant_cancel_decodes_strictly() -> TestResult {
        let port = FakePort::new(false)?;
        let method = harw_protocol::methods::METHOD_CLOUD_ASSISTANT_CANCEL;
        for invalid in [
            json!({"client_message_id": "private-id"}),
            json!({"client_message_id": "private-id", "shared": false, "account": "other"}),
        ] {
            let reply = plain(dispatch(&port, request(method, invalid)).await)?;
            let error = reply.error.ok_or("invalid cancel must be refused")?;
            assert_eq!(error.code, error_codes::INVALID_PARAMS);
            assert_eq!(error.message, "invalid Cloud Assistant cancel request");
        }
        assert!(port.calls().is_empty());
        let params = json!({"client_message_id": "message-1", "shared": true});
        let reply = plain(dispatch(&port, request(method, params)).await)?;
        assert_eq!(reply.result, Some(json!(true)));
        assert_eq!(port.calls(), vec!["cloud_assistant_cancel"]);
        Ok(())
    }

    #[tokio::test]
    async fn unknown_method_is_method_not_found() -> TestResult {
        let port = FakePort::new(false)?;
        let response = plain(dispatch(&port, request("session.exec", json!({}))).await)?;
        assert_eq!(error_code(&response), Some(error_codes::METHOD_NOT_FOUND));
        assert_eq!(response.id, "r-1");
        assert!(port.calls().is_empty());
        Ok(())
    }

    /// The Files channel admits the name for binary frames only.
    #[tokio::test]
    async fn a_json_request_for_a_sealed_file_frame_is_method_not_found() -> TestResult {
        let port = FakePort::new(false)?;
        let method = harw_protocol::methods::METHOD_CLOUD_FILES_FRAME;
        for params in [json!({}), json!(null), json!([1, 2, 3])] {
            let response = plain(dispatch(&port, request(method, params)).await)?;
            assert_eq!(error_code(&response), Some(error_codes::METHOD_NOT_FOUND));
        }
        assert!(port.calls().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn bad_params_are_invalid_params_and_never_reach_the_port() -> TestResult {
        let port = FakePort::new(false)?;
        let cases = [
            (METHOD_SESSION_HELLO, json!({ "client_label": 3 })),
            (METHOD_SESSION_ATTACH, json!({})),
            (METHOD_SESSION_DETACH, json!(null)),
            (
                METHOD_APPROVAL_RESP,
                json!({ "request_id": "a-1", "decision": "approved", "actor": "uid:0" }),
            ),
            (METHOD_SESSION_LIST, json!({ "tenant": "other" })),
        ];
        for (method, params) in cases {
            let response = plain(dispatch(&port, request(method, params)).await)?;
            assert_eq!(
                error_code(&response),
                Some(error_codes::INVALID_PARAMS),
                "{method}"
            );
        }
        assert!(port.calls().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn hello_round_trips_through_the_port() -> TestResult {
        let port = FakePort::new(false)?;
        let params = json!({ "client_label": "cli", "wire_minor": 1, "features": ["compact"] });
        let response = plain(dispatch(&port, request(METHOD_SESSION_HELLO, params)).await)?;
        assert!(response.error.is_none());
        let result = response.result.ok_or("missing result")?;
        let ack: HelloAck = ctx(serde_json::from_value(result), "decode ack")?;
        assert_eq!(ack.wire_minor, 1);
        assert_eq!(ack.features, vec!["compact".to_owned()]);
        assert_eq!(ack.granted, ClientCaps::OBSERVE);
        assert_eq!(port.calls(), vec!["hello"]);
        Ok(())
    }

    #[tokio::test]
    async fn attach_returns_attached_with_the_session_id() -> TestResult {
        let port = FakePort::new(false)?;
        let params = json!({ "session_id": "s-1" });
        match dispatch(&port, request(METHOD_SESSION_ATTACH, params)).await {
            Dispatched::Attached {
                response,
                session_id,
                mut source,
            } => {
                assert_eq!(session_id.as_str(), "s-1");
                let result = response.result.ok_or("missing result")?;
                let ack: AttachAck = ctx(serde_json::from_value(result), "decode ack")?;
                assert_eq!(ack.session.session_id.as_str(), "s-1");
                assert!(ctx(source.next().await, "source")?.is_none());
            }
            Dispatched::Response(response) => {
                return Err(format!("unexpected response {response:?}"));
            }
            Dispatched::Detached { .. } => return Err("unexpected Detached".into()),
            Dispatched::FileChunk(_) => return Err("unexpected file chunk".into()),
            Dispatched::GuardedResponse { .. } => return Err("unexpected guarded response".into()),
        }
        assert_eq!(port.calls(), vec!["attach"]);
        Ok(())
    }

    #[tokio::test]
    async fn detach_returns_detached_with_a_null_result() -> TestResult {
        let port = FakePort::new(false)?;
        let params = json!({ "session_id": "s-1" });
        match dispatch(&port, request(METHOD_SESSION_DETACH, params)).await {
            Dispatched::Detached {
                response,
                session_id,
            } => {
                assert_eq!(session_id.as_str(), "s-1");
                assert!(response.error.is_none());
                assert_eq!(response.result, Some(Value::Null));
            }
            Dispatched::Response(response) => {
                return Err(format!("unexpected response {response:?}"));
            }
            Dispatched::Attached { .. } => return Err("unexpected Attached".into()),
            Dispatched::FileChunk(_) => return Err("unexpected file chunk".into()),
            Dispatched::GuardedResponse { .. } => return Err("unexpected guarded response".into()),
        }
        assert_eq!(port.calls(), vec!["detach"]);
        Ok(())
    }

    #[tokio::test]
    async fn port_denied_maps_to_the_denied_code() -> TestResult {
        let port = FakePort::new(true)?;
        let attach = dispatch(
            &port,
            request(METHOD_SESSION_ATTACH, json!({ "session_id": "s-1" })),
        )
        .await;
        let response = plain(attach)?;
        assert_eq!(error_code(&response), Some(error_codes::DENIED));
        let detach = dispatch(
            &port,
            request(METHOD_SESSION_DETACH, json!({ "session_id": "s-1" })),
        )
        .await;
        let response = plain(detach)?;
        assert_eq!(error_code(&response), Some(error_codes::DENIED));
        let close = dispatch(
            &port,
            request(METHOD_SESSION_CLOSE, json!({ "session_id": "s-1" })),
        )
        .await;
        let response = plain(close)?;
        assert_eq!(error_code(&response), Some(error_codes::DENIED));
        assert_eq!(port.calls(), vec!["attach", "detach", "close"]);
        Ok(())
    }

    #[tokio::test]
    async fn list_accepts_null_and_empty_params() -> TestResult {
        let port = FakePort::new(false)?;
        for params in [Value::Null, json!({})] {
            let response = plain(dispatch(&port, request(METHOD_SESSION_LIST, params)).await)?;
            let result = response.result.ok_or("missing result")?;
            let list: ListResult = ctx(serde_json::from_value(result), "decode list")?;
            assert_eq!(list.sessions.len(), 1);
        }
        assert_eq!(port.calls(), vec!["list", "list"]);
        Ok(())
    }

    #[tokio::test]
    async fn unit_results_encode_as_null() -> TestResult {
        let port = FakePort::new(false)?;
        let params = json!({ "session_id": "s-1", "model": "m" });
        let response = plain(dispatch(&port, request(METHOD_SESSION_SET_MODEL, params)).await)?;
        assert!(response.error.is_none());
        assert_eq!(response.result, Some(Value::Null));
        assert_eq!(port.calls(), vec!["set_model"]);
        Ok(())
    }

    fn call_params() -> Value {
        json!({
            "session_id": "s-1",
            "turn_id": "t-1",
            "call_id": "c-1",
            "tool_name": "fs.read",
            "arguments": {"path": "a"}
        })
    }

    fn r18(port: FakePort) -> (Arc<FakePort>, Ports) {
        let port = Arc::new(port);
        let ports = Ports::all(Arc::clone(&port));
        (port, ports)
    }

    #[test]
    fn r18_methods_map_to_their_caps() {
        assert_eq!(required_cap(METHOD_TOOL_CALL), Some(RequiredCap::ToolCall));
        assert_eq!(
            required_cap(METHOD_GATEWAY_STATUS),
            Some(RequiredCap::GatewayRead)
        );
        assert_eq!(
            required_cap(METHOD_GATEWAY_DRAIN),
            Some(RequiredCap::GatewayAdmin)
        );
        assert_eq!(required_cap(METHOD_SESSION_LIST), None);
        assert_eq!(required_cap("tool.exec"), None);
    }

    /// TG-11: an identity field in `tool.call` params is a decode error and
    /// never reaches the port; an unknown `tool.*` name is `METHOD_NOT_FOUND`.
    #[tokio::test]
    async fn tool_call_with_identity_field_never_reaches_the_port() -> TestResult {
        let (port, ports) = r18(FakePort::new(false)?);
        let mut params = call_params();
        params["principal"] = json!("agent:uia");
        let response = plain(
            dispatch_ports(
                &ports,
                ClientCaps::TOOL_CALL,
                request(METHOD_TOOL_CALL, params),
            )
            .await,
        )?;
        assert_eq!(error_code(&response), Some(error_codes::INVALID_PARAMS));
        let unknown = plain(
            dispatch_ports(
                &ports,
                ClientCaps::TOOL_CALL,
                request("tool.exec", json!({})),
            )
            .await,
        )?;
        assert_eq!(error_code(&unknown), Some(error_codes::METHOD_NOT_FOUND));
        assert!(port.calls().is_empty());
        let ok = plain(
            dispatch_ports(
                &ports,
                ClientCaps::TOOL_CALL,
                request(METHOD_TOOL_CALL, call_params()),
            )
            .await,
        )?;
        assert!(ok.error.is_none(), "{ok:?}");
        let frame: ToolCallResultFrame = ctx(
            serde_json::from_value(ok.result.ok_or("missing result")?),
            "frame",
        )?;
        assert_eq!(frame.placement, ToolPlacement::Gateway { node: None });
        assert_eq!(port.calls(), vec!["call_tool"]);
        Ok(())
    }

    /// TG-12: `gateway.*` reads need `gateway_read`, mutations
    /// `gateway_admin`, `tool.*` needs `tool_call`; the gate answers
    /// `DENIED` without calling the port.
    #[tokio::test]
    async fn r18_caps_are_gated_before_the_port() -> TestResult {
        let (port, ports) = r18(FakePort::new(false)?);
        let operate = ClientCaps::OPERATE;
        for (method, params) in [
            (METHOD_GATEWAY_STATUS, Value::Null),
            (METHOD_GATEWAY_DRAIN, json!({"retry_after_ms": 10})),
            (METHOD_TOOL_LIST, json!({"session_id": "s-1"})),
        ] {
            let response = plain(dispatch_ports(&ports, operate, request(method, params)).await)?;
            assert_eq!(error_code(&response), Some(error_codes::DENIED), "{method}");
        }
        let read_only = ClientCaps::GATEWAY_READ;
        let drain = plain(
            dispatch_ports(
                &ports,
                read_only,
                request(METHOD_GATEWAY_DRAIN, json!({"retry_after_ms": 10})),
            )
            .await,
        )?;
        assert_eq!(error_code(&drain), Some(error_codes::DENIED));
        assert!(port.calls().is_empty());

        let status = plain(
            dispatch_ports(&ports, read_only, request(METHOD_GATEWAY_STATUS, json!({}))).await,
        )?;
        assert!(status.error.is_none(), "{status:?}");
        let admin = ClientCaps::GATEWAY_ADMIN;
        let drained = plain(
            dispatch_ports(
                &ports,
                admin,
                request(METHOD_GATEWAY_DRAIN, json!({"retry_after_ms": 10})),
            )
            .await,
        )?;
        assert!(drained.error.is_none(), "{drained:?}");
        let sessions = plain(
            dispatch_ports(
                &ports,
                admin,
                request(METHOD_GATEWAY_SESSIONS_LIST, Value::Null),
            )
            .await,
        )?;
        let listed: Vec<SessionSummary> = ctx(
            serde_json::from_value(sessions.result.ok_or("missing result")?),
            "sessions",
        )?;
        assert_eq!(listed.len(), 1);
        assert_eq!(port.calls(), vec!["status", "drain", "sessions"]);
        Ok(())
    }

    #[tokio::test]
    async fn gateway_params_are_strict() -> TestResult {
        let (port, ports) = r18(FakePort::new(false)?);
        let admin = ClientCaps::GATEWAY_ADMIN;
        for (method, params) in [
            (METHOD_GATEWAY_STATUS, json!({"tenant": "t"})),
            (
                METHOD_GATEWAY_TOOLS_GRANT,
                json!({"agent": "a", "tools": [], "role": "user-interface"}),
            ),
            (
                METHOD_GATEWAY_CONNECTIONS_REVOKE,
                json!({"connection": 1, "reason": "r", "actor": "uid:0"}),
            ),
        ] {
            let response = plain(dispatch_ports(&ports, admin, request(method, params)).await)?;
            assert_eq!(
                error_code(&response),
                Some(error_codes::INVALID_PARAMS),
                "{method}"
            );
        }
        assert!(port.calls().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn session_only_ports_do_not_serve_r18_methods() -> TestResult {
        let port = Arc::new(FakePort::new(false)?);
        let ports = Ports::session_only(Arc::clone(&port) as Arc<dyn SessionPort>);
        let all = ClientCaps::ALL
            .with(ClientCaps::TOOL_CALL)
            .with(ClientCaps::GATEWAY_ADMIN);
        for method in [
            METHOD_TOOL_CALL,
            METHOD_GATEWAY_STATUS,
            METHOD_GATEWAY_DRAIN,
        ] {
            let response = plain(dispatch_ports(&ports, all, request(method, json!({}))).await)?;
            assert_eq!(
                error_code(&response),
                Some(error_codes::METHOD_NOT_FOUND),
                "{method}"
            );
        }
        // Session methods still work through the same entry point.
        let list =
            plain(dispatch_ports(&ports, all, request(METHOD_SESSION_LIST, Value::Null)).await)?;
        assert!(list.error.is_none());
        assert_eq!(port.calls(), vec!["list"]);
        Ok(())
    }

    /// A tool refusal travels as its own code with the bare detail, so the
    /// client restores exactly the same `PortError`.
    #[tokio::test]
    async fn tool_refusal_message_is_the_bare_detail() -> TestResult {
        for refusal in ToolRefusal::ALL {
            let mut fake = FakePort::new(false)?;
            fake.refusal = Some(refusal);
            let (_, ports) = r18(fake);
            let response = plain(
                dispatch_ports(
                    &ports,
                    ClientCaps::TOOL_CALL,
                    request(METHOD_TOOL_CALL, call_params()),
                )
                .await,
            )?;
            let error = response.error.ok_or("missing error")?;
            assert_eq!(error.code, refusal.code());
            assert_eq!(error.message, "fs.read");
            assert_eq!(
                PortError::from_code(error.code, error.message),
                PortError::ToolRefused {
                    refusal,
                    detail: "fs.read".into()
                }
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn projects_routes_with_null_params() -> TestResult {
        let port = FakePort::new(false)?;
        for method in [METHOD_SESSION_PROJECTS, METHOD_SESSION_PAGE] {
            let response = plain(dispatch(&port, request(method, Value::Null)).await)?;
            assert!(response.error.is_none(), "{method}");
            assert!(response.result.is_some(), "{method}");
        }
        assert_eq!(port.calls(), vec!["projects", "page"]);
        Ok(())
    }

    #[tokio::test]
    async fn unknown_field_in_page_is_invalid_params() -> TestResult {
        let port = FakePort::new(false)?;
        let params = json!({ "project_key": "p", "tenant": "other" });
        let response = plain(dispatch(&port, request(METHOD_SESSION_PAGE, params)).await)?;
        assert_eq!(error_code(&response), Some(error_codes::INVALID_PARAMS));
        assert!(port.calls().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn adopt_and_create_in_route_to_the_port() -> TestResult {
        let port = FakePort::new(false)?;
        let adopt = plain(
            dispatch(
                &port,
                request(METHOD_SESSION_ADOPT, json!({ "session_id": "s-1" })),
            )
            .await,
        )?;
        assert!(adopt.error.is_none());
        let create = plain(
            dispatch(
                &port,
                request(METHOD_SESSION_CREATE_IN, json!({ "project_key": "proj-a" })),
            )
            .await,
        )?;
        assert!(create.error.is_none());
        assert_eq!(port.calls(), vec!["adopt", "create_in"]);
        Ok(())
    }

    #[tokio::test]
    async fn busy_round_trips_bare_detail() -> TestResult {
        let port = FakePort::new(false)?;
        let response = plain(
            dispatch(
                &port,
                request(METHOD_SESSION_PAGE, json!({ "query": "busy" })),
            )
            .await,
        )?;
        let error = response.error.ok_or("missing error")?;
        assert_eq!(error.code, error_codes::BUSY);
        assert_eq!(error.message, "running in the TUI");
        assert_eq!(
            PortError::from_code(error.code, error.message),
            PortError::Busy("running in the TUI".into())
        );
        Ok(())
    }

    /// `set_project` is not overridden by the fake, so the default body answers.
    #[tokio::test]
    async fn default_port_answers_protocol_error_for_projects() -> TestResult {
        let port = FakePort::new(false)?;
        let params = json!({ "session_id": "s-1", "project_key": "proj-a" });
        let response = plain(dispatch(&port, request(METHOD_SESSION_SET_PROJECT, params)).await)?;
        assert_eq!(error_code(&response), Some(error_codes::INVALID_PARAMS));
        assert!(port.calls().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn manage_reads_route_with_null_params() -> TestResult {
        let port = FakePort::new(false)?;
        for method in [METHOD_COMMANDS_LIST, METHOD_CATALOG_GET, METHOD_CONFIG_GET] {
            let response = plain(dispatch(&port, request(method, Value::Null)).await)?;
            assert!(response.error.is_none(), "{method}");
            assert!(response.result.is_some(), "{method}");
        }
        assert_eq!(
            port.calls(),
            vec!["commands_list", "catalog_get", "config_get"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn command_run_requires_line_and_client_msg_id() -> TestResult {
        let port = FakePort::new(false)?;
        let params = json!({ "line": "/status" });
        let response = plain(dispatch(&port, request(METHOD_COMMAND_RUN, params)).await)?;
        assert_eq!(error_code(&response), Some(error_codes::INVALID_PARAMS));
        assert!(port.calls().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn unknown_field_in_command_run_is_invalid_params() -> TestResult {
        let port = FakePort::new(false)?;
        let params = json!({ "line": "/status", "client_msg_id": "m-1", "tier": "owner" });
        let response = plain(dispatch(&port, request(METHOD_COMMAND_RUN, params)).await)?;
        assert_eq!(error_code(&response), Some(error_codes::INVALID_PARAMS));
        assert!(port.calls().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn secret_put_decode_error_never_echoes_value() -> TestResult {
        let port = FakePort::new(false)?;
        let bad = [
            json!("sk-test-FAKE-0000000000000000"),
            json!({
                "name": "k",
                "for_provider": "p",
                "value": "sk-test-FAKE-0000000000000000",
                "x": 1
            }),
        ];
        for params in bad {
            let response = plain(dispatch(&port, request(METHOD_SECRET_PUT, params)).await)?;
            assert_eq!(error_code(&response), Some(error_codes::INVALID_PARAMS));
            let error = response.error.ok_or("missing error")?;
            assert_eq!(error.message, "invalid secret.put params");
            assert!(!error.message.contains("FAKE"));
        }
        assert!(port.calls().is_empty());
        Ok(())
    }

    /// `command.run` is not overridden by the fake, so the default body answers.
    #[tokio::test]
    async fn default_port_answers_protocol_error_for_command_run() -> TestResult {
        let port = FakePort::new(false)?;
        let params = json!({ "line": "/status", "client_msg_id": "m-1" });
        let response = plain(dispatch(&port, request(METHOD_COMMAND_RUN, params)).await)?;
        assert_eq!(error_code(&response), Some(error_codes::INVALID_PARAMS));
        let error = response.error.ok_or("missing error")?;
        assert!(error.message.contains("command.run"), "{}", error.message);
        assert!(port.calls().is_empty());
        Ok(())
    }

    #[test]
    fn manage_methods_are_not_r18_gated() {
        for method in MANAGE_METHODS.iter().chain(STEPUP_METHODS) {
            assert_eq!(required_cap(method), None, "{method}");
        }
    }
}
