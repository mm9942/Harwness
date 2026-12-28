//! Client-side session port (PL-65 §3.3, W00 contract D1).
//!
//! One semantic contract for every transport: the in-process host port, the
//! WebSocket on a local Unix socket and the WebSocket over the node
//! transport. Only std futures appear here, so this crate stays free of any
//! async runtime.
//!
//! R18 (contract `docs/planning/65-cloud-sessions/contracts/R18-tool-gateway.md`)
//! adds two separate, equally transport-independent ports: [`ToolPort`]
//! (`tool.*`, agent principals only) and [`GatewayPort`] (`gateway.*`). They
//! are separate traits so existing [`SessionPort`] implementations stay
//! unchanged.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use harw_types::SessionId;

use crate::agent_tree::{AgentGraph, AgentGraphParams, METHOD_AGENT_GRAPH};
use crate::methods::{
    METHOD_ARCHIVE_CHECKPOINT_DESCRIBE, METHOD_ARCHIVE_CHECKPOINT_ISSUE,
    METHOD_ARCHIVE_CHECKPOINT_PAGE, METHOD_ARCHIVE_CHECKPOINT_PREVIOUS, METHOD_FORK_INCLUSIVE,
};
use crate::session_wire::{
    ArchiveCheckpointDescribeV1, ArchiveCheckpointInfoV1, ArchiveCheckpointIssueV1,
    ArchiveCheckpointPageV1, ArchiveCheckpointPreviousV1, ArchiveCheckpointRowsV1,
    ArchiveRetainedRevisionV1, ForkInclusiveV1,
};

use crate::methods::{
    METHOD_AGENTS_LIST, METHOD_AGENTS_SELECT, METHOD_AGENTS_STOP, METHOD_CATALOG_GET,
    METHOD_COMMAND_RUN, METHOD_COMMANDS_LIST, METHOD_CONFIG_GET, METHOD_CONFIG_RESET,
    METHOD_CONFIG_SET, METHOD_JOBS_CANCEL, METHOD_JOBS_GET, METHOD_JOBS_LIST, METHOD_JOBS_RETRY,
    METHOD_MEDIA_GET, METHOD_SECRET_PUT, METHOD_SESSION_ADOPT, METHOD_SESSION_ARCHIVE,
    METHOD_SESSION_CREATE_IN, METHOD_SESSION_PAGE, METHOD_SESSION_PROJECTS, METHOD_SESSION_RENAME,
    METHOD_SESSION_SET_PROJECT, METHOD_STEPUP_CANCEL, METHOD_STEPUP_CONFIRM,
};
use crate::session_wire::{
    AgentSelectParams, AgentStopParams, AgentsListParams, AgentsListResult, ApprovalRespondParams,
    ArchiveParams, AttachAck, AttachParams, CatalogGetParams, CatalogResult, CommandRunParams,
    CommandRunResult, CommandsListParams, CommandsListResult, ConfigGetParams, ConfigGetResult,
    ConfigResetParams, ConfigSetParams, CreateInParams, CreateParams, FrameEnvelope,
    GatewayConnectionsResult, GatewayDrainParams, GatewayListenerInfo, GatewayListenerSetParams,
    GatewayListenersResult, GatewayRevokeParams, GatewayRevokeResult, GatewayStatus,
    GatewayToolRights, GatewayToolRightsParams, GatewayToolsResult, HelloAck, HelloParams,
    HistoryParams, InterruptParams, JobDetail, JobTargetParams, JobsListParams, JobsListResult,
    MediaGetParams, MediaGetResult, PageParams, PageResult, ProjectsParams, ProjectsResult,
    RenameParams, RespondResult, SecretPutParams, SecretPutResult, SessionRow, SessionSummary,
    SetEffortParams, SetModeParams, SetModelParams, SetProjectParams, StepUpCancelParams,
    StepUpConfirmParams, SubmitParams, SubmitResult, ToolCallParams, ToolCallResultFrame,
    ToolCancelParams, ToolListParams, ToolListResult,
};

/// Boxed future returned by every port method.
pub type PortFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, PortError>> + Send + 'a>>;

/// Answer of a port implementation that does not serve an optional method.
fn unsupported<'a, T: Send + 'a>(method: &'static str) -> PortFuture<'a, T> {
    Box::pin(std::future::ready(Err(PortError::Protocol(format!(
        "{method} is not served by this port"
    )))))
}

/// A stream of frames for one attachment. `Ok(None)` ends the stream.
pub trait FrameSource: Send {
    /// Next frame, or `None` when the attachment ended.
    fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>>;
    /// Current head of this exact ready attachment for the optional plan read.
    /// A disconnected or unsupported source cannot establish a head.
    fn plan_status_head(&self) -> Option<crate::Cursor> {
        None
    }
}

/// The session control plane as seen by a client.
pub trait SessionPort: Send + Sync {
    fn hello(&self, params: HelloParams) -> PortFuture<'_, HelloAck>;
    fn list(&self) -> PortFuture<'_, Vec<SessionSummary>>;
    fn create(&self, params: CreateParams) -> PortFuture<'_, SessionSummary>;
    fn attach(&self, params: AttachParams) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)>;
    fn detach(&self, session: SessionId) -> PortFuture<'_, ()>;
    fn history(&self, params: HistoryParams) -> PortFuture<'_, Vec<FrameEnvelope>>;
    fn submit(&self, params: SubmitParams) -> PortFuture<'_, SubmitResult>;
    /// Submit a hub-reserved text turn on this separately authenticated owner connection.
    fn submit_fleet_turn(
        &self,
        _params: crate::fleet_turn::FleetTurnRequest,
    ) -> PortFuture<'_, crate::fleet_turn::FleetTurnReceipt> {
        unsupported(crate::fleet_turn::METHOD)
    }
    /// Recover the original owner receipt without a new submission.
    fn fleet_turn_receipt(
        &self,
        _prior: crate::fleet_turn::FleetTurnReceiptRef,
    ) -> PortFuture<'_, crate::fleet_turn::FleetTurnReceipt> {
        unsupported(crate::fleet_turn::RECEIPT_METHOD)
    }
    fn interrupt(&self, params: InterruptParams) -> PortFuture<'_, ()>;
    fn resume(&self, session: SessionId) -> PortFuture<'_, ()>;
    fn close(&self, session: SessionId) -> PortFuture<'_, ()>;
    fn respond(&self, params: ApprovalRespondParams) -> PortFuture<'_, RespondResult>;
    fn set_model(&self, params: SetModelParams) -> PortFuture<'_, ()>;
    fn set_mode(&self, params: SetModeParams) -> PortFuture<'_, ()>;
    fn set_effort(&self, params: SetEffortParams) -> PortFuture<'_, ()>;

    /// Explicit optional direct-owner read. The port must already own the
    /// exact, negotiated and independently authenticated originating connection.
    fn direct_owner_status(
        &self,
        _session: SessionId,
    ) -> PortFuture<'_, crate::session_wire::OwnerObservationStatus> {
        unsupported(crate::methods::METHOD_DIRECT_OWNER_STATUS)
    }

    /// Reserve one exact observation on this independently authenticated
    /// owner connection. This is not a grant or a standalone challenge.
    fn reserve_owner_observation(
        &self,
        _session: SessionId,
    ) -> PortFuture<'_, crate::owner_placement::OwnerObservationReservationReceipt> {
        unsupported(crate::methods::METHOD_RESERVE_OWNER_OBSERVATION)
    }

    /// Hub-selected status on the original independently authenticated owner
    /// connection. No fallback to the owner-local unplaced status method.
    fn fenced_direct_owner_status(
        &self,
        _selection: crate::owner_placement::FencedDirectOwnerStatus,
    ) -> PortFuture<'_, crate::session_wire::OwnerObservationStatus> {
        unsupported(crate::methods::METHOD_DIRECT_OWNER_STATUS_FENCED)
    }

    /// Host-issued archived revision selector (observe + steer, negotiated V5).
    fn archive_checkpoint_issue(
        &self,
        _params: ArchiveCheckpointIssueV1,
    ) -> PortFuture<'_, ArchiveCheckpointInfoV1> {
        unsupported(METHOD_ARCHIVE_CHECKPOINT_ISSUE)
    }

    /// Re-authorize and check a retained server-owned selector (negotiated V5).
    fn archive_checkpoint_describe(
        &self,
        _params: ArchiveCheckpointDescribeV1,
    ) -> PortFuture<'_, ArchiveCheckpointInfoV1> {
        unsupported(METHOD_ARCHIVE_CHECKPOINT_DESCRIBE)
    }

    /// Bounded visible rows in a server-authenticated checkpoint.
    fn archive_checkpoint_page(
        &self,
        _params: ArchiveCheckpointPageV1,
    ) -> PortFuture<'_, ArchiveCheckpointRowsV1> {
        unsupported(METHOD_ARCHIVE_CHECKPOINT_PAGE)
    }

    /// Discover one previous retained rewrite via a distinct negotiated feature.
    fn archive_checkpoint_previous(
        &self,
        _params: ArchiveCheckpointPreviousV1,
    ) -> PortFuture<'_, Option<ArchiveRetainedRevisionV1>> {
        unsupported(METHOD_ARCHIVE_CHECKPOINT_PREVIOUS)
    }

    /// Create or return the single durable target of this exact operation.
    fn fork_inclusive(&self, _params: ForkInclusiveV1) -> PortFuture<'_, SessionSummary> {
        unsupported(METHOD_FORK_INCLUSIVE)
    }

    /// Strictly separate, optional Cloud Assistant on the authenticated peer.
    fn cloud_assistant_status(
        &self,
    ) -> PortFuture<'_, crate::session_wire::CloudAssistantSnapshot> {
        unsupported(crate::methods::METHOD_CLOUD_ASSISTANT_STATUS)
    }
    fn cloud_assistant_provision(
        &self,
    ) -> PortFuture<'_, crate::session_wire::CloudAssistantSnapshot> {
        unsupported(crate::methods::METHOD_CLOUD_ASSISTANT_PROVISION)
    }
    fn cloud_assistant_submit(
        &self,
        _params: crate::session_wire::CloudAssistantSubmit,
    ) -> PortFuture<'_, crate::session_wire::CloudAssistantSnapshot> {
        unsupported(crate::methods::METHOD_CLOUD_ASSISTANT_SUBMIT)
    }
    /// Never interpret freeform slash commands or take a cross-room selector.
    fn cloud_assistant_submit_with_recall(
        &self,
        _params: crate::session_wire::CloudAssistantRecallSubmit,
    ) -> PortFuture<'_, crate::session_wire::CloudAssistantSnapshot> {
        unsupported(crate::methods::METHOD_CLOUD_ASSISTANT_SUBMIT_WITH_RECALL)
    }
    /// Ciphertext-only Browser offer on an explicitly admitted owner visit.
    fn app_browser_offer(&self,_call:crate::app_adapter::page::offer_transport::OfferCall)
        ->PortFuture<'_,crate::app_adapter::page::offer_transport::OfferReply>{
        unsupported(crate::app_adapter::page::offer_transport::METHOD)
    }
    /// An attributed call cannot fall back to a bare job operation.
    fn app_adapter_companion(
        &self,
        _call: crate::app_adapter::companion::Call,
    ) -> PortFuture<'_, crate::app_adapter::companion::Response> {
        unsupported(crate::app_adapter::METHOD)
    }

    /// Requires an independently mounted, paired application service.
    fn app_adapter_job(
        &self,
        _request: crate::app_adapter::Request,
    ) -> PortFuture<'_, crate::app_adapter::Reply> {
        unsupported(crate::app_adapter::METHOD)
    }

    fn cloud_assistant_models(&self) -> PortFuture<'_, Vec<String>> {
        unsupported(crate::methods::METHOD_CLOUD_ASSISTANT_MODELS)
    }
    fn cloud_assistant_submit_model(
        &self,
        _params: crate::session_wire::CloudAssistantModelSubmitV1,
    ) -> PortFuture<'_, crate::session_wire::CloudAssistantSnapshot> {
        unsupported(crate::methods::METHOD_CLOUD_ASSISTANT_SUBMIT_MODEL)
    }
    fn cloud_assistant_revoke(
        &self,
    ) -> PortFuture<'_, crate::session_wire::CloudAssistantSnapshot> {
        unsupported(crate::methods::METHOD_CLOUD_ASSISTANT_REVOKE)
    }

    /// Optional clean-room shared Assistant; never falls back to the device room.
    fn cloud_assistant_shared(
        &self,
        _input: crate::session_wire::CloudAssistantSharedCommandV1,
    ) -> PortFuture<'_, crate::session_wire::CloudAssistantSharedSnapshotV1> {
        unsupported(crate::methods::METHOD_CLOUD_ASSISTANT_SHARED)
    }

    /// Stop the exact running message of this connection. `true` promises that
    /// this run saves no reply; `false` claims nothing.
    fn cloud_assistant_cancel(
        &self,
        _params: crate::session_wire::CloudAssistantCancelV1,
    ) -> PortFuture<'_, bool> {
        unsupported(crate::methods::METHOD_CLOUD_ASSISTANT_CANCEL)
    }

    /// Explicit owner-only empty Cloud work publication or read-only reconciliation.
    fn manual_cloud_work(
        &self,
        _command: crate::session_wire::ManualCloudWorkCommandV1,
    ) -> PortFuture<'_, crate::session_wire::ManualCloudWorkReplyV1> {
        unsupported(crate::methods::METHOD_MANUAL_CLOUD_WORK)
    }

    /// Independently admitted DoD snapshot; optional on all existing ports.
    fn dod_snapshot(
        &self,
        _request: crate::dod::SnapshotRequest,
    ) -> PortFuture<'_, crate::dod::Snapshot> {
        unsupported(crate::methods::METHOD_DOD_SNAPSHOT)
    }

    /// Resolve a live owner binding or query an exact, ticket-free DoD summary.
    fn dod_overview(
        &self,
        _request: crate::dod::OverviewRequest,
    ) -> PortFuture<'_, crate::dod::OverviewReply> {
        unsupported(crate::methods::METHOD_DOD_OVERVIEW)
    }

    /// Host-only delivery guard for this private projection. Never an RPC.
    fn while_dod_overview_current(
        &self,
        _write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        Err(PortError::Revoked)
    }

    /// Manage only the current authenticated device's wake registration.
    fn dod_wake(&self, _request: crate::dod::WakeRequest) -> PortFuture<'_, crate::dod::WakeReply> {
        unsupported(crate::methods::METHOD_DOD_WAKE)
    }

    /// Check the live enrollment and grant around each wake response write poll.
    /// Hosts must opt in explicitly. Never exposed as an RPC.
    fn while_dod_wake_current(
        &self,
        _write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        Err(PortError::Revoked)
    }

    /// Independently granted triage-routing answer, not a tool/defense approval.
    fn dod_answer(
        &self,
        _request: crate::dod::AnswerRequest,
    ) -> PortFuture<'_, crate::dod::AnswerReceipt> {
        unsupported(crate::methods::METHOD_DOD_ASK_ANSWER)
    }

    /// Look up the retained receipt for an exact prior request. An absent
    /// receipt leaves the answer outcome unknown.
    fn dod_answer_receipt(
        &self,
        _request: crate::dod::AnswerRequest,
    ) -> PortFuture<'_, Option<crate::dod::AnswerReceipt>> {
        unsupported(crate::methods::METHOD_DOD_ASK_RECEIPT)
    }

    /// Read-only file operations bound to an admitted Onion session.
    fn cloud_files(
        &self,
        _command: crate::cloud_files::FilesCommand,
    ) -> PortFuture<'_, crate::cloud_files::FilesReply> {
        unsupported(crate::methods::METHOD_CLOUD_FILES)
    }

    fn cloud_file_chunk(
        &self,
        _request: crate::cloud_files::ChunkRequest,
    ) -> PortFuture<'_, crate::cloud_files::FileChunk> {
        unsupported(crate::methods::METHOD_CLOUD_FILE_CHUNK)
    }

    /// One opaque sealed Files frame (feature cloud_files.v2), on the Files channel only.
    fn cloud_files_frame(
        &self,
        _frame: crate::cloud_files_v2::SealedFileFrame,
    ) -> PortFuture<'_, crate::cloud_files_v2::SealedFileFrame> {
        unsupported(crate::methods::METHOD_CLOUD_FILES_FRAME)
    }

    /// Explicit Cloud Library operations, never implicit session-media access.
    fn cloud_library(
        &self,
        _command: crate::cloud_library::CloudLibraryCommandV1,
    ) -> PortFuture<'_, crate::cloud_library::CloudLibraryReplyV1> {
        unsupported(crate::methods::METHOD_CLOUD_LIBRARY)
    }

    /// Bind or inspect a separately released owner snapshot for a live attachment.
    fn plan_status(
        &self,
        _request: crate::plan_status::PlanStatusRequest,
    ) -> PortFuture<'_, crate::plan_status::PlanStatusReply> {
        unsupported(crate::methods::METHOD_PLAN_STATUS)
    }

    /// Host-only delivery guard for the exact request and reply, never an RPC.
    /// The callback must run under the same current grant on every write poll.
    fn while_plan_status_current(
        &self,
        _request: &crate::plan_status::PlanStatusRequest,
        _reply: &crate::plan_status::PlanStatusReply,
        _write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        Err(PortError::Revoked)
    }

    /// Read, ask for or decide device access. After an uncertain result read the
    /// request again, never repeat the change.
    fn device_access(
        &self,
        _command: crate::device_access::Command,
    ) -> PortFuture<'_, crate::device_access::Reply> {
        unsupported(crate::device_access::METHOD)
    }

    /// `session.projects` (observe, feature `projects`).
    fn projects(&self, _params: ProjectsParams) -> PortFuture<'_, ProjectsResult> {
        unsupported(METHOD_SESSION_PROJECTS)
    }
    fn file_begin(
        &self,
        _params: crate::session_wire::FileBeginParams,
    ) -> PortFuture<'_, crate::session_wire::FileUploadState> {
        unsupported(crate::methods::METHOD_FILE_BEGIN)
    }

    fn file_chunk(
        &self,
        _params: crate::session_wire::FileChunkParams,
    ) -> PortFuture<'_, crate::session_wire::FileUploadState> {
        unsupported(crate::methods::METHOD_FILE_CHUNK)
    }

    fn file_finish(
        &self,
        _params: crate::session_wire::FileFinishParams,
    ) -> PortFuture<'_, crate::session_wire::SessionFileRef> {
        unsupported(crate::methods::METHOD_FILE_FINISH)
    }

    fn file_read(
        &self,
        _params: crate::session_wire::FileReadParams,
    ) -> PortFuture<'_, crate::session_wire::FileReadResult> {
        unsupported(crate::methods::METHOD_FILE_READ)
    }

    /// One pinned, untrusted attachment chunk with a fresh session check.
    fn attachment_read(
        &self,
        _params: crate::channel::AttachmentRead,
    ) -> PortFuture<'_, crate::channel::AttachmentChunk> {
        unsupported(crate::channel::METHOD_ATTACHMENT_READ)
    }

    /// Read bounded parts from one exact, authorized session attachment.
    fn session_media_preview(
        &self,
        _params: crate::session_wire::SessionMediaPreviewV1,
    ) -> PortFuture<'_, crate::session_wire::SessionMediaPreviewReplyV1> {
        unsupported(crate::methods::METHOD_SESSION_MEDIA_PREVIEW)
    }

    /// `media.get` (observe, feature `media`): the stored bytes of a prompt image of the session.
    fn media_get(&self, _params: MediaGetParams) -> PortFuture<'_, MediaGetResult> {
        unsupported(METHOD_MEDIA_GET)
    }
    /// `session.page` (observe).
    fn page(&self, _params: PageParams) -> PortFuture<'_, PageResult> {
        unsupported(METHOD_SESSION_PAGE)
    }
    /// `session.adopt` (steer + mode continue). Same code path as adoption on `submit`.
    fn adopt(&self, _session: SessionId) -> PortFuture<'_, SessionSummary> {
        unsupported(METHOD_SESSION_ADOPT)
    }
    /// `session.create_in` (steer + continue).
    fn create_in(&self, _params: CreateInParams) -> PortFuture<'_, SessionSummary> {
        unsupported(METHOD_SESSION_CREATE_IN)
    }
    /// `session.set_project` (steer + continue); returns the updated row.
    fn set_project(&self, _params: SetProjectParams) -> PortFuture<'_, SessionRow> {
        unsupported(METHOD_SESSION_SET_PROJECT)
    }
    /// Non-creating assignment to an existing project. No transcript or row is returned.
    fn set_existing_project(&self, _params: SetProjectParams) -> PortFuture<'_, ()> {
        unsupported(crate::methods::METHOD_SESSION_SET_EXISTING_PROJECT)
    }
    /// Owner-only creation. The reply carries the real project key.
    fn project_create(
        &self,
        _params: crate::project_memory::ProjectCreateParams,
    ) -> PortFuture<'_, crate::project_memory::ProjectCreateResult> {
        unsupported(crate::methods::METHOD_PROJECT_CREATE)
    }
    fn project_memory(
        &self,
        _params: crate::project_memory::ProjectMemoryTarget,
    ) -> PortFuture<'_, crate::project_memory::ProjectMemoryView> {
        unsupported(crate::methods::METHOD_PROJECT_MEMORY_GET)
    }
    /// Compare-and-set. After an uncertain result read again, never repeat.
    fn project_memory_update(
        &self,
        _params: crate::project_memory::ProjectMemoryUpdateParams,
    ) -> PortFuture<'_, crate::project_memory::ProjectMemoryChange> {
        unsupported(crate::methods::METHOD_PROJECT_MEMORY_UPDATE)
    }
    fn project_memory_sources(
        &self,
        _params: crate::project_memory::ProjectMemoryTarget,
    ) -> PortFuture<'_, crate::project_memory::ProjectMemorySourcesResult> {
        unsupported(crate::methods::METHOD_PROJECT_MEMORY_SOURCES)
    }
    fn project_memory_relink(
        &self,
        _params: crate::project_memory::ProjectMemoryRelinkParams,
    ) -> PortFuture<'_, crate::project_memory::ProjectMemoryChange> {
        unsupported(crate::methods::METHOD_PROJECT_MEMORY_RELINK)
    }
    fn project_memory_delete(
        &self,
        _params: crate::project_memory::ProjectMemoryDeleteParams,
    ) -> PortFuture<'_, crate::project_memory::ProjectMemoryChange> {
        unsupported(crate::methods::METHOD_PROJECT_MEMORY_DELETE)
    }
    fn auto_title_probe(
        &self,
        _scope: crate::session_wire::AutoTitleSession,
    ) -> PortFuture<'_, bool> {
        unsupported(crate::methods::METHOD_AUTO_TITLE_PROBE)
    }
    fn auto_title_seed(
        &self,
        _scope: crate::session_wire::AutoTitleSession,
    ) -> PortFuture<'_, Option<crate::session_wire::AutoTitleSeed>> {
        unsupported(crate::methods::METHOD_AUTO_TITLE_SEED)
    }
    fn auto_title_publish(
        &self,
        _params: crate::session_wire::AutoTitlePublish,
    ) -> PortFuture<'_, crate::session_wire::AutoTitlePublication> {
        unsupported(crate::methods::METHOD_AUTO_TITLE_PUBLISH)
    }
    /// `session.rename` (steer + continue); returns the updated row.
    fn rename(&self, _params: RenameParams) -> PortFuture<'_, SessionRow> {
        unsupported(METHOD_SESSION_RENAME)
    }
    /// `session.archive` (steer + continue); returns the updated row.
    fn archive(&self, _params: ArchiveParams) -> PortFuture<'_, SessionRow> {
        unsupported(METHOD_SESSION_ARCHIVE)
    }
    /// `commands.list` (observe, feature `manage`): every command like the TUI popup, with availability.
    fn commands_list(&self, _params: CommandsListParams) -> PortFuture<'_, CommandsListResult> {
        unsupported(METHOD_COMMANDS_LIST)
    }
    /// `command.run` (observe at the host; the allow-list decides per form, W00 D5 amendment).
    fn command_run(&self, _params: CommandRunParams) -> PortFuture<'_, CommandRunResult> {
        unsupported(METHOD_COMMAND_RUN)
    }
    /// `catalog.get` (observe): redacted providers, models, roles, live model.
    fn catalog_get(&self, _params: CatalogGetParams) -> PortFuture<'_, CatalogResult> {
        unsupported(METHOD_CATALOG_GET)
    }
    /// `config.get` (observe): allow-listed keys only.
    fn config_get(&self, _params: ConfigGetParams) -> PortFuture<'_, ConfigGetResult> {
        unsupported(METHOD_CONFIG_GET)
    }
    /// `config.set` (control + approve, feature `stepup`): answers a step-up challenge, writes nothing.
    fn config_set(&self, _params: ConfigSetParams) -> PortFuture<'_, CommandRunResult> {
        unsupported(METHOD_CONFIG_SET)
    }
    /// `config.reset` (control + approve, feature `stepup`).
    fn config_reset(&self, _params: ConfigResetParams) -> PortFuture<'_, CommandRunResult> {
        unsupported(METHOD_CONFIG_RESET)
    }
    /// `secret.put` (control + approve, feature `stepup`): write-only staging, never returns the value.
    fn secret_put(&self, _params: SecretPutParams) -> PortFuture<'_, SecretPutResult> {
        unsupported(METHOD_SECRET_PUT)
    }
    /// `stepup.confirm` (control + approve): single use, owner bound, 60 s.
    fn stepup_confirm(&self, _params: StepUpConfirmParams) -> PortFuture<'_, CommandRunResult> {
        unsupported(METHOD_STEPUP_CONFIRM)
    }
    /// `stepup.cancel` (own step-ups only; an unknown id answers `NotFound`, never `Ok(())`).
    fn stepup_cancel(&self, _params: StepUpCancelParams) -> PortFuture<'_, ()> {
        unsupported(METHOD_STEPUP_CANCEL)
    }
    /// `jobs.list` (observe, feature `overview`): the durable jobs of the profile.
    fn jobs_list(&self, _params: JobsListParams) -> PortFuture<'_, JobsListResult> {
        unsupported(METHOD_JOBS_LIST)
    }
    /// `jobs.get` (observe): detail of one job.
    fn jobs_get(&self, _params: JobTargetParams) -> PortFuture<'_, JobDetail> {
        unsupported(METHOD_JOBS_GET)
    }
    /// Bounded overview together with the exact positions underlying its rows.
    fn job_table(&self, _params: JobsListParams) -> PortFuture<'_, crate::channel::JobTable> {
        unsupported(crate::channel::METHOD_JOB_TABLE)
    }
    /// Read the current job snapshot and report any gap since the prior cursor.
    fn job_events(
        &self,
        _params: crate::channel::JobEvents,
    ) -> PortFuture<'_, crate::channel::JobObservation> {
        unsupported(crate::channel::METHOD_JOB_EVENTS)
    }
    /// Apply a single control request to the exact observed attempt.
    fn job_control(&self, _params: crate::channel::JobControl) -> PortFuture<'_, CommandRunResult> {
        unsupported(crate::channel::METHOD_JOB_CONTROL)
    }
    /// Fetch details for display. A split client pins the selected cursor
    /// independently of any later table or detail refresh.
    fn job_view(&self, params: JobTargetParams) -> PortFuture<'_, crate::channel::JobView> {
        Box::pin(async move { self.jobs_get(params).await.map(Into::into) })
    }
    /// Apply a decision made against the displayed selection. An observation
    /// from a different transport cannot silently become an unscoped action.
    fn job_view_control(
        &self,
        params: JobTargetParams,
        action: crate::channel::JobAction,
        selection: Option<String>,
    ) -> PortFuture<'_, CommandRunResult> {
        if selection.is_some() {
            return unsupported(crate::channel::METHOD_JOB_CONTROL);
        }
        match action {
            crate::channel::JobAction::Cancel => self.jobs_cancel(params),
            crate::channel::JobAction::Retry => self.jobs_retry(params),
        }
    }
    /// `jobs.cancel` (steer): cancels a pending, ready or running job.
    fn jobs_cancel(&self, _params: JobTargetParams) -> PortFuture<'_, CommandRunResult> {
        unsupported(METHOD_JOBS_CANCEL)
    }
    /// `jobs.retry` (steer): requeues a failed or cancelled job.
    fn jobs_retry(&self, _params: JobTargetParams) -> PortFuture<'_, CommandRunResult> {
        unsupported(METHOD_JOBS_RETRY)
    }
    /// `agents.list` (observe): running child agents across sessions and the agent library.
    fn agents_list(&self, _params: AgentsListParams) -> PortFuture<'_, AgentsListResult> {
        unsupported(METHOD_AGENTS_LIST)
    }
    /// `agents.graph` (observe): agents and jobs of one session as one graph.
    fn agent_graph(&self, _params: AgentGraphParams) -> PortFuture<'_, AgentGraph> {
        unsupported(METHOD_AGENT_GRAPH)
    }
    /// `agents.stop` (steer): stops a running child agent of a session.
    fn agents_stop(&self, _params: AgentStopParams) -> PortFuture<'_, CommandRunResult> {
        unsupported(METHOD_AGENTS_STOP)
    }
    /// `agents.select` (steer): chooses the agent of a session from its next turn on.
    fn agents_select(&self, _params: AgentSelectParams) -> PortFuture<'_, CommandRunResult> {
        unsupported(METHOD_AGENTS_SELECT)
    }
}

/// The tool surface of the gateway as seen by an agent principal (R18 D-A).
///
/// Every call is admitted against the connection's identity: agent
/// principal, `tool_call` cap, tenant, session binding and tool grant. A
/// refusal is a typed [`PortError`] ([`PortError::ToolRefused`],
/// [`PortError::Denied`], [`PortError::Revoked`]); an implementation never
/// falls back to running the tool anywhere else.
pub trait ToolPort: Send + Sync {
    /// `tool.list`: exactly the caller's granted tools.
    fn list_tools(&self, params: ToolListParams) -> PortFuture<'_, ToolListResult>;
    /// `tool.call`: run one tool in the gateway tool host.
    fn call_tool(&self, params: ToolCallParams) -> PortFuture<'_, ToolCallResultFrame>;
    /// `tool.cancel`: cancel one of the caller's in-flight calls. Unknown or
    /// already finished calls answer `Ok(())` (idempotent).
    fn cancel_tool(&self, params: ToolCancelParams) -> PortFuture<'_, ()>;
}

/// Gateway inspection and administration (R18 D-B).
///
/// Reads need `gateway_read`, mutations `gateway_admin`. Results are
/// filtered by the caller's tenant exactly like `session.list`. Key
/// operations (`infra.auth.keys.*`) are deliberately not part of this port.
pub trait GatewayPort: Send + Sync {
    /// `gateway.status`.
    fn status(&self) -> PortFuture<'_, GatewayStatus>;
    /// `gateway.connections.list`.
    fn connections(&self) -> PortFuture<'_, GatewayConnectionsResult>;
    /// `gateway.sessions.list`.
    fn sessions(&self) -> PortFuture<'_, Vec<SessionSummary>>;
    /// `gateway.listeners.list`.
    fn listeners(&self) -> PortFuture<'_, GatewayListenersResult>;
    /// `gateway.tools.list`.
    fn tools(&self) -> PortFuture<'_, GatewayToolsResult>;
    /// `gateway.connections.revoke`.
    fn revoke_connection(&self, params: GatewayRevokeParams)
    -> PortFuture<'_, GatewayRevokeResult>;
    /// `gateway.drain`.
    fn drain(&self, params: GatewayDrainParams) -> PortFuture<'_, GatewayStatus>;
    /// `gateway.listeners.set`.
    fn set_listener(&self, params: GatewayListenerSetParams)
    -> PortFuture<'_, GatewayListenerInfo>;
    /// `gateway.tools.grant`.
    fn grant_tools(&self, params: GatewayToolRightsParams) -> PortFuture<'_, GatewayToolRights>;
    /// `gateway.tools.narrow`.
    fn narrow_tools(&self, params: GatewayToolRightsParams) -> PortFuture<'_, GatewayToolRights>;
}

/// Why the gateway refused a `tool.call` before running it (R18 §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolRefusal {
    /// The gateway tool host does not serve this tool.
    UnknownTool,
    /// The tool is outside the caller's tool grant.
    NotGranted,
    /// No gateway-side sandbox is available.
    SandboxUnavailable,
    /// The host is draining.
    Draining,
    /// The `call_id` is already in flight in this session.
    DuplicateCall,
}

impl ToolRefusal {
    /// Every refusal, for exhaustive tests and mappings.
    pub const ALL: [Self; 5] = [
        Self::UnknownTool,
        Self::NotGranted,
        Self::SandboxUnavailable,
        Self::Draining,
        Self::DuplicateCall,
    ];

    /// Stable wire code (see [`crate::session_wire::error_codes`]).
    #[must_use]
    pub const fn code(self) -> i32 {
        use crate::session_wire::error_codes;
        match self {
            Self::UnknownTool => error_codes::TOOL_UNKNOWN,
            Self::NotGranted => error_codes::TOOL_NOT_GRANTED,
            Self::SandboxUnavailable => error_codes::TOOL_SANDBOX_UNAVAILABLE,
            Self::Draining => error_codes::HOST_DRAINING,
            Self::DuplicateCall => error_codes::TOOL_CALL_DUPLICATE,
        }
    }

    /// The refusal for a wire code, if it is one.
    #[must_use]
    pub const fn from_code(code: i32) -> Option<Self> {
        use crate::session_wire::error_codes;
        match code {
            error_codes::TOOL_UNKNOWN => Some(Self::UnknownTool),
            error_codes::TOOL_NOT_GRANTED => Some(Self::NotGranted),
            error_codes::TOOL_SANDBOX_UNAVAILABLE => Some(Self::SandboxUnavailable),
            error_codes::HOST_DRAINING => Some(Self::Draining),
            error_codes::TOOL_CALL_DUPLICATE => Some(Self::DuplicateCall),
            _ => None,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::UnknownTool => "unknown tool",
            Self::NotGranted => "tool not granted",
            Self::SandboxUnavailable => "gateway sandbox unavailable",
            Self::Draining => "gateway draining",
            Self::DuplicateCall => "duplicate tool call id",
        }
    }
}

/// Why a port call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortError {
    /// The connection failed or closed.
    Transport(String),
    /// Capability, tenant or hello admission refused the call.
    Denied(String),
    /// Unknown session or approval.
    NotFound,
    /// The peer violated the protocol.
    Protocol(String),
    /// The client's authority was revoked.
    Revoked,
    /// R18: a `tool.call` was refused before it ran.
    ToolRefused {
        refusal: ToolRefusal,
        detail: String,
    },
    /// The session is busy (lease held by TUI/job/another gateway) or the
    /// connection is overloaded. Not a transport failure. `reason` is a short
    /// display text.
    Busy(String),
}

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(detail) => write!(f, "session transport failed: {detail}"),
            Self::Denied(reason) => write!(f, "session call denied: {reason}"),
            Self::NotFound => f.write_str("session or approval not found"),
            Self::Protocol(detail) => write!(f, "session protocol violation: {detail}"),
            Self::Revoked => f.write_str("session access revoked"),
            Self::ToolRefused { refusal, detail } => {
                write!(f, "tool call refused ({}): {detail}", refusal.label())
            }
            Self::Busy(reason) => write!(f, "session busy: {reason}"),
        }
    }
}

impl std::error::Error for PortError {}

impl PortError {
    /// Stable wire code for this error (see
    /// [`crate::session_wire::error_codes`]).
    #[must_use]
    pub const fn code(&self) -> i32 {
        use crate::session_wire::error_codes;
        match self {
            Self::Transport(_) => error_codes::INTERNAL,
            Self::Denied(_) => error_codes::DENIED,
            Self::NotFound => error_codes::NOT_FOUND,
            Self::Protocol(_) => error_codes::INVALID_PARAMS,
            Self::Revoked => error_codes::REVOKED,
            Self::ToolRefused { refusal, .. } => refusal.code(),
            Self::Busy(_) => error_codes::BUSY,
        }
    }

    /// Map a wire error code and message back to a port error.
    #[must_use]
    pub fn from_code(code: i32, message: String) -> Self {
        use crate::session_wire::error_codes;
        if let Some(refusal) = ToolRefusal::from_code(code) {
            return Self::ToolRefused {
                refusal,
                detail: message,
            };
        }
        match code {
            error_codes::DENIED | error_codes::HELLO_REQUIRED => Self::Denied(message),
            error_codes::NOT_FOUND => Self::NotFound,
            error_codes::REVOKED => Self::Revoked,
            error_codes::BUSY => Self::Busy(message),
            error_codes::INVALID_PARAMS
            | error_codes::METHOD_NOT_FOUND
            | error_codes::PARSE_ERROR => Self::Protocol(message),
            _ => Self::Transport(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PortError, ToolRefusal};

    #[test]
    fn port_error_codes_round_trip() {
        for error in [
            PortError::Denied("caps".into()),
            PortError::NotFound,
            PortError::Revoked,
            PortError::Protocol("bad".into()),
            PortError::Busy("Läuft gerade in der TUI".into()),
        ] {
            let back = PortError::from_code(
                error.code(),
                match &error {
                    PortError::Denied(m) | PortError::Protocol(m) | PortError::Busy(m) => m.clone(),
                    _ => String::new(),
                },
            );
            assert_eq!(back, error);
        }
    }

    #[test]
    fn tool_refusals_round_trip_through_their_codes() {
        for refusal in ToolRefusal::ALL {
            let error = PortError::ToolRefused {
                refusal,
                detail: "d".into(),
            };
            assert_eq!(PortError::from_code(error.code(), "d".into()), error);
            assert_eq!(ToolRefusal::from_code(refusal.code()), Some(refusal));
        }
        let codes: std::collections::BTreeSet<i32> = ToolRefusal::ALL
            .iter()
            .map(|refusal| refusal.code())
            .collect();
        assert_eq!(codes.len(), ToolRefusal::ALL.len());
        assert_eq!(ToolRefusal::from_code(-32002), None);
    }

    #[test]
    fn port_error_is_a_std_error() {
        fn assert_error<E: std::error::Error + Send + Sync + 'static>() {}
        assert_error::<PortError>();
        assert_eq!(PortError::Revoked.to_string(), "session access revoked");
    }

    #[test]
    fn busy_has_its_own_code_and_display() {
        let busy = PortError::Busy("running elsewhere".into());
        assert_eq!(busy.code(), crate::session_wire::error_codes::BUSY);
        assert_eq!(busy.to_string(), "session busy: running elsewhere");
        assert!(!matches!(
            PortError::from_code(busy.code(), "x".into()),
            PortError::Transport(_)
        ));
    }

    struct Bare;
    impl super::SessionPort for Bare {
        fn hello(
            &self,
            _: crate::session_wire::HelloParams,
        ) -> super::PortFuture<'_, crate::session_wire::HelloAck> {
            unreachable!()
        }
        fn list(&self) -> super::PortFuture<'_, Vec<crate::session_wire::SessionSummary>> {
            unreachable!()
        }
        fn create(
            &self,
            _: crate::session_wire::CreateParams,
        ) -> super::PortFuture<'_, crate::session_wire::SessionSummary> {
            unreachable!()
        }
        fn attach(
            &self,
            _: crate::session_wire::AttachParams,
        ) -> super::PortFuture<'_, (crate::session_wire::AttachAck, Box<dyn super::FrameSource>)>
        {
            unreachable!()
        }
        fn detach(&self, _: harw_types::SessionId) -> super::PortFuture<'_, ()> {
            unreachable!()
        }
        fn history(
            &self,
            _: crate::session_wire::HistoryParams,
        ) -> super::PortFuture<'_, Vec<crate::session_wire::FrameEnvelope>> {
            unreachable!()
        }
        fn submit(
            &self,
            _: crate::session_wire::SubmitParams,
        ) -> super::PortFuture<'_, crate::session_wire::SubmitResult> {
            unreachable!()
        }
        fn interrupt(&self, _: crate::session_wire::InterruptParams) -> super::PortFuture<'_, ()> {
            unreachable!()
        }
        fn resume(&self, _: harw_types::SessionId) -> super::PortFuture<'_, ()> {
            unreachable!()
        }
        fn close(&self, _: harw_types::SessionId) -> super::PortFuture<'_, ()> {
            unreachable!()
        }
        fn respond(
            &self,
            _: crate::session_wire::ApprovalRespondParams,
        ) -> super::PortFuture<'_, crate::session_wire::RespondResult> {
            unreachable!()
        }
        fn set_model(&self, _: crate::session_wire::SetModelParams) -> super::PortFuture<'_, ()> {
            unreachable!()
        }
        fn set_mode(&self, _: crate::session_wire::SetModeParams) -> super::PortFuture<'_, ()> {
            unreachable!()
        }
        fn set_effort(&self, _: crate::session_wire::SetEffortParams) -> super::PortFuture<'_, ()> {
            unreachable!()
        }
    }

    fn ready<T>(future: super::PortFuture<'_, T>) -> Result<T, PortError> {
        use std::task::{Context, Poll, Waker};
        let mut future = future;
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("default body must be ready immediately"),
        }
    }

    #[test]
    fn minor3_default_bodies_answer_protocol_error() {
        use super::SessionPort;
        let session = harw_types::SessionId::try_from_str("s-synthetic").ok();
        if let Some(session) = session {
            let err = ready(Bare.adopt(session)).err();
            assert!(matches!(err, Some(PortError::Protocol(m)) if m.contains("session.adopt")));
        }
    }

    #[test]
    fn project_memory_default_body_answers_protocol_error() {
        use super::SessionPort;
        let target = crate::project_memory::ProjectMemoryTarget {
            project_key: "notes".into(),
            instance_id: None,
        };
        let err = ready(Bare.project_memory(target)).err();
        assert!(matches!(err, Some(PortError::Protocol(m)) if m.contains("project.memory.get")));
    }

    #[test]
    fn agents_select_default_body_answers_protocol_error() {
        use super::SessionPort;
        let session = harw_types::SessionId::try_from_str("s-synthetic").ok();
        if let Some(session_id) = session {
            let params = crate::session_wire::AgentSelectParams {
                session_id,
                agent: None,
                client_msg_id: String::new(),
            };
            let err = ready(Bare.agents_select(params)).err();
            assert!(matches!(err, Some(PortError::Protocol(m)) if m.contains("agents.select")));
        }
    }

    #[test]
    fn cloud_files_frame_default_body_answers_protocol_error() {
        use super::SessionPort;
        let frame = crate::cloud_files_v2::SealedFileFrame::new(vec![1]);
        assert!(frame.is_ok());
        if let Ok(frame) = frame {
            let err = ready(Bare.cloud_files_frame(frame)).err();
            assert!(matches!(err, Some(PortError::Protocol(m)) if m.contains("cloud.files.frame")));
        }
    }

    #[test]
    fn device_access_default_body_answers_protocol_error() {
        use super::SessionPort;
        let command = crate::device_access::Command::List {
            after: None,
            limit: 1,
        };
        let err = ready(Bare.device_access(command)).err();
        assert!(matches!(err, Some(PortError::Protocol(m)) if m.contains("device.access_v1")));
    }

    #[test]
    fn minor4_default_bodies_answer_protocol_error() {
        use super::SessionPort;
        let run: Result<crate::session_wire::CommandRunParams, _> =
            serde_json::from_value(serde_json::json!({"line": "/status", "client_msg_id": "m-1"}));
        if let Ok(params) = run {
            let err = ready(Bare.command_run(params)).err();
            assert!(matches!(err, Some(PortError::Protocol(m)) if m.contains("command.run")));
        } else {
            panic!("command.run params must decode");
        }
        let secret: Result<crate::session_wire::SecretPutParams, _> =
            serde_json::from_value(serde_json::json!({
                "name": "key-1",
                "for_provider": "provider-test",
                "value": "sk-test-FAKE-0000000000000000"
            }));
        if let Ok(params) = secret {
            let err = ready(Bare.secret_put(params)).err();
            assert!(
                matches!(err, Some(PortError::Protocol(m)) if m.contains("secret.put")
                && !m.contains("FAKE"))
            );
        } else {
            panic!("secret.put params must decode");
        }
    }
}
