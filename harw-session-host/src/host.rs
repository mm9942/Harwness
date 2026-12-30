//! The session host: composition of records, replay, live ring, fan-out,
//! arbiter, approvals and the runtime driver (W00 §2.4, PL-65 §2–§3).
//!
//! Locking: one `std::sync::Mutex` per session slot. It is held only for
//! short, non-async sections (state changes, fan-out pushes, the attach
//! replay read), never across an `.await`, so driver events are recorded
//! without waiting on any client.
//!
//! R18 (contract `docs/planning/65-cloud-sessions/contracts/R18-tool-gateway.md`):
//! [`HostConnection`] also implements [`ToolPort`] (admission §4.2 steps
//! 1-7 here, 8-9 in [`crate::tool_host`]) and [`GatewayPort`] (`gateway.*`,
//! tenant-filtered, reads need `gateway_read`, mutations `gateway_admin`).
//! Hello masks the R18 caps below wire minor 2
//! ([`ClientCaps::for_wire_minor`]). Revoking a connection, device or agent
//! principal cancels its in-flight tool calls; draining refuses new ones and
//! lets in-flight calls finish.
//!
//! Sharing profile sessions (plan §3.2-§3.5, contract K-W1 §8.3): with a
//! [`ProfileShare`] ([`SessionHost::open_with_profile`]) the host lists, pages
//! and reads TUI sessions of the profile store without writing anything.
//! Steering one adopts it first (a hosted record with the caller's creator
//! authority, created at most once). Every turn of a shared session runs
//! under the session lease (`HolderKind::Gateway`); a lease held elsewhere
//! answers `BUSY` (or `SubmitResult::Denied` for a minor-2 client). Attached
//! profile sessions without a host turn are watched for transcript growth and
//! lease changes every [`HostConfig::profile_head_poll`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use harw_protocol::agent_tree::{
    AgentGraph, AgentGraphParams, AgentRunKind, AgentTerminal, GraphAgent,
    MAX_GRAPH_REVISION_BYTES, METHOD_AGENT_GRAPH,
};
use harw_protocol::approvals::APPROVAL_REPLAY_INCOMPLETE_NOTICE;
use harw_protocol::dod::ApplicationEvent;
use harw_protocol::methods::{
    METHOD_AGENTS_LIST, METHOD_AGENTS_STOP, METHOD_CATALOG_GET, METHOD_COMMAND_RUN,
    METHOD_COMMANDS_LIST, METHOD_CONFIG_GET, METHOD_CONFIG_RESET, METHOD_CONFIG_SET,
    METHOD_JOBS_CANCEL, METHOD_JOBS_GET, METHOD_JOBS_LIST, METHOD_JOBS_RETRY, METHOD_SECRET_PUT,
    METHOD_STEPUP_CANCEL, METHOD_STEPUP_CONFIRM,
};
use harw_protocol::session_wire::{
    ARCHIVE_CHECKPOINT_WIRE_MINOR, ArchiveCheckpointDescribeV1, ArchiveCheckpointInfoV1,
    ArchiveCheckpointIssueV1, ArchiveCheckpointPageV1, ArchiveCheckpointPreviousV1,
    ArchiveCheckpointRowsV1, ArchiveRetainedRevisionV1, ForkInclusiveV1,
};
use harw_protocol::session_wire::{
    AgentSelectParams, AgentStopParams, AgentsListParams, AgentsListResult, ApprovalRespondParams,
    ArchiveParams, AttachAck, AttachParams, CatalogGetParams, CatalogResult, CommandEffect,
    CommandRunParams, CommandRunResult, CommandsListParams, CommandsListResult, ConfigGetParams,
    ConfigGetResult, ConfigResetParams, ConfigSetParams, CreateInParams, CreateParams,
    DEFAULT_PAGE_LIMIT, GatewayConnectionInfo, GatewayConnectionsResult, GatewayDrainParams,
    GatewayListenerInfo, GatewayListenerSetParams, GatewayListenersResult, GatewayRevokeParams,
    GatewayRevokeResult, GatewayStatus, GatewayToolRights, GatewayToolRightsParams,
    GatewayToolsResult, HelloAck, HelloParams, HistoryParams, HolderInfo, InterruptParams,
    JobDetail, JobTargetParams, JobsListParams, JobsListResult, MANAGE_WIRE_MINOR, MAX_PAGE_LIMIT,
    MediaGetParams, MediaGetResult, NO_PROJECT_KEY, PROJECTS_WIRE_MINOR, PageParams, PageResult,
    PrincipalSummary, ProjectsParams, ProjectsResult, ReadOnlyReason, RenameParams, RespondResult,
    RowOrigin, SESSION_WIRE_MINOR, SecretPutParams, SecretPutResult, SessionRow, SessionRowPurpose,
    SessionSummary, SetEffortParams, SetModeParams, SetModelParams, SetProjectParams, ShareInfo,
    StepUpCancelParams, StepUpConfirmParams, SubmitParams, SubmitResult, TOOL_GATEWAY_WIRE_MINOR,
    ToolCallParams, ToolCallResultFrame, ToolCancelParams, ToolListParams, ToolListResult,
    features, refusal_codes,
};
use harw_protocol::{
    ApprovalRequest, ClientCaps, Cursor, FrameEnvelope, FrameSource, GatewayPort, HostedState,
    PortError, PortFuture, PresenceEntry, SessionEvent, SessionFrame, SessionPort, StreamProfile,
    ToolPort, ToolRefusal, TurnEvent,
};
use harw_session_store::{
    HolderKind, LastOrigin, SessionLease, SessionStoreError, TitleSource, TranscriptStore, meta,
    peek_holder,
};
use harw_types::{
    APPROVAL_TIMEOUT_REASON, ApprovalId, DeviceId, ReviewDecision, SessionId, TenantId, ThreadId,
    TurnId,
};
use tokio::sync::{oneshot, watch};

use crate::agents::{AgentRegistry, rights_of};
use crate::approvals::{ApprovalBackend, ResolveOutcome, same_approval};
use crate::arbiter::{Arbiter, ArbiterLimits};
use crate::cloud_library::{self, CloudLibrary};
use crate::driver::{
    DriverEvent, EventSink, MAX_NOTICE_CHARS, Setting, TurnDriver, TurnInput, TurnOutcome,
    sanitize_notice,
};
use crate::error::HostError;
use crate::fanout::{AttachmentQueue, QueueLimits, attachment};
use crate::identity::{
    AgentPrincipal, ClientIdentity, ConnectionId, Need, ToolGrant, admit, admit_tool_call,
    tenant_admits,
};
use crate::index::{
    DENIED_NOT_SHARED, DENIED_READ_ONLY, ProfileRow, ProfileShare, ShareMode, busy_reason,
    decode_cursor, encode_cursor, wire_holder, wire_last_origin,
};
use crate::live_ring::LiveRing;
use crate::ops::{OpsCaller, OpsPort, OpsRun, OpsSession, SessionAction, tier_for_caps};
use crate::record::{CreateOutcome, HostedSessionRecord, RecordStore};
use crate::replay::{TranscriptSource, history_before, replay_page, tail_start};
use crate::tool_host::{SessionScope, ToolEvents, ToolHost};
use harw_protocol::cloud_library::{
    CLOUD_LIBRARY_WIRE_MINOR, CloudLibraryCommandV1, CloudLibraryReplyV1,
};

/// Host configuration.
#[derive(Clone, Debug)]
pub struct HostConfig {
    /// Machine-local state directory (`HARW_STATE_DIR`); records live under
    /// `<state_dir>/hosted-sessions`.
    pub state_dir: PathBuf,
    /// Per-attachment queue bounds.
    pub queue: QueueLimits,
    /// Per-session input arbitration bounds.
    pub arbiter: ArbiterLimits,
    /// Upper bound for `session.history` pages.
    pub max_history_page: u32,
    /// Keep-alive frame interval.
    pub heartbeat: Duration,
    /// Interval of the head watch of attached profile sessions (plan §3.2
    /// step 10).
    pub profile_head_poll: Duration,
    /// Defer the empty local chat's inference runtime until it is needed.
    pub defer_empty_local_chat_runtime: bool,
    /// Most bytes of all images of one message (`HARW_PROMPT_IMAGE_MAX_BYTES`):
    /// raw bytes of uploaded images, base64 bytes of inline ones.
    pub max_prompt_image_bytes: u64,
    /// Most bytes of session files kept per tenant
    /// (`HARW_SESSION_FILE_QUOTA_BYTES`).
    pub session_file_quota_bytes: u64,
    /// Most session files kept per tenant (`HARW_SESSION_FILE_QUOTA_COUNT`).
    pub session_file_quota_count: usize,
}

const PROMPT_IMAGE_MAX_BYTES_ENV: &str = "HARW_PROMPT_IMAGE_MAX_BYTES";
const SESSION_FILE_QUOTA_BYTES_ENV: &str = "HARW_SESSION_FILE_QUOTA_BYTES";
const SESSION_FILE_QUOTA_COUNT_ENV: &str = "HARW_SESSION_FILE_QUOTA_COUNT";
const DEFAULT_PROMPT_IMAGE_MAX_BYTES: u64 = 512 * 1024 * 1024;
const DEFAULT_SESSION_FILE_QUOTA_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const DEFAULT_SESSION_FILE_QUOTA_COUNT: usize = 4096;

/// The operator's value of `name`, or `default` when it is unset or unusable.
/// The log names only the variable, never what it was set to.
fn configured_limit(name: &str, raw: Option<&str>, default: u64) -> u64 {
    let Some(raw) = raw else {
        return default;
    };
    match raw.trim().parse::<u64>() {
        Ok(limit) if limit > 0 => limit,
        _ => {
            tracing::warn!(
                variable = name,
                "session host: limit is not a positive number; the default applies"
            );
            default
        }
    }
}

fn limit_from_env(name: &str, default: u64) -> u64 {
    // A value that is not Unicode becomes unparsable, not unset.
    let raw = std::env::var_os(name).map(|raw| raw.to_string_lossy().into_owned());
    configured_limit(name, raw.as_deref(), default)
}

impl HostConfig {
    /// Defaults from PL-65 for `state_dir`. The image and session file limits
    /// can be set through the environment.
    #[must_use]
    pub fn new(state_dir: PathBuf) -> Self {
        let quota_count = limit_from_env(
            SESSION_FILE_QUOTA_COUNT_ENV,
            DEFAULT_SESSION_FILE_QUOTA_COUNT as u64,
        );
        Self {
            state_dir,
            queue: QueueLimits::default(),
            arbiter: ArbiterLimits::default(),
            max_history_page: 500,
            heartbeat: Duration::from_secs(15),
            profile_head_poll: Duration::from_secs(2),
            defer_empty_local_chat_runtime: false,
            max_prompt_image_bytes: limit_from_env(
                PROMPT_IMAGE_MAX_BYTES_ENV,
                DEFAULT_PROMPT_IMAGE_MAX_BYTES,
            ),
            session_file_quota_bytes: limit_from_env(
                SESSION_FILE_QUOTA_BYTES_ENV,
                DEFAULT_SESSION_FILE_QUOTA_BYTES,
            ),
            session_file_quota_count: usize::try_from(quota_count).unwrap_or_else(|_| {
                tracing::warn!(
                    variable = SESSION_FILE_QUOTA_COUNT_ENV,
                    "session host: limit is too large; the default applies"
                );
                DEFAULT_SESSION_FILE_QUOTA_COUNT
            }),
        }
    }
}

/// Features this host implements.
const HOST_FEATURES: &[&str] = &[
    harw_protocol::fleet_turn::FEATURE,
    harw_protocol::onion_rollover::hub_observer::managed_status::MANAGED_OWNER_STATUS_FEATURE,
    harw_protocol::onion_rollover::hub_observer::genesis_status::GENESIS_OWNER_STATUS_FEATURE,
    features::CLOUD_ASSISTANT_V1,
    features::CLOUD_ASSISTANT_RECALL_V1,
    features::CLOUD_ASSISTANT_MODELS_V1,
    features::CLOUD_ASSISTANT_SHARED_V1,
    features::CLOUD_ASSISTANT_CANCEL_V1,
    features::AUTO_TITLE_CAS_V1,
    features::AUTO_TITLE_SEED_V1,
    features::SESSION_DREAM_ROWS_V1,
    features::SESSION_SYSTEM_ROWS_V1,
    features::EXISTING_PROJECT_ASSIGNMENT_V1,
    features::COMPACT,
    features::HISTORY,
    features::BACKGROUND_RESULTS_V1,
    features::CHILD_FRAMES,
    features::TOOLS,
    features::GATEWAY,
    features::COMPACT_REASONING,
    features::JOB_FRAMES,
    features::PROJECTS,
    features::MANAGE,
    features::STEPUP,
    features::UIA_MODELS_STEPUP_V1,
    features::IMAGES,
    features::MEDIA,
    features::SESSION_MEDIA_PREVIEW_V1,
    features::SESSION_FILES_V1,
    features::STAGED_IMAGES_V1,
    features::OVERVIEW,
    features::AGENT_SELECT_V1,
    features::AGENT_GRAPH_V1,
    features::PLAN_STATUS_V1,
    features::ARCHIVE_CHECKPOINT_V1,
    features::ARCHIVE_RETAINED_REWRITE_V1,
    features::EXACT_REWIND_V1,
    features::EXACT_REWIND_RECEIPT_V1,
    features::EXACT_TURN_INTERRUPT_V1,
    features::CLOUD_FILES_V1,
    harw_protocol::cloud_files_v2::CLOUD_FILES_V2_FEATURE,
    features::DOD_READ_V1,
    features::DOD_LOCAL_BINDINGS_V1,
    features::DOD_VERDICTS_V1,
    features::DOD_HISTORY_V1,
    features::DOD_FEED_V1,
    features::DOD_INBOX_V1,
    features::DOD_ANSWER_V1,
    features::DOD_ANSWER_RECEIPT_V1,
    features::DOD_INBOX_PAGES_V1,
    features::DOD_ASSIGNED_V1,
    features::DOD_ASSIGNED_DETAIL_V1,
    features::DOD_OVERVIEW_V1,
    features::CLOUD_LIBRARY_V1,
    features::MANUAL_CLOUD_WORK_V1,
    features::DIRECT_OWNER_STATUS_V1,
    features::DIRECT_OWNER_STATUS_FENCED_V1,
    harw_protocol::device_access::FEATURE,
    features::PROJECT_MEMORY_V1,
    harw_protocol::channel::PROJECT_MEMORY_VISITS_V1,
];

/// Features that exist only from [`TOOL_GATEWAY_WIRE_MINOR`] on.
const R18_FEATURES: &[&str] = &[features::TOOLS, features::GATEWAY];

/// Features that exist only from [`PROJECTS_WIRE_MINOR`] on. Granted with or
/// without sharing (a client then shows its empty state).
const PROJECT_FEATURES: &[&str] = &[features::PROJECTS];

/// Features that exist only from [`MANAGE_WIRE_MINOR`] on (contract K-W3c
/// §8.2 no. 9). Each step-up scope needs `manage` and its own backend grant.
const MANAGE_FEATURES: &[&str] = &[
    features::MANAGE,
    features::STEPUP,
    features::UIA_MODELS_STEPUP_V1,
    features::OVERVIEW,
];

/// Answer of a session action on a profile session without a host record.
const TEXT_SESSION_NOT_HOSTED: &str = "Session läuft nicht auf dem Gateway; erst übernehmen";
/// Answer of a session action without a session (normally refused by the ops backend already).
const TEXT_SESSION_REQUIRED: &str = "braucht eine Session";

/// Denied: the project key is unknown or its root failed validation.
const DENIED_UNKNOWN_PROJECT: &str = "unbekanntes Projekt";
/// Denied: the session's first record is not a CLI session.
const DENIED_FOREIGN_ORIGIN: &str = "Session stammt nicht aus der TUI";
/// Denied: the session has no valid working directory.
const DENIED_NO_WORKDIR: &str = "Session hat keinen gültigen Arbeitsordner";
/// Busy: the loaded core of the session is in use, so it cannot change folder.
const BUSY_PROJECT_CHANGE: &str =
    "the project cannot be changed while a turn runs or an approval waits";
/// Busy: the loaded core of the session still has running child agents.
const BUSY_PROJECT_AGENTS: &str = "the project cannot be changed while agents of this session run";
/// Denied: the metadata of a fork source is unreadable.
const DENIED_FORK_PROJECT_UNKNOWN: &str =
    "the project of the source chat cannot be read; nothing was copied";
/// Denied: the folder a fork source names is gone or not admitted here.
const DENIED_FORK_FOLDER_MISSING: &str =
    "the folder of the source chat is missing or not available; nothing was copied";
/// Denied: the stored project root of a fork source is not its admitted folder.
const DENIED_FORK_PROJECT_UNVERIFIED: &str = "The displayed chat project could not be verified";
/// Denied: the fork would be written to another store than its source.
const DENIED_FORK_FOREIGN_STORE: &str = "Fork destination is outside the source profile";

/// One live connection as `gateway.connections.list` shows it.
struct ConnEntry {
    identity: ClientIdentity,
    label: String,
    principal: PrincipalSummary,
    tenant: Option<TenantId>,
    device: Option<DeviceId>,
    agent: Option<String>,
    granted: Option<ClientCaps>,
    since: jiff::Timestamp,
}

struct AttachEntry {
    connection: ConnectionId,
    plan_attachment: Option<u64>,
    device: Option<DeviceId>,
    queue: AttachmentQueue,
    presence: PresenceEntry,
    /// The connection negotiated feature `projects` (receives `holder`).
    projects: bool,
}

/// Folder and project a fork takes over from its source.
#[derive(Clone)]
struct ForkFolder {
    cwd: PathBuf,
    project_root: Option<PathBuf>,
    project_key: Option<String>,
}

/// The real path of a session store, looked up off the async runtime.
async fn canonical_root(path: PathBuf) -> Result<PathBuf, HostError> {
    let found = tokio::task::spawn_blocking(move || std::fs::canonicalize(path))
        .await
        .map_err(|_| HostError::Storage("Session store lookup stopped".into()))?;
    Ok(found?)
}

struct SlotState {
    record: HostedSessionRecord,
    arbiter: Arbiter,
    chat: app_chat::Correlation,
    ring: LiveRing,
    /// Last turn that ended here; its late events never reopen it.
    ended_turn: Option<TurnId>,
    /// Terminal frame of the last finished turn. The ring drops it at
    /// settlement, but a client that lost its connection just before still
    /// needs it on re-attach.
    last_terminal: Option<FrameEnvelope>,
    /// Transcript sequence of the next durable record (cached head).
    durable_head: u64,
    attachments: Vec<AttachEntry>,
    cancel: Option<watch::Sender<bool>>,
    pending_settings: Vec<Setting>,
    /// A turn is parked on an approval.
    parked: bool,
    /// The exact request emitted by the current driver leg.
    driver_approval: Option<ApprovalRequest>,
    /// Separate checkout decision. It never parks or resumes a model turn.
    patch_review: Option<patch_issuer::Waiting>,
    /// Dropped when the exact request resolves or the slot closes.
    approval_deadline: Option<oneshot::Sender<()>>,
    /// Profile session read without a hosted record: `record` is a
    /// synthetic in-memory view and is never saved.
    ephemeral: bool,
    /// Session lease held for the host's turns (shared profile store only),
    /// from the submit until the final turn outcome.
    lease: Option<SessionLease>,
    /// Transcript head the driver's cached state reflects (set when a host
    /// turn ends). `None`: the driver hydrates from the transcript.
    driver_head: Option<u64>,
    /// Last move of `durable_head` that only this process's own bookkeeping
    /// caused, as `(from, to)`. Clients get no frame for it. It counts only
    /// while `durable_head` is still `to`.
    own_advance: Option<(u64, u64)>,
    /// The loaded core no longer fits, for example after a change to its
    /// project. It is dropped once its child agents have ended.
    core_outdated: bool,
    /// Lease holder last announced to `projects` attachments.
    seen_holder: Option<HolderInfo>,
    /// Principal and `client_msg_id` of the last compaction that was started;
    /// a repeated request does not start a second one.
    last_compact: Option<(String, String)>,
    /// The user removed their limits since the host started. The driver may
    /// still know them, so it gets the defaults with every turn, as it would
    /// get stored limits.
    limits_reset: bool,
    /// Results of child agents may wait for a background turn.
    background_ready: bool,
    /// A task will try the waiting background turn again.
    background_retry: bool,
    /// Durable head when the current background turn began: a client that has
    /// not seen the turn yet still submits against it.
    background_base: Option<u64>,
    /// Open approvals of child agents, and closed ones until their timeout is
    /// recorded. They never park the root turn.
    child_approvals: Vec<agent_sessions::ChildApproval>,
    /// Stops asked for by an assistant that wait for the end of this turn.
    control_stops: Vec<session_control::PendingStop>,
}

impl SlotState {
    fn new(record: HostedSessionRecord, limits: ArbiterLimits, head: u64, ephemeral: bool) -> Self {
        Self {
            record,
            arbiter: Arbiter::new(limits),
            chat: app_chat::Correlation::default(),
            ring: LiveRing::default(),
            ended_turn: None,
            last_terminal: None,
            durable_head: head,
            attachments: Vec::new(),
            cancel: None,
            pending_settings: Vec::new(),
            parked: false,
            driver_approval: None,
            patch_review: None,
            approval_deadline: None,
            ephemeral,
            lease: None,
            driver_head: None,
            own_advance: None,
            core_outdated: false,
            seen_holder: None,
            last_compact: None,
            limits_reset: false,
            background_ready: false,
            background_retry: false,
            background_base: None,
            child_approvals: Vec::new(),
            control_stops: Vec::new(),
        }
    }
}

struct Slot {
    id: SessionId,
    state: Mutex<SlotState>,
}

impl Slot {
    fn lock(&self) -> Result<MutexGuard<'_, SlotState>, HostError> {
        self.state
            .lock()
            .map_err(|_| HostError::Storage("session slot poisoned".into()))
    }
}

struct HostInner {
    config: HostConfig,
    epoch: u64,
    records: RecordStore,
    transcripts: Arc<dyn TranscriptSource>,
    approvals: Arc<dyn ApprovalBackend>,
    driver: Arc<dyn TurnDriver>,
    execution_creators: Mutex<HashMap<SessionId, ClientIdentity>>,
    /// Sessions that may continue with results from before a restart.
    handoffs: Mutex<agent_sessions::HandoffSearch>,
    archive_checkpoint_storage: Mutex<()>,
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    cloud_files: std::sync::OnceLock<Arc<harw_cloud_files::Publisher>>,
    /// Locked while this process serves the Cloud Files store.
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    cloud_files_claim: std::sync::OnceLock<std::fs::File>,
    cloud_library: std::sync::OnceLock<Arc<CloudLibrary>>,
    dod_read: std::sync::OnceLock<crate::dod_read::DodReadService>,
    dod_overview: std::sync::OnceLock<dod_overview::Publisher>,
    dod_wake: std::sync::OnceLock<dod_wake::Service>,
    application_audit: std::sync::OnceLock<std::sync::Weak<crate::dod_read::LocalDodService>>,
    human_decision: Mutex<()>,
    slots: Mutex<HashMap<SessionId, Arc<Slot>>>,
    revoked_devices: Mutex<HashSet<DeviceId>>,
    revoked_connections: Mutex<HashSet<ConnectionId>>,
    owner_epoch_effect: Mutex<()>,
    draining: std::sync::atomic::AtomicBool,
    /// R18 gateway tool host (tools, agent registry, in-flight calls).
    tools: ToolHost,
    /// R18 live connections (`gateway.connections.list`).
    connections: Mutex<BTreeMap<ConnectionId, ConnEntry>>,
    /// R18 configured listeners (`gateway.listeners.*`).
    listeners: crate::listeners::ListenerRegistry,
    /// Sharing of profile (TUI) sessions; `None` without sharing.
    profile: Option<ProfileShare>,
    /// Present only when this host constructed both profile stores itself.
    profile_journals: Option<Arc<profile_journals::ProfileJournals>>,
    /// Minor-4 operations backend (`manage`/`stepup`); empty until
    /// [`SessionHost::install_ops`].
    ops: std::sync::OnceLock<Arc<dyn OpsPort>>,
    /// Backend of the `overview` feature (global jobs and agents views); empty
    /// until [`SessionHost::install_overview`].
    overview: std::sync::OnceLock<Arc<crate::overview::Overview>>,
    plan_status: std::sync::OnceLock<Arc<dyn plan_status::PlanStatusSource>>,
    device_access: std::sync::OnceLock<device_access::Installed>,
    app_jobs: std::sync::OnceLock<Arc<dyn AppJobService>>,
    cloud_assistant: std::sync::OnceLock<Arc<crate::cloud_assistant::CloudAssistant>>,
    user_memberships: std::sync::OnceLock<Arc<dyn crate::membership::UserMembershipResolver>>,
    owner_process: std::sync::OnceLock<owner_relay::ProcessCoordinates>,
    #[cfg(feature = "owner-creation-receipts")]
    owner_creation: std::sync::OnceLock<crate::owner_creation::InstalledOwnerCreation>,
    direct_owner_placement:
        std::sync::OnceLock<Arc<dyn owner_relay::DirectOwnerPlacementAuthority>>,
    fleet_turns: std::sync::OnceLock<fleet_turn::HostedFleetTurns>,
    persistent_uia: std::sync::OnceLock<persistent_uia::MountedAssistantAuthority>,
    /// Called for each message of a person; empty until
    /// [`SessionHost::install_user_activity`].
    user_activity: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    owner_observation_reservations: owner_relay::reservation::OwnerObservationReservations,
    /// Taken before a slot lock by controls of an assistant.
    session_control: session_control::Gate,
}

/// The persistent session host. Cheap to clone.
#[derive(Clone)]
pub struct SessionHost {
    inner: Arc<HostInner>,
}

impl std::fmt::Debug for SessionHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHost")
            .field("epoch", &self.inner.epoch)
            .field("state_dir", &self.inner.config.state_dir)
            .finish_non_exhaustive()
    }
}

impl SessionHost {
    /// Open the host: bump the host epoch and mark sessions that were
    /// running, queued or waiting on an approval as `Interrupted`
    /// (PL-65 §2.2 restart recovery, RP-03).
    pub fn open(
        config: HostConfig,
        driver: Arc<dyn TurnDriver>,
        transcripts: Arc<dyn TranscriptSource>,
        approvals: Arc<dyn ApprovalBackend>,
    ) -> Result<Self, HostError> {
        Self::open_with_tools(config, driver, transcripts, approvals, ToolHost::disabled())
    }

    /// Like [`SessionHost::open`], with the R18 gateway tool host. Tool
    /// approvals must be issued into the same store as `approvals`
    /// ([`crate::tool_host::ToolHostBuilder::approvals`]).
    pub fn open_with_tools(
        config: HostConfig,
        driver: Arc<dyn TurnDriver>,
        transcripts: Arc<dyn TranscriptSource>,
        approvals: Arc<dyn ApprovalBackend>,
        tools: ToolHost,
    ) -> Result<Self, HostError> {
        Self::open_inner(config, driver, transcripts, approvals, tools, None, None)
    }

    /// Like [`SessionHost::open_with_tools`], sharing the profile sessions of
    /// `share.index` (plan §3.2). `transcripts` must read the same store as
    /// `share.index.sessions_root()`. [`SessionHost::open`] and
    /// [`SessionHost::open_with_tools`] never share.
    pub fn open_with_profile(
        config: HostConfig,
        driver: Arc<dyn TurnDriver>,
        transcripts: Arc<dyn TranscriptSource>,
        approvals: Arc<dyn ApprovalBackend>,
        tools: ToolHost,
        share: ProfileShare,
    ) -> Result<Self, HostError> {
        Self::open_inner(
            config,
            driver,
            transcripts,
            approvals,
            tools,
            Some(share),
            None,
        )
    }

    fn open_inner(
        config: HostConfig,
        driver: Arc<dyn TurnDriver>,
        transcripts: Arc<dyn TranscriptSource>,
        approvals: Arc<dyn ApprovalBackend>,
        tools: ToolHost,
        profile: Option<ProfileShare>,
        profile_journals: Option<Arc<profile_journals::ProfileJournals>>,
    ) -> Result<Self, HostError> {
        let records = RecordStore::new(&config.state_dir);
        let epoch = records.next_epoch()?;
        let interrupted = records.recover_after_restart(epoch)?;
        if !interrupted.is_empty() {
            tracing::info!(
                count = interrupted.len(),
                epoch,
                "session host: interrupted sessions from previous epoch"
            );
        }
        let host = Self {
            inner: Arc::new(HostInner {
                config,
                epoch,
                records,
                transcripts,
                approvals,
                driver,
                execution_creators: Mutex::new(HashMap::new()),
                handoffs: Mutex::default(),
                archive_checkpoint_storage: Mutex::new(()),
                #[cfg(all(target_os = "linux", feature = "onion-files"))]
                cloud_files: std::sync::OnceLock::new(),
                #[cfg(all(target_os = "linux", feature = "onion-files"))]
                cloud_files_claim: std::sync::OnceLock::new(),
                cloud_library: std::sync::OnceLock::new(),
                dod_read: std::sync::OnceLock::new(),
                dod_overview: std::sync::OnceLock::new(),
                dod_wake: std::sync::OnceLock::new(),
                application_audit: std::sync::OnceLock::new(),
                human_decision: Mutex::new(()),
                slots: Mutex::new(HashMap::new()),
                revoked_devices: Mutex::new(HashSet::new()),
                revoked_connections: Mutex::new(HashSet::new()),
                owner_epoch_effect: Mutex::new(()),
                draining: std::sync::atomic::AtomicBool::new(false),
                tools,
                connections: Mutex::new(BTreeMap::new()),
                listeners: crate::listeners::ListenerRegistry::default(),
                profile,
                profile_journals,
                ops: std::sync::OnceLock::new(),
                overview: std::sync::OnceLock::new(),
                plan_status: std::sync::OnceLock::new(),
                device_access: std::sync::OnceLock::new(),
                app_jobs: std::sync::OnceLock::new(),
                cloud_assistant: std::sync::OnceLock::new(),
                user_memberships: std::sync::OnceLock::new(),
                owner_process: std::sync::OnceLock::new(),
                #[cfg(feature = "owner-creation-receipts")]
                owner_creation: std::sync::OnceLock::new(),
                direct_owner_placement: std::sync::OnceLock::new(),
                fleet_turns: std::sync::OnceLock::new(),
                persistent_uia: std::sync::OnceLock::new(),
                user_activity: std::sync::OnceLock::new(),
                owner_observation_reservations: Default::default(),
                session_control: session_control::Gate::default(),
            }),
        };
        host.inner.forget_deleted_project_chats();
        Ok(host)
    }

    /// Install a separated creation-only authority after protected startup.
    /// Launcher must hold and revalidate the canonical private writer guard.
    /// No connected device, shared host or ordinary RPC can install it.
    ///
    /// # Errors
    /// Refuses sharing, a draining/unprotected host or conflicting setup.
    #[cfg(feature = "owner-creation-receipts")]
    pub fn install_owner_creation_authority(
        &self,
        authority: crate::owner_creation::OwnerCreationAuthority,
        guard_is_live: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<(), HostError> {
        if self.inner.profile.is_some()
            || self.inner.is_draining()
            || self.inner.owner_process.get().is_some()
        {
            return Err(HostError::Denied(
                "owner creation authority requires an isolated writer".into(),
            ));
        }
        let installed =
            crate::owner_creation::InstalledOwnerCreation::new(authority, guard_is_live)?;
        self.inner
            .owner_creation
            .set(installed)
            .map_err(|_| HostError::Denied("owner creation authority is already installed".into()))
    }

    /// Export only evidence for this exact current isolated producer to
    /// trusted local composition, never through the device session wire.
    ///
    /// # Errors
    /// Refuses absent, inconsistent, stale or unguarded evidence.
    #[cfg(feature = "owner-creation-receipts")]
    pub fn owner_creation_receipt(
        &self,
        tenant: &TenantId,
        session: &SessionId,
    ) -> Result<crate::owner_creation::OwnerCreationReceipt, HostError> {
        let unavailable = || HostError::Denied("owner creation evidence is unavailable".into());
        let authority = self.inner.owner_creation.get().ok_or_else(unavailable)?;
        if self.inner.is_draining() {
            return Err(unavailable());
        }
        authority.check_live()?;
        let receipt = crate::owner_creation::read_owner_creation_receipt(
            &self.inner.config.state_dir,
            tenant,
            session,
        )?;
        if receipt.claims().epoch.get() != self.inner.epoch
            || !authority.verifies(&receipt)
            || self.inner.is_draining()
        {
            return Err(unavailable());
        }
        authority.check_live()?;
        Ok(receipt)
    }

    /// Mount once on the paired listener only. No grant is implied by mounting.
    ///
    /// # Errors
    /// Rejects replacing a live service.
    pub fn install_app_jobs(&self, service: Arc<dyn AppJobService>) -> Result<(), HostError> {
        self.inner.app_jobs.set(service)
            .map_err(|_| HostError::Protocol("App jobs already configured".into()))
    }

    /// Install the separate Cloud Assistant for this server-side profile.
    /// No feature is offered by embedded or local hosts without this service.
    pub fn install_cloud_assistant(
        &self,
        assistant: Arc<crate::cloud_assistant::CloudAssistant>,
    ) -> Result<(), HostError> {
        self.inner
            .cloud_assistant
            .set(assistant)
            .map_err(|_| HostError::Protocol("Cloud Assistant already configured".into()))
    }

    /// Mount trusted current membership lookup on a specific authenticated
    /// ingress. It does not extend the capability ceiling or expose an RPC.
    ///
    /// # Errors
    /// A second installation on the same host is rejected.
    pub fn install_user_memberships(
        &self,
        resolver: Arc<dyn crate::membership::UserMembershipResolver>,
    ) -> Result<(), HostError> {
        self.inner
            .user_memberships
            .set(resolver)
            .map_err(|_| HostError::Protocol("User membership authority already configured".into()))
    }

    /// Validate the listener's authenticated candidate-probe recipient
    /// without opening a session or issuing a domain grant.
    #[doc(hidden)]
    pub async fn verify_rollover_recipient(
        &self,
        identity: &ClientIdentity,
        revision: u64,
        policy_revision: u64,
    ) -> Result<bool, HostError> {
        let current = || {
            !self.inner.is_draining()
                && !self.inner.is_revoked(identity)
                && identity.zone == harw_types::TrustZone::Remote
                && identity.strength == harw_types::AuthStrength::MutualTls
                && identity.device.is_some()
                && identity.agent.is_none()
        };
        if revision == 0 || policy_revision == 0 || !current() {
            return Ok(false);
        }
        let Some(resolver) = self.inner.user_memberships.get().cloned() else {
            return Ok(false);
        };
        let member = identity.clone();
        let verified = tokio::task::spawn_blocking(move || {
            resolver
                .resolve_rollover(&member, policy_revision)
                .map(|result| {
                    result
                        .is_some_and(|row| row.issued_revision == revision && row.matches(&member))
                })
        })
        .await
        .map_err(|_| HostError::Storage("Current user membership lookup stopped".into()))??;
        Ok(verified && current())
    }

    /// Host epoch (increments on every open).
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.inner.epoch
    }

    /// Activate bounded service observations for this host's protected Unix
    /// mount only. A second listener cannot take over an existing host epoch.
    pub fn bind_application_audit(&self, service: &Arc<crate::dod_read::LocalDodService>) {
        let _ = self.inner.application_audit.set(Arc::downgrade(service));
    }

    /// Return a write-only sink scoped to the already authenticated tenant.
    #[must_use]
    pub fn application_audit(&self, tenant: Option<&TenantId>) -> crate::ApplicationAudit {
        self.inner.scoped_application_audit(tenant)
    }

    /// What this enrolled owner device did itself on this host, linked to the
    /// findings of `snapshot`. Never the window of the local operator. None if
    /// this host cannot observe it. Blocks on the evidence source.
    #[must_use]
    pub fn owner_dod_activity(
        &self,
        member: &crate::membership::VerifiedUserMembership,
        snapshot: &harw_protocol::dod::Snapshot,
    ) -> Option<harw_protocol::dod::ApplicationWindow> {
        if self.is_draining() {
            return None;
        }
        let service = self.inner.application_audit.get()?.upgrade()?;
        // Without this source nothing can name a finding. That is unknown.
        let targets = (service.observations.as_ref()?)(snapshot);
        let shown = self.inner.own_ordinary_sessions(member);
        service
            .application
            .owner_window(member, &shown, self.epoch(), snapshot, &targets)
            .filter(|_| !self.is_draining())
    }

    /// Point-in-time liveness of a locally composed owner grant.
    #[must_use]
    pub fn admits_owner_epoch(&self, expected: std::num::NonZeroU64) -> bool {
        self.epoch() == expected.get()
            && !self.is_draining()
            && self.inner.records.is_current_epoch(expected.get())
    }

    /// Commit one immediate owner effect under the durable epoch and drain
    /// fences. The caller must enforce the grant, endpoint and job lease.
    /// The effect must not call drain or reacquire this fence.
    pub fn with_live_owner_epoch<T>(
        &self,
        expected: std::num::NonZeroU64,
        effect: impl FnOnce() -> T,
    ) -> Option<T> {
        let _decision = self.inner.owner_epoch_effect.lock().ok()?;
        if self.epoch() != expected.get() || self.is_draining() {
            return None;
        }
        self.inner
            .records
            .with_current_epoch(expected.get(), effect)
    }

    /// Commit an authorized model choice or reconcile its catalog route. The
    /// caller holds the separate membership and policy guards and must use
    /// a nonblocking profile or catalog lock. This fence grants no authority.
    /// No network I/O, host re-entry or other owner effects are permitted.
    ///
    /// Each store serializes its own edits. Keep the durable epoch stable
    /// alongside ordinary approval replay, excluding restart and drain.
    /// Returns None if the host or epoch is unavailable.
    pub fn with_live_catalog_epoch(
        &self,
        expected: std::num::NonZeroU64,
        transaction: impl FnOnce() -> Result<(), HostError>,
    ) -> Option<Result<(), HostError>> {
        let _decision = self.inner.owner_epoch_effect.try_lock().ok()?;
        if self.epoch() != expected.get() || self.is_draining() {
            return None;
        }
        self.inner
            .records
            .with_stable_epoch(expected.get(), transaction)
    }

    /// Install the operations backend of the minor-4 `manage`/`stepup`
    /// methods (contract K-W3c §8.2). Without it hello never grants these
    /// features and the methods are denied. Installing twice is refused.
    pub fn install_ops(&self, ops: Arc<dyn OpsPort>) -> Result<(), HostError> {
        self.inner
            .ops
            .set(ops)
            .map_err(|_| HostError::Protocol("ops already installed".into()))
    }

    /// Install the backend of the `overview` feature (`jobs.*`, `agents.*`).
    /// Without it hello never grants the feature and the methods are denied.
    /// Installing twice is refused.
    pub fn install_overview(
        &self,
        overview: Arc<crate::overview::Overview>,
    ) -> Result<(), HostError> {
        self.inner
            .overview
            .set(overview)
            .map_err(|_| HostError::Protocol("overview already installed".into()))
    }

    /// Install a callback that runs for each message of a person to a hosted
    /// session or an assistant, never for automatic work. It gets no content
    /// and must not block.
    ///
    /// # Errors
    /// Installing twice is refused.
    pub fn install_user_activity(
        &self,
        note: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<(), HostError> {
        self.inner
            .user_activity
            .set(note)
            .map_err(|_| HostError::Protocol("user activity already installed".into()))
    }

    /// Let sessions continue with results that their child agents left before
    /// a restart. Call it once the host is set up; later calls do nothing.
    ///
    /// A session whose execution needs its creator waits until that client
    /// says hello. Without a Tokio runtime the search starts with the next
    /// hello.
    pub fn resume_handoffs(&self) {
        agent_sessions::resume_handoffs(&self.inner);
    }

    /// Mount a locally initialized, source-bound Cloud Files policy.
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    pub fn install_cloud_files(
        &self,
        state_dir: &std::path::Path,
        source: &str,
    ) -> std::io::Result<()> {
        let publisher = harw_cloud_files::Publisher::open(state_dir, source)?;
        self.inner
            .cloud_files
            .set(Arc::new(publisher))
            .map_err(|_| std::io::Error::other("Cloud Files already configured"))
    }

    /// Explicitly mount /root for currently enrolled Owner devices with individual export grants.
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    pub fn install_owner_root_files(
        &self,
        state_dir: &std::path::Path,
        source: &str,
    ) -> std::io::Result<()> {
        let publisher = harw_cloud_files::Publisher::open_owner_root(state_dir, source)?;
        self.inner
            .cloud_files
            .set(Arc::new(publisher))
            .map_err(|_| std::io::Error::other("Cloud Files already configured"))
    }

    /// Install Cloud Library only from trusted gateway composition, before listeners start.
    /// The server retains ciphertext under its dedicated host profile and device scopes.
    pub fn install_cloud_library(
        &self,
        profile: &std::path::Path,
        key_file: &std::path::Path,
    ) -> Result<(), HostError> {
        let backend = CloudLibrary::open(&self.inner.config.state_dir, profile, key_file)?;
        self.inner
            .cloud_library
            .set(Arc::new(backend))
            .map_err(|_| HostError::Protocol("cloud library already installed".into()))
    }

    /// A port bound to one authenticated client. The identity is fixed for
    /// the lifetime of the connection.
    pub fn connect(&self, identity: ClientIdentity) -> Result<HostConnection, HostError> {
        self.connect_with_presence(identity, true)
    }

    pub(crate) fn connect_tool_agent(
        &self,
        identity: ClientIdentity,
    ) -> Result<HostConnection, HostError> {
        self.connect_with_presence(identity, false)
    }

    fn connect_with_presence(
        &self,
        identity: ClientIdentity,
        ordinary_presence: bool,
    ) -> Result<HostConnection, HostError> {
        // Both workspace-tool listeners enter here. Do not retain an
        // operator label supplied by an agent mapper, even transiently in
        // the connection registry, approval routing or application audit.
        let identity = identity.bind_remote_tool_peer()?;
        identity.validate()?;
        let audit = (identity.device.is_some()
            && identity.authenticated_node.is_some()
            && identity.authenticated_key_fingerprint.is_some())
        .then(|| {
            self.application_audit(identity.tenant.as_ref())
                .for_identity(&identity)
        });
        let result = self.connect_validated(identity, ordinary_presence);
        if let Some(audit) = audit {
            audit.record(if result.is_ok() {
                ApplicationEvent::DeviceAdmitted
            } else {
                ApplicationEvent::DeviceRefused
            });
        }
        result
    }

    fn connect_validated(
        &self,
        identity: ClientIdentity,
        ordinary_presence: bool,
    ) -> Result<HostConnection, HostError> {
        if self.inner.is_revoked(&identity) {
            return Err(HostError::Revoked);
        }
        if self.inner.is_draining() {
            return Err(HostError::Denied("host is draining".into()));
        }
        if let Some(agent) = &identity.agent {
            #[cfg(feature = "read-only-workspace-tools")]
            self.inner.tools.check_read_only_agent(&identity)?;
            self.inner
                .check_agent_registration(agent, identity.tenant.as_ref())?;
        }
        if ordinary_presence {
            let entry = ConnEntry {
                identity: identity.clone(),
                label: identity.label.clone(),
                principal: identity.principal_summary(),
                tenant: identity.tenant.clone(),
                device: identity.device.clone(),
                agent: identity.agent.as_ref().map(|agent| agent.id.clone()),
                granted: None,
                since: jiff::Timestamp::now(),
            };
            self.inner
                .connections
                .lock()
                .map_err(|_| HostError::Storage("connection table poisoned".into()))?
                .insert(identity.connection, entry);
        }
        Ok(HostConnection {
            host: Arc::clone(&self.inner),
            identity,
            ordinary_presence,
            app_visit: Arc::new(AtomicBool::new(false)),
            app_closed: None,
            transport_admission: None,
            hello_observer: None,
            client_domain: None,
            granted: Mutex::new(None),
            #[cfg(feature = "read-only-workspace-tools")]
            workspace_tool_transport_retired: AtomicBool::new(false),
            wire_minor: AtomicU32::new(0),
            projects: AtomicBool::new(false),
            manage: AtomicBool::new(false),
            stepup: AtomicBool::new(false),
            uia_stepup: AtomicBool::new(false),
            overview: AtomicBool::new(false),
            plan_status: AtomicBool::new(false),
            device_access: AtomicBool::new(false),
            project_memory: project_memory::Visit::default(),
            agent_select: AtomicBool::new(false),
            agent_graph: AtomicBool::new(false),
            local_plan_bind: Mutex::new(None),
            plan_status_carrier: std::sync::OnceLock::new(),
            cloud_assistant: AtomicBool::new(false),
            cloud_assistant_recall: AtomicBool::new(false),
            cloud_assistant_models: AtomicBool::new(false),
            cloud_assistant_shared: AtomicBool::new(false),
            cloud_assistant_cancel: AtomicBool::new(false),
            auto_title: AtomicBool::new(false),
            auto_title_seed: AtomicBool::new(false),
            dream_session_rows: AtomicBool::new(false),
            system_session_rows: AtomicBool::new(false),
            existing_project_assignment: AtomicBool::new(false),
            archive_checkpoints: AtomicBool::new(false),
            media_preview: media_preview::PreviewState::new(),
            session_files: AtomicBool::new(false),
            staged_images: AtomicBool::new(false),
            file_read_cache: Mutex::new(None),
            archive_retained_rewrites: AtomicBool::new(false),
            exact_rewind: AtomicBool::new(false),
            #[cfg(all(target_os = "linux", feature = "onion-files"))]
            files_session: None,
            cloud_files: AtomicBool::new(false),
            dod_read_negotiated: AtomicBool::new(false),
            dod_local_bindings_negotiated: AtomicBool::new(false),
            dod_verdicts_negotiated: AtomicBool::new(false),
            dod_history_negotiated: AtomicBool::new(false),
            dod_feed_negotiated: AtomicBool::new(false),
            dod_inbox_negotiated: AtomicBool::new(false),
            dod_answer_negotiated: AtomicBool::new(false),
            dod_receipt_negotiated: AtomicBool::new(false),
            dod_pages_negotiated: AtomicBool::new(false),
            dod_assigned_negotiated: AtomicBool::new(false),
            dod_assigned_detail_negotiated: AtomicBool::new(false),
            dod_overview: Arc::new(dod_overview::Visit::default()),
            dod_wake: std::sync::OnceLock::new(),
            dod_read_current: None,
            dod_answer_current: None,
            dod_projection_visit: false,
            dod_policy_gate: None,
            dod_carrier_gate: std::sync::OnceLock::new(),
            local_dod: None,
            cloud_library: AtomicBool::new(false),
            manual_cloud_work: AtomicBool::new(false),
            direct_owner_status: None,
            direct_owner_status_negotiated: AtomicBool::new(false),
            fleet_turn_onion: None,
            persistent_uia_client: None,
            persistent_uia_send: None,
            persistent_uia_delivery: None,
            fleet_turn_negotiated: AtomicBool::new(false),
            fenced_direct_owner_status_negotiated: AtomicBool::new(false),
        })
    }

    /// Revoke a device: refuse new calls, close its streams with `Revoked`,
    /// drop its queued inputs and cancel its in-flight tool calls (W00 §7,
    /// REV-01, R18 §7).
    pub fn revoke_device(&self, device: &DeviceId) {
        let newly_revoked = {
            let _decision = self.inner.human_decision.lock();
            self.inner
                .revoked_devices
                .lock()
                .is_ok_and(|mut revoked| revoked.insert(device.clone()))
        };
        if newly_revoked {
            self.inner
                .audit_device(device, ApplicationEvent::DeviceRevoked);
        }
        for connection in self
            .inner
            .connections_where(|entry| entry.device.as_ref() == Some(device))
        {
            self.inner
                .tools
                .cancel_connection(connection, "device revoked");
            if let Some(assistant) = self.inner.cloud_assistant.get() {
                assistant.cancel_connection(connection);
            }
        }
        self.inner
            .close_matching(|entry| entry.device.as_ref() == Some(device), revoked_frame);
    }

    /// Authenticated facts still retained by this host, including detached
    /// session creators. Only trusted policy monitors should consume these.
    #[must_use]
    pub fn authenticated_identities(&self) -> Vec<ClientIdentity> {
        let mut identities = BTreeMap::new();
        if let Ok(connections) = self.inner.connections.lock() {
            identities.extend(
                connections
                    .iter()
                    .map(|(id, entry)| (*id, entry.identity.clone())),
            );
        }
        if let Ok(creators) = self.inner.execution_creators.lock() {
            identities.extend(
                creators
                    .values()
                    .map(|identity| (identity.connection, identity.clone())),
            );
        }
        identities
            .into_values()
            .filter(|identity| !self.inner.is_revoked(identity))
            .collect()
    }

    /// Devices whose authenticated facts remain live in this process, including
    /// creators whose transports detached. Used by trusted policy refresh.
    #[must_use]
    pub fn authenticated_devices(&self) -> Vec<DeviceId> {
        self.authenticated_identities()
            .into_iter()
            .filter_map(|identity| identity.device)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    }

    /// Invalidate old credentials when trusted device policy changes or cannot
    /// be read. This revokes existing connection ids, including detached creator
    /// facts, without banning freshly authenticated connections for the device.
    pub fn invalidate_device_policy(&self, device: &DeviceId) {
        self.inner
            .audit_device(device, ApplicationEvent::DevicePolicyInvalidated);
        let mut connections = self
            .inner
            .connections_where(|entry| entry.device.as_ref() == Some(device));
        if let Ok(creators) = self.inner.execution_creators.lock() {
            connections.extend(
                creators
                    .values()
                    .filter(|identity| identity.device.as_ref() == Some(device))
                    .map(|identity| identity.connection),
            );
        }
        connections.sort_unstable();
        connections.dedup();
        for connection in connections {
            self.inner.revoke_connection(connection);
        }
        if let Ok(mut creators) = self.inner.execution_creators.lock() {
            creators.retain(|_, identity| identity.device.as_ref() != Some(device));
        }
    }

    /// Revoke one connection (for example when its security context
    /// expired). Also cancels its in-flight tool calls (R18 §7).
    pub fn revoke_connection(&self, connection: ConnectionId) {
        self.inner.revoke_connection(connection);
    }

    /// Revoke an agent principal and every agent it delegated to: refuse
    /// their calls, close their streams with `Revoked` and cancel their
    /// in-flight tool calls (R18 §7). Returns the ids revoked by this call.
    pub fn revoke_agent(&self, agent: &str) -> Result<Vec<String>, HostError> {
        let revoked = self.inner.tools.agents().revoke(agent)?;
        self.inner
            .tools
            .cancel_agents(&revoked, "agent principal revoked");
        let connections: HashSet<ConnectionId> = self
            .inner
            .connections_where(|entry| {
                entry
                    .agent
                    .as_ref()
                    .is_some_and(|agent| revoked.contains(agent))
            })
            .into_iter()
            .collect();
        self.inner.close_matching(
            |entry| connections.contains(&entry.connection),
            revoked_frame,
        );
        Ok(revoked)
    }

    /// Drain: refuse new connections, turns and tool calls, tell every
    /// client when to come back, cancel running turns (they end
    /// `Interrupted` and resume after the restart by policy). In-flight
    /// tool calls finish (R18 §7).
    pub fn drain(&self, retry_after_ms: u64) {
        self.inner.drain(retry_after_ms);
    }

    /// True once [`SessionHost::drain`] ran.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.inner.is_draining()
    }

    /// Whether this identity was revoked on this host. It takes no decision
    /// lock, so currentness checks may ask it while they hold a policy lock.
    #[must_use]
    pub fn identity_is_revoked(&self, identity: &ClientIdentity) -> bool {
        self.inner.is_revoked(identity)
    }

    /// Order one immediate human effect with host drain and revocation. Route
    /// policy, carrier and any operation grant are checked by the effect's
    /// caller. Finish preparation before entry and release the gate before
    /// waiting for confirmation of the effect.
    pub fn with_current_human<T>(
        &self,
        identity: &ClientIdentity,
        effect: impl FnOnce() -> T,
    ) -> Option<T> {
        self.inner.with_current_human(identity, effect)
    }

    /// The R18 gateway tool host.
    #[must_use]
    pub fn tool_host(&self) -> &ToolHost {
        &self.inner.tools
    }

    /// The R18 agent principal registry (listeners resolve agent
    /// credentials here).
    #[must_use]
    pub fn agents(&self) -> &AgentRegistry {
        self.inner.tools.agents()
    }

    /// Bind the active agent principal `agent` (and with it every agent it
    /// delegates to) to `session` for gateway tool calls (R18 §4).
    ///
    /// A session admits `tool.list`/`tool.call`/`tool.cancel` only from the
    /// agent that created it, its delegates, and agents bound here — never
    /// from any other agent of the same tenant. This is a composition API
    /// (for example: a human creates the session, the host launches the UIA
    /// process for it), not a wire method; no payload can bind an agent.
    ///
    /// # Errors
    /// - [`HostError::NotFound`]: unknown session or agent.
    /// - [`HostError::Revoked`]: the agent is revoked.
    /// - [`HostError::Denied`]: the agent's tenant differs from the
    ///   session's tenant.
    pub fn bind_tool_agent(&self, session: &SessionId, agent: &str) -> Result<(), HostError> {
        let state = self.inner.tools.agents().state(agent)?;
        if state.revoked {
            return Err(HostError::Revoked);
        }
        let slot = self.inner.slot(session)?;
        let mut slot_state = slot.lock()?;
        if slot_state.record.tenant != state.tenant {
            return Err(HostError::Denied(
                "agent principal and session belong to different tenants".into(),
            ));
        }
        if !slot_state
            .record
            .tool_agents
            .iter()
            .any(|bound| bound == agent)
        {
            slot_state.record.tool_agents.push(agent.to_owned());
            self.inner.save(&mut slot_state);
        }
        Ok(())
    }

    pub(crate) fn require_agent_tool_workspace(
        &self,
        session: &SessionId,
        tenant: &TenantId,
        workspace: &harw_types::WorkspaceId,
    ) -> Result<(), HostError> {
        let slot = self.inner.slot(session)?;
        let state = slot.lock()?;
        if state.record.tenant.as_ref() != Some(tenant)
            || state.record.workspace.as_deref() != Some(workspace.as_str())
            || state.record.state.is_terminal()
        {
            return Err(HostError::NotFound);
        }
        Ok(())
    }

    /// Announce a configured listener (`gateway.listeners.*`). A listener
    /// with the same name is replaced.
    pub fn register_listener(&self, listener: GatewayListenerInfo) {
        self.inner.listeners.announce(listener);
    }

    /// Register serving custody for a logical or socket listener. The returned
    /// lease must live for the serving future; every derived inlet retires on
    /// Drop and cannot gain authority from a replacement with the same name.
    pub fn register_listener_scoped(
        &self,
        listener: GatewayListenerInfo,
    ) -> Result<crate::listeners::ListenerLease, HostError> {
        self.inner.listeners.acquire(listener)
    }

    /// Whether the listener `name` is enabled (`None`: unknown listener).
    /// Listener tasks poll this after `gateway.listeners.set`.
    #[must_use]
    pub fn listener_enabled(&self, name: &str) -> Option<bool> {
        self.inner.listeners.enabled(name)
    }

    /// Push a heartbeat frame to every attachment. Call from a timer task
    /// (see [`SessionHost::spawn_heartbeat`]).
    pub fn heartbeat(&self) {
        for slot in self.inner.all_slots() {
            if let Ok(state) = slot.lock() {
                state.publish_heartbeat(&slot.id);
            }
        }
    }

    /// Spawn the heartbeat timer on the current Tokio runtime. With sharing
    /// it also drives the profile head watch
    /// ([`SessionHost::poll_profile_heads`]) every
    /// [`HostConfig::profile_head_poll`].
    #[must_use]
    pub fn spawn_heartbeat(&self) -> tokio::task::JoinHandle<()> {
        let host = self.clone();
        let every = self.inner.config.heartbeat;
        let poll = self
            .inner
            .config
            .profile_head_poll
            .max(Duration::from_millis(100));
        let watch_heads = self.inner.share().is_some();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await;
            let mut heads = tokio::time::interval(poll);
            heads.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            heads.tick().await;
            loop {
                tokio::select! {
                    _ = tick.tick() => host.heartbeat(),
                    _ = heads.tick(), if watch_heads => host.poll_profile_heads(),
                }
            }
        })
    }

    /// One round of the profile head watch (plan §3.2 step 10): for every
    /// attached shared session without a host turn, send transcript records
    /// written elsewhere (as replay frames) and lease changes (`holder`
    /// frames, `projects` connections only). Never writes.
    pub fn poll_profile_heads(&self) {
        let Some(share) = self.inner.share() else {
            return;
        };
        let root = share.index.sessions_root();
        for slot in self.inner.all_slots() {
            let Ok(mut state) = slot.lock() else { continue };
            state.attachments.retain(|entry| !entry.queue.is_closed());
            if state.attachments.is_empty()
                || state.lease.is_some()
                || state.arbiter.is_running()
                || state.parked
            {
                continue;
            }
            self.inner.observe_head(&slot.id, &mut state);
            match peek_holder(root, &slot.id) {
                Ok(holder) => {
                    let holder = holder.as_ref().map(wire_holder);
                    if holder != state.seen_holder {
                        state.publish_holder(&slot.id, holder);
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, session = %slot.id.as_str(), "session host: lease peek failed");
                }
            }
        }
    }
}

fn revoked_frame(_: &SessionId) -> SessionFrame {
    SessionFrame::Revoked
}

impl HostInner {
    // A competing epoch writer makes this request retryable. Only a
    // different published epoch retires the host's approval authority.
    fn with_approval_epoch<T>(
        &self,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.records
            .try_with_current_durable_epoch(|current| {
                if current.get() != self.epoch {
                    return Err(HostError::Revoked);
                }
                effect()
            })?
            .ok_or_else(|| HostError::Busy("approval epoch is being updated".into()))?
    }

    fn with_current_human<T>(
        &self,
        identity: &ClientIdentity,
        effect: impl FnOnce() -> T,
    ) -> Option<T> {
        let _decision = self.human_decision.lock().ok()?;
        if identity.principal.kind() != harw_types::PrincipalKind::Human
            || identity.agent.is_some()
            || self.is_revoked(identity)
            || self.is_draining()
        {
            return None;
        }
        Some(effect())
    }

    fn scoped_application_audit(&self, tenant: Option<&TenantId>) -> crate::ApplicationAudit {
        self.application_audit
            .get()
            .and_then(std::sync::Weak::upgrade)
            .filter(|service| service.application.matches(tenant))
            .map(|service| service.application.clone())
            .unwrap_or_default()
    }

    fn audit_device(&self, device: &DeviceId, event: ApplicationEvent) {
        let Some(service) = self
            .application_audit
            .get()
            .and_then(std::sync::Weak::upgrade)
        else {
            return;
        };
        let matches = |id: &ClientIdentity| {
            id.device.as_ref() == Some(device)
                && id.authenticated_node.is_some()
                && id.authenticated_key_fingerprint.is_some()
                && service.application.matches(id.tenant.as_ref())
        };
        if self
            .connections
            .lock()
            .is_ok_and(|entries| entries.values().any(|entry| matches(&entry.identity)))
            || self
                .execution_creators
                .lock()
                .is_ok_and(|creators| creators.values().any(matches))
        {
            service.application.record(event);
        }
    }

    fn is_revoked(&self, identity: &ClientIdentity) -> bool {
        let device = identity.device.as_ref().is_some_and(|device| {
            self.revoked_devices
                .lock()
                .map(|revoked| revoked.contains(device))
                .unwrap_or(true)
        });
        let connection = self
            .revoked_connections
            .lock()
            .map(|revoked| revoked.contains(&identity.connection))
            .unwrap_or(true);
        let agent = identity
            .agent
            .as_ref()
            .is_some_and(|agent| self.tools.agents().is_revoked(&agent.id));
        device || connection || agent
    }

    /// A record supplies a ceiling only. The process keeps authenticated
    /// creator facts across transport detach, but never across a restart.
    /// Every new execution checks live revocation and agent registration.
    fn execution_admission(
        &self,
        record: &HostedSessionRecord,
    ) -> Result<Option<crate::driver::ExecutionAdmission>, HostError> {
        self.check_execution_admission(record, true)
    }

    fn check_execution_admission(
        &self,
        record: &HostedSessionRecord,
        refresh_creator: bool,
    ) -> Result<Option<crate::driver::ExecutionAdmission>, HostError> {
        if record.creator_execution.is_none() {
            // Dedicated-host compatibility for legacy transcripts. A shared
            // listener must not admit legacy records without a trusted migration.
            return Ok(None);
        }
        let connections = self
            .connections
            .lock()
            .map_err(|_| HostError::Storage("connection table poisoned".into()))?;
        let mut creators = self
            .execution_creators
            .lock()
            .map_err(|_| HostError::Storage("execution creator table poisoned".into()))?;
        let cached = creators.get(&record.session_id).cloned();
        let identities = connections
            .values()
            .filter(|entry| entry.granted.is_some())
            .map(|entry| &entry.identity)
            .chain(cached.iter());
        let mut admitted: Option<crate::driver::ExecutionAdmission> = None;
        let mut refreshed = None;
        for identity in identities {
            if self.is_revoked(identity) {
                continue;
            }
            if let Some(agent) = &identity.agent
                && self
                    .check_agent_registration(agent, identity.tenant.as_ref())
                    .is_err()
            {
                continue;
            }
            if let Ok(request) =
                record.revalidate_creator_execution(identity, harw_types::PermissionTier::Owner)
            {
                if admitted
                    .as_ref()
                    .is_none_or(|previous| request.maximum_tier <= previous.maximum_tier())
                {
                    refreshed = Some(identity.clone());
                }
                // Multiple authenticated credentials can only narrow.
                admitted = Some(match admitted {
                    Some(previous) => crate::driver::ExecutionAdmission::new(
                        identity,
                        request.maximum_tier.min(previous.maximum_tier()),
                        request.approval_actor,
                    ),
                    None => crate::driver::ExecutionAdmission::new(
                        identity,
                        request.maximum_tier,
                        request.approval_actor,
                    ),
                });
            }
        }
        if refresh_creator && let Some(identity) = refreshed {
            creators.insert(record.session_id.clone(), identity);
        }
        admitted.map(Some).ok_or_else(|| {
            HostError::Denied("execution requires fresh authenticated creator authority".into())
        })
    }

    async fn prepare_execution(&self, slot: &Slot) -> Result<(), HostError> {
        let (admission, agent) = {
            let state = slot.lock()?;
            (
                self.execution_admission(&state.record)?,
                state.record.agent.clone(),
            )
        };
        if let Some(admission) = admission {
            self.driver.prepare_execution(&slot.id, admission).await?;
        }
        self.apply_agent(&slot.id, agent.as_deref())
    }

    fn is_draining(&self) -> bool {
        self.draining.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// An agent identity must match its registration: known, not revoked,
    /// same role, parent and tenant (the listener built it from a
    /// credential; anything else is a listener bug, fail closed).
    fn check_agent_registration(
        &self,
        agent: &AgentPrincipal,
        tenant: Option<&TenantId>,
    ) -> Result<(), HostError> {
        let state = match self.tools.agents().state(&agent.id) {
            Ok(state) => state,
            Err(HostError::NotFound) => {
                return Err(HostError::Denied("unknown agent principal".into()));
            }
            Err(error) => return Err(error),
        };
        if state.revoked {
            return Err(HostError::Revoked);
        }
        if state.principal.role != agent.role
            || state.principal.parent != agent.parent
            || state.tenant.as_ref() != tenant
        {
            return Err(HostError::Denied(
                "agent principal does not match its registration".into(),
            ));
        }
        Ok(())
    }

    /// Connections whose table entry matches `pick`.
    fn connections_where(&self, pick: impl Fn(&ConnEntry) -> bool) -> Vec<ConnectionId> {
        self.connections
            .lock()
            .map(|connections| {
                connections
                    .iter()
                    .filter(|(_, entry)| pick(entry))
                    .map(|(id, _)| *id)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn revoke_connection(&self, connection: ConnectionId) {
        {
            let _decision = self.human_decision.lock();
            if let Ok(mut revoked) = self.revoked_connections.lock() {
                revoked.insert(connection);
            }
        }
        self.tools
            .cancel_connection(connection, "connection revoked");
        if let Some(assistant) = self.cloud_assistant.get() {
            assistant.cancel_connection(connection);
        }
        self.close_matching(|entry| entry.connection == connection, revoked_frame);
    }

    fn drain(&self, retry_after_ms: u64) {
        {
            let _decision = self.human_decision.lock();
            let _effect = self.owner_epoch_effect.lock();
            self.draining.store(true, Ordering::SeqCst);
        }
        if let Some(assistant) = self.cloud_assistant.get() {
            assistant.cancel_all();
        }
        self.close_matching(
            |_| true,
            move |_| SessionFrame::HostDraining { retry_after_ms },
        );
        for slot in self.all_slots() {
            if let Ok(mut state) = slot.lock() {
                state.background_ready = false;
                self.driver.stop_all_agents(&slot.id);
                if let Some(cancel) = &state.cancel {
                    let _ = cancel.send(true);
                }
            }
        }
    }

    fn all_slots(&self) -> Vec<Arc<Slot>> {
        self.slots
            .lock()
            .map(|slots| slots.values().cloned().collect())
            .unwrap_or_default()
    }

    /// The chats which this device started and which belong to no part of a
    /// project. An ended chat stays, a temporary one is left out. What cannot
    /// be verified is left out as well.
    fn own_ordinary_sessions(
        &self,
        member: &crate::membership::VerifiedUserMembership,
    ) -> Vec<SessionId> {
        let owner = format!("device:{}", member.device.as_str());
        self.all_slots()
            .into_iter()
            .filter(|slot| {
                self.is_ordinary_session(&slot.id)
                    && slot.lock().is_ok_and(|state| {
                        !state.ephemeral
                            && state.record.owner_agent.is_none()
                            && state.record.owner_principal == owner
                            && state.record.tenant.as_ref() == Some(&member.tenant)
                    })
            })
            .map(|slot| slot.id.clone())
            .collect()
    }

    /// Close every attachment matching `pick` with a final frame and drop the
    /// queued inputs of the affected connections.
    fn close_matching(
        &self,
        pick: impl Fn(&AttachEntry) -> bool,
        final_frame: impl Fn(&SessionId) -> SessionFrame,
    ) {
        for slot in self.all_slots() {
            let Ok(mut state) = slot.lock() else { continue };
            let cursor = state.head_cursor();
            let mut kept = Vec::with_capacity(state.attachments.len());
            let mut closed_connections = Vec::new();
            for entry in state.attachments.drain(..) {
                if pick(&entry) {
                    entry.queue.close(Some(FrameEnvelope {
                        session_id: slot.id.clone(),
                        cursor,
                        frame: final_frame(&slot.id),
                    }));
                    closed_connections.push(entry.connection);
                } else {
                    kept.push(entry);
                }
            }
            state.attachments = kept;
            for connection in closed_connections {
                state.arbiter.drop_origin(connection);
            }
            state.broadcast_presence(&slot.id);
            // Revocation also invalidates a detached creator's authority.
            // Cancellation does not depend on that creator still having an
            // attachment or on who submitted the current turn. Child agents
            // stop also when no turn runs.
            if state.record.creator_execution.is_some()
                && self.execution_admission(&state.record).is_err()
            {
                state.background_ready = false;
                self.driver.stop_all_agents(&slot.id);
                if let Some(cancel) = &state.cancel {
                    let _ = cancel.send(true);
                }
            }
        }
    }

    /// Load (or build from the record store) the slot of a session.
    fn slot(&self, id: &SessionId) -> Result<Arc<Slot>, HostError> {
        if let Some(slot) = self
            .slots
            .lock()
            .map_err(|_| HostError::Storage("slot table poisoned".into()))?
            .get(id)
        {
            return Ok(Arc::clone(slot));
        }
        let record = self.records.load(id)?.ok_or(HostError::NotFound)?;
        let head = self.transcripts.head(id)?;
        let slot = Arc::new(Slot {
            id: id.clone(),
            state: Mutex::new(SlotState::new(record, self.config.arbiter, head, false)),
        });
        let mut slots = self
            .slots
            .lock()
            .map_err(|_| HostError::Storage("slot table poisoned".into()))?;
        Ok(Arc::clone(slots.entry(id.clone()).or_insert(slot)))
    }

    /// The slot already in memory, without touching the record store.
    fn loaded_slot(&self, id: &SessionId) -> Option<Arc<Slot>> {
        self.slots
            .lock()
            .ok()
            .and_then(|slots| slots.get(id).cloned())
    }

    fn insert_slot(&self, record: HostedSessionRecord, head: u64) -> Result<Arc<Slot>, HostError> {
        let id = record.session_id.clone();
        let slot = Arc::new(Slot {
            id: id.clone(),
            state: Mutex::new(SlotState::new(record, self.config.arbiter, head, false)),
        });
        self.slots
            .lock()
            .map_err(|_| HostError::Storage("slot table poisoned".into()))?
            .insert(id, Arc::clone(&slot));
        Ok(slot)
    }

    /// Stored title of a chat a person started. Without a profile share the
    /// sidecar lies beside the driver's own journal.
    fn stored_title(&self, record: &HostedSessionRecord) -> Option<String> {
        if !record.fresh_human_origin {
            return None;
        }
        let root = match &self.profile {
            Some(_) => self
                .share_for(record.tenant.as_ref())?
                .index
                .sessions_root()
                .to_path_buf(),
            None => {
                self.driver
                    .archive_journal_binding(&record.session_id)
                    .ok()?
                    .root
            }
        };
        meta::load(&root, &record.session_id)
            .ok()
            .flatten()
            .filter(|stored| stored.title_source != TitleSource::Fallback)
            .and_then(|stored| stored.title)
    }

    fn summary(&self, state: &SlotState) -> SessionSummary {
        let record = &state.record;
        let stored_title = self.stored_title(record);
        SessionSummary {
            session_id: record.session_id.clone(),
            title: stored_title.or_else(|| record.title.clone()),
            tenant: state.record.tenant.clone(),
            state: state.displayed_state(),
            attached: u32::try_from(state.attachments.len()).unwrap_or(u32::MAX),
            updated_at: state.record.updated_at,
            model: self.driver.model_name(&state.record.session_id),
        }
    }

    fn save(&self, state: &mut SlotState) {
        if state.ephemeral {
            // A profile session read without adoption never gets a record.
            return;
        }
        state.record.updated_at = jiff::Timestamp::now();
        if let Err(error) = self.records.save(&state.record) {
            tracing::warn!(%error, session = %state.record.session_id.as_str(), "session host: record save failed");
        }
    }

    // -----------------------------------------------------------------------
    // Profile sharing (contract K-W1 §8.3)
    // -----------------------------------------------------------------------

    /// The active share (`None` without a profile or in mode `off`).
    fn share(&self) -> Option<&ProfileShare> {
        self.profile
            .as_ref()
            .filter(|share| share.settings.mode != ShareMode::Off)
    }

    /// The active share, if a caller of tenant `caller` may see its rows.
    fn share_for(&self, caller: Option<&TenantId>) -> Option<&ProfileShare> {
        self.share()
            .filter(|share| tenant_admits(caller, Some(&share.settings.tenant)))
    }

    /// The slot of `id`: a hosted one, or a read-only view of a visible
    /// profile session (no record, no file written; plan §3.2 step 5).
    fn profile_slot(
        &self,
        id: &SessionId,
        caller: Option<&TenantId>,
    ) -> Result<Arc<Slot>, HostError> {
        match self.slot(id) {
            Err(HostError::NotFound) => {}
            other => return other,
        }
        let share = self.share_for(caller).ok_or(HostError::NotFound)?;
        // Connections pass `check_session_memory` before they get here.
        let row = share
            .index
            .row_with_isolated(id)?
            .ok_or(HostError::NotFound)?;
        let head = self.transcripts.head(id)?;
        let now = jiff::Timestamp::now();
        let record = HostedSessionRecord {
            session_id: id.clone(),
            tenant: Some(share.settings.tenant.clone()),
            owner_principal: String::new(),
            fresh_human_origin: false,
            creator_execution: None,
            manual_cloud_work_receipt: None,
            exact_rewrites: Vec::new(),
            workspace: None,
            title: row.stored_title,
            created_at: now,
            updated_at: row.updated_at,
            state: HostedState::Idle,
            host_epoch: self.epoch,
            generation: 0,
            owner_agent: None,
            tool_agents: Vec::new(),
            agent: None,
        };
        let slot = Arc::new(Slot {
            id: id.clone(),
            state: Mutex::new(SlotState::new(record, self.config.arbiter, head, true)),
        });
        let mut slots = self
            .slots
            .lock()
            .map_err(|_| HostError::Storage("slot table poisoned".into()))?;
        Ok(Arc::clone(slots.entry(id.clone()).or_insert(slot)))
    }

    /// Install an adopted record: upgrade a read-only view in place (its
    /// attachments stay) or build a new slot at the current head.
    fn publish_record(&self, record: HostedSessionRecord) -> Result<Arc<Slot>, HostError> {
        let id = record.session_id.clone();
        if let Some(slot) = self.loaded_slot(&id) {
            let mut state = slot.lock()?;
            if state.ephemeral {
                state.record = record;
                state.ephemeral = false;
            }
            drop(state);
            return Ok(slot);
        }
        let head = self.transcripts.head(&id)?;
        let slot = Arc::new(Slot {
            id: id.clone(),
            state: Mutex::new(SlotState::new(record, self.config.arbiter, head, false)),
        });
        let mut slots = self
            .slots
            .lock()
            .map_err(|_| HostError::Storage("slot table poisoned".into()))?;
        Ok(Arc::clone(slots.entry(id).or_insert(slot)))
    }

    /// Take the session lease for a host turn (plan §3.5). No-op without
    /// sharing or when the slot holds it already. Afterwards the head check:
    /// a transcript that moved since the driver's last turn here makes the
    /// driver drop its cached state and hydrate again, unless the driver is
    /// certain that only its own bookkeeping (the state changes of running
    /// child agents) was added.
    ///
    /// # Errors
    /// [`HostError::Busy`] with the display reason when another process
    /// holds the lease; storage errors otherwise.
    fn ensure_lease(&self, id: &SessionId, state: &mut SlotState) -> Result<(), HostError> {
        let Some(share) = self.share() else {
            return Ok(());
        };
        if state.lease.is_some() {
            return Ok(());
        }
        let lease =
            match SessionLease::acquire(share.index.sessions_root(), id, HolderKind::Gateway) {
                Ok(lease) => lease,
                Err(SessionStoreError::LeaseHeld { holder, .. }) => {
                    return Err(HostError::Busy(
                        busy_reason(holder.map(|holder| holder.kind)).to_owned(),
                    ));
                }
                Err(error) => return Err(error.into()),
            };
        let mut head = self.transcripts.head(id)?;
        if let Some(seen) = state.driver_head
            && seen != head
        {
            match self.driver.own_head_since(id, seen) {
                Ok(Some(own)) if own >= head => {
                    let from = match state.own_advance {
                        Some((from, to)) if to == seen => from,
                        _ => seen,
                    };
                    state.own_advance = Some((from, own));
                    state.driver_head = Some(own);
                    head = own;
                }
                // Unknown counts as a foreign change.
                Ok(_) | Err(_) => {
                    tracing::info!(
                        session = %id.as_str(),
                        "session host: transcript changed outside the host; rehydrating"
                    );
                    self.forget_driver_state(id)?;
                    state.core_dropped();
                }
            }
        }
        if state.core_outdated && !self.driver.has_running_agents(id) {
            self.forget_driver_state(id)?;
            // What the head check found out about the clients stays true.
            let advance = state.own_advance;
            state.core_dropped();
            state.own_advance = advance;
        }
        state.durable_head = head;
        let holder = Some(wire_holder(lease.holder()));
        state.lease = Some(lease);
        state.publish_holder(id, holder);
        Ok(())
    }

    /// Drop the driver's cached core state of `id` ([OFFEN-1]).
    fn forget_driver_state(&self, id: &SessionId) -> Result<(), HostError> {
        self.driver.forget_session(id)
    }

    /// Release the turn lease. After a turn, `last_origin = gateway` is
    /// recorded first (still under the lease).
    fn release_lease(&self, id: &SessionId, state: &mut SlotState, turn_ran: bool) {
        let Some(lease) = state.lease.take() else {
            return;
        };
        if turn_ran
            && let Some(share) = self.share()
            && let Err(error) = meta::set_last_origin(
                share.index.sessions_root(),
                id,
                LastOrigin::Gateway,
                jiff::Timestamp::now(),
            )
        {
            tracing::warn!(%error, session = %id.as_str(), "session host: last_origin not recorded");
        }
        drop(lease);
        state.publish_holder(id, None);
    }

    /// Send records another writer appended since the cached head.
    fn observe_head(&self, id: &SessionId, state: &mut SlotState) {
        let head = match self.transcripts.head(id) {
            Ok(head) => head,
            Err(error) => {
                tracing::debug!(%error, session = %id.as_str(), "session host: head read failed");
                return;
            }
        };
        if head == state.durable_head {
            return;
        }
        let generation = state.record.generation;
        if head < state.durable_head {
            // Rewritten elsewhere (retention, repair): start over.
            state.durable_head = head;
            let cursor = state.head_cursor();
            state.publish_side(
                id,
                SessionFrame::Resync {
                    reason: "transcript rewritten outside the host".into(),
                    head: cursor,
                },
            );
            return;
        }
        let budget = (self.config.queue.max_frames / 2).max(1);
        let page = match replay_page(
            self.transcripts.as_ref(),
            id,
            generation,
            state.durable_head,
            budget,
        ) {
            Ok(page) => page,
            Err(error) => {
                tracing::debug!(%error, session = %id.as_str(), "session host: head replay failed");
                return;
            }
        };
        state.attachments.retain(|entry| !entry.queue.is_closed());
        for frame in page.frames {
            for entry in &state.attachments {
                entry.queue.push(frame.clone());
            }
        }
        state.durable_head = page.next_sequence.min(head);
    }

    /// Projects with a running or parked host turn, by project key
    /// (`""` = no project) [OFFEN-8: TUI leases are not counted].
    fn active_by_project(
        &self,
        share: &ProfileShare,
        caller: Option<&TenantId>,
    ) -> HashMap<String, u32> {
        let active: Vec<SessionId> = self
            .all_slots()
            .iter()
            .filter(|slot| {
                slot.lock().is_ok_and(|state| {
                    (state.arbiter.is_running() || state.parked)
                        && tenant_admits(caller, state.record.tenant.as_ref())
                })
            })
            .map(|slot| slot.id.clone())
            .collect();
        let mut out: HashMap<String, u32> = HashMap::new();
        for id in active {
            let key = match share.index.row_with_isolated(&id) {
                Ok(Some(row)) => row.project_key.unwrap_or_default(),
                Ok(None) | Err(_) => continue,
            };
            let entry = out.entry(key).or_insert(0);
            *entry = entry.saturating_add(1);
        }
        out
    }
}

impl SlotState {
    /// The driver has no core of this session any more.
    fn core_dropped(&mut self) {
        self.driver_head = None;
        self.own_advance = None;
        self.core_outdated = false;
    }

    /// The durable head a client can know: without this process's own
    /// bookkeeping, for which nobody gets a frame.
    fn settled_head(&self) -> u64 {
        match self.own_advance {
            Some((from, to)) if to == self.durable_head => from,
            _ => self.durable_head,
        }
    }

    fn head_cursor(&self) -> Cursor {
        Cursor {
            generation: self.record.generation,
            durable: self.durable_head,
            live: self.ring.next_index(),
        }
    }

    /// Open the live turn. `false`: it is already open, or it already ended.
    fn begin_turn(&mut self, turn_id: &TurnId) -> bool {
        if self.ring.active_turn() == Some(turn_id) || self.ended_turn.as_ref() == Some(turn_id) {
            return false;
        }
        self.ring.begin_turn(turn_id.clone());
        true
    }

    /// Open the live turn and announce its start once.
    fn open_turn(&mut self, session_id: &SessionId, turn_id: &TurnId) {
        if self.begin_turn(turn_id) {
            // The driver does not report a thread id and no client reads it:
            // the session id stands in.
            self.publish(
                session_id,
                SessionFrame::Turn(TurnEvent::TurnStarted {
                    turn_id: turn_id.clone(),
                    thread_id: ThreadId::from_str(session_id.as_str()),
                }),
            );
        }
    }

    /// State shown to clients. A turn that is finished on the wire no longer
    /// counts as running, while settlement still owns the real state, queue
    /// and lease. An idle session that is compacted shows as running; its
    /// record stays idle, because a restart loses nothing there.
    fn displayed_state(&self) -> HostedState {
        if self.arbiter.is_maintaining() && self.record.state == HostedState::Idle {
            return HostedState::Running;
        }
        if self.record.state != HostedState::Running || !self.ring.is_finished() {
            return self.record.state.clone();
        }
        match self.arbiter.depth() {
            0 => HostedState::Idle,
            depth => HostedState::Queued { depth },
        }
    }

    /// Record a frame of the running turn and fan it out.
    fn publish(&mut self, session_id: &SessionId, frame: SessionFrame) {
        let finished = self.ring.is_finished();
        let live = if frame.is_disposable()
            || matches!(frame, SessionFrame::Turn(_) | SessionFrame::Child { .. })
        {
            self.ring.push(frame.clone())
        } else {
            self.ring.next_index()
        };
        let envelope = FrameEnvelope {
            session_id: session_id.clone(),
            cursor: Cursor {
                generation: self.record.generation,
                durable: self.durable_head,
                live,
            },
            frame,
        };
        if !finished && self.ring.is_finished() {
            self.last_terminal = Some(envelope.clone());
        }
        self.attachments.retain(|entry| !entry.queue.is_closed());
        for entry in &self.attachments {
            entry.queue.push(envelope.clone());
        }
    }

    /// End of the last finished turn for a client that resumes at `from`,
    /// unless its cursor is already past it. An equal cursor is not: the
    /// error before the terminal frame carries the same one.
    fn missed_terminal(&self, from: Cursor) -> Option<&FrameEnvelope> {
        self.last_terminal.as_ref().filter(|terminal| {
            let end = terminal.cursor;
            // Clients record control frames, such as the settled heartbeat,
            // with `live: 0`; there only the durable part says how far they are.
            let past = from.live > end.live || (from.live == 0 && from.durable > end.durable);
            end.generation == self.record.generation && from.generation == end.generation && !past
        })
    }

    fn broadcast_presence(&mut self, session_id: &SessionId) {
        self.attachments.retain(|entry| !entry.queue.is_closed());
        let attached: Vec<PresenceEntry> = self
            .attachments
            .iter()
            .map(|entry| entry.presence.clone())
            .collect();
        let envelope = FrameEnvelope {
            session_id: session_id.clone(),
            cursor: self.head_cursor(),
            frame: SessionFrame::Presence { attached },
        };
        for entry in &self.attachments {
            entry.queue.push(envelope.clone());
        }
    }

    fn set_state(&mut self, state: HostedState) {
        self.record.state = state;
    }

    /// Send a heartbeat at the current head to every attachment. Every wire
    /// minor decodes it, so its cursor is a durable checkpoint for all clients.
    fn publish_heartbeat(&self, session_id: &SessionId) {
        let cursor = self.head_cursor();
        for entry in &self.attachments {
            entry.queue.push(FrameEnvelope {
                session_id: session_id.clone(),
                cursor,
                frame: SessionFrame::Heartbeat,
            });
        }
    }

    /// Announce a lease change to the attachments that negotiated
    /// `projects` (older clients would only decode `Unknown`).
    fn publish_holder(&mut self, session_id: &SessionId, holder: Option<HolderInfo>) {
        self.seen_holder.clone_from(&holder);
        self.attachments.retain(|entry| !entry.queue.is_closed());
        let envelope = FrameEnvelope {
            session_id: session_id.clone(),
            cursor: self.head_cursor(),
            frame: SessionFrame::Holder {
                session_id: session_id.clone(),
                holder,
            },
        };
        for entry in self.attachments.iter().filter(|entry| entry.projects) {
            entry.queue.push(envelope.clone());
        }
    }

    /// Fan out a frame that does not belong to a driver turn (gateway tool
    /// events of an agent-run turn, and child-agent and agent-job frames from
    /// the driver). Buffered in the live ring only while a driver turn is
    /// active there, so it never outlives the ring's turn.
    fn publish_side(&mut self, session_id: &SessionId, frame: SessionFrame) {
        if self.ring.active_turn().is_some() {
            self.publish(session_id, frame);
            return;
        }
        let envelope = FrameEnvelope {
            session_id: session_id.clone(),
            cursor: self.head_cursor(),
            frame,
        };
        self.attachments.retain(|entry| !entry.queue.is_closed());
        for entry in &self.attachments {
            entry.queue.push(envelope.clone());
        }
    }
}

/// Gateway tool events of one session.
struct SlotEvents {
    slot: Arc<Slot>,
}

impl ToolEvents for SlotEvents {
    fn turn_event(&self, event: TurnEvent) {
        if let Ok(mut state) = self.slot.lock() {
            state.publish_side(&self.slot.id, SessionFrame::Turn(event));
        }
    }

    fn approval_requested(&self, request: ApprovalRequest) {
        if let Ok(mut state) = self.slot.lock() {
            state.publish_side(&self.slot.id, SessionFrame::ApprovalRequested(request));
        }
    }
}

/// The turn that `event` opens when none is active: turn events can overtake
/// the session event that announces the start.
///
/// Child events never open a turn: a background child reports on the root's
/// channel with the id of the turn that spawned it, which may have ended.
fn opening_turn(event: &TurnEvent) -> Option<&TurnId> {
    match event {
        TurnEvent::TurnStarted { turn_id, .. }
        | TurnEvent::ItemAdded { turn_id, .. }
        | TurnEvent::ToolCallRequested { turn_id, .. }
        | TurnEvent::ToolCallCompleted { turn_id, .. }
        | TurnEvent::TurnCompleted { turn_id, .. }
        | TurnEvent::TurnFailed { turn_id, .. }
        | TurnEvent::TurnAborted { turn_id }
        | TurnEvent::AssistantDelta { turn_id, .. }
        | TurnEvent::ReasoningDelta { turn_id, .. }
        | TurnEvent::UsageUpdated { turn_id, .. }
        | TurnEvent::ContextUpdated { turn_id, .. } => Some(turn_id),
        TurnEvent::CompactionApplied { turn_id, .. } => turn_id.as_ref(),
        TurnEvent::ChildSpawned { .. }
        | TurnEvent::ChildProgress { .. }
        | TurnEvent::ChildCompleted { .. }
        | TurnEvent::PlanUpdated { .. }
        | TurnEvent::ModeChanged { .. } => None,
    }
}

/// Event sink of one session: maps driver events to frames without waiting.
struct SlotSink {
    host: Weak<HostInner>,
    slot: Arc<Slot>,
    rewrite_receipt: Option<String>,
}

mod app_chat;
pub use app_chat::{ChatEvidence, ChatObservation};
mod work_audit;
pub use work_audit::HostedWorkOrigin;

impl EventSink for SlotSink {
    fn work_origin(&self, input: &TurnInput) -> Option<HostedWorkOrigin> {
        HostedWorkOrigin::capture(self, input)
    }

    fn work_audit(&self, input: &TurnInput) -> Option<harw_tools::executor::WorkAudit> {
        work_audit::bind(self, input)
    }

    fn provider_requested(&self, class: Option<harw_protocol::endpoint::ProviderClass>) {
        if let Ok(mut state) = self.slot.lock() {
            state.ring.provider_requested(class);
        }
    }

    fn emit(&self, event: DriverEvent) {
        // A shared session's live job channel is for child agents only.
        // Durable jobs need the overview's origin check. This non-blocking
        // sink cannot read the store, even for an apparently ordinary job.
        if let DriverEvent::Job { work_id, kind, .. } = &event
            && (kind != "agent"
                || work_id.starts_with("trigger-")
                || work_id.starts_with("work-driver-"))
            && self
                .host
                .upgrade()
                .is_none_or(|host| host.share().is_some() || host.overview.get().is_some())
        {
            return;
        }
        let Ok(mut state) = self.slot.lock() else {
            return;
        };
        let id = &self.slot.id;
        match event {
            DriverEvent::HistoryReplaced => {
                if let Some(host) = self.host.upgrade()
                    && let Ok(head) = host.transcripts.head(id)
                {
                    // This sink belongs to the specific turn that requested
                    // the rewrite, not a later turn or an approval continuation.
                    if let Some(receipt) = self.rewrite_receipt.as_deref()
                        && state.arbiter.running_rewrite() == Some(receipt)
                        && let Some(index) = state.record.exact_rewrites.iter().position(|entry| {
                            entry.id == receipt && !entry.committed && head > entry.original_durable
                        })
                    {
                        state.record.exact_rewrites[index].committed = true;
                        if let Err(error) = host.records.save(&state.record) {
                            state.record.exact_rewrites[index].committed = false;
                            tracing::warn!(%error, "committed history edit receipt was not persisted");
                        }
                    }
                    state.durable_head = head;
                    let turn = state.ring.active_turn().cloned();
                    let finished = state.ring.is_finished();
                    state.ring.end_turn();
                    let cursor = state.head_cursor();
                    state.publish_side(
                        id,
                        SessionFrame::Resync {
                            reason: "committed prompt replacement".into(),
                            head: cursor,
                        },
                    );
                    match turn {
                        Some(turn) if finished => state.ended_turn = Some(turn),
                        // Resync told the clients to drop their view, so the
                        // start of the running turn is announced again.
                        Some(turn) => state.open_turn(id, &turn),
                        None => {}
                    }
                }
            }
            DriverEvent::DurableAdvanced => {
                if let Some(host) = self.host.upgrade()
                    && let Ok(head) = host.transcripts.head(id)
                {
                    state.durable_head = head;
                }
            }
            DriverEvent::Turn(event) => {
                if let TurnEvent::TurnStarted { turn_id, .. } = &event {
                    // The driver's own frame is the single start; a late or
                    // repeated one is dropped.
                    if !state.begin_turn(turn_id) {
                        return;
                    }
                } else if state.ring.active_turn().is_none()
                    && let Some(turn_id) = opening_turn(&event)
                {
                    state.open_turn(id, turn_id);
                }
                state.publish(id, SessionFrame::Turn(event));
            }
            DriverEvent::Session(event) => {
                // The runtime announces a turn only here. Another id takes
                // over even while a turn is open.
                if let SessionEvent::TurnStarted { turn_id, .. } = &event {
                    state.open_turn(id, turn_id);
                }
                state.publish(id, SessionFrame::Session(event));
            }
            DriverEvent::Child {
                agent,
                parent,
                role,
                event,
            } => state.publish_side(
                id,
                SessionFrame::Child {
                    agent,
                    parent,
                    role,
                    event,
                },
            ),
            DriverEvent::RateLimit { retry_after_ms } => {
                state.publish_side(id, SessionFrame::RateLimit { retry_after_ms });
            }
            DriverEvent::Job {
                work_id,
                kind,
                state: job_state,
                summary,
            } => state.publish_side(
                id,
                SessionFrame::Job {
                    work_id,
                    kind,
                    state: job_state,
                    summary,
                },
            ),
            DriverEvent::ApprovalRequested(request) => {
                state.driver_approval = Some(request);
            }
            DriverEvent::ChildApprovalRequested(request) => {
                agent_sessions::child_requested(id, &mut state, request);
            }
            DriverEvent::ChildApprovalClosed { request } => {
                agent_sessions::child_closed(&self.host, &self.slot, &mut state, &request);
            }
            DriverEvent::BackgroundResultsReady => {
                if state.ephemeral || state.record.state.is_terminal() {
                    return;
                }
                state.background_ready = true;
                drop(state);
                // A pump that runs already checks the flag after its turn.
                if let Some(host) = self.host.upgrade()
                    && tokio::runtime::Handle::try_current().is_ok()
                {
                    pump(host, Arc::clone(&self.slot));
                }
            }
        }
    }
}

/// Run queued turns of one session until its queue is empty or a turn parks,
/// then a background turn when results of child agents wait.
fn pump(host: Arc<HostInner>, slot: Arc<Slot>) {
    tokio::spawn(async move {
        loop {
            let background = {
                let Ok(mut state) = slot.lock() else { return };
                agent_sessions::begin_background(&host, &slot, &mut state)
            };
            if let Some(turn) = background {
                let outcome = agent_sessions::run_background(&host, &slot, turn).await;
                if !settle(&host, &slot, &outcome) {
                    return;
                }
                continue;
            }
            let next = {
                let Ok(mut state) = slot.lock() else { return };
                if state.parked || state.record.state.is_terminal() {
                    return;
                }
                let Some(input) = state.arbiter.next_input() else {
                    return;
                };
                let durable = state.durable_head;
                state.chat.begin(&input, durable);
                // Normally taken at submit already; a queue resumed after a
                // restart takes it here (plan §3.5: no turn without lease).
                match host.ensure_lease(&slot.id, &mut state) {
                    Err(error) => Err(error),
                    Ok(()) => {
                        let (cancel_tx, cancel_rx) = watch::channel(false);
                        state.cancel = Some(cancel_tx);
                        let depth = state.arbiter.depth();
                        state.set_state(if depth > 0 {
                            HostedState::Queued { depth }
                        } else {
                            HostedState::Running
                        });
                        host.save(&mut state);
                        Ok((
                            input,
                            std::mem::take(&mut state.pending_settings),
                            cancel_rx,
                        ))
                    }
                }
            };
            let (input, settings, cancel_rx) = match next {
                Ok(next) => next,
                Err(error) => {
                    if !settle(&host, &slot, &TurnOutcome::Failed(error.to_string())) {
                        return;
                    }
                    continue;
                }
            };
            if let Err(error) = host.prepare_execution(&slot).await {
                if !settle(&host, &slot, &TurnOutcome::Failed(error.to_string())) {
                    return;
                }
                continue;
            }
            for setting in settings {
                if let Err(error) = host.driver.apply_setting(&slot.id, setting).await {
                    tracing::warn!(%error, "session host: setting failed");
                }
            }
            limits::push_stored_limits(&host, &slot).await;
            let sink: Arc<dyn EventSink> = Arc::new(SlotSink {
                host: Arc::downgrade(&host),
                slot: Arc::clone(&slot),
                rewrite_receipt: input
                    .rewind_before
                    .as_ref()
                    .map(|_| input.client_msg_id.clone()),
            });
            let sink = match slot.lock() {
                Ok(state) => state.chat.wrap(sink),
                Err(_) => return,
            };
            let outcome = host
                .driver
                .run_turn(input, cancel_rx, sink)
                .await
                .unwrap_or_else(|error| TurnOutcome::Failed(error.to_string()));
            if !settle(&host, &slot, &outcome) {
                return;
            }
        }
    });
}

/// Shown to a client that attaches to a session a host restart interrupted.
const INTERRUPTED_NOTICE: &str = "session was interrupted by a host restart; the turn that was running is lost. \
     Resume the session (session.resume) to continue, then submit your message again";

/// Reason of a submit refused because the session is `Interrupted`.
const INTERRUPTED_DENIED: &str = "session interrupted by a host restart; session.resume first";

/// Reason of an exact interrupt whose turn is already over.
const TURN_FINISHED_DENIED: &str = "The displayed turn has already finished";

/// Reason of an exact interrupt that names some other turn.
const TURN_NOT_ACTIVE_DENIED: &str = "The displayed turn is not the active turn";

/// Informational only. No request or decision can be recovered from IDs alone.
const UNBOUND_APPROVAL_NOTICE: &str = "An earlier approval record has no request details. It remains unchanged and cannot be answered here.";

/// Apply a turn outcome. Returns `true` when the pump should continue with
/// the next queued input.
fn settle(host: &Arc<HostInner>, slot: &Arc<Slot>, outcome: &TurnOutcome) -> bool {
    let Ok(mut state) = slot.lock() else {
        return false;
    };
    let observed_head = host.transcripts.head(&slot.id).ok();
    if let Some(head) = observed_head {
        state.durable_head = head;
    }
    state.cancel = None;
    state.approval_deadline = None;
    // The driver's state now reflects the transcript up to here (head check
    // before the next leased turn).
    state.driver_head = Some(state.durable_head);
    let outcome =
        if state.record.state.is_terminal() && matches!(outcome, TurnOutcome::AwaitingApproval) {
            &TurnOutcome::Interrupted
        } else {
            outcome
        };
    let generation = state.record.generation;
    let live = !state.record.state.is_terminal() && (state.lease.is_some() || host.share().is_none());
    if live {
        let SlotState { chat, last_terminal, ring, .. } = &mut *state;
        let terminal = match last_terminal.as_ref().map(|frame| &frame.frame) {
            Some(SessionFrame::Turn(TurnEvent::TurnCompleted { turn_id, .. }))
                if ring.is_finished() && ring.active_turn() == Some(turn_id) => Some(turn_id),
            _ => None,
        };
        chat.finish(outcome, generation, observed_head, terminal);
    } else {
        state.chat = app_chat::Correlation::default();
    }
    session_control::settle_stops(host, &mut state, outcome);
    match outcome {
        TurnOutcome::AwaitingApproval if !state.record.state.is_terminal() => {
            // The lease stays through the approval pause (plan §3.5).
            state.parked = true;
            state.set_state(HostedState::WaitingForApproval);
            host.save(&mut state);
            if let Some(request) = state.driver_approval.clone() {
                state.publish(&slot.id, SessionFrame::ApprovalRequested(request.clone()));
                state.approval_deadline = Some(schedule_approval_deadline(host, slot, request));
            }
            false
        }
        TurnOutcome::AwaitingApproval
        | TurnOutcome::Completed
        | TurnOutcome::Interrupted
        | TurnOutcome::Failed(_)
        | TurnOutcome::FailedWith { .. } => {
            // Liveness contract: a failed turn is reported as a visible
            // `SessionError` frame with its cause, and the session returns
            // to `Idle` below so the next submit works. `HostedState::Failed`
            // is intentionally never produced (see `FailureCause`).
            let mut notice = String::new();
            if let Some((cause, reason)) = outcome.failure() {
                tracing::warn!(session = %slot.id.as_str(), %reason, "session host: turn failed");
                notice = sanitize_notice(reason, MAX_NOTICE_CHARS);
                let message = format!("turn failed ({}): {notice}", cause.label());
                state.publish(
                    &slot.id,
                    SessionFrame::Session(SessionEvent::SessionError {
                        session_id: slot.id.clone(),
                        message,
                        retryable: true,
                    }),
                );
            }
            // Every opened turn ends with exactly one terminal event, also when
            // the driver sent none. It follows the error above: a client
            // re-attaches on it and would miss a later frame.
            if let Some(turn_id) = state.ring.active_turn().cloned() {
                if !state.ring.is_finished() {
                    let turn_id = turn_id.clone();
                    let event = match outcome {
                        TurnOutcome::Completed => TurnEvent::TurnCompleted {
                            turn_id,
                            usage: None,
                        },
                        TurnOutcome::Interrupted | TurnOutcome::AwaitingApproval => {
                            TurnEvent::TurnAborted { turn_id }
                        }
                        TurnOutcome::Failed(_) | TurnOutcome::FailedWith { .. } => {
                            TurnEvent::TurnFailed {
                                turn_id,
                                reason: notice,
                                retryable: true,
                            }
                        }
                    };
                    state.publish(&slot.id, SessionFrame::Turn(event));
                }
                state.ended_turn = Some(turn_id);
            }
            state.parked = false;
            state.driver_approval = None;
            state.patch_review = None;
            state.background_base = None;
            state.arbiter.finish();
            state.ring.end_turn();
            let closed = state.record.state.is_terminal();
            if !closed {
                let depth = state.arbiter.depth();
                state.set_state(if depth > 0 {
                    HostedState::Queued { depth }
                } else {
                    HostedState::Idle
                });
            }
            host.save(&mut state);
            // The last turn frame is sent before the turn's final records are
            // counted, and only `projects` clients get a `holder` frame. Give
            // everyone the settled head, or their next submit is `Stale`.
            // Without the lease the head may include another writer's records.
            if !closed && (state.lease.is_some() || host.share().is_none()) {
                state.publish_heartbeat(&slot.id);
            }
            // Final outcome: keep the lease only for a queued next turn.
            if closed || state.arbiter.depth() == 0 {
                host.release_lease(&slot.id, &mut state, true);
            }
            !closed
        }
    }
}

/// Schedule only the request advertised by a completed parking transition.
/// The task does not retain the host or session while waiting.
fn schedule_approval_deadline(
    host: &Arc<HostInner>,
    slot: &Arc<Slot>,
    request: ApprovalRequest,
) -> oneshot::Sender<()> {
    let (cancel, mut retired) = oneshot::channel();
    let host = Arc::downgrade(host);
    let slot = Arc::downgrade(slot);
    tokio::spawn(async move {
        let remaining = || {
            Duration::try_from(request.timeout_at.duration_since(jiff::Timestamp::now()))
                .unwrap_or_default()
        };
        let mut delay = remaining();
        let mut retry = Duration::from_secs(1);
        loop {
            tokio::select! {
                biased;
                _ = &mut retired => return,
                () = tokio::time::sleep(delay) => {}
            }
            let now = jiff::Timestamp::now();
            if !request.is_expired(now) {
                delay = remaining();
                continue;
            }
            let (Some(host), Some(slot)) = (host.upgrade(), slot.upgrade()) else {
                return;
            };
            match expire_parked_approval(&host, &slot, &request, now) {
                Ok(true) => {
                    drop(resume_parked(host, slot, request.id));
                    return;
                }
                Ok(false) => return,
                Err(error) => {
                    tracing::warn!(%error, session = %slot.id.as_str(), "could not record hosted approval timeout");
                    delay = retry;
                    retry = (retry * 2).min(Duration::from_secs(30));
                }
            }
        }
    });
    cancel
}

fn expire_parked_approval(
    host: &HostInner,
    slot: &Slot,
    request: &ApprovalRequest,
    now: jiff::Timestamp,
) -> Result<bool, HostError> {
    let mut state = slot.lock()?;
    if !state.parked
        || state.approval_deadline.is_none()
        || state.record.state.is_terminal()
        || host.is_draining()
        || !state
            .driver_approval
            .as_ref()
            .is_some_and(|pending| same_approval(pending, request))
    {
        return Ok(false);
    }
    match host.with_approval_epoch(|| host.approvals.expire(&slot.id, request, now)) {
        Ok(true) => {}
        Ok(false) | Err(HostError::Revoked) => return Ok(false),
        Err(error) => return Err(error),
    }
    state.approval_deadline = None;
    state.publish(
        &slot.id,
        SessionFrame::ApprovalResolved {
            request_id: request.id.clone(),
            decision: ReviewDecision::Rejected,
            by: "approval timeout".into(),
        },
    );
    Ok(true)
}

/// A committed decision can outlive the host that parked the turn. Retry
/// contention only before the synchronous step runs. Never hold the epoch
/// while waiting for the driver.
async fn in_resume_epoch<T>(
    host: &HostInner,
    slot: &Slot,
    step: impl FnOnce() -> Option<T>,
) -> Option<T> {
    let mut pending = Some(step);
    let mut delay = Duration::from_millis(10);
    while !host.is_draining() {
        match host.with_approval_epoch(|| Ok(pending.take().and_then(|run| run()))) {
            Ok(result) => return result,
            Err(HostError::Busy(_)) => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
            Err(HostError::Revoked) => break,
            Err(error) => {
                tracing::warn!(%error, session = %slot.id, "could not verify approval continuation epoch");
                break;
            }
        }
    }
    // Leave the durable record to recovery. Release only this process's
    // lease without publishing an origin, settling the turn or pumping input.
    if let Ok(mut state) = slot.lock() {
        host.release_lease(&slot.id, &mut state, false);
    }
    None
}

/// Resume a parked turn after its approval was resolved.
fn resume_parked(
    host: Arc<HostInner>,
    slot: Arc<Slot>,
    request_id: ApprovalId,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Some(cancel_rx) = in_resume_epoch(&host, &slot, || {
            let mut state = slot.lock().ok()?;
            if !state.parked
                || state.record.state.is_terminal()
                || !state
                    .driver_approval
                    .as_ref()
                    .is_some_and(|request| request.id == request_id)
            {
                return None;
            }
            state.parked = false;
            state.driver_approval = None;
            state.approval_deadline = None;
            let (cancel_tx, cancel_rx) = watch::channel(false);
            state.cancel = Some(cancel_tx);
            state.set_state(HostedState::Running);
            host.save(&mut state);
            // Held since the turn parked; re-taken only if it was lost.
            if let Err(error) = host.ensure_lease(&slot.id, &mut state) {
                drop(state);
                if settle(&host, &slot, &TurnOutcome::Failed(error.to_string())) {
                    pump(Arc::clone(&host), Arc::clone(&slot));
                }
                return None;
            }
            Some(cancel_rx)
        })
        .await
        else {
            return;
        };
        let sink: Arc<dyn EventSink> = Arc::new(SlotSink {
            host: Arc::downgrade(&host),
            slot: Arc::clone(&slot),
            rewrite_receipt: None,
        });
        if let Err(error) = host.prepare_execution(&slot).await {
            // Input and results that arrived during the pause still run.
            let failed = TurnOutcome::Failed(error.to_string());
            if in_resume_epoch(&host, &slot, || Some(settle(&host, &slot, &failed))).await
                == Some(true)
            {
                pump(host, slot);
            }
            return;
        }
        let Some(resume) = in_resume_epoch(&host, &slot, || {
            let sink = slot.lock().ok()?.chat.wrap(sink);
            Some(host.driver.resume_after_approval(&slot.id, cancel_rx, sink))
        })
        .await
        else {
            return;
        };
        let outcome = resume
            .await
            .unwrap_or_else(|error| TurnOutcome::Failed(error.to_string()));
        if in_resume_epoch(&host, &slot, || Some(settle(&host, &slot, &outcome))).await
            == Some(true)
        {
            pump(host, slot);
        }
    })
}

/// Synchronous rollback also runs when a caller drops the create future.
/// A creation never executes a model/tool turn. Retained transcript metadata,
/// if a custom driver writes it, has no hosted record and grants no authority.
struct UnpublishedCreation<'a> {
    host: &'a HostInner,
    session_id: SessionId,
    armed: bool,
    remove_record: bool,
}

impl Drop for UnpublishedCreation<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut slots) = self.host.slots.lock() {
            slots.remove(&self.session_id);
        }
        if let Err(cleanup) = self
            .host
            .driver
            .discard_unpublished_session(&self.session_id)
        {
            tracing::error!(%cleanup, "session host: failed creation runtime cleanup");
        }
        if let Ok(mut creators) = self.host.execution_creators.lock() {
            creators.remove(&self.session_id);
        }
        if self.remove_record
            && let Err(cleanup) = self.host.records.remove(&self.session_id)
        {
            tracing::error!(%cleanup, "session host: failed creation record cleanup");
        }
    }
}

/// One client's view of the host: a [`SessionPort`] (and, R18, a
/// [`ToolPort`] and [`GatewayPort`]) bound to an identity.
pub struct HostConnection {
    host: Arc<HostInner>,
    ordinary_presence: bool,
    identity: ClientIdentity,
    // Retirement is shared by every visit captured on this transport.
    app_visit: Arc<AtomicBool>,
    app_closed: Option<tokio::sync::watch::Receiver<bool>>,
    transport_admission: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    hello_observer: Option<Arc<dyn Fn(&[String]) + Send + Sync>>,
    client_domain: Option<Arc<client_domains::Visit>>,
    granted: Mutex<Option<ClientCaps>>,
    #[cfg(feature = "read-only-workspace-tools")]
    workspace_tool_transport_retired: AtomicBool,
    /// Negotiated wire minor (0 before hello).
    wire_minor: AtomicU32,
    /// Feature `projects` was granted at hello.
    projects: AtomicBool,
    /// Feature `manage` was granted at hello (minor 4).
    manage: AtomicBool,
    /// Feature `stepup` was granted at hello (minor 4).
    stepup: AtomicBool,
    /// Only the dedicated UIA model change was negotiated by this flag.
    uia_stepup: AtomicBool,
    /// Feature `overview` was granted at hello.
    overview: AtomicBool,
    plan_status: AtomicBool,
    /// Feature `device_access_v1` was granted at hello.
    device_access: AtomicBool,
    /// Feature `project_memory_v1` and its open confirmations.
    project_memory: project_memory::Visit,
    /// Feature `agent_select_v1` was granted at hello.
    agent_select: AtomicBool,
    /// Feature `agent_graph_v1` was granted at hello.
    agent_graph: AtomicBool,
    local_plan_bind: Mutex<Option<Box<harw_protocol::plan_status::PlanStatusReply>>>,
    plan_status_carrier: std::sync::OnceLock<plan_status::PlanStatusGate>,
    cloud_assistant: AtomicBool,
    cloud_assistant_recall: AtomicBool,
    cloud_assistant_models: AtomicBool,
    cloud_assistant_shared: AtomicBool,
    cloud_assistant_cancel: AtomicBool,
    auto_title: AtomicBool,
    auto_title_seed: AtomicBool,
    dream_session_rows: AtomicBool,
    system_session_rows: AtomicBool,
    existing_project_assignment: AtomicBool,
    /// Optional V5 durable checkpoint issue/describe was negotiated.
    archive_checkpoints: AtomicBool,
    media_preview: media_preview::PreviewState,
    session_files: AtomicBool,
    /// Prompt images may name finished uploads (feature `staged_images_v1`).
    staged_images: AtomicBool,
    file_read_cache: Mutex<Option<session_files::CachedRead>>,
    archive_retained_rewrites: AtomicBool,
    exact_rewind: AtomicBool,
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    files_session: Option<FilesSession>,
    cloud_files: AtomicBool,
    dod_read_negotiated: AtomicBool,
    dod_local_bindings_negotiated: AtomicBool,
    dod_verdicts_negotiated: AtomicBool,
    dod_history_negotiated: AtomicBool,
    dod_feed_negotiated: AtomicBool,
    dod_inbox_negotiated: AtomicBool,
    dod_answer_negotiated: AtomicBool,
    dod_receipt_negotiated: AtomicBool,
    dod_pages_negotiated: AtomicBool,
    dod_assigned_negotiated: AtomicBool,
    dod_assigned_detail_negotiated: AtomicBool,
    dod_overview: Arc<dod_overview::Visit>,
    dod_wake: std::sync::OnceLock<Arc<dod_wake::Visit>>,
    dod_read_current: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Currentness of the owner behind this Assistant visit. It serves only
    /// the provenance of own answers and mounts no DoD operation.
    dod_answer_current: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    dod_projection_visit: bool,
    dod_policy_gate: Option<crate::dod_read::DodDecisionGate>,
    dod_carrier_gate: std::sync::OnceLock<crate::dod_read::DodDecisionGate>,
    local_dod: Option<Arc<crate::dod_read::LocalDodService>>,
    cloud_library: AtomicBool,
    manual_cloud_work: AtomicBool,
    direct_owner_status: Option<owner_relay::DirectOwnerStatus>,
    direct_owner_status_negotiated: AtomicBool,
    fenced_direct_owner_status_negotiated: AtomicBool,
    fleet_turn_onion: Option<String>,
    persistent_uia_client: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    persistent_uia_send: Option<persistent_uia::AssistantSendGate>,
    persistent_uia_delivery: Option<persistent_uia::AssistantSendGate>,
    fleet_turn_negotiated: AtomicBool,
}

#[cfg(all(target_os = "linux", feature = "onion-files"))]
#[derive(Clone)]
struct FilesSession {
    session: Arc<tokio::sync::Mutex<harw_cloud_files::BrowseSession>>,
    enrolled: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Version 2; `None` while this host has no file keys.
    sealed: Option<Arc<sealed_files::Visit>>,
}

impl Drop for HostConnection {
    fn drop(&mut self) {
        self.app_visit.store(true, Ordering::Release);
        if !self.ordinary_presence {
            return;
        }
        if let Ok(mut connections) = self.host.connections.lock() {
            connections.remove(&self.identity.connection);
        }
        if let Some(ops) = self.host.ops.get() {
            ops.connection_closed(&self.identity);
        }
        if let Some(assistant) = self.host.cloud_assistant.get() {
            assistant.cancel_connection(self.identity.connection);
        }
    }
}

/// A `tool.*` call that passed admission steps 1-6.
struct ToolAdmission {
    slot: Arc<Slot>,
    principal: AgentPrincipal,
    tenant: Option<TenantId>,
    workspace: Option<String>,
}

impl std::fmt::Debug for HostConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostConnection")
            .field("connection", &self.identity.connection)
            .field("label", &self.identity.label)
            .finish_non_exhaustive()
    }
}

impl HostConnection {
    /// The identity this connection is bound to.
    #[must_use]
    pub fn identity(&self) -> &ClientIdentity {
        &self.identity
    }

    /// Recheck this admitted identity against connection and device revocation.
    /// Separate application routes must also apply their own grants.
    #[must_use]
    pub fn identity_is_current(&self) -> bool {
        #[cfg(feature = "read-only-workspace-tools")]
        if self
            .workspace_tool_transport_retired
            .load(Ordering::Acquire)
        {
            return false;
        }
        !self.host.is_revoked(&self.identity)
    }

    /// Report a message of a person to the installed activity callback.
    /// Connections of agents never count.
    pub fn note_user_message(&self) {
        if self.identity.agent.is_none()
            && let Some(note) = self.host.user_activity.get()
        {
            note();
        }
    }

    /// Retire the exact read-only agent socket and cancel its admitted calls.
    #[cfg(feature = "read-only-workspace-tools")]
    pub fn retire_workspace_tool_transport(&self) {
        if self.identity.agent.is_some() && self.host.tools.read_only_workspace_scope().is_some() {
            self.workspace_tool_transport_retired
                .store(true, Ordering::Release);
            self.host
                .tools
                .cancel_connection(self.identity.connection, "workspace tool transport retired");
        }
    }

    /// Tie new request effects to the exact trusted listener connection.
    /// Existing accepted work continues under its domain owner's authority.
    #[doc(hidden)]
    pub fn bind_transport_admission(&mut self, current: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.app_visit.store(true, Ordering::Release);
        self.app_visit = Arc::new(AtomicBool::new(false));
        self.app_closed = None;
        self.transport_admission = Some(current);
    }

    /// Bind only the exact authenticated client Onion session. Its live-table
    /// sender disappears when the upgrade fails or the socket task exits,
    /// even if a pending dispatch still owns the port.
    #[doc(hidden)]
    pub fn bind_app_job_carrier(&mut self, closed: tokio::sync::watch::Receiver<bool>) {
        self.app_visit.store(true, Ordering::Release);
        self.app_visit = Arc::new(AtomicBool::new(false));
        self.app_closed = Some(closed);
    }

    /// Report the features a client offered, once, after its hello succeeded.
    /// The names are unverified client text and grant nothing.
    #[doc(hidden)]
    pub fn bind_hello_observer(&mut self, observer: Arc<dyn Fn(&[String]) + Send + Sync>) {
        self.hello_observer = Some(observer);
    }

    fn require_transport_admission(&self) -> Result<(), HostError> {
        if self
            .transport_admission
            .as_ref()
            .is_some_and(|current| !current())
        {
            return Err(HostError::Busy("listener is draining".into()));
        }
        Ok(())
    }

    /// Caps granted at hello; hello is required before anything else.
    fn granted(&self) -> Result<ClientCaps, HostError> {
        if !self.identity_is_current() {
            return Err(HostError::Revoked);
        }
        self.require_transport_admission()?;
        self.granted
            .lock()
            .map_err(|_| HostError::Storage("connection state poisoned".into()))?
            .ok_or(HostError::HelloRequired)
    }

    /// Resolve only this connection's current registered member. No client
    /// supplies the user, tenant, device, or fingerprint, and the result
    /// cannot be used as a bearer grant or forwarded to the wire.
    ///
    /// # Errors
    /// Denies unnegotiated, revoked, non-remote or disallowed peers, and
    /// returns a storage error when the mounted authority cannot be read.
    pub async fn authenticated_membership(
        &self,
    ) -> Result<Option<crate::membership::VerifiedUserMembership>, HostError> {
        let admit = || {
            let caps = self.granted()?;
            if !caps.observe
                || self.identity.zone != harw_types::TrustZone::Remote
                || self.identity.strength != harw_types::AuthStrength::MutualTls
                || self.identity.agent.is_some()
            {
                return Err(HostError::Denied(
                    "Current user membership is unavailable".into(),
                ));
            }
            Ok(())
        };
        admit()?;
        let resolver =
            self.host.user_memberships.get().cloned().ok_or_else(|| {
                HostError::Denied("Current user membership is unavailable".into())
            })?;
        let identity = self.identity.clone();
        let member = tokio::task::spawn_blocking(move || resolver.resolve_current(&identity))
            .await
            .map_err(|_| HostError::Storage("Current user membership lookup stopped".into()))??;
        admit()?;
        if member
            .as_ref()
            .is_some_and(|row| !row.matches(&self.identity))
        {
            return Err(HostError::Revoked);
        }
        Ok(member)
    }

    async fn app_call<T: Send + 'static>(
        &self,
        call: impl FnOnce(&dyn AppJobService, &AppJobVisit) -> Result<T, HostError> + Send + 'static,
    ) -> Result<T, PortError> {
        let service = self.host.app_jobs.get().cloned().ok_or(HostError::Revoked)?;
        let visit = self.app_job_visit().await?;
        let host = SessionHost { inner: Arc::clone(&self.host) };
        let bound = visit.clone();
        let reply = tokio::task::spawn_blocking(move || {
            let epoch = std::num::NonZeroU64::new(host.epoch()).ok_or(HostError::Revoked)?;
            host.with_live_owner_epoch(epoch, || {
                host.with_current_human(&bound.identity, || {
                    if !bound.current() {
                        return Err(HostError::Revoked);
                    }
                    call(service.as_ref(), &bound)
                }).ok_or(HostError::Revoked)?
            }).ok_or(HostError::Revoked)?
        }).await.map_err(|_| HostError::Revoked)??;
        if self.authenticated_membership().await?.as_ref() != Some(visit.member())
            || !visit.current()
        {
            return Err(PortError::Revoked);
        }
        Ok(reply)
    }

    /// Capture this negotiated remote owner connection for local review.
    /// No application right is issued by this lookup.
    ///
    /// # Errors
    /// Reject non-owner, unregistered, retired or unbound transports.
    pub async fn app_job_visit(&self) -> Result<AppJobVisit, HostError> {
        let admitted = self.transport_admission.as_ref().ok_or(HostError::Revoked)?;
        if !self.ordinary_presence || self.identity.agent.is_some()
            || self.identity.principal.kind() != harw_types::PrincipalKind::Human
            || self.identity.principal.tier() != harw_types::PermissionTier::Owner
        {
            return Err(HostError::Revoked);
        }
        let member = self.authenticated_membership().await?.ok_or(HostError::Revoked)?;
        let visit = AppJobVisit {
            identity: self.identity.clone(),
            member,
            host: Arc::downgrade(&self.host),
            connection: Arc::downgrade(&self.app_visit),
            closed: self.app_closed.clone().ok_or(HostError::Revoked)?,
            admitted: Arc::downgrade(admitted),
        };
        if !visit.current() {
            return Err(HostError::Revoked);
        }
        Ok(visit)
    }

    fn cloud_assistant_owner(
        &self,
    ) -> Result<
        (
            &Arc<crate::cloud_assistant::CloudAssistant>,
            crate::cloud_assistant::CloudAssistantGrant,
        ),
        HostError,
    > {
        let caps = self.granted()?;
        if !self.cloud_assistant.load(Ordering::SeqCst) {
            return Err(HostError::Denied("Cloud Assistant not negotiated".into()));
        }
        let store = self
            .host
            .cloud_assistant
            .get()
            .ok_or_else(|| HostError::Denied("Cloud Assistant not configured".into()))?;
        let host = Arc::downgrade(&self.host);
        let identity = self.identity.clone();
        let grant = store.grant(&self.identity, caps, move || {
            let host = host.upgrade().ok_or(HostError::Revoked)?;
            if host.is_revoked(&identity) {
                return Err(HostError::Revoked);
            }
            let current = host
                .connections
                .lock()
                .map_err(|_| HostError::Revoked)?
                .get(&identity.connection)
                .is_some_and(|entry| {
                    let now = &entry.identity;
                    now.principal == identity.principal
                        && now.tenant == identity.tenant
                        && now.device == identity.device
                        && now.authenticated_node == identity.authenticated_node
                        && now.authenticated_key_fingerprint
                            == identity.authenticated_key_fingerprint
                });
            if !current {
                return Err(HostError::Revoked);
            }
            if host.is_draining() {
                return Err(HostError::Busy(
                    "Cloud Assistant gateway is draining".into(),
                ));
            }
            Ok(())
        })?;
        Ok((store, grant))
    }

    /// The shared room of this device connection and its current membership.
    /// Commands and stop both use it, so their checks are identical.
    async fn cloud_assistant_shared_owner(
        &self,
    ) -> Result<
        (
            &Arc<crate::cloud_assistant::CloudAssistant>,
            crate::cloud_assistant::CloudAssistantGrant,
        ),
        HostError,
    > {
        let (store, device_grant) = self.cloud_assistant_owner()?;
        if !self.cloud_assistant_shared.load(Ordering::SeqCst) {
            return Err(HostError::Denied(
                "Shared Cloud Assistant not negotiated".into(),
            ));
        }
        let member = self.authenticated_membership().await?.ok_or_else(|| {
            HostError::Denied("Shared Cloud Assistant requires current user membership".into())
        })?;
        let resolver = self
            .host
            .user_memberships
            .get()
            .cloned()
            .ok_or_else(|| HostError::Denied("Current user membership unavailable".into()))?;
        let identity = self.identity.clone();
        let expected = member.clone();
        let pending_resolver = resolver.clone();
        let grant = store.shared_grant(
            device_grant,
            &member,
            move || match resolver.resolve_current(&identity)? {
                Some(current) if current == expected => Ok(()),
                _ => Err(HostError::Revoked),
            },
            move |pending| pending_resolver.binding_is_current(pending),
        )?;
        Ok((store, grant))
    }

    fn admitted_slot(&self, id: &SessionId, need: Need) -> Result<Arc<Slot>, HostError> {
        let granted = self.granted()?;
        self.check_session_memory(id)?;
        let slot = self.host.slot(id)?;
        let tenant = slot.lock()?.record.tenant.clone();
        admit(&self.identity, granted, tenant.as_ref(), need)?;
        Ok(slot)
    }

    /// Bind an explicit DoD read grant only on a verified accepted Onion stream.
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    pub fn bind_dod_read(
        &mut self,
        _ingress: &harw_onion::AcceptedOnionIngress,
        channel: harw_protocol::channel::ClientChannel,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
        policy_gate: crate::dod_read::DodDecisionGate,
    ) -> bool {
        if !self
            .host
            .dod_read
            .get()
            .is_some_and(|service| service.grant.admits(&self.identity))
            || !current()
        {
            return false;
        }
        self.dod_projection_visit = channel == harw_protocol::channel::ClientChannel::Dod;
        self.dod_read_current = Some(current);
        self.dod_policy_gate = Some(policy_gate);
        true
    }

    /// Let an Assistant visit prove which DoD answers are its own. Unlike
    /// [`Self::bind_dod_read`] this mounts no DoD read or answer operation.
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    pub fn bind_dod_answer_scope(
        &mut self,
        _ingress: &harw_onion::AcceptedOnionIngress,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) {
        self.dod_answer_current = Some(current);
    }

    /// The actor of this device's own DoD answers under the installed exact
    /// read and answer grant. None without the right to answer.
    fn dod_own_answers(&self) -> Option<String> {
        if !self
            .dod_answer_current
            .as_ref()
            .is_some_and(|current| current())
        {
            return None;
        }
        let service = self.host.dod_read.get()?;
        if !service.grant.admits(&self.identity) {
            return None;
        }
        crate::dod_read::AdmittedDodService::Onion(service)
            .answer(&self.identity)
            .map(|(_, actor)| actor)
    }

    /// Bind the actual upgraded carrier's ordered retirement gate.
    pub fn bind_dod_carrier(&self, gate: crate::dod_read::DodDecisionGate) {
        let _ = self.dod_carrier_gate.set(gate);
    }

    /// Bind the independently configured protection of this accepted Unix stream.
    /// The caller must be the Unix listener that supplied the kernel peer identity.
    pub fn bind_unix_dod(&mut self, service: Arc<crate::dod_read::LocalDodService>) {
        if service.admits(&self.identity) {
            self.local_dod = Some(service);
        }
    }

    fn dod_read_service(&self) -> Option<crate::dod_read::AdmittedDodService<'_>> {
        use crate::dod_read::AdmittedDodService;
        if let Some(service) = &self.local_dod {
            return service
                .admits(&self.identity)
                .then_some(AdmittedDodService::Unix(service));
        }
        let service = self.host.dod_read.get()?;
        (service.grant.admits(&self.identity)
            && self
                .dod_read_current
                .as_ref()
                .is_some_and(|current| current()))
        .then_some(AdmittedDodService::Onion(service))
    }

    fn dod_feature(
        &self,
        feature: &str,
        requested: &[String],
        wire_minor: u32,
        observe: bool,
    ) -> bool {
        if wire_minor < harw_protocol::dod::WIRE_MINOR || !observe {
            return false;
        }
        let Some(service) = self.dod_read_service() else {
            return false;
        };
        if feature == features::DOD_READ_V1 {
            return true;
        }
        if !requested.iter().any(|name| name == features::DOD_READ_V1) {
            return false;
        }
        if feature == features::DOD_LOCAL_BINDINGS_V1 {
            return matches!(service, crate::dod_read::AdmittedDodService::Unix(_));
        }
        if feature == features::DOD_OVERVIEW_V1 {
            return self.dod_projection_visit
                && self.host.dod_overview.get().is_some()
                && matches!(service, crate::dod_read::AdmittedDodService::Onion(_));
        }
        if matches!(
            feature,
            features::DOD_FEED_V1 | features::DOD_VERDICTS_V1 | features::DOD_HISTORY_V1
        ) {
            return true;
        }
        // Hello describes the mounted authority. Source freshness changes
        // during a connection and is evaluated by the owner for each answer.
        if !service.inbox_mounted() {
            return false;
        }
        if feature == features::DOD_INBOX_V1 {
            return true;
        }
        if !requested.iter().any(|name| name == features::DOD_INBOX_V1) {
            return false;
        }
        match feature {
            features::DOD_INBOX_PAGES_V1 => true,
            features::DOD_ASSIGNED_V1 => {
                self.dod_projection_visit
                    && self.host.user_memberships.get().is_some()
                    && matches!(service, crate::dod_read::AdmittedDodService::Onion(_))
            }
            features::DOD_ASSIGNED_DETAIL_V1 => {
                requested
                    .iter()
                    .any(|name| name == features::DOD_ASSIGNED_V1)
                    && self.dod_feature(features::DOD_ASSIGNED_V1, requested, wire_minor, observe)
            }
            features::DOD_ANSWER_V1 => service.answer(&self.identity).is_some(),
            features::DOD_ANSWER_RECEIPT_V1 => {
                requested.iter().any(|name| name == features::DOD_ANSWER_V1)
                    && matches!(service, crate::dod_read::AdmittedDodService::Onion(service)
                    if service.answer.as_ref().is_some_and(|answer| {
                        answer.receipt.is_some() && answer.grant.admits(&self.identity)
                    }))
            }
            _ => false,
        }
    }

    fn dod_answer_authority(
        &self,
    ) -> Result<
        (
            &crate::dod_read::DodAnswerService,
            crate::dod_read::DodAuthority,
        ),
        PortError,
    > {
        self.require_decision_visit()?;
        let caps = self.granted()?;
        if !caps.observe
            || self.dod_read_service().is_none()
            || !self.dod_read_negotiated.load(Ordering::Acquire)
            || !self.dod_inbox_negotiated.load(Ordering::Acquire)
            || !self.dod_answer_negotiated.load(Ordering::Acquire)
            || self.host.is_draining()
        {
            return Err(PortError::Denied("DoD answer unavailable".into()));
        }
        let service = self
            .host
            .dod_read
            .get()
            .and_then(|service| service.answer.as_ref())
            .ok_or_else(|| PortError::Denied("DoD answer unavailable".into()))?;
        if !service.grant.admits(&self.identity) {
            return Err(PortError::Revoked);
        }
        let mapper = self
            .dod_read_current
            .as_ref()
            .cloned()
            .ok_or(PortError::Revoked)?;
        let host = Arc::clone(&self.host);
        let identity = self.identity.clone();
        let current = Arc::new(move || {
            !host.is_draining()
                && !host.is_revoked(&identity)
                && mapper()
                && host
                    .dod_read
                    .get()
                    .and_then(|service| service.answer.as_ref())
                    .is_some_and(|service| service.grant.admits(&identity))
        });
        Ok((service, current))
    }

    /// Bind only the session derived from this exact accepted Onion stream.
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    pub fn bind_cloud_files(
        &mut self,
        _ingress: &harw_onion::AcceptedOnionIngress,
        enrolled: Arc<dyn Fn(bool) -> bool + Send + Sync>,
    ) {
        let id = &self.identity;
        let (Some(publisher), Some(tenant), Some(device), Some(node), Some(key)) = (
            self.host.cloud_files.get(),
            &id.tenant,
            &id.device,
            &id.authenticated_node,
            id.authenticated_key_fingerprint,
        ) else {
            return;
        };
        // Both are asked again for every decision; a demotion or a removal acts
        // on the next one. They must not hold the host: a finishing upload keeps
        // these closures.
        let owner: harw_cloud_files::OwnerCheck = {
            let enrolled = Arc::clone(&enrolled);
            Arc::new(move || enrolled(true))
        };
        let owner_only = !publisher.allows_role(false);
        let enrolled: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || enrolled(owner_only));
        if !publisher.allows_role(id.principal.tier() == harw_types::PermissionTier::Owner)
            || id.zone != harw_types::TrustZone::Remote
            || id.strength != harw_types::AuthStrength::MutualTls
            || id.agent.is_some()
            || key == [0; 32]
            || id.principal.id() != format!("device:{}", device.as_str())
            || !enrolled()
        {
            return;
        }
        let session = publisher.session(tenant.as_str(), device.as_str(), key);
        let peer = harw_cloud_files::HostPeer {
            tenant: tenant.as_str().to_owned(),
            device: device.as_str().to_owned(),
            end: harw_cloud_files::FileEnd {
                node: node.clone(),
                fingerprint: key,
            },
        };
        let sealed = publisher
            .sealed_session(peer, owner)
            // A finishing upload keeps this check too. Without it, v2 is not
            // offered.
            .filter(|session| session.bind_enrolment(Arc::clone(&enrolled)))
            .map(|session| Arc::new(sealed_files::Visit::new(session)));
        self.files_session = Some(FilesSession {
            session: Arc::new(tokio::sync::Mutex::new(session)),
            enrolled,
            sealed,
        });
    }

    fn cloud_files_admitted(&self) -> bool {
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        {
            self.files_session.is_some()
        }
        #[cfg(not(all(target_os = "linux", feature = "onion-files")))]
        {
            false
        }
    }

    /// Version 2 only beside version 1 on a visit for nothing but files. An
    /// ordinary Session channel can carry version 1 as well.
    fn sealed_files_admitted(&self, params: &HelloParams) -> bool {
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        {
            self.files_session
                .as_ref()
                .is_some_and(|files| files.sealed.is_some())
                && sealed_files::bare_visit(params)
        }
        #[cfg(not(all(target_os = "linux", feature = "onion-files")))]
        {
            let _ = params;
            false
        }
    }

    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    async fn with_files_session<T: Send + 'static>(
        &self,
        run: impl FnOnce(&mut harw_cloud_files::BrowseSession) -> Result<T, PortError> + Send + 'static,
    ) -> Result<T, PortError> {
        self.granted()?;
        if !self.cloud_files.load(Ordering::SeqCst) {
            return Err(PortError::Denied("Cloud Files unavailable".into()));
        }
        // One operation per connection. Cancel waits behind at most the bounded
        // admitted work. Across all connections only eight blocking workers
        // may enter the local filesystem or policy store at once.
        static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
        let FilesSession {
            session, enrolled, ..
        } = self.files_session.clone().ok_or(PortError::NotFound)?;
        let (mut state, permit) = tokio::time::timeout(Duration::from_secs(5), async {
            let state = session.lock_owned().await;
            let permit = WORKERS.acquire().await.map_err(|_| PortError::Revoked)?;
            Ok::<_, PortError>((state, permit))
        })
        .await
        .map_err(|_| PortError::Busy("cloud_files.busy".into()))??;
        let host = self.host.clone();
        let identity = self.identity.clone();
        tokio::task::spawn_blocking(move || {
            let live = || {
                if host.is_revoked(&identity) || !enrolled() {
                    return Err(PortError::Revoked);
                }
                if host.is_draining() {
                    return Err(PortError::Denied("host draining".into()));
                }
                Ok(())
            };
            live()?;
            let _permit = permit;
            let result = run(&mut state)?;
            live()?;
            Ok(result)
        })
        .await
        .map_err(|_| PortError::Transport("Cloud Files unavailable".into()))?
    }

    async fn run_cloud_library(
        &self,
        input: CloudLibraryCommandV1,
    ) -> Result<CloudLibraryReplyV1, HostError> {
        let caps = self.granted()?;
        if !self.cloud_library.load(Ordering::SeqCst)
            || !caps.observe
            || !caps.steer
            || !cloud_library::authorised(&self.identity)
            || self.host.is_draining()
        {
            return Err(HostError::Denied("cloud library is unavailable".into()));
        }
        let backend = self
            .host
            .cloud_library
            .get()
            .cloned()
            .ok_or(HostError::NotFound)?;
        let domain = self.client_domain.clone();
        let permit = backend.admit_worker()?;
        let host = Arc::clone(&self.host);
        let identity = self.identity.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let live = || {
                if host.is_revoked(&identity) {
                    return Err(HostError::Revoked);
                }
                if host.is_draining() {
                    return Err(HostError::Denied("host is draining".into()));
                }
                Ok(())
            };
            backend.run(&identity, input, live, |path, wire| {
                let publish = || {
                    // This short fence excludes both revocation writers through
                    // atomic publication, including on the local carrier.
                    let devices = host
                        .revoked_devices
                        .lock()
                        .map_err(|_| HostError::Revoked)?;
                    let connections = host
                        .revoked_connections
                        .lock()
                        .map_err(|_| HostError::Revoked)?;
                    if identity
                        .device
                        .as_ref()
                        .is_none_or(|device| devices.contains(device))
                        || connections.contains(&identity.connection)
                    {
                        return Err(HostError::Revoked);
                    }
                    if host.is_draining() {
                        return Err(HostError::Denied("host is draining".into()));
                    }
                    cloud_library::write_encrypted(path, wire)
                };
                match &domain {
                    Some(visit) => visit.commit(&host, &identity, publish),
                    None => publish(),
                }
            })
        })
        .await
        .map_err(|_| HostError::Storage("cloud library worker stopped".into()))??;
        self.granted()?;
        Ok(result)
    }

    fn hello_sync(&self, params: HelloParams) -> Result<HelloAck, HostError> {
        self.identity.validate()?;
        if let Some(domain) = &self.client_domain {
            self.require_transport_admission()?;
            if !params.requested_caps.is_some_and(|caps| {
                domain
                    .channel
                    .domain_hello(params.wire_minor, caps, &params.features)
            }) {
                return Err(HostError::Denied("unexpected client channel hello".into()));
            }
        }
        if !self.identity_is_current() {
            return Err(HostError::Revoked);
        }
        let mut granted = self
            .granted
            .lock()
            .map_err(|_| HostError::Storage("connection state poisoned".into()))?;
        if granted.is_some() || self.dod_wake.get().is_some() {
            return Err(HostError::Protocol(
                "session.hello already completed".into(),
            ));
        }
        use harw_protocol::onion_rollover::hub_observer::{
            genesis_status::GENESIS_OWNER_STATUS_FEATURE,
            managed_status::MANAGED_OWNER_STATUS_FEATURE,
        };

        let signed_lane = self
            .direct_owner_status
            .as_ref()
            .and_then(owner_relay::DirectOwnerStatus::managed_stamp)
            .map(owner_relay::SignedStatusStamp::feature);
        let ceiling = if signed_lane.is_some() {
            self.identity.caps.intersect(ClientCaps::OBSERVE)
        } else {
            self.identity.caps
        };
        let wire_minor = params.wire_minor.min(SESSION_WIRE_MINOR);
        // Below minor 2 the R18 caps are masked: an older client never
        // receives a caps field it cannot decode (R18 §2.3).
        let caps = params
            .requested_caps
            .map_or(ceiling, |requested| requested.intersect(ceiling))
            .for_wire_minor(wire_minor);
        if self.client_domain.is_some() && params.requested_caps != Some(caps) {
            return Err(HostError::Denied(
                "insufficient client channel authority".into(),
            ));
        }
        *granted = Some(caps);
        if self.ordinary_presence
            && let Ok(mut connections) = self.host.connections.lock()
            && let Some(entry) = connections.get_mut(&self.identity.connection)
        {
            entry.granted = Some(caps);
        }
        let archive_supported = wire_minor >= ARCHIVE_CHECKPOINT_WIRE_MINOR
            && caps.observe
            && caps.steer
            && self.identity.agent.is_none()
            && self.host.driver.supports_archive_checkpoints()
            && self
                .host
                .share_for(self.identity.tenant.as_ref())
                .is_some_and(|share| share.settings.mode == ShareMode::Continue);
        let retained_rewrites_supported = archive_supported
            && params
                .features
                .iter()
                .any(|feature| feature == features::ARCHIVE_CHECKPOINT_V1);
        let mut granted_features: Vec<String> = params
            .features
            .iter()
            .filter(|feature| HOST_FEATURES.contains(&feature.as_str()))
            .filter(|feature| signed_lane.is_none_or(|lane| feature.as_str() == lane))
            .filter(|feature| match feature.as_str() {
                features::PLAN_STATUS_V1 => {
                    caps.observe
                        && wire_minor >= harw_protocol::plan_status::PLAN_STATUS_WIRE_MINOR
                        && params
                            .features
                            .iter()
                            .filter(|name| name.as_str() == features::PLAN_STATUS_V1)
                            .count()
                            == 1
                        && self.plan_status_available()
                }
                harw_protocol::fleet_turn::FEATURE => {
                    caps.observe && caps.steer && self.supports_fleet_turn()
                }
                features::EXISTING_PROJECT_ASSIGNMENT_V1 => {
                    wire_minor >= PROJECTS_WIRE_MINOR
                        && caps.observe
                        && caps.steer
                        && self.identity.agent.is_none()
                        && params
                            .features
                            .iter()
                            .any(|name| name == features::PROJECTS)
                        && self
                            .host
                            .share_for(self.identity.tenant.as_ref())
                            .is_some_and(|share| {
                                share.settings.mode == ShareMode::Continue
                                    && share.index.supports_existing_project_assignment()
                            })
                }
                features::AUTO_TITLE_CAS_V1 | features::AUTO_TITLE_SEED_V1 => {
                    wire_minor >= PROJECTS_WIRE_MINOR
                        && caps.observe
                        && caps.steer
                        && self.identity.agent.is_none()
                        && self
                            .host
                            .share_for(self.identity.tenant.as_ref())
                            .is_some_and(|share| share.settings.mode == ShareMode::Continue)
                }
                features::SESSION_DREAM_ROWS_V1 => {
                    wire_minor >= ARCHIVE_CHECKPOINT_WIRE_MINOR
                        && caps.observe
                        && self.identity.agent.is_none()
                        && params
                            .features
                            .iter()
                            .any(|name| name == features::PROJECTS)
                        && self
                            .host
                            .share_for(self.identity.tenant.as_ref())
                            .is_some_and(|share| share.index.supports_dream_session_rows())
                }
                features::SESSION_SYSTEM_ROWS_V1 => {
                    wire_minor >= ARCHIVE_CHECKPOINT_WIRE_MINOR
                        && caps.observe
                        && self.identity.agent.is_none()
                        && params
                            .features
                            .iter()
                            .any(|name| name == features::PROJECTS)
                        && self
                            .host
                            .share_for(self.identity.tenant.as_ref())
                            .is_some_and(|share| share.index.supports_system_session_rows())
                }
                features::CLOUD_ASSISTANT_V1 => {
                    wire_minor >= ARCHIVE_CHECKPOINT_WIRE_MINOR
                        && self.host.cloud_assistant.get().is_some()
                        && crate::cloud_assistant::CloudAssistant::admits(&self.identity, caps)
                }
                features::CLOUD_ASSISTANT_RECALL_V1 | features::CLOUD_ASSISTANT_CANCEL_V1 => {
                    wire_minor >= ARCHIVE_CHECKPOINT_WIRE_MINOR
                        && self.host.cloud_assistant.get().is_some()
                        && crate::cloud_assistant::CloudAssistant::admits(&self.identity, caps)
                        && params
                            .features
                            .iter()
                            .any(|name| name == features::CLOUD_ASSISTANT_V1)
                }
                features::CLOUD_ASSISTANT_MODELS_V1 => {
                    wire_minor >= ARCHIVE_CHECKPOINT_WIRE_MINOR
                        && self
                            .host
                            .cloud_assistant
                            .get()
                            .is_some_and(|store| store.has_model_choices())
                        && crate::cloud_assistant::CloudAssistant::admits(&self.identity, caps)
                        && params
                            .features
                            .iter()
                            .any(|name| name == features::CLOUD_ASSISTANT_V1)
                }
                features::CLOUD_ASSISTANT_SHARED_V1 => {
                    wire_minor >= ARCHIVE_CHECKPOINT_WIRE_MINOR
                        && self.host.cloud_assistant.get().is_some()
                        && self.host.user_memberships.get().is_some()
                        && crate::cloud_assistant::CloudAssistant::admits(&self.identity, caps)
                        && params
                            .features
                            .iter()
                            .any(|name| name == features::CLOUD_ASSISTANT_V1)
                }
                features::BACKGROUND_RESULTS_V1 => caps.observe,
                features::SESSION_FILES_V1 => caps.observe && self.identity.agent.is_none(),
                features::STAGED_IMAGES_V1 => {
                    caps.observe
                        && self.identity.agent.is_none()
                        && self.host.driver.archive_media_store().is_some()
                        && [features::SESSION_FILES_V1, features::IMAGES]
                            .iter()
                            .all(|needed| params.features.iter().any(|name| name == needed))
                }
                features::SESSION_MEDIA_PREVIEW_V1 => {
                    wire_minor >= ARCHIVE_CHECKPOINT_WIRE_MINOR
                        && caps.observe
                        && self.identity.agent.is_none()
                        && self.host.driver.archive_media_store().is_some()
                }
                features::ARCHIVE_CHECKPOINT_V1 => archive_supported,
                features::ARCHIVE_RETAINED_REWRITE_V1 => retained_rewrites_supported,
                features::EXACT_REWIND_V1 => {
                    retained_rewrites_supported
                        && self.host.driver.supports_exact_rewind()
                        && params
                            .features
                            .iter()
                            .any(|name| name == features::ARCHIVE_RETAINED_REWRITE_V1)
                }
                features::EXACT_TURN_INTERRUPT_V1 => caps.steer,
                features::EXACT_REWIND_RECEIPT_V1 => {
                    retained_rewrites_supported
                        && self.host.driver.supports_exact_rewind()
                        && params
                            .features
                            .iter()
                            .any(|name| name == features::EXACT_REWIND_V1)
                        && params
                            .features
                            .iter()
                            .any(|name| name == features::ARCHIVE_RETAINED_REWRITE_V1)
                }
                features::MANUAL_CLOUD_WORK_V1 => {
                    wire_minor >= ARCHIVE_CHECKPOINT_WIRE_MINOR
                        && crate::cloud_assistant::CloudAssistant::admits(&self.identity, caps)
                        && self
                            .host
                            .share_for(self.identity.tenant.as_ref())
                            .is_some_and(|share| share.settings.mode == ShareMode::Continue)
                }
                GENESIS_OWNER_STATUS_FEATURE => {
                    signed_lane == Some(GENESIS_OWNER_STATUS_FEATURE)
                        && wire_minor >= harw_protocol::session_wire::DIRECT_OWNER_STATUS_WIRE_MINOR
                        && caps.observe
                        && self
                            .host
                            .direct_owner_placement
                            .get()
                            .is_some_and(|authority| authority.supports_genesis_status())
                        && self
                            .direct_owner_status
                            .as_ref()
                            .is_some_and(owner_relay::DirectOwnerStatus::reservable)
                        && self.host.user_memberships.get().is_some()
                }
                MANAGED_OWNER_STATUS_FEATURE => {
                    signed_lane == Some(MANAGED_OWNER_STATUS_FEATURE)
                        && wire_minor >= harw_protocol::session_wire::DIRECT_OWNER_STATUS_WIRE_MINOR
                        && caps.observe
                        && self
                            .host
                            .direct_owner_placement
                            .get()
                            .is_some_and(|authority| authority.supports_managed_status())
                        && self
                            .direct_owner_status
                            .as_ref()
                            .is_some_and(owner_relay::DirectOwnerStatus::reservable)
                        && self.host.user_memberships.get().is_some()
                }
                features::DIRECT_OWNER_STATUS_FENCED_V1 => {
                    wire_minor >= harw_protocol::session_wire::DIRECT_OWNER_STATUS_WIRE_MINOR
                        && caps.observe
                        && self.host.direct_owner_placement.get().is_some()
                        && self
                            .direct_owner_status
                            .as_ref()
                            .is_some_and(owner_relay::DirectOwnerStatus::reservable)
                        && self.host.user_memberships.get().is_some()
                }
                features::DIRECT_OWNER_STATUS_V1 => {
                    wire_minor >= harw_protocol::session_wire::DIRECT_OWNER_STATUS_WIRE_MINOR
                        && caps.observe
                        && self.host.direct_owner_placement.get().is_none()
                        && self
                            .direct_owner_status
                            .as_ref()
                            .is_some_and(owner_relay::DirectOwnerStatus::is_live)
                        && self.host.user_memberships.get().is_some()
                }
                features::DOD_OVERVIEW_V1 => {
                    caps == ClientCaps::OBSERVE
                        && harw_protocol::channel::ClientChannel::Dod.dod_overview_hello(
                            params.wire_minor,
                            params.requested_caps,
                            &params.features,
                        )
                        && self.dod_feature(
                            feature.as_str(),
                            &params.features,
                            wire_minor,
                            caps.observe,
                        )
                }
                features::DOD_READ_V1
                | features::DOD_LOCAL_BINDINGS_V1
                | features::DOD_VERDICTS_V1
                | features::DOD_HISTORY_V1
                | features::DOD_FEED_V1
                | features::DOD_INBOX_V1
                | features::DOD_INBOX_PAGES_V1
                | features::DOD_ASSIGNED_V1
                | features::DOD_ASSIGNED_DETAIL_V1
                | features::DOD_ANSWER_V1
                | features::DOD_ANSWER_RECEIPT_V1 => {
                    self.dod_feature(feature.as_str(), &params.features, wire_minor, caps.observe)
                }
                features::CLOUD_FILES_V1 => {
                    wire_minor >= harw_protocol::cloud_files::WIRE_MINOR
                        && self.cloud_files_admitted()
                }
                harw_protocol::cloud_files_v2::CLOUD_FILES_V2_FEATURE => {
                    wire_minor >= harw_protocol::cloud_files::WIRE_MINOR
                        && self.sealed_files_admitted(&params)
                }
                features::CLOUD_LIBRARY_V1 => {
                    wire_minor >= CLOUD_LIBRARY_WIRE_MINOR
                        && caps.observe
                        && caps.steer
                        && cloud_library::authorised(&self.identity)
                        && self.host.cloud_library.get().is_some()
                }
                harw_protocol::device_access::FEATURE => self.device_access_available(caps),
                features::PROJECT_MEMORY_V1 => self.project_memory_available(caps, wire_minor),
                harw_protocol::channel::PROJECT_MEMORY_VISITS_V1 => {
                    self.project_memory_visits_available(caps, wire_minor, &params.features)
                }
                features::AGENT_SELECT_V1 => {
                    caps.steer
                        && self.identity.agent.is_none()
                        && self.host.driver.supports_agent_selection()
                }
                _ => true,
            })
            .filter(|feature| {
                wire_minor >= TOOL_GATEWAY_WIRE_MINOR || !R18_FEATURES.contains(&feature.as_str())
            })
            .filter(|feature| {
                wire_minor >= PROJECTS_WIRE_MINOR || !PROJECT_FEATURES.contains(&feature.as_str())
            })
            .filter(|feature| {
                wire_minor >= MANAGE_WIRE_MINOR || !MANAGE_FEATURES.contains(&feature.as_str())
            })
            .cloned()
            .collect();
        // Contract K-W3c §8.2 no. 9: `manage` only with installed ops,
        // `stepup` only together with `manage` and an enabled step-up slice.
        let ops = self.host.ops.get();
        if ops.is_none() {
            granted_features.retain(|feature| feature.as_str() != features::MANAGE);
        }
        let manage = granted_features
            .iter()
            .any(|feature| feature.as_str() == features::MANAGE);
        if !manage || !ops.is_some_and(|ops| ops.stepup_enabled()) {
            granted_features.retain(|feature| feature.as_str() != features::STEPUP);
        }
        let stepup = granted_features
            .iter()
            .any(|feature| feature.as_str() == features::STEPUP);
        let uia_stepup = manage
            && granted_features
                .iter()
                .any(|name| name == features::UIA_MODELS_STEPUP_V1)
            && ops.is_some_and(|ops| {
                let caller = self.ops_caller(caps, self.host.share());
                self.uia_stepup_allowed(ops.as_ref(), &caller)
            });
        if !uia_stepup {
            granted_features.retain(|name| name != features::UIA_MODELS_STEPUP_V1);
        }
        if self.host.overview.get().is_none() {
            granted_features.retain(|feature| feature.as_str() != features::OVERVIEW);
        }
        if !granted_features
            .iter()
            .any(|feature| feature.as_str() == features::OVERVIEW)
        {
            granted_features.retain(|feature| feature.as_str() != features::AGENT_SELECT_V1);
            granted_features.retain(|feature| feature.as_str() != features::AGENT_GRAPH_V1);
        }
        if self.client_domain.as_ref().is_some_and(|visit| {
            !visit
                .channel
                .domain_hello(wire_minor, caps, &granted_features)
        }) {
            *granted = None;
            return Err(HostError::Denied("client domain is unavailable".into()));
        }
        let overview = granted_features
            .iter()
            .any(|feature| feature.as_str() == features::OVERVIEW);
        self.overview.store(overview, Ordering::SeqCst);
        self.plan_status.store(
            granted_features
                .iter()
                .any(|name| name == features::PLAN_STATUS_V1),
            Ordering::Release,
        );
        self.device_access.store(
            granted_features
                .iter()
                .any(|name| name == harw_protocol::device_access::FEATURE),
            Ordering::Release,
        );
        self.set_project_memory(self.project_memory_negotiated(&granted_features));
        self.agent_select.store(
            granted_features
                .iter()
                .any(|name| name == features::AGENT_SELECT_V1),
            Ordering::Release,
        );
        self.agent_graph.store(
            granted_features
                .iter()
                .any(|name| name == features::AGENT_GRAPH_V1),
            Ordering::Release,
        );
        self.existing_project_assignment.store(
            granted_features
                .iter()
                .any(|feature| feature == features::EXISTING_PROJECT_ASSIGNMENT_V1),
            Ordering::SeqCst,
        );
        self.auto_title_seed.store(
            granted_features
                .iter()
                .any(|feature| feature == features::AUTO_TITLE_SEED_V1),
            Ordering::SeqCst,
        );
        self.auto_title.store(
            granted_features
                .iter()
                .any(|feature| feature == features::AUTO_TITLE_CAS_V1),
            Ordering::SeqCst,
        );
        self.dream_session_rows.store(
            granted_features
                .iter()
                .any(|feature| feature == features::SESSION_DREAM_ROWS_V1),
            Ordering::SeqCst,
        );
        self.system_session_rows.store(
            granted_features
                .iter()
                .any(|feature| feature == features::SESSION_SYSTEM_ROWS_V1),
            Ordering::SeqCst,
        );
        self.cloud_assistant.store(
            granted_features
                .iter()
                .any(|feature| feature == features::CLOUD_ASSISTANT_V1),
            Ordering::SeqCst,
        );
        self.cloud_assistant_recall.store(
            granted_features
                .iter()
                .any(|feature| feature == features::CLOUD_ASSISTANT_RECALL_V1),
            Ordering::SeqCst,
        );
        self.cloud_assistant_models.store(
            granted_features
                .iter()
                .any(|feature| feature == features::CLOUD_ASSISTANT_MODELS_V1),
            Ordering::SeqCst,
        );
        self.cloud_assistant_shared.store(
            granted_features
                .iter()
                .any(|feature| feature == features::CLOUD_ASSISTANT_SHARED_V1),
            Ordering::SeqCst,
        );
        self.cloud_assistant_cancel.store(
            granted_features
                .iter()
                .any(|feature| feature == features::CLOUD_ASSISTANT_CANCEL_V1),
            Ordering::SeqCst,
        );
        self.session_files.store(
            granted_features
                .iter()
                .any(|f| f == features::SESSION_FILES_V1),
            Ordering::Release,
        );
        self.staged_images.store(
            granted_features
                .iter()
                .any(|f| f == features::STAGED_IMAGES_V1),
            Ordering::Release,
        );
        self.media_preview.set_negotiated(
            granted_features
                .iter()
                .any(|feature| feature == features::SESSION_MEDIA_PREVIEW_V1),
        );
        self.archive_checkpoints.store(
            granted_features
                .iter()
                .any(|feature| feature == features::ARCHIVE_CHECKPOINT_V1),
            Ordering::SeqCst,
        );
        self.manual_cloud_work.store(
            granted_features
                .iter()
                .any(|feature| feature == features::MANUAL_CLOUD_WORK_V1),
            Ordering::SeqCst,
        );
        self.dod_read_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_READ_V1),
            Ordering::Release,
        );
        self.dod_verdicts_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_VERDICTS_V1),
            Ordering::Release,
        );
        self.dod_history_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_HISTORY_V1),
            Ordering::Release,
        );
        self.dod_feed_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_FEED_V1),
            Ordering::Release,
        );
        self.dod_inbox_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_INBOX_V1),
            Ordering::Release,
        );
        self.dod_pages_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_INBOX_PAGES_V1),
            Ordering::Release,
        );
        self.dod_local_bindings_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_LOCAL_BINDINGS_V1),
            Ordering::Release,
        );
        self.dod_assigned_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_ASSIGNED_V1),
            Ordering::Release,
        );
        self.dod_assigned_detail_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_ASSIGNED_DETAIL_V1),
            Ordering::Release,
        );
        self.dod_overview.negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_OVERVIEW_V1),
            Ordering::Release,
        );
        self.dod_answer_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_ANSWER_V1),
            Ordering::Release,
        );
        self.dod_receipt_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DOD_ANSWER_RECEIPT_V1),
            Ordering::Release,
        );
        self.cloud_files.store(
            granted_features
                .iter()
                .any(|feature| feature == features::CLOUD_FILES_V1),
            Ordering::SeqCst,
        );
        #[cfg(all(target_os = "linux", feature = "onion-files"))]
        if let Some(visit) = self
            .files_session
            .as_ref()
            .and_then(|files| files.sealed.as_ref())
        {
            visit.set_negotiated(
                granted_features
                    .iter()
                    .any(|name| name == harw_protocol::cloud_files_v2::CLOUD_FILES_V2_FEATURE),
            );
        }
        self.cloud_library.store(
            granted_features
                .iter()
                .any(|feature| feature == features::CLOUD_LIBRARY_V1),
            Ordering::SeqCst,
        );
        self.archive_retained_rewrites.store(
            granted_features
                .iter()
                .any(|feature| feature == features::ARCHIVE_RETAINED_REWRITE_V1),
            Ordering::SeqCst,
        );
        self.exact_rewind.store(
            granted_features
                .iter()
                .any(|feature| feature == features::EXACT_REWIND_V1),
            Ordering::SeqCst,
        );
        self.fenced_direct_owner_status_negotiated.store(
            granted_features.iter().any(|feature| {
                feature == features::DIRECT_OWNER_STATUS_FENCED_V1
                    || feature == MANAGED_OWNER_STATUS_FEATURE
                    || feature == GENESIS_OWNER_STATUS_FEATURE
            }),
            Ordering::Release,
        );
        self.direct_owner_status_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == features::DIRECT_OWNER_STATUS_V1),
            Ordering::Release,
        );
        self.fleet_turn_negotiated.store(
            granted_features
                .iter()
                .any(|feature| feature == harw_protocol::fleet_turn::FEATURE),
            Ordering::Release,
        );
        self.manage.store(manage, Ordering::SeqCst);
        self.stepup.store(stepup, Ordering::SeqCst);
        self.uia_stepup.store(uia_stepup, Ordering::SeqCst);
        self.wire_minor.store(wire_minor, Ordering::SeqCst);
        self.projects.store(
            granted_features
                .iter()
                .any(|feature| feature.as_str() == features::PROJECTS),
            Ordering::SeqCst,
        );
        // The observer is foreign code and never runs under this lock.
        drop(granted);
        if let Some(observer) = &self.hello_observer {
            observer(&params.features);
        }
        Ok(HelloAck {
            wire_minor,
            features: granted_features,
            host_epoch: self.host.epoch,
            granted: caps,
        })
    }

    fn list_sync(&self) -> Result<Vec<SessionSummary>, HostError> {
        let granted = self.granted()?;
        if !granted.observe {
            return Err(HostError::Denied("capability `observe` not granted".into()));
        }
        let mut out = self.summaries()?;
        // Minor-2 clients see the newest profile sessions in the flat list,
        // prefixed with their project (contract K-W1 §8.3).
        if !self.has_projects()
            && let Some(share) = self.host.share_for(self.identity.tenant.as_ref())
        {
            let hosted: HashSet<SessionId> = out
                .iter()
                .map(|summary| summary.session_id.clone())
                .collect();
            for row in share.index.newest(share.settings.legacy_rows)? {
                if hosted.contains(&row.session_id) {
                    continue;
                }
                let title = match row.project_label.as_deref() {
                    Some(label) if !label.is_empty() => format!("{label} · {}", row.title),
                    _ => row.title,
                };
                out.push(SessionSummary {
                    session_id: row.session_id,
                    title: Some(title),
                    tenant: Some(share.settings.tenant.clone()),
                    state: HostedState::Idle,
                    attached: 0,
                    updated_at: row.updated_at,
                    model: None,
                });
            }
        }
        Ok(out)
    }

    /// Feature `projects` was negotiated at hello.
    fn has_projects(&self) -> bool {
        self.projects.load(Ordering::SeqCst)
    }

    /// Observe admission that also reaches visible profile sessions without
    /// a record (read-only view, nothing written).
    fn observed_slot(&self, id: &SessionId) -> Result<Arc<Slot>, HostError> {
        let granted = self.granted()?;
        Need::Observe.require(granted)?;
        self.check_session_memory(id)?;
        let slot = self.host.profile_slot(id, self.identity.tenant.as_ref())?;
        let tenant = slot.lock()?.record.tenant.clone();
        admit(&self.identity, granted, tenant.as_ref(), Need::Observe)?;
        Ok(slot)
    }

    /// Summaries of every session visible to this caller's tenant.
    fn summaries(&self) -> Result<Vec<SessionSummary>, HostError> {
        let mut out = Vec::new();
        for record in self.host.records.list()? {
            if !crate::identity::tenant_admits(
                self.identity.tenant.as_ref(),
                record.tenant.as_ref(),
            ) {
                continue;
            }
            if self.check_session_memory(&record.session_id).is_err() {
                continue;
            }
            let loaded = self
                .host
                .slots
                .lock()
                .ok()
                .and_then(|slots| slots.get(&record.session_id).cloned());
            let mut summary = match loaded {
                Some(slot) => self.host.summary(&*slot.lock()?),
                None => SessionSummary {
                    session_id: record.session_id.clone(),
                    title: self
                        .host
                        .stored_title(&record)
                        .or_else(|| record.title.clone()),
                    tenant: record.tenant.clone(),
                    state: record.state.clone(),
                    attached: 0,
                    updated_at: record.updated_at,
                    model: self.host.driver.model_name(&record.session_id),
                },
            };
            // This list uses the durable title sidecar when available; never
            // publish an automatic title into a second cache that can lag a
            // manual rename performed by another writer such as the TUI.
            if record.fresh_human_origin
                && let Some(share) = self.host.share_for(self.identity.tenant.as_ref())
                && let Ok(Some(saved)) = meta::load(share.index.sessions_root(), &record.session_id)
                && saved.title.is_some()
            {
                summary.title = saved.title;
            }
            out.push(summary);
        }
        Ok(out)
    }

    fn attach_sync(
        &self,
        params: &AttachParams,
    ) -> Result<(AttachAck, crate::fanout::AttachmentStream), HostError> {
        let granted = self.granted()?;
        let slot = self.observed_slot(&params.session_id)?;
        let mut state = slot.lock()?;
        let generation = state.record.generation;
        let head = self.host.transcripts.head(&slot.id)?;
        state.durable_head = head;
        let (queue, stream) = attachment(slot.id.clone(), params.profile, self.host.config.queue);

        // Bound both the durable replay records and their serialized bytes.
        // The remainder arrives through `Lagged` and re-attach at the cursor.
        // h19: `params.from` comes from the client's recorded resume cursor
        // (`ResumeCursors`, see harw-session-remote reconnect.rs) — the
        // client never fabricates a cursor. A generation change forces a
        // resync below instead of a stale-position resume.
        let budget = (self.host.config.queue.max_frames / 2).max(1);
        let floor = self.host.transcripts.canonical_floor(&slot.id, head)?;
        let tail = tail_start(head, params.tail_items).max(floor);
        let (start, resync) = match params.from {
            Some(cursor) if cursor.generation == generation && cursor.durable >= floor => {
                (cursor.durable.min(head), false)
            }
            Some(_) => (tail, true),
            None => (tail, false),
        };
        let replay_from = Cursor {
            generation,
            durable: start,
            live: 0,
        };
        let no_room =
            || HostError::Busy("session attachment exceeds the configured delivery budget".into());
        if resync
            && !queue.try_attach([FrameEnvelope {
                session_id: slot.id.clone(),
                cursor: replay_from,
                frame: SessionFrame::Resync {
                    reason: "transcript generation or history changed".into(),
                    head: state.head_cursor(),
                },
            }])
        {
            return Err(no_room());
        }
        let page = replay_page(
            self.host.transcripts.as_ref(),
            &slot.id,
            generation,
            start,
            budget,
        )?;
        let mut next_sequence = page.next_sequence.min(head);
        let mut last_visible = start;
        for frame in page
            .frames
            .into_iter()
            .take_while(|frame| frame.cursor.durable <= head)
        {
            let after = frame.cursor.durable;
            if !queue.try_attach([frame]) {
                next_sequence = after.saturating_sub(1);
                break;
            }
            last_visible = after;
        }
        let complete = next_sequence == head;
        let connection = self.identity.connection;
        let projects = self.has_projects();
        let presence = PresenceEntry {
            label: self.identity.label.clone(),
            device: self.identity.device.clone(),
            caps: granted,
            since: jiff::Timestamp::now(),
        };
        let control = |frame| FrameEnvelope {
            session_id: slot.id.clone(),
            cursor: state.head_cursor(),
            frame,
        };
        let presence_frame = if !complete {
            let mut resume_from = Cursor {
                generation,
                durable: next_sequence,
                live: 0,
            };
            if next_sequence > last_visible
                && !queue.try_attach([FrameEnvelope {
                    session_id: slot.id.clone(),
                    cursor: resume_from,
                    frame: SessionFrame::Heartbeat,
                }])
            {
                // Lagged alone does not acknowledge hidden records.
                resume_from.durable = last_visible;
            }
            if resume_from.durable <= start {
                return Err(no_room());
            }
            // Presence signals the end of replay, so only the last page
            // sends it and the authoritative attachment controls.
            queue.close(Some(FrameEnvelope {
                session_id: slot.id.clone(),
                cursor: resume_from,
                frame: SessionFrame::Lagged { resume_from },
            }));
            None
        } else {
            // Pending approvals come from the approval store, never from the
            // transcript (PL-65 §3.4 step 3).
            let (pending, incomplete, unbound_notice) = match self.host.with_approval_epoch(|| {
                let (mut replay, unbound) = self.host.approvals.pending_with_unbound_ids(&slot.id)?;
                let mut unbound_notice = false;
                // The driver can issue a pending row before the bridge marks
                // it and publishes its identity to the slot.
                let active_turn = state.parked || state.arbiter.is_running();
                for id in unbound {
                    if state.driver_approval.as_ref().map_or(active_turn, |active| active.id == id)
                        || self.host.driver.child_approval_waiting(&slot.id, &id)
                        || self.host.tools.is_approval_waiting(&id)?
                    {
                        replay.incomplete = true;
                    } else {
                        unbound_notice = true;
                    }
                }
                let mut pending = Vec::new();
                for request in replay.requests {
                    let driver_request = state
                        .driver_approval
                        .as_ref()
                        .is_some_and(|active| active.id == request.id);
                    if driver_request && state.record.state.is_terminal() {
                        continue;
                    }
                    let child_waiting = !driver_request
                        && self.host.driver.child_approval_waiting(&slot.id, &request.id);
                    if child_waiting && !state.record.state.is_terminal() {
                        pending.push(control(SessionFrame::ApprovalRequested(request)));
                        continue;
                    }
                    if child_waiting || agent_sessions::is_child_approval(&state, &request.id) {
                        // Nobody waits for this answer any more.
                        continue;
                    }
                    if (state.parked && driver_request)
                        || self.host.tools.is_approval_waiting(&request.id)?
                    {
                        pending.push(control(SessionFrame::ApprovalRequested(request)));
                    } else if !state.arbiter.is_running() {
                        match self.host.approvals.is_pending_hosted_turn(&slot.id, &request.id) {
                            Ok(false) => pending.push(control(SessionFrame::ApprovalRequested(request))),
                            Ok(true) => {}
                            Err(error) => {
                                tracing::debug!(session = %slot.id, %error, "approval origin could not be replayed");
                                replay.incomplete = true;
                            }
                        }
                    }
                }
                Ok((pending, replay.incomplete, unbound_notice))
            }) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    tracing::debug!(session = %slot.id, %error, "approval authority could not be replayed");
                    (Vec::new(), true, false)
                }
            };
            let replay_frames = queue.len();
            let live_from = params
                .from
                .filter(|c| c.generation == generation)
                .map(|c| c.live);
            // A settled turn left the ring, so its end is replayed from the
            // slot, before the frames of a turn that runs by now. An end still
            // in the ring is replayed below, except for a closed session.
            if (!state.ring.is_finished() || state.record.state.is_terminal())
                && let Some(terminal) = params.from.and_then(|from| state.missed_terminal(from))
            {
                let _ = queue.try_attach([FrameEnvelope {
                    cursor: Cursor {
                        durable: head,
                        ..terminal.cursor
                    },
                    ..terminal.clone()
                }]);
            }
            if !state.record.state.is_terminal() && state.ring.active_turn().is_some() {
                let resumed = live_from
                    .and_then(|live| state.ring.since(live))
                    .is_some_and(|frames| {
                        queue.try_attach(frames.into_iter().map(|(live, frame)| FrameEnvelope {
                            session_id: slot.id.clone(),
                            cursor: Cursor {
                                generation,
                                durable: head,
                                live,
                            },
                            frame,
                        }))
                    });
                if !resumed {
                    if let Some((live, frame)) = state.ring.terminal_frame() {
                        let _ = queue.try_attach([FrameEnvelope {
                            session_id: slot.id.clone(),
                            cursor: Cursor {
                                generation,
                                durable: head,
                                live,
                            },
                            frame: frame.clone(),
                        }]);
                    } else if let Some(mut frame) = state.ring.snapshot() {
                        if params.profile == StreamProfile::Compact
                            && let SessionFrame::Snapshot { reasoning_text, .. } = &mut frame
                        {
                            *reasoning_text = None;
                        }
                        if queue.try_attach([control(frame)]) {
                            // These redacted observations share the authenticated
                            // snapshot cursor and never advance the live replay head.
                            for frame in state.ring.snapshot_context() {
                                let _ = queue.try_attach([control(frame)]);
                            }
                        }
                    }
                }
            }
            let mut trailing = Vec::new();
            if unbound_notice {
                trailing.push(control(SessionFrame::Session(SessionEvent::SessionError {
                    session_id: slot.id.clone(),
                    message: UNBOUND_APPROVAL_NOTICE.to_owned(),
                    retryable: false,
                })));
            }
            if state.record.state == HostedState::Interrupted {
                trailing.push(control(SessionFrame::Session(SessionEvent::SessionError {
                    session_id: slot.id.clone(),
                    message: INTERRUPTED_NOTICE.to_owned(),
                    retryable: true,
                })));
            }
            if projects && let Some(share) = self.host.share() {
                match peek_holder(share.index.sessions_root(), &slot.id) {
                    // Also when free: a release announced while the client was
                    // detached is repaired here.
                    Ok(holder) => trailing.push(control(SessionFrame::Holder {
                        session_id: slot.id.clone(),
                        holder: holder.as_ref().map(wire_holder),
                    })),
                    // An unreadable lease is not reported as free.
                    Err(error) => {
                        tracing::debug!(%error, session = %slot.id.as_str(), "session host: lease peek failed");
                    }
                }
            }
            let mut attached = state
                .attachments
                .iter()
                .filter(|entry| entry.connection != connection && !entry.queue.is_closed())
                .map(|entry| entry.presence.clone())
                .collect::<Vec<_>>();
            attached.push(presence.clone());
            let ready = control(SessionFrame::Presence { attached });
            let incomplete_notice = control(SessionFrame::Session(SessionEvent::SessionError {
                session_id: slot.id.clone(),
                message: APPROVAL_REPLAY_INCOMPLETE_NOTICE.to_owned(),
                retryable: true,
            }));
            if !queue.finish_attach(
                replay_frames,
                pending,
                trailing,
                ready.clone(),
                incomplete_notice,
                incomplete,
            ) {
                return Err(HostError::Protocol(
                    "session attachment controls exceed the delivery budget".into(),
                ));
            }
            Some(ready)
        };
        // Replace an older attachment of the same connection.
        state.attachments.retain(|entry| {
            if entry.connection == connection {
                entry.queue.close(None);
                false
            } else {
                !entry.queue.is_closed()
            }
        });
        if state.patch_review.as_ref().is_some_and(patch_issuer::Waiting::ended) {
            state.patch_review = None;
        }
        if let Some(ready) = presence_frame {
            for entry in &state.attachments {
                entry.queue.push(ready.clone());
            }
            state.attachments.push(AttachEntry {
                connection,
                plan_attachment: self.new_plan_attachment(),
                device: self.identity.device.clone(),
                queue,
                presence,
                projects,
            });
        } else {
            state.broadcast_presence(&slot.id);
        }
        let session = self.host.summary(&state);
        let ack = AttachAck {
            session,
            granted,
            head: state.head_cursor(),
            replay_from,
            host_epoch: self.host.epoch,
        };
        Ok((ack, stream))
    }

    fn detach_sync(&self, id: &SessionId) -> Result<(), HostError> {
        self.granted()?;
        // A stream that is still open can always be closed, also after its
        // project was locked or deleted.
        let hidden = self.check_session_memory(id).is_err();
        let slot = self.host.slot(id)?;
        let mut state = slot.lock()?;
        let connection = self.identity.connection;
        if hidden
            && !state
                .attachments
                .iter()
                .any(|entry| entry.connection == connection)
        {
            return Err(HostError::NotFound);
        }
        state.attachments.retain(|entry| {
            if entry.connection == connection {
                entry.queue.close(None);
                false
            } else {
                true
            }
        });
        if state.patch_review.as_ref().is_some_and(patch_issuer::Waiting::ended) {
            state.patch_review = None;
        }
        state.broadcast_presence(&slot.id);
        Ok(())
    }

    fn create_sync(
        &self,
        params: &CreateParams,
        destination: SessionId,
    ) -> Result<HostedSessionRecord, HostError> {
        let granted = self.granted()?;
        if !granted.steer {
            return Err(HostError::Denied("capability `steer` not granted".into()));
        }
        let mut record = self.new_record(
            destination,
            params.title.as_deref(),
            params.workspace.clone(),
            self.identity.tenant.clone(),
        );
        record.fresh_human_origin = params.fork_from.is_none() && self.identity.agent.is_none();
        Ok(record)
    }

    // Initialize only as part of fresh creation before the record is published.
    // This is optional evidence: inability to index must not block session creation.
    fn initialize_title_source(&self, record: &HostedSessionRecord) {
        if !record.fresh_human_origin
            || record.title.is_some()
            || record.generation != 0
            || !self.auto_title_seed.load(Ordering::SeqCst)
        {
            return;
        }
        let Ok(share) = self.steering_share() else {
            return;
        };
        let Ok(binding) = self.host.driver.archive_journal_binding(&record.session_id) else {
            return;
        };
        let (Ok(root), Ok(shared)) = (
            std::fs::canonicalize(&binding.root),
            std::fs::canonicalize(share.index.sessions_root()),
        ) else {
            return;
        };
        if root == shared
            && harw_session_store::title_seed::initialize_title_seed(&root, &record.session_id)
                .is_err()
        {
            tracing::warn!("automatic title source initialization was not confirmed");
        }
    }

    /// Tenant of a record created or adopted through the profile share. The
    /// creator revalidation requires the record tenant to equal the creator's
    /// own tenant, so a tenant-less local owner (which `tenant_admits` lets
    /// see every tenant) gets a tenant-less record; a tenanted caller already
    /// passed `steering_share`, so its tenant equals the share's.
    fn record_tenant(&self) -> Option<TenantId> {
        self.identity.tenant.clone()
    }

    /// A fresh record owned by this caller (creator authority from the
    /// authenticated identity, never from the wire).
    fn new_record(
        &self,
        session_id: SessionId,
        title: Option<&str>,
        workspace: Option<String>,
        tenant: Option<TenantId>,
    ) -> HostedSessionRecord {
        let now = jiff::Timestamp::now();
        let title = title
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(|title| title.chars().take(200).collect::<String>());
        HostedSessionRecord {
            session_id,
            tenant,
            owner_principal: self.identity.principal.id().to_owned(),
            fresh_human_origin: false,
            creator_execution: Some(crate::record::CreatorExecutionRequest {
                binding: Some(crate::record::CreatorExecutionBinding::from_identity(
                    &self.identity,
                )),
                maximum_tier: self.identity.principal.tier(),
                approval_actor: self.identity.actor.clone(),
            }),
            manual_cloud_work_receipt: None,
            exact_rewrites: Vec::new(),
            workspace,
            title,
            created_at: now,
            updated_at: now,
            state: HostedState::Idle,
            host_epoch: self.host.epoch,
            generation: 0,
            // R18 §4: the creating agent (if any) owns the session's tool
            // calls; its delegates inherit access, other agents do not.
            owner_agent: self.identity.agent.as_ref().map(|agent| agent.id.clone()),
            tool_agents: Vec::new(),
            agent: None,
        }
    }

    fn submit_sync(
        &self,
        params: SubmitParams,
    ) -> Result<(SubmitResult, Option<Arc<Slot>>), HostError> {
        self.submit_resolved(params, Vec::new())
    }

    /// Admit and queue one submission. `images` are the stored references
    /// that `resolve_prompt_images` took out of `params`.
    fn submit_resolved(
        &self,
        params: SubmitParams,
        images: Vec<harw_protocol::MediaRef>,
    ) -> Result<(SubmitResult, Option<Arc<Slot>>), HostError> {
        let slot = self.admitted_slot(&params.session_id, Need::Steer)?;
        if self.host.is_draining() {
            return Ok((
                SubmitResult::Denied {
                    reason: "host draining".into(),
                },
                None,
            ));
        }
        if params.rewind_before.is_some() && !self.exact_rewind.load(Ordering::SeqCst) {
            return Ok((
                SubmitResult::Denied {
                    reason: "exact retained prompt editing is not available on this host".into(),
                },
                None,
            ));
        }
        if !params.images.is_empty() {
            // Never drop an image silently.
            return Ok((
                SubmitResult::Denied {
                    reason: "images were not resolved".into(),
                },
                None,
            ));
        }
        let (files, file_context) = self.submitted_files(&params)?;
        let mut state = slot.lock()?;
        let client_msg_id = params.client_msg_id;
        let input = TurnInput {
            session_id: params.session_id.clone(),
            text: params.text,
            images,
            files,
            file_context,
            client_msg_id: client_msg_id.clone(),
            submitted_by: self.identity.label.clone(),
            title_seed_human: self.identity.agent.is_none(),
            actor: self.identity.actor.clone(),
            origin: self.identity.connection,
            rewrite_replacement_id: params.rewind_before.as_deref().map(|target| {
                harw_protocol::session_wire::exact_rewrite_item_id(
                    &params.session_id,
                    target,
                    params.expect_head,
                    &client_msg_id,
                )
            }),
            rewind_before: params.rewind_before,
        };
        // A receipt is a historical fact, never a new authorization. Current
        // steering admission ran above; still bind to the exact original peer,
        // request payload, and displayed durable revision before reporting it.
        if let Some(receipt) = state
            .record
            .exact_rewrites
            .iter()
            .find(|receipt| receipt.id == input.client_msg_id)
        {
            let binding = crate::record::CreatorExecutionBinding::from_identity(&self.identity);
            if receipt.principal != self.identity.principal.id()
                || receipt.binding != binding
                || receipt.fingerprint
                    != *crate::arbiter::fingerprint(&input, params.expect_head, params.force)
                        .as_bytes()
            {
                return Ok((
                    SubmitResult::Denied {
                        reason: "submission ID is bound to another exact edit".into(),
                    },
                    None,
                ));
            }
            return Ok((
                if receipt.committed {
                    SubmitResult::Accepted { position: 0 }
                } else if let Some(position) = state.arbiter.active_position(&input.client_msg_id) {
                    SubmitResult::Accepted { position }
                } else {
                    SubmitResult::Denied {
                    reason: "the previous exact edit has no confirmed commit; reload the conversation before starting a new edit".into(),
                }
                },
                None,
            ));
        }
        match state.record.state {
            HostedState::Closed => {
                return Ok((
                    SubmitResult::Denied {
                        reason: "session closed".into(),
                    },
                    None,
                ));
            }
            HostedState::Interrupted => {
                return Ok((
                    SubmitResult::Denied {
                        reason: INTERRUPTED_DENIED.into(),
                    },
                    None,
                ));
            }
            _ => {}
        }
        if input.rewind_before.is_some() && state.parked {
            return Ok((
                SubmitResult::Denied {
                    reason: "an exact edit needs an idle session".into(),
                },
                None,
            ));
        }
        if state.ephemeral {
            // Profile sessions are adopted before a submit reaches here.
            return Err(HostError::NotFound);
        }
        // Plan §3.5: no turn without the session lease. Taken only when no
        // host turn holds it already (running or parked).
        let idle = !state.arbiter.is_running() && !state.parked;
        let leased_now = idle && state.lease.is_none();
        if idle && let Err(error) = self.host.ensure_lease(&params.session_id, &mut state) {
            return match error {
                // A minor-2 app maps BUSY onto a broken transport.
                HostError::Busy(reason) if !self.has_projects() => {
                    Ok((SubmitResult::Denied { reason }, None))
                }
                other => Err(other),
            };
        }
        if input.rewind_before.is_some() && idle {
            // A cached head is not a rewrite fence after an uncertain write.
            match self.host.transcripts.head(&params.session_id) {
                Ok(head) => state.durable_head = head,
                Err(error) => {
                    if leased_now {
                        self.host
                            .release_lease(&params.session_id, &mut state, false);
                    }
                    return Err(error);
                }
            }
        }
        let head = Cursor {
            generation: state.record.generation,
            // A background turn moves the head without any action of the
            // client: a message written before it is queued, not stale. The
            // same goes for records about its child agents. An exact edit
            // always needs the exact head.
            durable: if input.rewind_before.is_some() {
                state.durable_head
            } else {
                state
                    .background_base
                    .filter(|_| state.arbiter.is_background())
                    .unwrap_or_else(|| state.settled_head())
            },
            live: 0,
        };
        let eligible = idle && !params.force && state.arbiter.depth() == 0
            && state.durable_head == head.durable && !state.background_ready;
        let pending = state.chat.take_request(self, &input, params.expect_head, head, eligible);
        let SlotState {
            arbiter, record, chat, ..
        } = &mut *state;
        let result = arbiter.submit_reserved(
            input,
            params.expect_head,
            params.force,
            head,
            |input, fingerprint| {
                if input.rewind_before.is_none() {
                    if !input.files.is_empty() {
                        session_files::retain_files(
                            &self.files_root(record.tenant.as_ref()),
                            input,
                            self.upload_binding(&input.session_id, record.generation)?,
                        )?;
                    }
                    if pending.strong_count() > 0 {
                        chat.queued = pending;
                    }
                    return Ok(());
                }
                const RECEIPT_WINDOW: usize = 64;
                if record.exact_rewrites.len() >= RECEIPT_WINDOW {
                    // Never evict a reservation at the same revision: an uncertain
                    // old packet must not be able to rewrite this boundary again.
                    let old = record
                        .exact_rewrites
                        .iter()
                        .position(|receipt| {
                            receipt.original_generation != head.generation
                                || receipt.original_durable < head.durable
                        })
                        .ok_or_else(|| {
                            HostError::Busy("too many unresolved edits at this revision".into())
                        })?;
                    record.exact_rewrites.remove(old);
                }
                record
                    .exact_rewrites
                    .push(crate::record::ExactRewriteReceipt {
                        id: input.client_msg_id.clone(),
                        principal: self.identity.principal.id().to_owned(),
                        binding: crate::record::CreatorExecutionBinding::from_identity(
                            &self.identity,
                        ),
                        fingerprint: *fingerprint.as_bytes(),
                        original_generation: head.generation,
                        original_durable: head.durable,
                        committed: false,
                    });
                // Reserve before queueing. Uncertain writes intentionally keep the
                // reservation locally and do not queue; only a later explicit new
                // request with a new ID and a freshly examined boundary can run.
                self.host.records.save(record)
            },
        );
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                if leased_now {
                    self.host
                        .release_lease(&params.session_id, &mut state, false);
                }
                return Err(error);
            }
        };
        let run = matches!(result, SubmitResult::Accepted { .. })
            && !state.arbiter.is_running()
            && !state.parked;
        if matches!(result, SubmitResult::Accepted { .. }) {
            // Visible immediately: the input waits in the queue until the
            // pump (or the running turn) picks it up.
            let depth = state.arbiter.depth();
            if depth > 0 {
                state.set_state(HostedState::Queued { depth });
            }
        }
        if leased_now && !run && !state.arbiter.is_running() && !state.parked {
            // Nothing will run (stale, queue full, duplicate): give it back.
            self.host
                .release_lease(&params.session_id, &mut state, false);
        }
        drop(state);
        if matches!(result, SubmitResult::Accepted { .. }) {
            self.note_user_message();
        }
        Ok((result, run.then_some(slot)))
    }

    fn interrupt_sync(&self, params: &InterruptParams) -> Result<(), HostError> {
        let slot = self.admitted_slot(&params.session_id, Need::Steer)?;
        let state = slot.lock()?;
        if let Some(expected) = params.turn_id.as_ref() {
            // Do not let a delayed mobile Stop hit a different turn in
            // the same session. Hold the same slot lock as TurnStarted.
            let active = state.ring.active_turn() == Some(expected);
            let finished = if active {
                state.ring.is_finished()
            } else {
                state.ended_turn.as_ref() == Some(expected)
            };
            if finished {
                return Err(HostError::Denied(TURN_FINISHED_DENIED.into()));
            }
            if !active {
                return Err(HostError::Denied(TURN_NOT_ACTIVE_DENIED.into()));
            }
            let cancel = state.cancel.as_ref().ok_or_else(|| {
                HostError::Denied("The displayed turn cannot currently be interrupted".into())
            })?;
            return cancel
                .send(true)
                .map_err(|_| HostError::Denied(TURN_FINISHED_DENIED.into()));
        }
        // Older session-wide callers retain the legacy semantics.
        if let Some(cancel) = &state.cancel {
            let _ = cancel.send(true);
        }
        Ok(())
    }

    fn resume_sync(&self, id: &SessionId) -> Result<Option<Arc<Slot>>, HostError> {
        let slot = self.admitted_slot(id, Need::Steer)?;
        let mut state = slot.lock()?;
        let resumed = state.record.state == HostedState::Interrupted;
        if resumed {
            state.set_state(HostedState::Idle);
            self.host.save(&mut state);
        }
        let run =
            (state.arbiter.depth() > 0 || state.background_ready) && !state.arbiter.is_running();
        drop(state);
        if resumed {
            agent_sessions::session_resumed(&self.host, id);
        }
        Ok(run.then_some(slot))
    }

    fn close_sync(&self, id: &SessionId) -> Result<(), HostError> {
        let granted = self.granted()?;
        self.check_session_memory(id)?;
        let slot = self.host.slot(id)?;
        let mut state = slot.lock()?;
        let owner = state.record.owner_principal == self.identity.principal.id();
        let need = if owner { Need::Steer } else { Need::Control };
        admit(&self.identity, granted, state.record.tenant.as_ref(), need)?;
        if state.ephemeral {
            // A TUI session read through the share is not the host's to close.
            return Err(HostError::Denied(
                "profile session is not hosted; nothing to close".into(),
            ));
        }
        state.arbiter.clear();
        state.approval_deadline = None;
        if let Some(cancel) = &state.cancel {
            let _ = cancel.send(true);
        }
        state.background_ready = false;
        self.host.driver.stop_all_agents(id);
        state.set_state(HostedState::Closed);
        self.host.save(&mut state);
        // A running leg gives the lease back when it settles. Without one
        // (parked, or an input the pump has not taken) nothing else would.
        if state.cancel.is_none() {
            self.host.release_lease(id, &mut state, false);
        }
        let cursor = state.head_cursor();
        for entry in state.attachments.drain(..) {
            entry.queue.close(Some(FrameEnvelope {
                session_id: slot.id.clone(),
                cursor,
                frame: SessionFrame::Session(SessionEvent::SessionClosed {
                    session_id: slot.id.clone(),
                    reason: Some(format!("closed by {}", self.identity.label)),
                }),
            }));
        }
        Ok(())
    }

    fn respond_sync(
        &self,
        params: &ApprovalRespondParams,
    ) -> Result<(RespondResult, Option<Arc<Slot>>), HostError> {
        // Serialize the last authorization decision and durable response
        // with host device revocation and connection policy invalidation.
        let _decision = self
            .host
            .human_decision
            .lock()
            .map_err(|_| HostError::Storage("human authority gate unavailable".into()))?;
        let granted = self.granted()?;
        if self.host.is_draining() {
            return Err(HostError::Busy("host is draining".into()));
        }
        // R18: approvals ask a human. An agent principal never resolves
        // one, not even with the `approve` cap (it could approve its own
        // gateway tool call).
        if self.identity.agent.is_some() || self.identity.principal.kind() == harw_types::PrincipalKind::Model {
            return Err(HostError::Denied(
                "agent principals cannot resolve approvals".into(),
            ));
        }
        let Some(session) = self.host.approvals.session_of(&params.request_id)? else {
            return Err(HostError::NotFound);
        };
        self.check_session_memory(&session)?;
        let slot = self.host.slot(&session)?;
        let mut state = slot.lock()?;
        admit(
            &self.identity,
            granted,
            state.record.tenant.as_ref(),
            Need::Approve,
        )?;
        if state.patch_review.as_ref().is_some_and(|p| p.id() == &params.request_id) {
            let result = patch_issuer::respond(self, &mut state, params)?;
            return Ok((result, None));
        }
        let driver_request = state
            .driver_approval
            .as_ref()
            .is_some_and(|request| request.id == params.request_id);
        if driver_request && state.record.state.is_terminal() {
            return Ok((RespondResult::Expired, None));
        }
        if driver_request && !state.parked {
            return Err(HostError::Busy(
                "The turn is still preparing the request".into(),
            ));
        }
        // An approval of a child agent is answerable while the child waits,
        // whatever the root turn does.
        let child_request = !driver_request
            && self
                .host
                .driver
                .child_approval_waiting(&session, &params.request_id);
        let ended_child = !driver_request
            && !child_request
            && agent_sessions::is_child_approval(&state, &params.request_id);
        if ended_child || (child_request && state.record.state.is_terminal()) {
            return Ok((RespondResult::Expired, None));
        }
        if !driver_request
            && !child_request
            && self
                .host
                .approvals
                .is_pending_hosted_turn(&session, &params.request_id)?
        {
            // A durable row can outlive its in-memory continuation. An
            // answer after restart must never claim to have resumed it.
            return Ok((RespondResult::Expired, None));
        }
        if params.decision == ReviewDecision::Rejected
            && params.reason.as_deref() == Some(APPROVAL_TIMEOUT_REASON)
        {
            return Err(HostError::Protocol(
                "approval timeout is host-managed".into(),
            ));
        }
        self.require_transport_admission()?;
        let outcome = self.host.with_approval_epoch(|| {
            self.host.approvals.resolve_at_ingress(
                &params.request_id,
                params.decision,
                params.reason.clone(),
                &self.identity,
                state.record.tenant.as_ref(),
                jiff::Timestamp::now(),
            )
        })?;
        let result = match outcome {
            ResolveOutcome::Resolved if child_request => {
                // Wakes only the waiting child, never a parked root turn. The
                // entry goes, so that a second answer is `AlreadyResolved`.
                state
                    .child_approvals
                    .retain(|child| child.request.id != params.request_id);
                let taken = self.host.driver.resolve_child_approval(
                    &session,
                    &params.request_id,
                    params.decision,
                    params.reason.as_deref(),
                );
                let (decision, by) = if taken {
                    (params.decision, self.identity.actor_label())
                } else {
                    (ReviewDecision::Rejected, agent_sessions::ENDED.to_owned())
                };
                state.publish(
                    &slot.id,
                    SessionFrame::ApprovalResolved {
                        request_id: params.request_id.clone(),
                        decision,
                        by,
                    },
                );
                if taken {
                    RespondResult::Resolved
                } else {
                    RespondResult::Expired
                }
            }
            ResolveOutcome::Resolved => {
                // A gateway tool approval wakes its waiting call, never a
                // parked driver turn.
                let tool_approval = self
                    .host
                    .tools
                    .resolve_approval(&params.request_id, params.decision);
                state.publish(
                    &slot.id,
                    SessionFrame::ApprovalResolved {
                        request_id: params.request_id.clone(),
                        decision: params.decision,
                        by: self.identity.actor_label(),
                    },
                );
                let resume = state.parked
                    && driver_request
                    && !tool_approval
                    && !state.record.state.is_terminal();
                if resume {
                    state.approval_deadline = None;
                }
                drop(state);
                return Ok((RespondResult::Resolved, resume.then_some(slot)));
            }
            ResolveOutcome::AlreadyResolved { by } => RespondResult::AlreadyResolved { by },
            ResolveOutcome::Expired => RespondResult::Expired,
            ResolveOutcome::NotFound => return Err(HostError::NotFound),
        };
        Ok((result, None))
    }

    fn setting_sync(&self, id: &SessionId, setting: Setting) -> Result<bool, HostError> {
        let slot = self.admitted_slot(id, Need::Control)?;
        let mut state = slot.lock()?;
        if state.arbiter.is_running() || state.parked {
            state.pending_settings.push(setting);
            Ok(false)
        } else {
            state.pending_settings.push(setting);
            Ok(true)
        }
    }

    async fn apply_settings_now(&self, id: &SessionId) -> Result<(), HostError> {
        let slot = self.host.slot(id)?;
        let settings = {
            let mut state = slot.lock()?;
            if state.arbiter.is_running() || state.parked {
                return Ok(());
            }
            std::mem::take(&mut state.pending_settings)
        };
        for setting in settings {
            self.host.driver.apply_setting(id, setting).await?;
        }
        Ok(())
    }

    async fn set(&self, id: SessionId, setting: Setting) -> Result<(), HostError> {
        if self.setting_sync(&id, setting)? {
            self.apply_settings_now(&id).await?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Profile sharing: projects, pages, adoption (contract K-W1 §8.3)
// ---------------------------------------------------------------------------

/// Page size after clamping (`None | 0` -> default, upper bound).
fn page_limit(limit: Option<u32>) -> usize {
    let limit = limit
        .filter(|limit| *limit > 0)
        .unwrap_or(DEFAULT_PAGE_LIMIT)
        .min(MAX_PAGE_LIMIT);
    usize::try_from(limit).unwrap_or(usize::MAX)
}

/// Whether every turn of a hosted session would be refused because the folder
/// it names is gone or its metadata is unreadable. A session that never named
/// a folder runs in the default workspace and is fine.
fn folder_lost(share: &ProfileShare, id: &SessionId) -> bool {
    match meta::assigned_folder(share.index.sessions_root(), id) {
        Err(_) => true,
        Ok(Some(folder)) => !folder.is_dir(),
        Ok(None) => false,
    }
}

/// Why a hosted row cannot be continued (`None`: it can).
fn hosted_reason(granted: ClientCaps, state: &HostedState) -> Option<ReadOnlyReason> {
    if !granted.steer {
        Some(ReadOnlyReason::NoSteer)
    } else if *state == HostedState::Closed {
        Some(ReadOnlyReason::Closed)
    } else {
        None
    }
}

impl HostConnection {
    /// The share for a steering method: mode `continue`, else the matching
    /// refusal (`read`: read-only, `off`/no profile: not shared).
    fn share_for_change(&self) -> Result<&ProfileShare, HostError> {
        match self.host.profile.as_ref() {
            Some(share) if share.settings.mode == ShareMode::Continue => Ok(share),
            Some(share) if share.settings.mode == ShareMode::Read => {
                Err(HostError::Denied(DENIED_READ_ONLY.into()))
            }
            _ => Err(HostError::Denied(DENIED_NOT_SHARED.into())),
        }
    }

    /// The share for a steering method on a profile session: mode, `steer`,
    /// then tenant (a foreign tenant reads as `NotFound`).
    fn steering_share(&self) -> Result<&ProfileShare, HostError> {
        let granted = self.granted()?;
        let share = self.share_for_change()?;
        Need::Steer.require(granted)?;
        if !tenant_admits(self.identity.tenant.as_ref(), Some(&share.settings.tenant)) {
            return Err(HostError::NotFound);
        }
        Ok(share)
    }

    /// True when `turn.submit` on `id` must adopt the profile session first.
    fn needs_adoption(&self, id: &SessionId) -> Result<bool, HostError> {
        if self.host.share().is_none() {
            return Ok(false);
        }
        // A hidden chat takes the path of an unknown one; `adopt_inner`
        // refuses both with the same answer and adopts nothing.
        if self.check_session_memory(id).is_err() {
            return Ok(true);
        }
        if let Some(slot) = self.host.loaded_slot(id) {
            return Ok(slot.lock()?.ephemeral);
        }
        Ok(self.host.records.load(id)?.is_none())
    }

    /// Adoption, synchronous part (plan §3.2 step 6): the hosted record of a
    /// continuable profile session, created at most once (`O_EXCL`; a second
    /// device gets the first device's record).
    fn adopt_sync(&self, id: &SessionId) -> Result<HostedSessionRecord, HostError> {
        let granted = self.granted()?;
        let share = self.steering_share()?;
        self.check_session_memory(id)?;
        if let Some(record) = self.host.records.load(id)? {
            admit(&self.identity, granted, record.tenant.as_ref(), Need::Steer)?;
            return Ok(record);
        }
        let row = self.shared_row(share, id)?.ok_or(HostError::NotFound)?;
        if !row.origin.is_continuable() {
            return Err(HostError::Denied(DENIED_FOREIGN_ORIGIN.into()));
        }
        if share.index.workdir(id)?.is_none() {
            return Err(HostError::Denied(DENIED_NO_WORKDIR.into()));
        }
        let record = self.new_record(id.clone(), Some(&row.title), None, self.record_tenant());
        match self.host.records.create_if_absent(&record)? {
            CreateOutcome::Created => {
                tracing::info!(session = %id.as_str(), "session host: profile session adopted");
                Ok(record)
            }
            CreateOutcome::Existing(existing) => {
                admit(
                    &self.identity,
                    granted,
                    existing.tenant.as_ref(),
                    Need::Steer,
                )?;
                Ok(*existing)
            }
        }
    }

    /// Adoption: record, fresh creator admission, `last_origin`, slot. No
    /// `create_session`: the transcript exists.
    async fn adopt_inner(&self, id: &SessionId) -> Result<Arc<Slot>, HostError> {
        self.steering_share()?;
        self.check_session_memory(id)?;
        if let Some(slot) = self.host.loaded_slot(id) {
            let (ephemeral, tenant) = {
                let state = slot.lock()?;
                (state.ephemeral, state.record.tenant.clone())
            };
            if !ephemeral {
                // Already hosted: adoption is idempotent.
                admit(
                    &self.identity,
                    self.granted()?,
                    tenant.as_ref(),
                    Need::Steer,
                )?;
                return Ok(slot);
            }
        }
        let record = self.adopt_sync(id)?;
        if let Some(admission) = self.host.execution_admission(&record)? {
            self.host.driver.prepare_execution(id, admission).await?;
        }
        if let Some(share) = self.host.share()
            && let Err(error) = meta::update(share.index.sessions_root(), id, |meta| {
                meta.last_origin = Some(LastOrigin::Gateway);
            })
        {
            tracing::warn!(%error, session = %id.as_str(), "session host: adoption meta not updated");
        }
        self.host.publish_record(record)
    }

    fn projects_sync(&self, params: &ProjectsParams) -> Result<ProjectsResult, HostError> {
        let granted = self.granted()?;
        Need::Observe.require(granted)?;
        let device_tier = self.identity.principal.tier();
        let caller = self.identity.tenant.as_ref();
        let Some(share) = self.host.share_for(caller) else {
            let tier = self.host.profile.as_ref().map_or(device_tier, |share| {
                device_tier.min(share.settings.listener_tier)
            });
            return Ok(ProjectsResult {
                projects: Vec::new(),
                next_cursor: None,
                share: ShareInfo {
                    mode: ShareMode::Off,
                    tier,
                },
            });
        };
        let page = self.shared_projects(share, params)?;
        let active = self.host.active_by_project(share, caller);
        let projects = page
            .projects
            .into_iter()
            .map(|mut project| {
                let running = active.get(&project.project_key).copied().unwrap_or(0);
                project.active_count = project.active_count.saturating_add(running);
                project
            })
            .collect();
        Ok(ProjectsResult {
            projects,
            next_cursor: page.next_cursor,
            share: ShareInfo {
                mode: share.settings.mode,
                tier: device_tier.min(share.settings.listener_tier),
            },
        })
    }

    fn page_sync(&self, params: &PageParams) -> Result<PageResult, HostError> {
        let granted = self.granted()?;
        Need::Observe.require(granted)?;
        let selection = crate::index::ProfileSessionSelection::from_page(params)?;
        if params.include_system && !self.system_session_rows.load(Ordering::SeqCst) {
            return Err(HostError::Denied(
                "System session metadata is not available".into(),
            ));
        }
        if params.include_dreams && !self.dream_session_rows.load(Ordering::SeqCst) {
            return Err(HostError::Denied(
                "Dream session metadata is not available".into(),
            ));
        }
        match self.host.share_for(self.identity.tenant.as_ref()) {
            Some(share) => {
                let page = self.shared_page(share, params)?;
                let sessions = page
                    .rows
                    .into_iter()
                    .filter(|row| selection.allows(row))
                    .map(|row| self.profile_row(share, granted, row))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(PageResult {
                    sessions,
                    next_cursor: page.next_cursor,
                })
            }
            None => self.record_page(granted, params),
        }
    }

    /// One `session.page` row of a profile session (hosted when a record
    /// exists; state, attachments and model then come from the host).
    fn profile_row(
        &self,
        share: &ProfileShare,
        granted: ClientCaps,
        row: ProfileRow,
    ) -> Result<SessionRow, HostError> {
        if let Some(category) = row.system_category() {
            // Never inspect the runtime, transcript, or holder of an internal session.
            return Ok(SessionRow {
                session_id: row.session_id,
                title: Some(category.label().to_owned()),
                project_key: None,
                updated_at: row.updated_at,
                turns: None,
                state: HostedState::Closed,
                attached: 0,
                model: None,
                origin: RowOrigin::Profile,
                purpose: category.wire(),
                continuable: false,
                reason: Some(ReadOnlyReason::ForeignOrigin),
                holder: None,
                last_origin: None,
                first_message: None,
                memory: None,
            });
        }
        let id = row.session_id.clone();
        let (state, attached, model, hosted) = match self.host.loaded_slot(&id) {
            Some(slot) => {
                let slot_state = slot.lock()?;
                let attached = slot_state
                    .attachments
                    .iter()
                    .filter(|entry| !entry.queue.is_closed())
                    .count();
                let hosted = !slot_state.ephemeral;
                (
                    slot_state.displayed_state(),
                    count(attached),
                    hosted.then(|| self.host.driver.model_name(&id)).flatten(),
                    hosted,
                )
            }
            None => match self.host.records.load(&id)? {
                Some(record) => (record.state, 0, self.host.driver.model_name(&id), true),
                None => (HostedState::Idle, 0, None, false),
            },
        };
        let reason = if hosted {
            hosted_reason(granted, &state)
                .or_else(|| folder_lost(share, &id).then_some(ReadOnlyReason::NoWorkdir))
        } else if share.settings.mode != ShareMode::Continue {
            Some(ReadOnlyReason::ShareReadOnly)
        } else if !granted.steer {
            Some(ReadOnlyReason::NoSteer)
        } else if !row.origin.is_continuable() {
            Some(ReadOnlyReason::ForeignOrigin)
        } else if share.index.workdir(&id)?.is_none() {
            Some(ReadOnlyReason::NoWorkdir)
        } else if state == HostedState::Closed {
            Some(ReadOnlyReason::Closed)
        } else {
            None
        };
        let holder = match peek_holder(share.index.sessions_root(), &id) {
            Ok(holder) => holder.as_ref().map(wire_holder),
            Err(error) => {
                tracing::debug!(%error, session = %id.as_str(), "session host: lease peek failed");
                None
            }
        };
        let memory = self.row_badge(share, &id);
        Ok(SessionRow {
            session_id: id,
            title: row.stored_title,
            project_key: row.project_key,
            updated_at: row.updated_at,
            turns: (row.turns > 0).then_some(row.turns),
            state,
            attached,
            model,
            origin: if hosted {
                RowOrigin::Hosted
            } else {
                RowOrigin::Profile
            },
            purpose: SessionRowPurpose::Unknown,
            continuable: reason.is_none(),
            reason,
            holder,
            last_origin: row.last_origin.map(wire_last_origin),
            first_message: row.first_message,
            memory,
        })
    }

    /// A `session.page` row of a hosted session without profile data.
    fn hosted_row(granted: ClientCaps, summary: SessionSummary) -> SessionRow {
        let reason = hosted_reason(granted, &summary.state);
        SessionRow {
            session_id: summary.session_id,
            title: summary.title,
            project_key: None,
            updated_at: summary.updated_at,
            turns: None,
            state: summary.state,
            attached: summary.attached,
            model: summary.model,
            origin: RowOrigin::Hosted,
            purpose: SessionRowPurpose::Unknown,
            continuable: reason.is_none(),
            reason,
            holder: None,
            last_origin: None,
            first_message: None,
            memory: None,
        }
    }

    /// `session.page` without sharing: the caller's records as rows, newest
    /// first, paged with the opaque cursor.
    fn record_page(
        &self,
        granted: ClientCaps,
        params: &PageParams,
    ) -> Result<PageResult, HostError> {
        let after = match params.cursor.as_deref() {
            None => None,
            Some(cursor) => Some(
                decode_cursor(cursor)
                    .ok_or_else(|| HostError::Protocol("invalid cursor".into()))?,
            ),
        };
        if params
            .project_key
            .as_deref()
            .is_some_and(|key| key != NO_PROJECT_KEY)
        {
            // Records carry no project.
            return Ok(PageResult {
                sessions: Vec::new(),
                next_cursor: None,
            });
        }
        let query = params
            .query
            .as_deref()
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .map(str::to_lowercase);
        let mut summaries: Vec<SessionSummary> = self
            .summaries()?
            .into_iter()
            .filter(|summary| {
                query.as_deref().is_none_or(|query| {
                    summary
                        .title
                        .as_deref()
                        .is_some_and(|title| title.to_lowercase().contains(query))
                })
            })
            .collect();
        let sort_key = |summary: &SessionSummary| {
            (
                summary.updated_at.as_millisecond(),
                summary.session_id.as_str().to_owned(),
            )
        };
        summaries.sort_by_key(|summary| std::cmp::Reverse(sort_key(summary)));
        if let Some((at, key)) = after {
            let bound = (at.as_millisecond(), key);
            summaries.retain(|summary| sort_key(summary) < bound);
        }
        let limit = page_limit(params.limit);
        let next_cursor = (summaries.len() > limit)
            .then(|| summaries.get(limit - 1))
            .flatten()
            .map(|last| encode_cursor(last.updated_at, last.session_id.as_str()));
        summaries.truncate(limit);
        Ok(PageResult {
            sessions: summaries
                .into_iter()
                .map(|summary| Self::hosted_row(granted, summary))
                .collect(),
            next_cursor,
        })
    }

    /// The updated row after a profile mutation.
    fn row_for(&self, share: &ProfileShare, id: &SessionId) -> Result<SessionRow, HostError> {
        let granted = self.granted()?;
        self.check_session_memory(id)?;
        if let Some(row) = self.shared_row(share, id)? {
            return self.profile_row(share, granted, row);
        }
        let slot = self.host.slot(id)?;
        let summary = self.host.summary(&*slot.lock()?);
        Ok(Self::hosted_row(granted, summary))
    }

    /// Steering admission of a profile mutation on `id`: the session is a
    /// visible profile session or a hosted one of the caller's tenant.
    fn profile_target(&self, id: &SessionId) -> Result<&ProfileShare, HostError> {
        let share = self.steering_share()?;
        self.check_session_memory(id)?;
        if self.shared_row(share, id)?.is_some() {
            return Ok(share);
        }
        match self.host.records.load(id)? {
            Some(record)
                if tenant_admits(self.identity.tenant.as_ref(), record.tenant.as_ref()) =>
            {
                Ok(share)
            }
            _ => Err(HostError::NotFound),
        }
    }

    fn check_displayed_fork_attachment(&self, state: &SlotState) -> Result<(), HostError> {
        self.granted()?;
        if self.identity.agent.is_some()
            || self.host.is_draining()
            || state.record.tenant != self.identity.tenant
            || !state.attachments.iter().any(|attachment| {
                attachment.connection == self.identity.connection && !attachment.queue.is_closed()
            })
        {
            return Err(HostError::Denied(
                "This chat is not attached to the current profile".into(),
            ));
        }
        Ok(())
    }

    fn check_displayed_fork_source(&self, slot: &Slot, head: Cursor) -> Result<(), HostError> {
        let state = slot.lock()?;
        self.check_displayed_fork_attachment(&state)?;
        if state.record.generation != head.generation
            || state.durable_head != head.durable
            || !matches!(
                state.record.state,
                HostedState::Idle | HostedState::Interrupted
            )
            // A compaction replaces the history under an idle state.
            || state.arbiter.is_running()
        {
            return Err(HostError::Busy(
                "Displayed chat changed or is still running; refresh it and try Fork again".into(),
            ));
        }
        Ok(())
    }

    /// The folder a fork of `source` must run in, `None` when the source
    /// never named one. The caller was already admitted to `source`.
    ///
    /// # Errors
    /// [`HostError::Denied`] when the folder is unknown, missing or not
    /// admitted here: the fork must not run elsewhere unnoticed.
    fn fork_folder(
        &self,
        share: &ProfileShare,
        root: &Path,
        source: &SessionId,
    ) -> Result<Option<ForkFolder>, HostError> {
        let unreadable = |error: SessionStoreError| {
            tracing::warn!(
                %error,
                session = %source.as_str(),
                "session host: fork source metadata unreadable"
            );
            HostError::Denied(DENIED_FORK_PROJECT_UNKNOWN.into())
        };
        if meta::assigned_folder(root, source)
            .map_err(unreadable)?
            .is_none()
        {
            return Ok(None);
        }
        let workdir = share
            .index
            .workdir(source)?
            .ok_or_else(|| HostError::Denied(DENIED_FORK_FOLDER_MISSING.into()))?;
        let stored = meta::load(root, source)
            .map_err(unreadable)?
            .ok_or_else(|| HostError::Denied(DENIED_FORK_PROJECT_UNKNOWN.into()))?;
        if stored
            .project_root
            .as_ref()
            .is_some_and(|project_root| *project_root != workdir)
        {
            return Err(HostError::Denied(DENIED_FORK_PROJECT_UNVERIFIED.into()));
        }
        Ok(Some(ForkFolder {
            cwd: stored
                .cwd
                .filter(|cwd| cwd.starts_with(&workdir))
                .unwrap_or(workdir),
            project_root: stored.project_root,
            project_key: stored.project_key.filter(|key| !key.is_empty()),
        }))
    }

    async fn prepare_displayed_fork(
        &self,
        fork: &harw_protocol::session_wire::ForkFrom,
    ) -> Result<
        (
            Vec<harw_protocol::items::TurnItem>,
            Option<ForkFolder>,
            std::path::PathBuf,
        ),
        HostError,
    > {
        use harw_protocol::items::{ContentPart, TurnItem};
        use harw_protocol::session_wire::DISPLAYED_FORK_MAX_ROWS;
        let picked = fork
            .displayed
            .as_ref()
            .ok_or_else(|| HostError::Protocol("missing displayed fork".into()))?;
        if !(1..=DISPLAYED_FORK_MAX_ROWS).contains(&picked.rows.len())
            || picked.head.durable == 0
            || picked
                .rows
                .last()
                .is_none_or(|row| row.item_id != fork.before_item)
            || picked.rows.iter().any(|row| {
                row.item_id.is_empty()
                    || row.item_id.len() > 128
                    || !row.item_id.bytes().all(|b| b.is_ascii_graphic())
            })
        {
            return Err(HostError::Denied(
                "The entire displayed fork selection is unavailable".into(),
            ));
        }
        let share = self.profile_target(&fork.session_id)?;
        let slot = self.observed_slot(&fork.session_id)?;
        self.check_displayed_fork_source(&slot, picked.head)?;
        let binding = self.host.driver.archive_journal_binding(&fork.session_id)?;
        let root = std::fs::canonicalize(&binding.root)?;
        if root != std::fs::canonicalize(share.index.sessions_root())? {
            return Err(HostError::Denied(
                "The displayed chat belongs to a different profile".into(),
            ));
        }
        let folder = self.fork_folder(share, &root, &fork.session_id)?;
        let source = fork.session_id.clone();
        let selection = picked.clone();
        let source_root = root.clone();
        let driver = Arc::clone(&self.host.driver);
        let items = tokio::task::spawn_blocking(move || {
            // Do not pull a newer/uncommitted transcript after the user tapped. Tie
            // the read to the exact source store and the same canonical cursor.
            let _lease = if let Some(lease) = SessionLease::held_here(&source_root, &source) {
                lease
            } else {
                SessionLease::acquire(&source_root, &source, HolderKind::Gateway)?
            };
            let reader = crate::replay::StoreTranscripts::new(TranscriptStore::new(&source_root));
            let items = reader.displayed_fork_prefix(&source, &selection, &binding.thread)?;
            // No own picture count: the verified prefix already bounds the number of
            // references, and their bytes are bounded here.
            let mut seen = std::collections::HashSet::new();
            let mut media_bytes = 0u64;
            for item in &items {
                if let TurnItem::UserMessage(message) = item {
                    for part in &message.content {
                        let ContentPart::Media { media, .. } = part else { continue; };
                        if seen.insert(media.clone()) {
                            media_bytes = media_bytes.saturating_add(media.bytes());
                            let store = driver.archive_media_store()
                                .ok_or_else(|| HostError::Denied("Displayed attachments are not available in this profile".into()))?;
                            if media_bytes > 128 * 1024 * 1024
                                || media.bytes() > store.limits().max_bytes || !store.contains(media)
                            {
                                return Err(HostError::Denied("An attachment in the displayed chat is missing or exceeds the fork limit; nothing was copied".into()));
                            }
                        }
                    }
                }
            }
            Ok::<_, HostError>(items)
        }).await.map_err(|_| HostError::Storage("Displayed fork source reader stopped".into()))??;
        self.profile_target(&fork.session_id)?;
        self.check_displayed_fork_source(&slot, picked.head)?;
        Ok((items, folder, root))
    }

    /// The store the driver writes the journal of `id` to.
    async fn journal_root(&self, id: &SessionId) -> Result<PathBuf, HostError> {
        let binding = self.host.driver.archive_journal_binding(id)?;
        canonical_root(binding.root).await
    }

    /// Publish only the supplied fresh destination. Displayed callers reserve
    /// their exact target before this function can create or write anything.
    async fn create_prepared(
        &self,
        params: CreateParams,
        destination: SessionId,
        displayed: Option<(
            Vec<harw_protocol::items::TurnItem>,
            Option<ForkFolder>,
            std::path::PathBuf,
        )>,
    ) -> Result<SessionSummary, HostError> {
        let mut record = self.create_sync(&params, destination)?;
        #[cfg(feature = "owner-creation-receipts")]
        let creation_authority = self.host.owner_creation.get().filter(|_| {
            displayed.is_none()
                && record.fresh_human_origin
                && record.generation == 0
                && self.identity.zone == harw_types::TrustZone::Remote
                && self.identity.strength == harw_types::AuthStrength::MutualTls
                && self.identity.device.is_some()
                && self.identity.authenticated_node.is_some()
                && self
                    .identity
                    .authenticated_key_fingerprint
                    .is_some_and(|key| key != [0; 32])
                && record.tenant.is_some()
        });
        #[cfg(feature = "owner-creation-receipts")]
        let _creator_gate = if let Some(authority) = creation_authority {
            let gate = authority
                .gate
                .try_lock()
                .map_err(|_| HostError::Busy("isolated writer is publishing a record".into()))?;
            authority.check_live()?;
            self.host.records.require_absent(&record.session_id)?;
            if self.host.loaded_slot(&record.session_id).is_some() || self.host.is_draining() {
                return Err(HostError::Denied(
                    "isolated writer cannot publish this record".into(),
                ));
            }
            Some(gate)
        } else {
            None
        };
        #[cfg(feature = "owner-creation-receipts")]
        let creation_guarded = creation_authority.is_some();
        #[cfg(not(feature = "owner-creation-receipts"))]
        let creation_guarded = false;
        self.granted()?;
        let mut publication = UnpublishedCreation {
            host: &self.host,
            session_id: record.session_id.clone(),
            armed: true,
            remove_record: !creation_guarded,
        };
        if let Some(fork) = &params.fork_from {
            // Before anything exists under the new id.
            let share = self.profile_target(&fork.session_id)?;
            share
                .index
                .bind_fork(&fork.session_id, &record.session_id)?;
        }
        if let Some(admission) = self.host.execution_admission(&record)? {
            self.host
                .driver
                .prepare_execution(&record.session_id, admission)
                .await?;
        }
        self.granted()?;
        // The core is built in its folder by `create_session` below, so a fork
        // gets the folder of its source before that.
        let folder = match (&displayed, &params.fork_from) {
            (Some((_, folder, root)), _) => {
                if self.journal_root(&record.session_id).await? != *root {
                    return Err(HostError::Denied(DENIED_FORK_FOREIGN_STORE.into()));
                }
                folder.clone().map(|folder| (folder, root.clone()))
            }
            (None, Some(fork)) => {
                let share = self.profile_target(&fork.session_id)?;
                let sessions_root = share.index.sessions_root();
                match self.fork_folder(share, sessions_root, &fork.session_id)? {
                    Some(folder) => {
                        // Asked for only here: a driver without a binding still
                        // forks chats that never named a folder.
                        let root = canonical_root(sessions_root.to_path_buf()).await?;
                        if self.journal_root(&record.session_id).await? != root
                            || self.journal_root(&fork.session_id).await? != root
                        {
                            return Err(HostError::Denied(DENIED_FORK_FOREIGN_STORE.into()));
                        }
                        Some((folder, root))
                    }
                    None => None,
                }
            }
            (None, None) => None,
        };
        if let Some((folder, root)) = folder {
            // Access may have ended while the paths were looked up.
            self.granted()?;
            meta::update(&root, &record.session_id, |meta| {
                meta.cwd = Some(folder.cwd);
                meta.project_root = folder.project_root;
                meta.project_key = folder.project_key;
                meta.last_origin = Some(LastOrigin::Gateway);
            })?;
        }
        self.granted()?;
        // A fork keeps the agent of its source. The core is built with it.
        if let Some(fork) = &params.fork_from {
            let source = self.observed_slot(&fork.session_id)?;
            record.agent = source.lock()?.record.agent.clone();
        }
        self.host
            .apply_agent(&record.session_id, record.agent.as_deref())?;
        // The embedded phone host already has everything needed to publish an
        // empty chat and keep its upload scope. The turn pump will assemble the
        // same core after rechecking the creator and acquiring the turn lease.
        let defer_runtime = self.host.config.defer_empty_local_chat_runtime
            && record.fresh_human_origin
            && record.title.is_none()
            && record.workspace.is_none()
            && displayed.is_none()
            && self.identity.zone == harw_types::TrustZone::Local
            && self.identity.strength == harw_types::AuthStrength::PeerCredential
            && self.identity.principal.kind() == harw_types::PrincipalKind::Human;
        if !defer_runtime {
            self.host
                .driver
                .create_session(&record.session_id, record.title.as_deref())
                .await?;
        }
        let head = match (displayed, &params.fork_from) {
            (Some((items, _, _)), Some(fork)) => {
                let source = self.observed_slot(&fork.session_id)?;
                let head = fork
                    .displayed
                    .as_ref()
                    .ok_or_else(|| HostError::Protocol("missing displayed fork".into()))?
                    .head;
                self.check_displayed_fork_source(&source, head)?;
                self.host
                    .driver
                    .seed_fork_history(&record.session_id, items)
                    .await?
            }
            (None, Some(fork)) => self.fork_into(&record.session_id, fork).await?,
            (None, None) => 0,
            (Some(_), None) => return Err(HostError::Protocol("missing fork source".into())),
        };
        self.granted()?;
        self.initialize_title_source(&record);
        if creation_guarded {
            #[cfg(feature = "owner-creation-receipts")]
            if let Some(authority) = creation_authority {
                authority.check_live()?;
                self.granted()?;
                if self.host.is_draining() {
                    return Err(HostError::Denied("isolated writer is draining".into()));
                }
                // No existing or uncertain record is removed in rollback.
                if !matches!(
                    self.host.records.create_if_absent(&record)?,
                    CreateOutcome::Created
                ) {
                    return Err(HostError::Denied(
                        "isolated writer record already exists".into(),
                    ));
                }
                publication.remove_record = true;
            }
        } else {
            self.host.records.save(&record)?;
        }
        let slot = self.host.insert_slot(record, head)?;
        let state = slot.lock()?;
        let summary = self.host.summary(&state);
        publication.armed = false;
        #[cfg(feature = "owner-creation-receipts")]
        if let Some(authority) = creation_authority
            && !self.host.is_draining()
            && self.granted().is_ok()
        {
            // Complete the ordinary create regardless of sidecar availability.
            // Returning an error now could cause a duplicate user-visible create.
            let _ = authority.persist_committed(&self.host.records, &state.record, self.host.epoch);
        }
        Ok(summary)
    }

    /// Fork: the caller must be able to see the source session (same rule as steering it).
    async fn fork_into(
        &self,
        new: &SessionId,
        fork: &harw_protocol::session_wire::ForkFrom,
    ) -> Result<u64, HostError> {
        if fork.before_item.is_empty()
            || fork.before_item.len() > 128
            || !fork.before_item.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(HostError::Denied("invalid fork target".into()));
        }
        self.profile_target(&fork.session_id)?;
        let source_slot = self.observed_slot(&fork.session_id)?;
        let generation = source_slot.lock()?.record.generation;
        // SlotState::durable_head is a replay cache. It may not advance
        // until an inference leg finishes, even after a user item is fsynced.
        let committed_head = self
            .host
            .driver
            .committed_fork_head(new, &fork.session_id)
            .await?
            .ok_or_else(|| {
                HostError::Denied("fork source has no verified completed write in this host".into())
            })?;
        let source = fork.session_id.clone();
        let before = fork.before_item.clone();
        let transcripts = Arc::clone(&self.host.transcripts);
        let items = tokio::task::spawn_blocking(move || {
            transcripts.fork_prefix(&source, &before, committed_head)
        })
        .await
        .map_err(|_| HostError::Storage("fork snapshot reader stopped".into()))??;
        // Re-authorize and fence identity before persisting any of the
        // source's contents. Only the new slot can be materialized by the driver.
        if self
            .host
            .driver
            .committed_fork_head(new, &fork.session_id)
            .await?
            != Some(committed_head)
        {
            return Err(HostError::Busy(
                "fork source journal has changed; try again".into(),
            ));
        }
        self.profile_target(&fork.session_id)?;
        let current = self.observed_slot(&fork.session_id)?;
        if !Arc::ptr_eq(&source_slot, &current) || current.lock()?.record.generation != generation {
            return Err(HostError::Denied("fork source generation changed".into()));
        }
        self.host.driver.seed_fork_history(new, items).await
    }

    async fn create_in_inner(&self, params: CreateInParams) -> Result<SessionSummary, HostError> {
        let share = self.steering_share()?;
        let project = self
            .target_project(share, &params.project_key)?
            .ok_or_else(|| HostError::Denied(DENIED_UNKNOWN_PROJECT.into()))?;
        let mut record = self.new_record(
            SessionId::new(),
            params.title.as_deref(),
            None,
            self.record_tenant(),
        );
        record.fresh_human_origin = self.identity.agent.is_none();
        let mut publication = UnpublishedCreation {
            host: &self.host,
            session_id: record.session_id.clone(),
            armed: true,
            remove_record: true,
        };
        // Before anything exists under the new id.
        share.index.bind_new_session(&record.session_id, &project)?;
        if let Some(admission) = self.host.execution_admission(&record)? {
            self.host
                .driver
                .prepare_execution(&record.session_id, admission)
                .await?;
        }
        // The project goes into the meta before the driver writes anything,
        // so the TUI and the index see the session in its project.
        meta::update(share.index.sessions_root(), &record.session_id, |meta| {
            meta.cwd = Some(project.project_root.clone());
            meta.project_root = Some(project.project_root.clone());
            meta.project_key = Some(project.project_key.clone());
            meta.last_origin = Some(LastOrigin::Gateway);
        })?;
        self.host
            .apply_agent(&record.session_id, record.agent.as_deref())?;
        self.host
            .driver
            .create_session(&record.session_id, record.title.as_deref())
            .await?;
        self.initialize_title_source(&record);
        self.host.records.save(&record)?;
        let slot = self.host.insert_slot(record, 0)?;
        let summary = self.host.summary(&*slot.lock()?);
        publication.armed = false;
        Ok(summary)
    }

    /// Write a project change and drop the loaded core, so the next turn runs
    /// in the new folder. `write` gets the sessions root and whether the
    /// session is hosted here. It runs under the slot lock and must not lock
    /// a slot itself.
    ///
    /// # Errors
    /// [`HostError::Busy`] while a turn runs, waits or is parked here, while
    /// child agents of the session run, or while another process holds the
    /// session; nothing is written then.
    fn change_project(
        &self,
        share: &ProfileShare,
        id: &SessionId,
        write: impl FnOnce(&Path, bool) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let root = share.index.sessions_root();
        let slot = match self.host.loaded_slot(id) {
            Some(slot) => Some(slot),
            None if self.host.records.load(id)?.is_some() => Some(self.host.slot(id)?),
            None => None,
        };
        let Some(slot) = slot else {
            return write(root, false);
        };
        let mut state = slot.lock()?;
        if state.ephemeral {
            return write(root, false);
        }
        if state.cancel.is_some()
            || state.parked
            || state.arbiter.is_running()
            || state.arbiter.depth() > 0
            || state.lease.is_some()
            || matches!(
                state.record.state,
                HostedState::Running
                    | HostedState::Queued { .. }
                    | HostedState::WaitingForApproval
                    | HostedState::WaitingForChild
            )
        {
            return Err(HostError::Busy(BUSY_PROJECT_CHANGE.into()));
        }
        // They work in the old folder and would be cancelled with the core.
        if self.host.driver.has_running_agents(id) {
            return Err(HostError::Busy(BUSY_PROJECT_AGENTS.into()));
        }
        // Local, not the slot's turn lease: that one would announce a holder
        // and skip records another writer appended.
        let _lease = SessionLease::acquire(root, id, HolderKind::Gateway)?;
        let written = write(root, true);
        // After the write, so a core that loads right now cannot keep the old
        // folder; also when it failed, because it may have reached the disk.
        let forgotten = self.host.forget_driver_state(id);
        let outdated = forgotten.is_err() && state.core_outdated;
        state.core_dropped();
        state.core_outdated = outdated;
        written?;
        forgotten
    }

    fn set_project_sync(&self, params: &SetProjectParams) -> Result<SessionRow, HostError> {
        let id = &params.session_id;
        let share = self.profile_target(id)?;
        self.check_project_move(share, id, None)?;
        if params.project_key == NO_PROJECT_KEY {
            // "Ohne Projekt": drop the assignment, keep the working directory
            // while this host still admits it. A hosted session that names any
            // other folder could never run again.
            self.change_project(share, id, |root, hosted| {
                meta::update(root, id, |meta| {
                    meta.project_root = None;
                    meta.project_key = None;
                })?;
                if hosted && share.index.workdir(id)?.is_none() {
                    meta::update(root, id, |meta| meta.cwd = None)?;
                }
                Ok(())
            })?;
        } else {
            let project = self
                .target_project(share, &params.project_key)?
                .ok_or_else(|| HostError::Denied(DENIED_UNKNOWN_PROJECT.into()))?;
            self.check_project_move(share, id, Some(&project))?;
            self.change_project(share, id, |root, _| {
                meta::set_project(
                    root,
                    id,
                    Some(project.project_root.as_path()),
                    Some(project.project_root.as_path()),
                    Some(project.project_key.as_str()),
                )?;
                Ok(())
            })?;
        }
        // The slot is unlocked again; the row locks it once more.
        self.row_for(share, id)
    }

    fn set_existing_project_sync(&self, params: &SetProjectParams) -> Result<(), HostError> {
        if !self.existing_project_assignment.load(Ordering::SeqCst) || self.host.is_draining() {
            return Err(HostError::Denied(
                "Existing project assignment unavailable".into(),
            ));
        }
        if params.project_key.is_empty() || params.project_key.len() > 128 {
            return Err(HostError::Denied(DENIED_UNKNOWN_PROJECT.into()));
        }
        let share = self.profile_target(&params.session_id)?;
        self.check_project_move(share, &params.session_id, None)?;
        let project = share
            .index
            .resolve_existing_project(&params.project_key)?
            .ok_or_else(|| HostError::Denied(DENIED_UNKNOWN_PROJECT.into()))?;
        self.check_project_move(share, &params.session_id, Some(&project))?;
        self.change_project(share, &params.session_id, |root, _| {
            self.granted()?;
            if self.host.is_draining() {
                return Err(HostError::Denied(
                    "Existing project assignment unavailable".into(),
                ));
            }
            meta::set_project(
                root,
                &params.session_id,
                Some(project.project_root.as_path()),
                Some(project.project_root.as_path()),
                Some(project.project_key.as_str()),
            )?;
            Ok(())
        })
    }

    fn rename_sync(&self, params: &RenameParams) -> Result<SessionRow, HostError> {
        let id = &params.session_id;
        let title = params.title.trim();
        if title.is_empty() {
            return Err(HostError::Protocol("empty title".into()));
        }
        let share = self.profile_target(id)?;
        meta::set_title(share.index.sessions_root(), id, title, TitleSource::Manual)?;
        let slot = match self.host.loaded_slot(id) {
            Some(slot) => Some(slot),
            None if self.host.records.load(id)?.is_some() => Some(self.host.slot(id)?),
            None => None,
        };
        if let Some(slot) = slot {
            let mut state = slot.lock()?;
            state.record.title = Some(title.chars().take(200).collect());
            self.host.save(&mut state);
        }
        self.row_for(share, id)
    }

    fn archive_sync(&self, params: &ArchiveParams) -> Result<SessionRow, HostError> {
        let id = &params.session_id;
        let share = self.profile_target(id)?;
        meta::set_archived(share.index.sessions_root(), id, params.archived)?;
        self.row_for(share, id)
    }
}

// ---------------------------------------------------------------------------
// R18: `tool.*` and `gateway.*`
// ---------------------------------------------------------------------------

impl HostConnection {
    /// Admission steps 1-6 of R18 §4.2 for a call in `session_id`
    /// (`tool = None` for `tool.list`/`tool.cancel`). The agent principal is
    /// re-read from the registry, so grant changes and revocations apply to
    /// the next call.
    fn tool_admission(
        &self,
        session_id: &SessionId,
        tool: Option<&str>,
    ) -> Result<ToolAdmission, HostError> {
        let granted = self.granted()?;
        #[cfg(feature = "read-only-workspace-tools")]
        self.host.tools.check_read_only_agent(&self.identity)?;
        self.check_session_memory(session_id)?;
        let slot = self.host.slot(session_id)?;
        let record = slot.lock()?.record.clone();
        #[cfg(feature = "read-only-workspace-tools")]
        if record.state.is_terminal() && self.host.tools.read_only_workspace_scope().is_some() {
            return Err(HostError::NotFound);
        }
        let tenant = record.tenant.clone();
        let workspace = record.workspace.clone();
        #[cfg(feature = "read-only-workspace-tools")]
        self.host.tools.check_read_only_scope(&SessionScope {
            session_id,
            tenant: tenant.as_ref(),
            workspace: workspace.as_deref(),
        })?;
        let live = match &self.identity.agent {
            Some(agent) => match self.host.tools.agents().state(&agent.id) {
                Ok(state) => Some(state),
                Err(HostError::NotFound) => {
                    return Err(HostError::Denied("unknown agent principal".into()));
                }
                Err(error) => return Err(error),
            },
            None => None,
        };
        // Session binding (R18 §4.2 step 1, same tenant is not enough): an
        // agent reaches only sessions created by itself or an ancestor in
        // its delegation chain, or bound to one of them
        // (`SessionHost::bind_tool_agent`). Anything else answers exactly
        // like an unknown session, so the refusal is no existence oracle
        // for other sessions of the tenant (and their workspaces).
        if let Some(state) = &live {
            let lineage = self.host.tools.agents().lineage(&state.principal.id)?;
            if !record.admits_tool_agent(&lineage) {
                return Err(HostError::NotFound);
            }
        }
        let mut effective = self.identity.clone();
        effective.agent = live.as_ref().map(|state| state.principal.clone());
        let standalone = !self.ordinary_presence;
        if live
            .as_ref()
            .is_some_and(|state| state.standalone_lease != standalone)
        {
            return Err(HostError::NotFound);
        }
        let known = tool.map(|name| (name, self.host.tools.serves_on_route(name, standalone)));
        let principal = admit_tool_call(&effective, granted, tenant.as_ref(), known)?.clone();
        // Step 6: revocation of the connection, device or agent principal.
        if live.as_ref().is_some_and(|state| state.revoked) || self.host.is_revoked(&self.identity)
        {
            return Err(HostError::Revoked);
        }
        Ok(ToolAdmission {
            slot,
            principal,
            tenant,
            workspace,
        })
    }

    fn list_tools_sync(&self, params: &ToolListParams) -> Result<ToolListResult, HostError> {
        let admission = self.tool_admission(&params.session_id, None)?;
        Ok(ToolListResult {
            tools: self
                .host
                .tools
                .descriptors_on_route(&admission.principal.tools, !self.ordinary_presence),
        })
    }

    async fn call_tool_inner(
        &self,
        params: ToolCallParams,
    ) -> Result<ToolCallResultFrame, HostError> {
        self.call_tool_with_authority(params, None).await
    }

    pub(crate) async fn call_tool_with_authority(
        &self,
        params: ToolCallParams,
        authority: Option<crate::tool_host::StandaloneToolAuthority>,
    ) -> Result<ToolCallResultFrame, HostError> {
        let audit = self
            .host
            .scoped_application_audit(self.identity.tenant.as_ref())
            .for_identity(&self.identity);
        self.call_tool_audited(params, authority, &audit)
            .await
            .inspect_err(|error| {
                audit.record(match error {
                    HostError::ToolRefused {
                        refusal: ToolRefusal::SandboxUnavailable,
                        ..
                    } => ApplicationEvent::SandboxRefused,
                    _ => ApplicationEvent::ToolRefused,
                });
            })
    }

    async fn call_tool_audited(
        &self,
        params: ToolCallParams,
        authority: Option<crate::tool_host::StandaloneToolAuthority>,
        audit: &crate::ApplicationAudit,
    ) -> Result<ToolCallResultFrame, HostError> {
        let admission = self.tool_admission(&params.session_id, Some(&params.tool_name))?;
        // Step 7.
        if self.host.is_draining() {
            return Err(HostError::ToolRefused {
                refusal: ToolRefusal::Draining,
                detail: "host draining".into(),
            });
        }
        // Step 8.
        let scope = SessionScope {
            session_id: &params.session_id,
            tenant: admission.tenant.as_ref(),
            workspace: admission.workspace.as_deref(),
        };
        let sandbox = self
            .host
            .tools
            .sandbox_for(&scope, &admission.principal.id)?;
        // Step 9.
        let call = self.host.tools.reserve(
            params,
            sandbox,
            &admission.principal.id,
            self.identity.connection,
        )?;
        // Keep the reservation cancellable during the file check. Re-read
        // the grant and session afterwards because the check can suspend.
        #[cfg(feature = "read-only-workspace-tools")]
        if let Some(policy) = &self.host.tools.workspace_policy {
            policy.check().await?;
            let request = call.params();
            let live = self.tool_admission(&request.session_id, Some(&request.tool_name))?;
            if !Arc::ptr_eq(&live.slot, &admission.slot)
                || live.principal != admission.principal
                || live.tenant != admission.tenant
                || live.workspace != admission.workspace
                || self.host.is_draining()
            {
                return Err(HostError::Revoked);
            }
        }
        // A revocation between step 6 and the reservation found nothing to
        // cancel; re-check now that the call is visible to revocation.
        if !self.identity_is_current() {
            return Err(HostError::Revoked);
        }
        if let Some(authority) = authority {
            if !authority.is_current() {
                return Err(HostError::Revoked);
            }
            return Ok(self
                .host
                .tools
                .run(call, None, Some(authority), audit)
                .await);
        }
        let audit = audit.for_session(&admission.slot.id);
        let events = SlotEvents {
            slot: admission.slot,
        };
        Ok(self.host.tools.run(call, Some(&events), None, &audit).await)
    }

    pub(crate) fn cancel_scoped_tool(&self, params: &ToolCancelParams) -> Result<(), HostError> {
        self.tool_admission(&params.session_id, None)?;
        self.host.tools.cancel_scoped_call(
            &params.session_id,
            &params.call_id,
            self.identity.connection,
        );
        Ok(())
    }

    fn cancel_tool_sync(&self, params: &ToolCancelParams) -> Result<(), HostError> {
        let admission = self.tool_admission(&params.session_id, None)?;
        self.host
            .tools
            .cancel_call(&params.session_id, &params.call_id, &admission.principal.id);
        Ok(())
    }

    /// Caps check for `gateway.*` (not bound to a session).
    fn gateway_admit(&self, need: Need) -> Result<(), HostError> {
        need.require(self.granted()?)
    }

    /// Host-wide mutations (`gateway.drain`, `gateway.listeners.set`) are
    /// for unscoped (local operator) callers only.
    fn require_unscoped(&self) -> Result<(), HostError> {
        if self.identity.tenant.is_some() {
            return Err(HostError::Denied(
                "host-wide gateway operation needs an unscoped caller".into(),
            ));
        }
        Ok(())
    }

    fn caller_tenant(&self) -> Option<&TenantId> {
        self.identity.tenant.as_ref()
    }

    fn status_view(&self) -> Result<GatewayStatus, HostError> {
        let caller = self.caller_tenant();
        let connections = self
            .host
            .connections_where(|entry| tenant_admits(caller, entry.tenant.as_ref()))
            .len();
        let sessions = self.summaries()?;
        let running_turns = self
            .host
            .all_slots()
            .iter()
            .filter(|slot| {
                self.check_session_memory(&slot.id).is_ok()
                    && slot.lock().is_ok_and(|state| {
                        state.arbiter.is_running()
                            && tenant_admits(caller, state.record.tenant.as_ref())
                    })
            })
            .count();
        let listeners = self.host.listeners.len();
        Ok(GatewayStatus {
            host_epoch: self.host.epoch,
            node: self.host.tools.node().map(str::to_owned),
            draining: self.host.is_draining(),
            connections: count(connections),
            sessions: count(sessions.len()),
            running_turns: count(running_turns),
            listeners: count(listeners),
            tools: count(self.host.tools.len()),
            sandbox_available: self.host.tools.sandbox_available(),
        })
    }

    fn status_sync(&self) -> Result<GatewayStatus, HostError> {
        self.gateway_admit(Need::GatewayRead)?;
        self.status_view()
    }

    fn connections_sync(&self) -> Result<GatewayConnectionsResult, HostError> {
        self.gateway_admit(Need::GatewayRead)?;
        let caller = self.caller_tenant();
        let mut attached: HashMap<ConnectionId, u32> = HashMap::new();
        for slot in self.host.all_slots() {
            if self.check_session_memory(&slot.id).is_err() {
                continue;
            }
            if let Ok(state) = slot.lock() {
                for entry in &state.attachments {
                    let slot_count = attached.entry(entry.connection).or_insert(0);
                    *slot_count = slot_count.saturating_add(1);
                }
            }
        }
        let connections = self
            .host
            .connections
            .lock()
            .map_err(|_| HostError::Storage("connection table poisoned".into()))?
            .iter()
            .filter(|(_, entry)| tenant_admits(caller, entry.tenant.as_ref()))
            .map(|(id, entry)| GatewayConnectionInfo {
                connection: id.0,
                label: entry.label.clone(),
                principal: entry.principal.clone(),
                tenant: entry.tenant.clone(),
                granted: entry.granted,
                attached: attached.get(id).copied().unwrap_or(0),
                since: entry.since,
            })
            .collect();
        Ok(GatewayConnectionsResult { connections })
    }

    fn sessions_sync(&self) -> Result<Vec<SessionSummary>, HostError> {
        self.gateway_admit(Need::GatewayRead)?;
        self.summaries()
    }

    fn listeners_sync(&self) -> Result<GatewayListenersResult, HostError> {
        self.gateway_admit(Need::GatewayRead)?;
        let listeners = self.host.listeners.snapshot()?;
        Ok(GatewayListenersResult { listeners })
    }

    fn tools_sync(&self) -> Result<GatewayToolsResult, HostError> {
        self.gateway_admit(Need::GatewayRead)?;
        Ok(GatewayToolsResult {
            tools: self.host.tools.descriptors(),
            grants: self.host.tools.agents().rights(self.caller_tenant()),
        })
    }

    fn revoke_connection_sync(
        &self,
        params: &GatewayRevokeParams,
    ) -> Result<GatewayRevokeResult, HostError> {
        self.gateway_admit(Need::GatewayAdmin)?;
        let target = ConnectionId(params.connection);
        let visible = self
            .host
            .connections
            .lock()
            .map_err(|_| HostError::Storage("connection table poisoned".into()))?
            .get(&target)
            .is_some_and(|entry| tenant_admits(self.caller_tenant(), entry.tenant.as_ref()));
        if !visible {
            return Err(HostError::NotFound);
        }
        let already = self
            .host
            .revoked_connections
            .lock()
            .map(|revoked| revoked.contains(&target))
            .unwrap_or(false);
        if already {
            return Ok(GatewayRevokeResult { revoked: false });
        }
        let reason: String = params.reason.chars().take(200).collect();
        tracing::info!(
            connection = target.0,
            by = %self.identity.label,
            %reason,
            "session host: connection revoked through gateway.connections.revoke"
        );
        self.host.revoke_connection(target);
        Ok(GatewayRevokeResult { revoked: true })
    }

    fn drain_sync(&self, params: &GatewayDrainParams) -> Result<GatewayStatus, HostError> {
        self.gateway_admit(Need::GatewayAdmin)?;
        self.require_unscoped()?;
        tracing::info!(
            by = %self.identity.label,
            retry_after_ms = params.retry_after_ms,
            "session host: drain through gateway.drain"
        );
        self.host.drain(params.retry_after_ms);
        self.status_view()
    }

    fn set_listener_sync(
        &self,
        params: &GatewayListenerSetParams,
    ) -> Result<GatewayListenerInfo, HostError> {
        self.gateway_admit(Need::GatewayAdmin)?;
        self.require_unscoped()?;
        let _decision = self
            .host
            .human_decision
            .lock()
            .map_err(|_| HostError::Storage("human authority gate unavailable".into()))?;
        self.host
            .listeners
            .set_enabled(&params.name, params.enabled)
    }

    /// Admission of `gateway.tools.*`: admin cap and the agent visible to
    /// the caller's tenant (a foreign agent reads as `NotFound`).
    fn tool_rights_target(&self, params: &GatewayToolRightsParams) -> Result<ToolGrant, HostError> {
        self.gateway_admit(Need::GatewayAdmin)?;
        let agent = self.host.tools.agents().state(&params.agent)?;
        if agent.standalone_lease || !tenant_admits(self.caller_tenant(), agent.tenant.as_ref()) {
            return Err(HostError::NotFound);
        }
        Ok(ToolGrant::from_names(params.tools.iter()))
    }

    fn grant_tools_sync(
        &self,
        params: &GatewayToolRightsParams,
    ) -> Result<GatewayToolRights, HostError> {
        let tools = self.tool_rights_target(params)?;
        let principal = self.host.tools.agents().grant(&params.agent, &tools)?;
        Ok(rights_of(&principal))
    }

    fn narrow_tools_sync(
        &self,
        params: &GatewayToolRightsParams,
    ) -> Result<GatewayToolRights, HostError> {
        let tools = self.tool_rights_target(params)?;
        let principal = self.host.tools.agents().narrow(&params.agent, &tools)?;
        Ok(rights_of(&principal))
    }
}

// ---------------------------------------------------------------------------
// Minor 4: `manage` / `stepup` admission (contract K-W3c §8.2)
// ---------------------------------------------------------------------------

/// The negotiated feature a minor-4 method needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManageFeature {
    /// `commands.list`, `command.run`, `catalog.get`, `config.get`.
    Manage,
    /// `config.set|reset`, `secret.put`: general step-up only.
    Stepup,
    /// `stepup.confirm|cancel`: the backend validates the exact parked operation.
    StepupDecision,
}

/// Caps of the step-up confirmed global writes (K-W3b 7.4, R8).
const NEED_CONTROL_APPROVE: &[Need] = &[Need::Control, Need::Approve];
/// Caps of the read-only manage methods and `stepup.cancel`.
const NEED_OBSERVE: &[Need] = &[Need::Observe];
/// Caps of the mutating `overview` methods.
const NEED_STEER: &[Need] = &[Need::Steer];

/// A refused `command.run` answer with a gateway refusal code.
fn refused_run(code: &str, text: &str) -> CommandRunResult {
    CommandRunResult {
        ok: false,
        text: text.to_owned(),
        data: None,
        effect: CommandEffect::Refused,
        reason_code: Some(code.to_owned()),
        stepup: None,
    }
}

impl HostConnection {
    /// Admission steps 1-5 and 7 of contract K-W3c §8.2 (first failure
    /// wins): hello, negotiated feature, installed ops, profile tenant,
    /// caps. Returns the backend and the host-built caller. Logs only the
    /// method and the connection, never parameters.
    fn manage_admit(
        &self,
        method: &'static str,
        feature: ManageFeature,
        needs: &[Need],
    ) -> Result<(&Arc<dyn OpsPort>, OpsCaller), HostError> {
        let granted = self.granted()?;
        tracing::debug!(
            method,
            connection = self.identity.connection.0,
            "manage call"
        );
        match feature {
            ManageFeature::Manage if !self.manage.load(Ordering::SeqCst) => {
                return Err(HostError::Denied("feature `manage` not negotiated".into()));
            }
            ManageFeature::Stepup if !self.stepup.load(Ordering::SeqCst) => {
                return Err(HostError::Denied("feature `stepup` not negotiated".into()));
            }
            ManageFeature::StepupDecision
                if !self.stepup.load(Ordering::SeqCst)
                    && !self.uia_stepup.load(Ordering::SeqCst) =>
            {
                return Err(HostError::Denied("feature `stepup` not negotiated".into()));
            }
            ManageFeature::Manage | ManageFeature::Stepup | ManageFeature::StepupDecision => {}
        }
        let ops =
            self.host.ops.get().ok_or_else(|| {
                HostError::Denied("management not offered by this gateway".into())
            })?;
        let share = self.host.share();
        if self.identity.tenant.is_some()
            && self.host.share_for(self.identity.tenant.as_ref()).is_none()
        {
            return Err(HostError::Denied(
                "management not offered for this tenant".into(),
            ));
        }
        for need in needs {
            need.require(granted)?;
        }
        let mut caller = self.ops_caller(granted, share);
        if self.uia_stepup.load(Ordering::SeqCst)
            && matches!(
                method,
                METHOD_COMMANDS_LIST
                    | METHOD_COMMAND_RUN
                    | METHOD_STEPUP_CONFIRM
                    | METHOD_STEPUP_CANCEL
            )
        {
            caller.uia_stepup = self.uia_stepup_allowed(ops.as_ref(), &caller);
        }
        if feature == ManageFeature::StepupDecision
            && !self.stepup.load(Ordering::SeqCst)
            && !caller.uia_stepup
        {
            return Err(HostError::Denied("UIA model change unavailable".into()));
        }
        Ok((ops, caller))
    }

    /// An owner may request only a subset of its caps. Respect both the
    /// effective listener ceiling and the authenticated principal's actual tier.
    fn uia_stepup_allowed(&self, ops: &dyn OpsPort, caller: &OpsCaller) -> bool {
        use harw_types::{AuthStrength, IngressSurface, PermissionTier, PrincipalKind, TrustZone};

        let id = &caller.identity;
        let Some(device) = &id.device else {
            return false;
        };
        id.zone == TrustZone::Remote
            && id.strength == AuthStrength::MutualTls
            && id.agent.is_none()
            && id.principal.kind() == PrincipalKind::Human
            && id.principal.surface() == IngressSurface::Gateway
            && id.principal.tier() == PermissionTier::Owner
            && id.principal.id() == format!("device:{}", device.as_str())
            && id.authenticated_node.is_some()
            && id
                .authenticated_key_fingerprint
                .is_some_and(|key| key != [0; 32])
            && id.tenant.is_some()
            && self
                .host
                .share_for(id.tenant.as_ref())
                .is_some_and(|share| share.settings.mode == ShareMode::Continue)
            && caller.tier >= PermissionTier::Maintainer
            && caller.granted.observe
            && caller.granted.control
            && caller.granted.approve
            && !self.host.is_draining()
            && ops.uia_stepup_enabled(caller)
    }

    /// Step 7: the caller the ops backend sees. Effective tier is the
    /// granted tier capped by the listener tier of the profile share.
    fn ops_caller(&self, granted: ClientCaps, share: Option<&ProfileShare>) -> OpsCaller {
        let tier = tier_for_caps(granted);
        OpsCaller {
            identity: self.identity.clone(),
            granted,
            tier: share.map_or(tier, |share| tier.min(share.settings.listener_tier)),
            profile_tenant: share.map(|share| share.settings.tenant.clone()),
            uia_stepup: false,
        }
    }

    /// Step 6: the referenced session after observe admission. A hosted
    /// session needs its record's tenant to admit the caller; a profile
    /// session must be visible to the caller's tenant (else `NotFound`).
    fn ops_session(&self, id: Option<SessionId>) -> Result<Option<OpsSession>, HostError> {
        let Some(id) = id else {
            return Ok(None);
        };
        // `observed_slot`: a hosted slot (record store) first, otherwise a
        // read-only view of a visible profile session; then tenant + observe.
        let slot = self.observed_slot(&id)?;
        let hosted = !slot.lock()?.ephemeral;
        let model = self.host.driver.model_name(&id);
        Ok(Some(OpsSession {
            session_id: id,
            hosted,
            model,
        }))
    }

    /// Step 8: run the typed session way an `OpsRun::Session` asks for,
    /// with the host's own admission (`steer` for interrupt and compaction,
    /// `control` for settings, limits and taking a temporary right back,
    /// `observe` for showing limits and temporary rights).
    /// Success answers `result`, or the action's own answer for compaction,
    /// limits and temporary rights; a host error is the answer.
    async fn run_session_action(
        &self,
        session: Option<OpsSession>,
        action: SessionAction,
        client_msg_id: &str,
        result: CommandRunResult,
    ) -> Result<CommandRunResult, HostError> {
        let Some(session) = session else {
            return Ok(refused_run(
                refusal_codes::SESSION_REQUIRED,
                TEXT_SESSION_REQUIRED,
            ));
        };
        if !session.hosted {
            return Ok(refused_run(
                refusal_codes::SESSION_NOT_HOSTED,
                TEXT_SESSION_NOT_HOSTED,
            ));
        }
        let id = session.session_id;
        match action {
            SessionAction::Interrupt => self.interrupt_sync(&InterruptParams {
                session_id: id,
                turn_id: None,
            })?,
            SessionAction::SetModel(model) => self.set(id, Setting::Model(model)).await?,
            SessionAction::SetMode(mode) => self.set(id, Setting::Mode(mode)).await?,
            SessionAction::SetEffort(effort) => self.set(id, Setting::Effort(effort)).await?,
            SessionAction::Compact => return self.compact_action(&id, client_msg_id),
            SessionAction::ShowBudget => return self.budget_show(&id),
            SessionAction::SetBudget(patch) => return self.budget_set(&id, &patch).await,
            SessionAction::ResetBudget => return self.budget_reset(&id).await,
            SessionAction::ShowRights => return self.show_rights(&id),
            SessionAction::RevokeRight { id: right, note } => {
                return self.revoke_right(&id, &right, note.as_deref());
            }
        }
        Ok(result)
    }

    /// Admission of the `overview` methods: hello, negotiated feature,
    /// installed backend, profile tenant, caps. Returns the backend and the
    /// tenant the job records are filtered by. Logs only the method.
    fn overview_admit(
        &self,
        method: &'static str,
        needs: &[Need],
    ) -> Result<(&Arc<crate::overview::Overview>, Option<TenantId>), HostError> {
        let granted = self.granted()?;
        tracing::debug!(
            method,
            connection = self.identity.connection.0,
            "overview call"
        );
        if !self.overview.load(Ordering::SeqCst) {
            return Err(HostError::Denied(
                "feature `overview` not negotiated".into(),
            ));
        }
        let overview = self
            .host
            .overview
            .get()
            .ok_or_else(|| HostError::Denied("overview not offered by this host".into()))?;
        let share = self.host.share_for(self.identity.tenant.as_ref());
        if self.identity.tenant.is_some() && share.is_none() {
            return Err(HostError::Denied(
                "overview not offered for this tenant".into(),
            ));
        }
        for need in needs {
            need.require(granted)?;
        }
        Ok((overview, self.identity.tenant.clone()))
    }

    async fn jobs_list_inner(&self, params: JobsListParams) -> Result<JobsListResult, HostError> {
        let (overview, tenant) = self.overview_admit(METHOD_JOBS_LIST, NEED_OBSERVE)?;
        let ledgers = self.job_ledgers()?;
        if ledgers == crate::overview::JobLedgers::Profile {
            return overview.jobs_list(tenant.as_ref(), &params);
        }
        // More files are read here.
        let overview = Arc::clone(overview);
        let listed = client_domains::run(&client_domains::JOB_READS, move || {
            overview
                .jobs_view(ledgers)
                .jobs_list(tenant.as_ref(), &params)
                .map(|seen| seen.answer)
        })
        .await?;
        self.overview_admit(METHOD_JOBS_LIST, NEED_OBSERVE)?;
        if self.job_ledgers()? != ledgers {
            return Err(HostError::Revoked);
        }
        Ok(listed)
    }

    async fn jobs_get_inner(&self, params: JobTargetParams) -> Result<JobDetail, HostError> {
        let (overview, tenant) = self.overview_admit(METHOD_JOBS_GET, NEED_OBSERVE)?;
        overview
            .jobs_view(self.job_ledgers()?)
            .jobs_get(tenant.as_ref(), &params.work_id)
    }

    async fn jobs_cancel_inner(
        &self,
        params: JobTargetParams,
    ) -> Result<CommandRunResult, HostError> {
        let (overview, tenant) = self.overview_admit(METHOD_JOBS_CANCEL, NEED_STEER)?;
        overview.jobs_view(self.job_ledgers()?).jobs_cancel(
            tenant.as_ref(),
            &self.identity.actor,
            &params.work_id,
        )
    }

    async fn jobs_retry_inner(
        &self,
        params: JobTargetParams,
    ) -> Result<CommandRunResult, HostError> {
        let (overview, tenant) = self.overview_admit(METHOD_JOBS_RETRY, NEED_STEER)?;
        overview.jobs_view(self.job_ledgers()?).jobs_retry(
            tenant.as_ref(),
            &self.identity.actor,
            &params.work_id,
        )
    }

    async fn agents_list_inner(
        &self,
        _params: AgentsListParams,
    ) -> Result<AgentsListResult, HostError> {
        let (overview, _tenant) = self.overview_admit(METHOD_AGENTS_LIST, NEED_OBSERVE)?;
        let can_stop = self.granted()?.steer;
        let mut running = Vec::new();
        for agent in self.host.driver.live_agents() {
            if self.check_session_memory(&agent.session_id).is_err() {
                continue;
            }
            let slot = self
                .host
                .slots
                .lock()
                .ok()
                .and_then(|slots| slots.get(&agent.session_id).cloned());
            let Some(slot) = slot else {
                continue;
            };
            let tenant = slot.lock()?.record.tenant.clone();
            if !crate::identity::tenant_admits(self.identity.tenant.as_ref(), tenant.as_ref()) {
                continue;
            }
            running.push(harw_protocol::session_wire::RunningAgent {
                agent_id: agent.agent_id,
                session_id: agent.session_id,
                parent: agent.parent,
                role: agent.role,
                model: agent.model,
                state: agent.state,
                current_tool: agent.current_tool,
                started_ms: agent.started_ms,
                tool_calls: agent.tool_calls,
                can_stop,
            });
        }
        let library = overview.library();
        let (startable, selected) = self.agent_choices(&library)?;
        Ok(AgentsListResult {
            running,
            library,
            startable,
            selected,
        })
    }

    /// Admission of `agents.graph`: that of the overview plus its feature.
    fn agent_graph_admit(
        &self,
    ) -> Result<(Arc<crate::overview::Overview>, Option<TenantId>), HostError> {
        let (overview, tenant) = self.overview_admit(METHOD_AGENT_GRAPH, NEED_OBSERVE)?;
        if !self.agent_graph.load(Ordering::Acquire) {
            return Err(HostError::Denied(
                "feature `agent_graph_v1` not negotiated".into(),
            ));
        }
        Ok((Arc::clone(overview), tenant))
    }

    /// `agents.graph`: agents and jobs of one session, visible exactly to those
    /// who may observe the session itself.
    async fn agent_graph_inner(&self, params: AgentGraphParams) -> Result<AgentGraph, HostError> {
        let (overview, tenant) = self.agent_graph_admit()?;
        if params
            .after
            .as_ref()
            .is_some_and(|after| after.len() > MAX_GRAPH_REVISION_BYTES)
        {
            return Err(HostError::Protocol("invalid graph revision".into()));
        }
        let id = &params.session_id;
        self.observed_slot(id)?;
        // The jobs of a project with its own memory are in another ledger:
        // unknown here, which is not the same as none.
        let jobs = if self.host.is_ordinary_session(id) {
            match overview.session_jobs(tenant, id.clone()).await {
                Ok(jobs) => jobs,
                Err(_) => {
                    tracing::warn!(
                        method = METHOD_AGENT_GRAPH,
                        "session host: job ledger not readable"
                    );
                    None
                }
            }
        } else {
            None
        };
        // A right withdrawn or a project changed while the ledger was read wins.
        self.agent_graph_admit()?;
        let slot = self.observed_slot(id)?;
        let jobs = jobs.filter(|_| self.host.is_ordinary_session(id));
        let summary = self.host.summary(&*slot.lock()?);
        let live = self
            .host
            .driver
            .live_agents()
            .into_iter()
            .filter(|agent| &agent.session_id == id)
            .collect();
        let (own_turn_active, terminal) = match summary.state {
            HostedState::Running | HostedState::WaitingForApproval | HostedState::Queued { .. } => {
                (true, None)
            }
            HostedState::Idle | HostedState::WaitingForChild | HostedState::Interrupted => {
                (false, None)
            }
            HostedState::Closed => (false, Some(AgentTerminal::Completed)),
            HostedState::Failed => (false, Some(AgentTerminal::Failed(String::new()))),
        };
        let root = GraphAgent {
            id: id.as_str().to_owned(),
            parent: None,
            role: "root".to_owned(),
            kind: AgentRunKind::Foreground,
            own_turn_active,
            terminal,
            task: None,
            started_at: None,
            job_work_id: None,
            last_milestone: None,
            tokens: None,
            tool_calls: None,
            model: summary.model,
        };
        let agents = crate::overview::graph_agents(live, jobs.as_ref());
        let jobs = jobs.map(|jobs| {
            let rows = jobs.jobs.into_iter().map(|job| job.row).collect();
            (rows, jobs.truncated)
        });
        AgentGraph::build(jiff::Timestamp::now(), root, agents, jobs)
            .map(|graph| graph.since(params.after.as_deref()))
            .map_err(|_| HostError::Storage("agent graph could not be encoded".into()))
    }

    async fn agents_stop_inner(
        &self,
        params: AgentStopParams,
    ) -> Result<CommandRunResult, HostError> {
        self.overview_admit(METHOD_AGENTS_STOP, NEED_STEER)?;
        // Session admission: tenant and `steer` on the owning session.
        let _slot = self.admitted_slot(&params.session_id, Need::Steer)?;
        if params.agent_id.is_empty() || params.agent_id.len() > 200 {
            return Err(HostError::Protocol("invalid agent_id".into()));
        }
        let stopped = self
            .host
            .driver
            .stop_agent(&params.session_id, &params.agent_id)
            .await?;
        Ok(if stopped {
            CommandRunResult {
                ok: true,
                text: format!("Agent {} wird gestoppt.", params.agent_id),
                data: None,
                effect: CommandEffect::Applied,
                reason_code: None,
                stepup: None,
            }
        } else {
            refused_run(
                refusal_codes::OP_FAILED,
                "Kein laufender Agent mit dieser Kennung.",
            )
        })
    }

    async fn commands_list_inner(
        &self,
        params: CommandsListParams,
    ) -> Result<CommandsListResult, HostError> {
        let (ops, caller) =
            self.manage_admit(METHOD_COMMANDS_LIST, ManageFeature::Manage, NEED_OBSERVE)?;
        let session = self.ops_session(params.session_id.clone())?;
        ops.commands_list(caller, session, params).await
    }

    async fn command_run_inner(
        &self,
        params: CommandRunParams,
    ) -> Result<CommandRunResult, HostError> {
        let (ops, caller) =
            self.manage_admit(METHOD_COMMAND_RUN, ManageFeature::Manage, NEED_OBSERVE)?;
        let session = self.ops_session(params.session_id.clone())?;
        let client_msg_id = params.client_msg_id.clone();
        match ops.command_run(caller, session.clone(), params).await? {
            OpsRun::Done(result) => Ok(result),
            OpsRun::Session { action, result } => {
                self.run_session_action(session, action, &client_msg_id, result)
                    .await
            }
        }
    }

    async fn catalog_get_inner(
        &self,
        params: CatalogGetParams,
    ) -> Result<CatalogResult, HostError> {
        let (ops, caller) =
            self.manage_admit(METHOD_CATALOG_GET, ManageFeature::Manage, NEED_OBSERVE)?;
        let session = self.ops_session(params.session_id.clone())?;
        ops.catalog_get(caller, session, params).await
    }

    async fn config_get_inner(
        &self,
        params: ConfigGetParams,
    ) -> Result<ConfigGetResult, HostError> {
        let (ops, caller) =
            self.manage_admit(METHOD_CONFIG_GET, ManageFeature::Manage, NEED_OBSERVE)?;
        ops.config_get(caller, params).await
    }

    async fn config_set_inner(
        &self,
        params: ConfigSetParams,
    ) -> Result<CommandRunResult, HostError> {
        let (ops, caller) = self.manage_admit(
            METHOD_CONFIG_SET,
            ManageFeature::Stepup,
            NEED_CONTROL_APPROVE,
        )?;
        ops.config_set(caller, params).await
    }

    async fn config_reset_inner(
        &self,
        params: ConfigResetParams,
    ) -> Result<CommandRunResult, HostError> {
        let (ops, caller) = self.manage_admit(
            METHOD_CONFIG_RESET,
            ManageFeature::Stepup,
            NEED_CONTROL_APPROVE,
        )?;
        ops.config_reset(caller, params).await
    }

    async fn secret_put_inner(
        &self,
        params: SecretPutParams,
    ) -> Result<SecretPutResult, HostError> {
        let (ops, caller) = self.manage_admit(
            METHOD_SECRET_PUT,
            ManageFeature::Stepup,
            NEED_CONTROL_APPROVE,
        )?;
        ops.secret_put(caller, params).await
    }

    async fn stepup_confirm_inner(
        &self,
        params: StepUpConfirmParams,
    ) -> Result<CommandRunResult, HostError> {
        let (ops, caller) = self.manage_admit(
            METHOD_STEPUP_CONFIRM,
            ManageFeature::StepupDecision,
            NEED_CONTROL_APPROVE,
        )?;
        ops.stepup_confirm(caller, params).await
    }

    async fn stepup_cancel_inner(&self, params: StepUpCancelParams) -> Result<(), HostError> {
        // Observe only: the registry cancels the caller's own step-ups only.
        let (ops, caller) = self.manage_admit(
            METHOD_STEPUP_CANCEL,
            ManageFeature::StepupDecision,
            NEED_OBSERVE,
        )?;
        ops.stepup_cancel(caller, params).await
    }
}

fn count(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn port<T: Send + 'static>(result: Result<T, HostError>) -> PortFuture<'static, T> {
    Box::pin(std::future::ready(result.map_err(PortError::from)))
}

impl SessionPort for HostConnection {
    fn dod_wake(
        &self,
        request: harw_protocol::dod::WakeRequest,
    ) -> PortFuture<'_, harw_protocol::dod::WakeReply> {
        Box::pin(self.serve_wake(request))
    }

    fn while_dod_wake_current(
        &self,
        write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.guard_wake(write)
    }

    fn dod_overview(
        &self,
        request: harw_protocol::dod::OverviewRequest,
    ) -> PortFuture<'_, harw_protocol::dod::OverviewReply> {
        Box::pin(self.serve_overview(request))
    }

    fn while_dod_overview_current(
        &self,
        write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.guard_overview(write)
    }

    fn dod_snapshot(
        &self,
        request: harw_protocol::dod::SnapshotRequest,
    ) -> PortFuture<'_, harw_protocol::dod::Snapshot> {
        Box::pin(async move {
            if self.dod_overview.negotiated.load(Ordering::Acquire) {
                return Err(PortError::Denied("overview visit is summary only".into()));
            }
            let caps = self.granted()?;
            if !caps.observe
                || !self.dod_read_negotiated.load(Ordering::Acquire)
                || self.host.is_draining()
            {
                return Err(PortError::Denied("DoD read unavailable".into()));
            }
            let service = self
                .dod_read_service()
                .ok_or_else(|| PortError::Denied("DoD read unavailable".into()))?;
            request.validate()?;
            if request.include_inbox && !self.dod_inbox_negotiated.load(Ordering::Acquire) {
                return Err(PortError::Denied("DoD inbox not negotiated".into()));
            }
            if request.include_assigned_details
                && !(self.dod_assigned_negotiated.load(Ordering::Acquire)
                    && self.dod_assigned_detail_negotiated.load(Ordering::Acquire))
            {
                return Err(PortError::Denied(
                    "DoD assignment details not negotiated".into(),
                ));
            }
            if request.feed.is_some() && !self.dod_feed_negotiated.load(Ordering::Acquire) {
                return Err(PortError::Denied("DoD feed not negotiated".into()));
            }
            if request.include_verdicts && !self.dod_verdicts_negotiated.load(Ordering::Acquire) {
                return Err(PortError::Denied("DoD verdicts not negotiated".into()));
            }
            if (request.include_origin || request.history.is_some())
                && !self.dod_history_negotiated.load(Ordering::Acquire)
            {
                return Err(PortError::Denied("DoD history not negotiated".into()));
            }
            // Fixed global limit; no unbounded blocking workers on slow exports.
            static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
            let permit = WORKERS
                .try_acquire()
                .map_err(|_| PortError::Busy("DoD read busy".into()))?;
            let question_paging = self.dod_pages_negotiated.load(Ordering::Acquire);
            if request.receipt_request_id.is_some() {
                self.require_decision_visit()?;
            }
            if !question_paging
                && (request.question_after.is_some() || request.receipt_request_id.is_some())
            {
                return Err(PortError::Denied("DoD inbox paging not negotiated".into()));
            }
            let actor = service.answer(&self.identity).map(|(_, actor)| actor);
            let answer_scope =
                if question_paging && self.dod_answer_negotiated.load(Ordering::Acquire) {
                    actor.clone()
                } else {
                    None
                };
            if request.receipt_request_id.is_some() && answer_scope.is_none() {
                return Err(PortError::Denied("DoD receipt read unavailable".into()));
            }
            let assigned = request.include_inbox
                && request.receipt_request_id.is_none()
                && self.dod_assigned_negotiated.load(Ordering::Acquire);
            let assignments_only = request.assignments_only;
            let assigned_details = request.include_assigned_details;
            if assignments_only && !assigned {
                return Err(PortError::Denied("DoD assignments not negotiated".into()));
            }
            let member = if assigned {
                self.authenticated_membership().await.ok().flatten()
            } else {
                None
            };
            let options = crate::dod_read::DodReadOptions {
                question_paging,
                actor: if assignments_only { None } else { actor },
                assignment_reader: member.clone(),
            };
            let expected_receipt = request.receipt_request_id.clone();
            let read = Arc::clone(service.read());
            let bindings = self.dod_local_bindings_negotiated.load(Ordering::Acquire)
                && matches!(service, crate::dod_read::AdmittedDodService::Unix(_))
                && !assignments_only;
            let evidence = self
                .local_dod
                .as_ref()
                .filter(|_| bindings)
                .and_then(|local| local.observations.clone());
            let (mut snapshot, observed) = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let mut snapshot = read(request, options)?;
                snapshot.application = None;
                let observed = evidence.map_or_else(Vec::new, |source| source(&snapshot));
                Ok::<_, PortError>((snapshot, observed))
            })
            .await
            .map_err(|_| PortError::Busy("DoD read failed".into()))??;
            if !snapshot.assignments.is_empty()
                && (member.is_none()
                    || self.authenticated_membership().await.ok().flatten() != member)
            {
                // Optional assistance cannot suppress an ordinary alert.
                snapshot.assignments.clear();
                snapshot.assigned_details.clear();
            }
            if !assigned_details {
                snapshot.assigned_details.clear();
            }
            self.granted()?;
            if self.dod_read_service().is_none() || self.host.is_draining() {
                return Err(PortError::Denied("DoD read no longer admitted".into()));
            }
            if assignments_only {
                return if assigned_details {
                    snapshot.into_assignment_detail_view()
                } else {
                    snapshot.into_assignment_view()
                };
            }
            if let Some(inbox) = &mut snapshot.inbox {
                inbox.answer_scope = answer_scope;
            }
            // Never forward provider-supplied service evidence or expose the
            // host's observations to a remote read grant.
            snapshot.application = self.local_dod.as_ref().and_then(|local| {
                let active = self.host.application_audit.get()?.upgrade()?;
                if !Arc::ptr_eq(&active, local) {
                    return None;
                }
                local.application.window(
                    self.host.epoch,
                    snapshot.as_of_unix,
                    bindings.then_some((&snapshot, observed.as_slice())),
                )
            });
            snapshot.validate()?;
            if snapshot
                .inbox
                .as_ref()
                .and_then(|inbox| inbox.receipt.as_ref())
                .is_some_and(|receipt| {
                    expected_receipt.as_deref() != Some(receipt.request.request_id.as_str())
                })
            {
                return Err(PortError::Protocol("DoD receipt query mismatch".into()));
            }
            Ok(snapshot)
        })
    }

    fn dod_answer(
        &self,
        request: harw_protocol::dod::AnswerRequest,
    ) -> PortFuture<'_, harw_protocol::dod::AnswerReceipt> {
        Box::pin(async move {
            self.require_decision_visit()?;
            let caps = self.granted()?;
            if !caps.observe
                || !self.dod_read_negotiated.load(Ordering::Acquire)
                || !self.dod_inbox_negotiated.load(Ordering::Acquire)
                || !self.dod_answer_negotiated.load(Ordering::Acquire)
                || self.host.is_draining()
            {
                return Err(PortError::Denied("DoD answer unavailable".into()));
            }
            request.validate()?;
            static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
            let permit = WORKERS
                .try_acquire()
                .map_err(|_| PortError::Busy("DoD answer busy".into()))?;
            let (answer, actor) = self
                .dod_read_service()
                .and_then(|service| {
                    service
                        .answer(&self.identity)
                        .map(|(answer, actor)| (Arc::clone(answer), actor))
                })
                .ok_or_else(|| PortError::Denied("DoD answer unavailable".into()))?;
            let unix = self.local_dod.clone();
            let onion = self.dod_read_current.clone();
            let host = Arc::clone(&self.host);
            let identity = self.identity.clone();
            let decision_identity = identity.clone();
            let current_host = Arc::clone(&host);
            let current_identity = identity.clone();
            let local = unix.is_some();
            let permits = Arc::new(move || {
                if let Some(service) = &unix {
                    return service.admits(&identity);
                }
                current_host.dod_read.get().is_some_and(|service| {
                    service.grant.admits(&identity)
                        && service
                            .answer
                            .as_ref()
                            .is_some_and(|answer| answer.grant.admits(&identity))
                })
            });
            let check = Arc::clone(&permits);
            let current_host = Arc::clone(&host);
            let current: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
                !current_host.is_draining()
                    && !current_host.is_revoked(&current_identity)
                    && check()
                    && (local || onion.as_ref().is_some_and(|current| current()))
            });
            let carrier = self.dod_carrier_gate.get().cloned();
            let policy = self.dod_policy_gate.clone();
            let authority = crate::dod_read::DodAnswerAuthority::new(
                Arc::clone(&current),
                Arc::new(move |write| {
                    // Lock order: in-process authority, carrier retirement,
                    // connection, node policy, managed publication, then exact listener registration.
                    // No remote prepare, apply or journal fsync under these guards.
                    let carrier = carrier.as_ref().ok_or(PortError::Revoked)?;
                    host.with_current_human(&decision_identity, || {
                        if !permits() {
                            return Err(PortError::Revoked);
                        }
                        if local {
                            carrier(write)
                        } else {
                            let policy = policy.as_ref().ok_or(PortError::Revoked)?;
                            carrier(&mut || policy(write))
                        }
                    })
                    .ok_or(PortError::Revoked)?
                }),
            );
            let worker_authority = authority.clone();
            let expected = request.clone();
            let receipt = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                answer(&actor, request, worker_authority)
            })
            .await
            .map_err(|_| PortError::Busy("DoD answer outcome unknown".into()))??;
            if !authority.committed() && !current() {
                self.granted()?;
                return Err(PortError::Denied("DoD answer admission changed".into()));
            }
            receipt.validate()?;
            if receipt.request != expected {
                return Err(PortError::Protocol("DoD receipt mismatch".into()));
            }
            Ok(receipt)
        })
    }

    fn dod_answer_receipt(
        &self,
        request: harw_protocol::dod::AnswerRequest,
    ) -> PortFuture<'_, Option<harw_protocol::dod::AnswerReceipt>> {
        Box::pin(async move {
            let (service, current) = self.dod_answer_authority()?;
            let lookup = service
                .receipt
                .as_ref()
                .filter(|_| self.dod_receipt_negotiated.load(Ordering::Acquire))
                .cloned()
                .ok_or_else(|| PortError::Denied("DoD answer receipt unavailable".into()))?;
            request.validate()?;
            static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
            let permit = WORKERS
                .try_acquire()
                .map_err(|_| PortError::Busy("DoD receipt lookup busy".into()))?;
            let actor = service.grant.answer_actor();
            let check = Arc::clone(&current);
            let expected = request.clone();
            let receipt = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                lookup(&actor, &request, check)
            })
            .await
            .map_err(|_| PortError::Busy("DoD receipt lookup failed".into()))??;
            if !current() {
                return Err(PortError::Revoked);
            }
            if let Some(receipt) = &receipt {
                receipt.validate()?;
                if receipt.request != expected {
                    return Err(PortError::Protocol("DoD receipt mismatch".into()));
                }
            }
            Ok(receipt)
        })
    }

    fn manual_cloud_work(
        &self,
        command: harw_protocol::session_wire::ManualCloudWorkCommandV1,
    ) -> PortFuture<'_, harw_protocol::session_wire::ManualCloudWorkReplyV1> {
        Box::pin(async move {
            self.run_manual_cloud_work(command)
                .await
                .map_err(PortError::from)
        })
    }

    fn direct_owner_status(
        &self,
        session: SessionId,
    ) -> PortFuture<'_, harw_protocol::session_wire::OwnerObservationStatus> {
        Box::pin(async move {
            // The one refusal of this seam, also for a hidden chat.
            self.check_session_memory(&session)
                .map_err(|_| HostError::Denied("owner observation unavailable".into()))?;
            self.direct_owner_status_for(&session)
                .await
                .map_err(PortError::from)
        })
    }

    fn reserve_owner_observation(
        &self,
        session: SessionId,
    ) -> PortFuture<'_, harw_protocol::owner_placement::OwnerObservationReservationReceipt> {
        Box::pin(async move {
            // The one refusal of this seam, also for a hidden chat.
            self.check_session_memory(&session)
                .map_err(|_| HostError::Denied("owner observation unavailable".into()))?;
            self.reserve_direct_owner_observation(session)
                .await
                .map_err(PortError::from)
        })
    }

    fn fenced_direct_owner_status(
        &self,
        selection: harw_protocol::owner_placement::FencedDirectOwnerStatus,
    ) -> PortFuture<'_, harw_protocol::session_wire::OwnerObservationStatus> {
        Box::pin(async move {
            // The one refusal of this seam, also for a hidden chat. It spends
            // no reservation.
            let selection = selection
                .into_selection()
                .filter(|(expected, ..)| self.check_session_memory(&expected.session_id).is_ok())
                .and_then(|(expected, pair, reservation)| {
                    harw_protocol::owner_placement::FencedDirectOwnerStatus::new(
                        expected,
                        pair,
                        reservation,
                    )
                })
                .ok_or_else(|| HostError::Denied("owner observation unavailable".into()))?;
            self.fenced_direct_owner_status_for(selection)
                .await
                .map_err(PortError::from)
        })
    }

    fn cloud_assistant_status(
        &self,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            let (store, grant) = self.cloud_assistant_owner()?;
            store.status(grant).await.map_err(PortError::from)
        })
    }

    fn cloud_assistant_provision(
        &self,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            let (store, grant) = self.cloud_assistant_owner()?;
            store.provision(grant).await.map_err(PortError::from)
        })
    }

    fn cloud_assistant_submit(
        &self,
        params: harw_protocol::session_wire::CloudAssistantSubmit,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            let (store, grant) = self.cloud_assistant_owner()?;
            self.note_user_message();
            store.submit(grant, params).await.map_err(PortError::from)
        })
    }

    fn cloud_assistant_submit_with_recall(
        &self,
        params: harw_protocol::session_wire::CloudAssistantRecallSubmit,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            let (store, grant) = self.cloud_assistant_owner()?;
            if !self.cloud_assistant_recall.load(Ordering::SeqCst) {
                return Err(
                    HostError::Denied("Cloud Assistant recall not negotiated".into()).into(),
                );
            }
            self.note_user_message();
            store
                .submit_with_recall(grant, params)
                .await
                .map_err(PortError::from)
        })
    }

    fn app_browser_offer(&self,call:harw_protocol::app_adapter::page::offer_transport::OfferCall)
        ->PortFuture<'_,harw_protocol::app_adapter::page::offer_transport::OfferReply>{
        Box::pin(self.app_call(move |service,visit|service.browser_offer(visit,call)))
    }
    fn app_adapter_companion(
        &self,
        call: harw_protocol::app_adapter::companion::Call,
    ) -> PortFuture<'_, harw_protocol::app_adapter::companion::Response> {
        Box::pin(self.app_call(move |service, visit| service.companion(visit, call)))
    }

    fn app_adapter_job(
        &self,
        request: harw_protocol::app_adapter::Request,
    ) -> PortFuture<'_, harw_protocol::app_adapter::Reply> {
        Box::pin(self.app_call(move |service, visit| service.request(visit, request)))
    }

    fn cloud_assistant_models(&self) -> PortFuture<'_, Vec<String>> {
        Box::pin(async move {
            let (store, grant) = self.cloud_assistant_owner()?;
            if !self.cloud_assistant_models.load(Ordering::SeqCst) {
                return Err(HostError::Denied(
                    "Cloud Assistant model selection not negotiated".into(),
                )
                .into());
            }
            store.models(grant).await.map_err(PortError::from)
        })
    }

    fn cloud_assistant_submit_model(
        &self,
        params: harw_protocol::session_wire::CloudAssistantModelSubmitV1,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            let (store, grant) = self.cloud_assistant_owner()?;
            if !self.cloud_assistant_models.load(Ordering::SeqCst)
                || (!params.recall_message_ids.is_empty()
                    && !self.cloud_assistant_recall.load(Ordering::SeqCst))
            {
                return Err(HostError::Denied(
                    "Cloud Assistant model or recall selection not negotiated".into(),
                )
                .into());
            }
            self.note_user_message();
            store
                .submit_model(grant, params)
                .await
                .map_err(PortError::from)
        })
    }

    fn cloud_assistant_shared(
        &self,
        input: harw_protocol::session_wire::CloudAssistantSharedCommandV1,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSharedSnapshotV1> {
        Box::pin(async move {
            let (store, grant) = self.cloud_assistant_shared_owner().await?;
            if matches!(
                input,
                harw_protocol::session_wire::CloudAssistantSharedCommandV1::Submit { .. }
            ) {
                self.note_user_message();
            }
            store
                .shared_command(grant, input)
                .await
                .map_err(PortError::from)
        })
    }

    fn cloud_assistant_cancel(
        &self,
        params: harw_protocol::session_wire::CloudAssistantCancelV1,
    ) -> PortFuture<'_, bool> {
        Box::pin(async move {
            if !self.cloud_assistant_cancel.load(Ordering::SeqCst) {
                return Err(
                    HostError::Denied("Cloud Assistant cancel not negotiated".into()).into(),
                );
            }
            let (store, grant) = if params.shared {
                self.cloud_assistant_shared_owner().await?
            } else {
                self.cloud_assistant_owner()?
            };
            store
                .cancel_turn(&grant, &params.client_message_id)
                .map_err(PortError::from)
        })
    }

    fn cloud_assistant_revoke(
        &self,
    ) -> PortFuture<'_, harw_protocol::session_wire::CloudAssistantSnapshot> {
        Box::pin(async move {
            let (store, grant) = self.cloud_assistant_owner()?;
            store.revoke(grant).await.map_err(PortError::from)
        })
    }

    fn hello(&self, params: HelloParams) -> PortFuture<'_, HelloAck> {
        // Wake is an exclusive visit. It never grants ordinary session caps
        // or enters the general feature intersection, even for mixed offers.
        if params
            .features
            .iter()
            .any(|name| name == features::DOD_WAKE_V1)
        {
            return Box::pin(self.hello_wake(params));
        }
        let ack = self.hello_sync(params);
        if ack.is_ok() {
            agent_sessions::client_arrived(&self.host);
        }
        port(ack)
    }

    fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        port(self.list_sync())
    }

    fn create(&self, params: CreateParams) -> PortFuture<'_, SessionSummary> {
        Box::pin(
            async move {
                if params
                    .fork_from
                    .as_ref()
                    .is_some_and(|source| source.displayed.is_some())
                {
                    self.create_displayed_once(params).await
                } else {
                    self.create_prepared(params, SessionId::new(), None).await
                }
            }
            .map_err_port(),
        )
    }

    fn attach(&self, params: AttachParams) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
        port(
            self.attach_sync(&params)
                .map(|(ack, stream)| (ack, Box::new(stream) as Box<dyn FrameSource>)),
        )
    }

    fn detach(&self, session: SessionId) -> PortFuture<'_, ()> {
        port(self.detach_sync(&session))
    }

    fn archive_checkpoint_issue(
        &self,
        params: ArchiveCheckpointIssueV1,
    ) -> PortFuture<'_, ArchiveCheckpointInfoV1> {
        Box::pin(async move {
            self.issue_checkpoint_wire(params)
                .await
                .map_err(PortError::from)
        })
    }

    fn archive_checkpoint_describe(
        &self,
        params: ArchiveCheckpointDescribeV1,
    ) -> PortFuture<'_, ArchiveCheckpointInfoV1> {
        Box::pin(async move {
            self.describe_checkpoint_wire(params)
                .await
                .map_err(PortError::from)
        })
    }

    fn archive_checkpoint_page(
        &self,
        params: ArchiveCheckpointPageV1,
    ) -> PortFuture<'_, ArchiveCheckpointRowsV1> {
        Box::pin(async move {
            self.page_checkpoint_wire(params)
                .await
                .map_err(PortError::from)
        })
    }

    fn archive_checkpoint_previous(
        &self,
        params: ArchiveCheckpointPreviousV1,
    ) -> PortFuture<'_, Option<ArchiveRetainedRevisionV1>> {
        Box::pin(async move {
            self.previous_checkpoint_wire(params)
                .await
                .map_err(PortError::from)
        })
    }

    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    fn cloud_files(
        &self,
        input: harw_protocol::cloud_files::FilesCommand,
    ) -> PortFuture<'_, harw_protocol::cloud_files::FilesReply> {
        Box::pin(self.with_files_session(move |session| Ok(session.command(input))))
    }

    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    fn cloud_file_chunk(
        &self,
        input: harw_protocol::cloud_files::ChunkRequest,
    ) -> PortFuture<'_, harw_protocol::cloud_files::FileChunk> {
        Box::pin(self.with_files_session(move |session| {
            session
                .chunk(input)
                .map_err(harw_protocol::cloud_files::FilesError::into_port_error)
        }))
    }

    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    fn cloud_files_frame(
        &self,
        frame: harw_protocol::cloud_files_v2::SealedFileFrame,
    ) -> PortFuture<'_, harw_protocol::cloud_files_v2::SealedFileFrame> {
        Box::pin(self.answer_file_frame(frame))
    }

    fn cloud_library(&self, input: CloudLibraryCommandV1) -> PortFuture<'_, CloudLibraryReplyV1> {
        Box::pin(async move { self.run_cloud_library(input).await.map_err(PortError::from) })
    }

    fn fork_inclusive(&self, params: ForkInclusiveV1) -> PortFuture<'_, SessionSummary> {
        Box::pin(async move {
            self.fork_inclusive_wire(params)
                .await
                .map_err(PortError::from)
        })
    }

    fn history(&self, params: HistoryParams) -> PortFuture<'_, Vec<FrameEnvelope>> {
        let result = (|| {
            let slot = self.observed_slot(&params.session_id)?;
            let generation = slot.lock()?.record.generation;
            if params.before.generation != generation {
                return Err(HostError::Protocol(
                    "cursor from another transcript generation".into(),
                ));
            }
            let limit = params.limit.min(self.host.config.max_history_page) as usize;
            history_before(
                self.host.transcripts.as_ref(),
                &slot.id,
                generation,
                params.before.durable,
                limit,
            )
        })();
        port(result)
    }

    fn submit(&self, mut params: SubmitParams) -> PortFuture<'_, SubmitResult> {
        Box::pin(
            async move {
                // A denied edit must not adopt or otherwise mutate a source.
                if params.rewind_before.is_some() && !self.exact_rewind.load(Ordering::SeqCst) {
                    return Ok(SubmitResult::Denied {
                        reason: "exact retained prompt editing is not available on this host"
                            .into(),
                    });
                }
                // A profile session without a record is adopted first (same
                // code as `session.adopt`).
                if self.needs_adoption(&params.session_id)? {
                    self.adopt_inner(&params.session_id).await?;
                }
                // Images are checked and stored before anything is queued.
                let resolved = match self.resolve_prompt_images(&mut params).await? {
                    Ok(resolved) => resolved,
                    Err(reason) => return Ok(SubmitResult::Denied { reason }),
                };
                let (result, run) = self.submit_resolved(params, resolved.media)?;
                if let Some(slot) = run {
                    pump(Arc::clone(&self.host), slot);
                }
                // After any other answer the next send needs the uploads again.
                if matches!(result, SubmitResult::Accepted { .. })
                    && let Some(used) = resolved.used
                {
                    used.expire_soon();
                }
                Ok(result)
            }
            .map_err_port(),
        )
    }

    fn submit_fleet_turn(
        &self,
        params: harw_protocol::fleet_turn::FleetTurnRequest,
    ) -> PortFuture<'_, harw_protocol::fleet_turn::FleetTurnReceipt> {
        Box::pin(async move {
            self.submit_fleet_turn_for(params)
                .await
                .map_err(PortError::from)
        })
    }

    fn fleet_turn_receipt(
        &self,
        prior: harw_protocol::fleet_turn::FleetTurnReceiptRef,
    ) -> PortFuture<'_, harw_protocol::fleet_turn::FleetTurnReceipt> {
        Box::pin(async move {
            self.read_fleet_turn_receipt(prior)
                .await
                .map_err(PortError::from)
        })
    }

    fn interrupt(&self, params: InterruptParams) -> PortFuture<'_, ()> {
        port(self.interrupt_sync(&params))
    }

    fn resume(&self, session: SessionId) -> PortFuture<'_, ()> {
        let result = self.resume_sync(&session).map(|run| {
            if let Some(slot) = run {
                pump(Arc::clone(&self.host), slot);
            }
        });
        port(result)
    }

    fn close(&self, session: SessionId) -> PortFuture<'_, ()> {
        port(self.close_sync(&session))
    }

    fn respond(&self, params: ApprovalRespondParams) -> PortFuture<'_, RespondResult> {
        let result = self.respond_sync(&params).map(|(result, resume)| {
            if let Some(slot) = resume {
                drop(resume_parked(
                    Arc::clone(&self.host),
                    slot,
                    params.request_id,
                ));
            }
            result
        });
        port(result)
    }

    fn set_model(&self, params: SetModelParams) -> PortFuture<'_, ()> {
        Box::pin(
            self.set(params.session_id, Setting::Model(params.model))
                .map_err_port(),
        )
    }

    fn set_mode(&self, params: SetModeParams) -> PortFuture<'_, ()> {
        Box::pin(
            self.set(params.session_id, Setting::Mode(params.mode))
                .map_err_port(),
        )
    }

    fn set_effort(&self, params: SetEffortParams) -> PortFuture<'_, ()> {
        Box::pin(
            self.set(params.session_id, Setting::Effort(params.effort))
                .map_err_port(),
        )
    }

    fn projects(&self, params: ProjectsParams) -> PortFuture<'_, ProjectsResult> {
        port(self.projects_sync(&params))
    }

    fn file_begin(
        &self,
        params: harw_protocol::session_wire::FileBeginParams,
    ) -> PortFuture<'_, harw_protocol::session_wire::FileUploadState> {
        Box::pin(async move { self.session_file_begin(params).await }.map_err_port())
    }

    fn file_chunk(
        &self,
        params: harw_protocol::session_wire::FileChunkParams,
    ) -> PortFuture<'_, harw_protocol::session_wire::FileUploadState> {
        Box::pin(async move { self.session_file_chunk(params).await }.map_err_port())
    }

    fn file_finish(
        &self,
        params: harw_protocol::session_wire::FileFinishParams,
    ) -> PortFuture<'_, harw_protocol::session_wire::SessionFileRef> {
        Box::pin(async move { self.session_file_finish(params).await }.map_err_port())
    }

    fn file_read(
        &self,
        params: harw_protocol::session_wire::FileReadParams,
    ) -> PortFuture<'_, harw_protocol::session_wire::FileReadResult> {
        Box::pin(async move { self.session_file_read(params).await }.map_err_port())
    }

    fn attachment_read(
        &self,
        params: harw_protocol::channel::AttachmentRead,
    ) -> PortFuture<'_, harw_protocol::channel::AttachmentChunk> {
        Box::pin(self.read_attachment_inner(params).map_err_port())
    }

    fn session_media_preview(
        &self,
        params: harw_protocol::session_wire::SessionMediaPreviewV1,
    ) -> PortFuture<'_, harw_protocol::session_wire::SessionMediaPreviewReplyV1> {
        Box::pin(async move {
            self.preview_session_media(params)
                .await
                .map_err(PortError::from)
        })
    }

    fn media_get(&self, params: MediaGetParams) -> PortFuture<'_, MediaGetResult> {
        Box::pin(async move {
            self.read_legacy_session_media(params)
                .await
                .map_err(PortError::from)
        })
    }

    fn page(&self, params: PageParams) -> PortFuture<'_, PageResult> {
        port(self.page_sync(&params))
    }

    fn adopt(&self, session: SessionId) -> PortFuture<'_, SessionSummary> {
        Box::pin(
            async move {
                let slot = self.adopt_inner(&session).await?;
                let summary = self.host.summary(&*slot.lock()?);
                Ok(summary)
            }
            .map_err_port(),
        )
    }

    fn create_in(&self, params: CreateInParams) -> PortFuture<'_, SessionSummary> {
        Box::pin(self.create_in_inner(params).map_err_port())
    }

    fn set_project(&self, params: SetProjectParams) -> PortFuture<'_, SessionRow> {
        port(self.set_project_sync(&params))
    }

    fn set_existing_project(&self, params: SetProjectParams) -> PortFuture<'_, ()> {
        port(self.set_existing_project_sync(&params))
    }

    fn auto_title_probe(
        &self,
        scope: harw_protocol::session_wire::AutoTitleSession,
    ) -> PortFuture<'_, bool> {
        port(self.auto_title_probe_sync(&scope))
    }

    fn auto_title_seed(
        &self,
        scope: harw_protocol::session_wire::AutoTitleSession,
    ) -> PortFuture<'_, Option<harw_protocol::session_wire::AutoTitleSeed>> {
        port(self.auto_title_seed_sync(&scope))
    }

    fn auto_title_publish(
        &self,
        params: harw_protocol::session_wire::AutoTitlePublish,
    ) -> PortFuture<'_, harw_protocol::session_wire::AutoTitlePublication> {
        port(self.auto_title_publish_sync(&params))
    }

    fn rename(&self, params: RenameParams) -> PortFuture<'_, SessionRow> {
        port(self.rename_sync(&params))
    }

    fn archive(&self, params: ArchiveParams) -> PortFuture<'_, SessionRow> {
        port(self.archive_sync(&params))
    }

    fn commands_list(&self, params: CommandsListParams) -> PortFuture<'_, CommandsListResult> {
        Box::pin(self.commands_list_inner(params).map_err_port())
    }

    fn command_run(&self, params: CommandRunParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(self.command_run_inner(params).map_err_port())
    }

    fn catalog_get(&self, params: CatalogGetParams) -> PortFuture<'_, CatalogResult> {
        Box::pin(self.catalog_get_inner(params).map_err_port())
    }

    fn config_get(&self, params: ConfigGetParams) -> PortFuture<'_, ConfigGetResult> {
        Box::pin(self.config_get_inner(params).map_err_port())
    }

    fn config_set(&self, params: ConfigSetParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(self.config_set_inner(params).map_err_port())
    }

    fn config_reset(&self, params: ConfigResetParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(self.config_reset_inner(params).map_err_port())
    }

    fn secret_put(&self, params: SecretPutParams) -> PortFuture<'_, SecretPutResult> {
        Box::pin(self.secret_put_inner(params).map_err_port())
    }

    fn stepup_confirm(&self, params: StepUpConfirmParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(self.stepup_confirm_inner(params).map_err_port())
    }

    fn stepup_cancel(&self, params: StepUpCancelParams) -> PortFuture<'_, ()> {
        Box::pin(self.stepup_cancel_inner(params).map_err_port())
    }

    fn plan_status(
        &self,
        request: harw_protocol::plan_status::PlanStatusRequest,
    ) -> PortFuture<'_, harw_protocol::plan_status::PlanStatusReply> {
        Box::pin(async move {
            // An attachment may outlive the active state of its project.
            self.check_session_memory(&request.session_id)
                .map_err(|_| PortError::Revoked)?;
            self.read_plan_status(&request)
        })
    }

    fn while_plan_status_current(
        &self,
        request: &harw_protocol::plan_status::PlanStatusRequest,
        reply: &harw_protocol::plan_status::PlanStatusReply,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.check_session_memory(&request.session_id)
            .map_err(|_| PortError::Revoked)?;
        self.publish_plan_status(request, reply, transmit)
    }

    fn device_access(
        &self,
        command: harw_protocol::device_access::Command,
    ) -> PortFuture<'_, harw_protocol::device_access::Reply> {
        Box::pin(self.run_device_access(command))
    }

    fn project_create(
        &self,
        params: harw_protocol::project_memory::ProjectCreateParams,
    ) -> PortFuture<'_, harw_protocol::project_memory::ProjectCreateResult> {
        Box::pin(self.run_project_create(params))
    }

    fn project_memory(
        &self,
        params: harw_protocol::project_memory::ProjectMemoryTarget,
    ) -> PortFuture<'_, harw_protocol::project_memory::ProjectMemoryView> {
        Box::pin(self.run_project_memory(params))
    }

    fn project_memory_update(
        &self,
        params: harw_protocol::project_memory::ProjectMemoryUpdateParams,
    ) -> PortFuture<'_, harw_protocol::project_memory::ProjectMemoryChange> {
        Box::pin(self.run_project_memory_update(params))
    }

    fn project_memory_sources(
        &self,
        params: harw_protocol::project_memory::ProjectMemoryTarget,
    ) -> PortFuture<'_, harw_protocol::project_memory::ProjectMemorySourcesResult> {
        Box::pin(self.run_project_memory_sources(params))
    }

    fn project_memory_relink(
        &self,
        params: harw_protocol::project_memory::ProjectMemoryRelinkParams,
    ) -> PortFuture<'_, harw_protocol::project_memory::ProjectMemoryChange> {
        Box::pin(self.run_project_memory_relink(params))
    }

    fn project_memory_delete(
        &self,
        params: harw_protocol::project_memory::ProjectMemoryDeleteParams,
    ) -> PortFuture<'_, harw_protocol::project_memory::ProjectMemoryChange> {
        Box::pin(self.run_project_memory_delete(params))
    }

    fn jobs_list(&self, params: JobsListParams) -> PortFuture<'_, JobsListResult> {
        Box::pin(self.jobs_list_inner(params).map_err_port())
    }

    fn jobs_get(&self, params: JobTargetParams) -> PortFuture<'_, JobDetail> {
        Box::pin(self.jobs_get_inner(params).map_err_port())
    }

    fn job_table(
        &self,
        params: JobsListParams,
    ) -> PortFuture<'_, harw_protocol::channel::JobTable> {
        Box::pin(self.job_table_inner(params).map_err_port())
    }

    fn job_events(
        &self,
        params: harw_protocol::channel::JobEvents,
    ) -> PortFuture<'_, harw_protocol::channel::JobObservation> {
        Box::pin(self.job_events_inner(params).map_err_port())
    }

    fn job_control(
        &self,
        params: harw_protocol::channel::JobControl,
    ) -> PortFuture<'_, CommandRunResult> {
        Box::pin(self.job_control_inner(params).map_err_port())
    }

    fn jobs_cancel(&self, params: JobTargetParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(self.jobs_cancel_inner(params).map_err_port())
    }

    fn jobs_retry(&self, params: JobTargetParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(self.jobs_retry_inner(params).map_err_port())
    }

    fn agents_list(&self, params: AgentsListParams) -> PortFuture<'_, AgentsListResult> {
        Box::pin(self.agents_list_inner(params).map_err_port())
    }

    fn agent_graph(&self, params: AgentGraphParams) -> PortFuture<'_, AgentGraph> {
        Box::pin(self.agent_graph_inner(params).map_err_port())
    }

    fn agents_stop(&self, params: AgentStopParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(self.agents_stop_inner(params).map_err_port())
    }

    fn agents_select(&self, params: AgentSelectParams) -> PortFuture<'_, CommandRunResult> {
        Box::pin(self.agents_select_inner(params).map_err_port())
    }
}

impl ToolPort for HostConnection {
    fn list_tools(&self, params: ToolListParams) -> PortFuture<'_, ToolListResult> {
        #[cfg(feature = "read-only-workspace-tools")]
        if let Some(policy) = &self.host.tools.workspace_policy {
            return Box::pin(async move {
                policy.check().await?;
                self.list_tools_sync(&params).map_err(PortError::from)
            });
        }
        port(self.list_tools_sync(&params))
    }

    fn call_tool(&self, params: ToolCallParams) -> PortFuture<'_, ToolCallResultFrame> {
        Box::pin(self.call_tool_inner(params).map_err_port())
    }

    fn cancel_tool(&self, params: ToolCancelParams) -> PortFuture<'_, ()> {
        port(self.cancel_tool_sync(&params))
    }
}

impl GatewayPort for HostConnection {
    fn status(&self) -> PortFuture<'_, GatewayStatus> {
        port(self.status_sync())
    }

    fn connections(&self) -> PortFuture<'_, GatewayConnectionsResult> {
        port(self.connections_sync())
    }

    fn sessions(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        port(self.sessions_sync())
    }

    fn listeners(&self) -> PortFuture<'_, GatewayListenersResult> {
        port(self.listeners_sync())
    }

    fn tools(&self) -> PortFuture<'_, GatewayToolsResult> {
        port(self.tools_sync())
    }

    fn revoke_connection(
        &self,
        params: GatewayRevokeParams,
    ) -> PortFuture<'_, GatewayRevokeResult> {
        port(self.revoke_connection_sync(&params))
    }

    fn drain(&self, params: GatewayDrainParams) -> PortFuture<'_, GatewayStatus> {
        port(self.drain_sync(&params))
    }

    fn set_listener(
        &self,
        params: GatewayListenerSetParams,
    ) -> PortFuture<'_, GatewayListenerInfo> {
        port(self.set_listener_sync(&params))
    }

    fn grant_tools(&self, params: GatewayToolRightsParams) -> PortFuture<'_, GatewayToolRights> {
        port(self.grant_tools_sync(&params))
    }

    fn narrow_tools(&self, params: GatewayToolRightsParams) -> PortFuture<'_, GatewayToolRights> {
        port(self.narrow_tools_sync(&params))
    }
}

/// Map a host future's error type onto the port error.
trait MapErrPort<T> {
    fn map_err_port(self) -> impl std::future::Future<Output = Result<T, PortError>> + Send;
}

impl<T, F> MapErrPort<T> for F
where
    F: std::future::Future<Output = Result<T, HostError>> + Send,
{
    async fn map_err_port(self) -> Result<T, PortError> {
        self.await.map_err(PortError::from)
    }
}

mod agent_sessions;
mod client_domains;
pub mod device_access;
mod dod_overview;
mod dod_wake;
mod endpoint_diagnostics;
mod endpoint_sample;
mod fleet_turn;
mod limits;
#[allow(
    dead_code,
    reason = "archived fork is an internal host capability, not negotiated by wire"
)]
mod manual_cloud_work;
mod media_preview;
mod owner_relay;
mod patch_issuer;
pub use patch_issuer::PatchIssuer;
mod local_job_operator;
pub use local_job_operator::LocalJobOperatorVisit;
mod persistent_uia;
pub mod plan_status;
mod profile_journals;
mod project_memory;
mod right_grants;
#[cfg(all(target_os = "linux", feature = "onion-files"))]
mod sealed_files;
pub mod session_control;
mod session_files;
pub use endpoint_diagnostics::{
    EndpointDiagnosticIdentity, EndpointDiagnosticScope, EndpointDiagnosticTransport,
    EndpointDiagnostics, PassiveEndpointGrant, PassiveEndpointGrants, PassiveEndpointStatus,
    PassiveMetadataState,
};
pub use endpoint_sample::EndpointSessionSample;
pub use fleet_turn::{
    FleetTurnAdmission, FleetTurnAuthority, FleetTurnCompletion, FleetTurnCurrent, FleetTurnOwner,
};
pub use owner_relay::{
    ClaimedOwnerObservation, CurrentOwnerPlacement, DirectOwnerPlacementAuthority,
    ManagedOwnerStatusPublication, OwnerObservationScope, OwnerObservationStatus, OwnerProcessPin,
};
pub use persistent_uia::{
    AssistantAdmission, AssistantDeliveryGuard, AssistantDeliveryScope, AssistantDeviceGrant,
    AssistantGrantAuthority, AssistantHistoryCursor, AssistantHistoryMessage, AssistantHistoryPage,
    AssistantHistoryPartCursor, AssistantHistoryPartPage, AssistantHistoryRequest,
    AssistantHistoryRole, AssistantInboxDeliveryGuard, AssistantInteractionCheck,
    AssistantInteractionHorizon, AssistantInteractionReceipt, AssistantJobStatusProvider,
    AssistantLearningProvider, AssistantMemoryProvider, AssistantNotebookDeliveryGuard,
    AssistantNotebookWitness, AssistantOutreachProvider, AssistantPlanningProvider,
    AssistantPresentationProvider, AssistantSchedulingProvider, AssistantSendGate,
    AssistantSetupProjection, AssistantSetupProvider, AssistantSetupStepsSource,
    AssistantSubmitHorizon, AssistantSubmitStatus, AssistantTrust, AssistantTurnTarget,
    AssistantTurnWriter, AssistantWorkDriverOrigin, AssistantWorkDriverStatusProvider,
    AssistantWorkbenchProjection, AssistantWorkbenchProvider, CompletedPersonalUiaReceipt,
    MAX_ASSISTANT_HISTORY_MESSAGES, PersonalUiaReceiptRequest,
    canonical_persistent_uia_user_message_id, read_persistent_uia_completed_receipt,
};
pub use persistent_uia::{
    AssistantApprovalsProvider, AssistantAttachmentCapabilityProvider,
    AssistantAttachmentPutProvider, AssistantAttachmentReadProvider, AssistantAttachmentRefused,
    AssistantAttachmentStore, AssistantAttachmentVault, AssistantAutomationProvider,
    AssistantCapabilitiesProvider, AssistantChatSettingsProvider, AssistantContactProvider,
    AssistantConversationVisit, AssistantCooperationProvider, AssistantDefenseProvider,
    AssistantDevicesProvider, AssistantDocumentText, AssistantHistoryV2Details,
    AssistantHistoryV2Provider, AssistantHistoryV2Query, AssistantHistoryV2Read,
    AssistantIntentsProvider, AssistantLearningControlProvider, AssistantNotebook2Provider,
    AssistantNoticesProvider, AssistantPersonaEditorProvider, AssistantPolicyProvider,
    AssistantProjectProvider, AssistantProvisioningProvider, AssistantResultDecisionProvider,
    AssistantSessionControlProvider, AssistantStoredFiles, AssistantSubmitV2Provider,
    AssistantThreadsProvider, AssistantTopicsProvider, AssistantTurnFiles,
    AssistantTurnLiveProvider, AssistantWatchesProvider, AssistantWorkControlProvider,
    AssistantWorkListProvider, PersistentUiaReviewTargets,
};
pub(crate) use right_grants::command_action as right_grants_action;
pub use right_grants::{OpenRightRequest, RightGrant, RightGrants};
mod archived_import;
mod auto_title;

impl SessionHost {
    /// Install one explicitly scoped read provider; never grants execution.
    pub fn install_dod_read(
        &self,
        grant: crate::dod_read::DodReadGrant,
        read: crate::dod_read::DodReadProvider,
    ) -> Result<(), HostError> {
        self.install_dod_owner(grant, read, false, None)
    }

    /// Optional inbox and independent answer grant. Read-only and older
    /// clients remain unchanged. A different identity needs its own read
    /// grant; one startup grant cannot silently widen to another tenant.
    pub fn install_dod_owner(
        &self,
        grant: crate::dod_read::DodReadGrant,
        read: crate::dod_read::DodReadProvider,
        inbox_mounted: bool,
        answer: Option<(
            crate::dod_read::DodReadGrant,
            crate::dod_read::DodAnswerProvider,
        )>,
    ) -> Result<(), HostError> {
        self.install_dod_owner_with_receipts(grant, read, inbox_mounted, answer, None)
    }

    /// Install read-only recovery under the exact answer grant.
    pub fn install_dod_owner_with_receipts(
        &self,
        grant: crate::dod_read::DodReadGrant,
        read: crate::dod_read::DodReadProvider,
        inbox_mounted: bool,
        answer: Option<(
            crate::dod_read::DodReadGrant,
            crate::dod_read::DodAnswerProvider,
        )>,
        receipt: Option<crate::dod_read::DodReceiptProvider>,
    ) -> Result<(), HostError> {
        if receipt.is_some() && answer.is_none() {
            return Err(HostError::Denied(
                "DoD receipt requires the exact answer grant".into(),
            ));
        }
        if answer
            .as_ref()
            .is_some_and(|(other, _)| !inbox_mounted || other != &grant)
        {
            return Err(HostError::Denied(
                "DoD answer grant does not match read identity".into(),
            ));
        }
        let answer = answer.map(|(grant, answer)| crate::dod_read::DodAnswerService {
            grant,
            answer,
            receipt,
        });
        self.inner
            .dod_read
            .set(crate::dod_read::DodReadService {
                grant,
                read,
                inbox_mounted,
                answer,
            })
            .map_err(|_| HostError::Denied("DoD read already installed".into()))
    }
}

/// Local evidence only. Neither a bearer grant nor proof of a companion's
/// caller. A retained visit cannot keep the transport or host alive.
#[derive(Clone)]
pub struct AppJobVisit {
    identity: ClientIdentity,
    member: crate::membership::VerifiedUserMembership,
    host: Weak<HostInner>,
    connection: Weak<AtomicBool>,
    closed: tokio::sync::watch::Receiver<bool>,
    admitted: Weak<dyn Fn() -> bool + Send + Sync>,
}

impl AppJobVisit {
    /// Membership captured on this connection. Recheck the registry at use.
    #[must_use]
    pub fn member(&self) -> &crate::membership::VerifiedUserMembership {
        &self.member
    }

    /// Compare host instances, independent of their numeric epoch.
    #[must_use]
    pub fn belongs_to(&self, host: &SessionHost) -> bool {
        self.host.ptr_eq(&Arc::downgrade(&host.inner))
    }

    /// Identity comparison only. Also require current admission at the effect.
    #[must_use]
    pub fn same_connection(&self, other: &Self) -> bool {
        self.connection.ptr_eq(&other.connection) && self.member == other.member
    }

    /// Checks port lifetime and bound listener admission. Observing retirement
    /// invalidates all visits on this binding, even if a listener later resumes.
    #[must_use]
    pub fn current(&self) -> bool {
        let Some(retired) = self.connection.upgrade() else { return false; };
        if retired.load(Ordering::Acquire) { return false; }
        if !self.host.upgrade().is_some_and(|host| {
            !host.is_draining() && !host.is_revoked(&self.identity)
        }) || !self.admitted.upgrade().is_some_and(|current| current())
            || self.closed.has_changed().is_err() || *self.closed.borrow()
        {
            retired.store(true, Ordering::Release);
            return false;
        }
        !retired.load(Ordering::Acquire)
    }
}

/// Independently authorized application jobs. Implementations must validate
/// the live application grant at the effect, not just the device membership.
pub trait AppJobService: Send + Sync {
    /// A short ciphertext-only mailbox operation. No decrypt, model or job
    /// admission while the host/member guard is held. Default denies.
    fn browser_offer(&self,_visit:&AppJobVisit,_call:harw_protocol::app_adapter::page::offer_transport::OfferCall)
        ->Result<harw_protocol::app_adapter::page::offer_transport::OfferReply,HostError>{Err(HostError::Revoked)}
    /// Verify attribution independently of membership on this exact visit.
    ///
    /// # Errors
    /// Services without an enrolled companion verifier always reject.
    fn companion(
        &self,
        _visit: &AppJobVisit,
        _call: harw_protocol::app_adapter::companion::Call,
    ) -> Result<harw_protocol::app_adapter::companion::Response, HostError> {
        Err(HostError::Revoked)
    }

    /// One bounded store operation. Do not re-enter the host or wait for a worker.
    ///
    /// # Errors
    /// Reject missing, stale or mismatched app grants before any effect.
    fn request(
        &self,
        visit: &AppJobVisit,
        request: harw_protocol::app_adapter::Request,
    ) -> Result<harw_protocol::app_adapter::Reply, HostError>;
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod ops_tests;

/// Acceptance S3 (contract K-W1 §8.3): sharing profile sessions. Synthetic
/// ids and temp dirs only.
#[cfg(test)]
mod share_tests {
    use std::collections::HashMap;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use harw_protocol::approvals::ApprovalKind;
    use harw_protocol::session_wire::{
        ApprovalRespondParams, AttachParams, CreateInParams, CreateParams, ForkFrom, HelloParams,
        HistoryParams, HolderKind as WireHolderKind, NO_PROJECT_KEY, PageParams, ProjectsParams,
        ReadOnlyReason, RespondResult, SessionRow, SetProjectParams, SubmitParams, SubmitResult,
        features,
    };
    use harw_protocol::{
        ApprovalRequest, Cursor, FrameSource, HostedState, PortError, SessionEvent, SessionFrame,
        SessionPort, StreamProfile, TurnEvent,
    };
    use harw_session_store::meta::{self, SessionMeta};
    use harw_session_store::{RecordKind, TranscriptRecord};
    use harw_types::{
        ApprovalId, PermissionTier, ReviewDecision, RiskLevel, SessionId, TenantId, ThreadRef,
        TurnId, WorkId,
    };

    use super::{HostConfig, HostConnection, SessionHost, Slot, SlotState};
    use crate::approvals::MemoryApprovals;
    use crate::driver::{
        ArchiveJournalBinding, CancelSignal, DriverEvent, DriverFuture, EventSink,
        ExecutionAdmission, Setting, TurnDriver, TurnInput, TurnOutcome,
    };
    use crate::error::HostError;
    use crate::identity::ClientIdentity;
    use crate::identity::test_identity::scoped;
    use crate::index::{
        DENIED_READ_ONLY, ProfileIndex, ProfilePage, ProfileRow, ProfileShare, ProjectPage,
        ResolvedProject, ShareMode, ShareSettings, SystemSessionCategory, ThreadOrigin,
    };
    use crate::record::CreateOutcome;
    use crate::replay::{MemoryTranscripts, TranscriptSource as _};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    /// Minimal runtime: admission and creation succeed, turns complete.
    struct QuietDriver;

    impl TurnDriver for QuietDriver {
        fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn run_turn(
            &self,
            _: TurnInput,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }

        fn resume_after_approval(
            &self,
            _: &SessionId,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }

        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }
    }

    /// Append one hidden durable record at the current head.
    fn append_record(transcripts: &MemoryTranscripts, id: &SessionId) -> Result<(), HostError> {
        let head = transcripts.head(id)?;
        transcripts.append(TranscriptRecord::new(
            id.clone(),
            ThreadRef::from_str("root"),
            head,
            jiff::Timestamp::now(),
            RecordKind::Turn,
            serde_json::Value::Null,
        ));
        Ok(())
    }

    /// Like the runtime bridge: the terminal frame is sent first, the head
    /// moves afterwards.
    struct WritingDriver {
        transcripts: Arc<MemoryTranscripts>,
    }

    impl TurnDriver for WritingDriver {
        fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn run_turn(
            &self,
            input: TurnInput,
            _: CancelSignal,
            sink: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async move {
                let turn_id = TurnId::new();
                sink.emit(DriverEvent::Session(SessionEvent::TurnStarted {
                    session_id: input.session_id.clone(),
                    turn_id: turn_id.clone(),
                }));
                append_record(&self.transcripts, &input.session_id)?;
                sink.emit(DriverEvent::Turn(TurnEvent::TurnCompleted {
                    turn_id,
                    usage: None,
                }));
                sink.emit(DriverEvent::DurableAdvanced);
                Ok(TurnOutcome::Completed)
            })
        }

        fn resume_after_approval(
            &self,
            _: &SessionId,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }

        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }
    }

    /// Scripted profile index over a temp profile store.
    struct FakeIndex {
        root: PathBuf,
        rows: Mutex<Vec<ProfileRow>>,
        workdirs: Mutex<HashMap<SessionId, PathBuf>>,
        projects: Mutex<HashMap<String, ResolvedProject>>,
    }

    impl ProfileIndex for FakeIndex {
        fn sessions_root(&self) -> &Path {
            &self.root
        }

        fn supports_dream_session_rows(&self) -> bool {
            true
        }

        fn supports_system_session_rows(&self) -> bool {
            true
        }

        fn projects(&self, _: &ProjectsParams) -> Result<ProjectPage, HostError> {
            Ok(ProjectPage {
                projects: Vec::new(),
                next_cursor: None,
            })
        }

        fn page(&self, _: &PageParams) -> Result<ProfilePage, HostError> {
            Ok(ProfilePage {
                rows: self.newest(usize::MAX)?,
                next_cursor: None,
            })
        }

        fn row(&self, id: &SessionId) -> Result<Option<ProfileRow>, HostError> {
            Ok(self
                .rows
                .lock()
                .map_err(|_| HostError::Storage("rows poisoned".into()))?
                .iter()
                .find(|row| &row.session_id == id && !row.is_system())
                .cloned())
        }

        fn newest(&self, limit: usize) -> Result<Vec<ProfileRow>, HostError> {
            let mut rows: Vec<ProfileRow> = self
                .rows
                .lock()
                .map_err(|_| HostError::Storage("rows poisoned".into()))?
                .iter()
                .filter(|row| !row.archived)
                .cloned()
                .collect();
            rows.sort_by_key(|row| std::cmp::Reverse(row.updated_at));
            rows.truncate(limit);
            Ok(rows)
        }

        fn resolve_project(&self, key: &str) -> Result<Option<ResolvedProject>, HostError> {
            Ok(self
                .projects
                .lock()
                .map_err(|_| HostError::Storage("projects poisoned".into()))?
                .get(key)
                .cloned())
        }

        fn resolve_existing_project(
            &self,
            key: &str,
        ) -> Result<Option<ResolvedProject>, HostError> {
            self.resolve_project(key)
        }

        fn workdir(&self, id: &SessionId) -> Result<Option<PathBuf>, HostError> {
            Ok(self
                .workdirs
                .lock()
                .map_err(|_| HostError::Storage("workdirs poisoned".into()))?
                .get(id)
                .cloned())
        }
    }

    struct Share {
        state: tempfile::TempDir,
        profile: tempfile::TempDir,
        host: SessionHost,
        index: Arc<FakeIndex>,
        tenant: TenantId,
    }

    fn tenant() -> TestResult<TenantId> {
        Ok(TenantId::try_from_str("tenant-test")?)
    }

    fn share_fixture(mode: ShareMode, legacy_rows: usize) -> TestResult<Share> {
        share_fixture_with(
            mode,
            legacy_rows,
            Arc::new(QuietDriver),
            Arc::new(MemoryTranscripts::new()),
        )
    }

    fn share_fixture_with(
        mode: ShareMode,
        legacy_rows: usize,
        driver: Arc<dyn TurnDriver>,
        transcripts: Arc<MemoryTranscripts>,
    ) -> TestResult<Share> {
        let approvals = Arc::new(MemoryApprovals::new());
        share_fixture_over(mode, legacy_rows, driver, transcripts, approvals)
    }

    fn share_fixture_over(
        mode: ShareMode,
        legacy_rows: usize,
        driver: Arc<dyn TurnDriver>,
        transcripts: Arc<MemoryTranscripts>,
        approvals: Arc<MemoryApprovals>,
    ) -> TestResult<Share> {
        let state = tempfile::tempdir()?;
        let profile = tempfile::tempdir()?;
        let tenant = tenant()?;
        let index = Arc::new(FakeIndex {
            root: profile.path().to_path_buf(),
            rows: Mutex::new(Vec::new()),
            workdirs: Mutex::new(HashMap::new()),
            projects: Mutex::new(HashMap::new()),
        });
        let host = SessionHost::open_with_profile(
            HostConfig::new(state.path().to_path_buf()),
            driver,
            transcripts,
            approvals,
            crate::tool_host::ToolHost::disabled(),
            ProfileShare {
                settings: ShareSettings {
                    mode,
                    tenant: tenant.clone(),
                    legacy_rows,
                    listener_tier: PermissionTier::Operator,
                },
                index: Arc::clone(&index) as Arc<dyn ProfileIndex>,
            },
        )?;
        Ok(Share {
            state,
            profile,
            host,
            index,
            tenant,
        })
    }

    impl Share {
        /// A visible profile session; continuable when `origin` is Cli.
        fn add_row(
            &self,
            origin: ThreadOrigin,
            project: Option<&str>,
            title: &str,
        ) -> TestResult<SessionId> {
            let id = SessionId::new();
            let count = self.index.rows.lock().map_err(|_| "rows poisoned")?.len();
            let millis = 1_764_000_000_000_i64 + i64::try_from(count)? * 1_000;
            self.index
                .rows
                .lock()
                .map_err(|_| "rows poisoned")?
                .push(ProfileRow {
                    session_id: id.clone(),
                    title: title.to_owned(),
                    stored_title: Some(title.to_owned()),
                    project_key: project.map(|label| format!("{label}-0123456789ab")),
                    project_label: project.map(str::to_owned),
                    updated_at: jiff::Timestamp::from_millisecond(millis)?,
                    turns: 1,
                    first_message: Some("hallo".into()),
                    origin,
                    last_origin: None,
                    archived: false,
                });
            self.index
                .workdirs
                .lock()
                .map_err(|_| "workdirs poisoned")?
                .insert(id.clone(), self.profile.path().to_path_buf());
            Ok(id)
        }
    }

    async fn connect(
        host: &SessionHost,
        identity: ClientIdentity,
        wire_minor: u32,
        with_projects: bool,
    ) -> TestResult<HostConnection> {
        let connection = host.connect(identity)?;
        let features = if with_projects {
            vec![features::PROJECTS.to_owned()]
        } else {
            Vec::new()
        };
        connection
            .hello(HelloParams {
                client_label: "test".into(),
                wire_minor,
                features,
                requested_caps: None,
            })
            .await?;
        Ok(connection)
    }

    fn attach(session: &SessionId) -> AttachParams {
        AttachParams {
            session_id: session.clone(),
            from: None,
            profile: StreamProfile::Full,
            tail_items: 200,
        }
    }

    #[tokio::test]
    async fn profile_observe_excludes_personal_jobs_and_keeps_child_events() -> TestResult {
        use harw_job_core::JobKind;
        use harw_protocol::session_wire::{JobTargetParams, JobsListParams, SESSION_WIRE_MINOR};
        use harw_session_store::JobStore;
        use harw_types::ContentDigest;

        use crate::overview::{Overview, tests::fixture_job};

        for mode in [ShareMode::Read, ShareMode::Continue] {
            let fx = share_fixture(mode, 20)?;
            let session = fx.add_row(ThreadOrigin::Cli, None, "profile session")?;
            let store = Arc::new(JobStore::new(fx.profile.path()));
            let cycle = JobKind::Custom("intent_cycle".into());
            store.admit(&fixture_job(
                &fx.tenant,
                "trigger-ordinary",
                cycle.clone(),
                serde_json::json!({}),
            )?)?;
            let source = ContentDigest::of(b"private source");
            let private = format!("trigger-{source}");
            store.admit(&fixture_job(
                &fx.tenant,
                &private,
                cycle,
                serde_json::json!({"personal_execution": source, "title": "private task"}),
            )?)?;
            fx.host
                .install_overview(Arc::new(Overview::new(Some(store), None)))?;
            let caller = fx
                .host
                .connect(scoped(22, PermissionTier::Observer, &fx.tenant))?;
            let ack = caller
                .hello(HelloParams {
                    client_label: "profile observer".into(),
                    wire_minor: SESSION_WIRE_MINOR,
                    features: vec![features::OVERVIEW.into(), features::JOB_FRAMES.into()],
                    requested_caps: None,
                })
                .await?;
            assert!(ack.features.iter().any(|name| name == features::OVERVIEW));
            let list = caller.jobs_list(JobsListParams::default()).await?;
            let [ordinary] = list.jobs.as_slice() else {
                return Err("expected exactly one profile job".into());
            };
            assert_eq!(ordinary.work_id, "trigger-ordinary");
            let target = |work_id: &str| JobTargetParams {
                work_id: work_id.to_owned(),
                client_msg_id: String::new(),
            };
            assert!(matches!(
                caller.jobs_get(target(&private)).await,
                Err(PortError::NotFound)
            ));
            assert_eq!(
                &caller.jobs_get(target("trigger-ordinary")).await?.job,
                ordinary
            );

            let (_, mut frames) = caller.attach(attach(&session)).await?;
            let sink = super::SlotSink {
                host: Arc::downgrade(&fx.host.inner),
                slot: fx
                    .host
                    .inner
                    .loaded_slot(&session)
                    .ok_or("missing profile slot")?,
                rewrite_receipt: None,
            };
            for (work_id, kind) in [
                (private.as_str(), "intent_cycle"),
                (private.as_str(), "agent"),
                ("work-driver-private", "agent"),
                ("unclassified", "work_driver"),
                ("child", "agent"),
            ] {
                sink.emit(DriverEvent::Job {
                    work_id: work_id.into(),
                    kind: kind.into(),
                    state: "running".into(),
                    summary: None,
                });
            }
            let jobs: Vec<_> = drain(&mut frames)
                .await?
                .into_iter()
                .filter_map(|frame| match frame {
                    SessionFrame::Job { work_id, .. } => Some(work_id),
                    _ => None,
                })
                .collect();
            assert_eq!(jobs, ["child"]);
        }
        Ok(())
    }

    /// A connection that asked for `names`, and whether the graph was granted.
    async fn graph_client(
        fx: &Share,
        identity: ClientIdentity,
        names: &[&str],
    ) -> TestResult<(HostConnection, bool)> {
        let connection = fx.host.connect(identity)?;
        let ack = connection
            .hello(HelloParams {
                client_label: "agent graph".into(),
                wire_minor: harw_protocol::session_wire::SESSION_WIRE_MINOR,
                features: names.iter().map(|name| (*name).to_owned()).collect(),
                requested_caps: None,
            })
            .await?;
        let granted = ack
            .features
            .iter()
            .any(|name| name == features::AGENT_GRAPH_V1);
        Ok((connection, granted))
    }

    #[tokio::test]
    async fn the_graph_of_a_chat_needs_its_feature_and_joins_its_jobs() -> TestResult {
        use harw_job_core::JobKind;
        use harw_protocol::agent_tree::{AgentGraphParams, AgentRunKind};
        use harw_session_store::JobStore;

        use crate::overview::{Overview, tests::fixture_job};

        const BOTH: &[&str] = &[features::OVERVIEW, features::AGENT_GRAPH_V1];
        let fx = share_fixture(ShareMode::Continue, 20)?;
        let session = fx.add_row(ThreadOrigin::Cli, None, "chat")?;
        let store = Arc::new(JobStore::new(fx.profile.path()));
        let mut child = fixture_job(
            &fx.tenant,
            "child-job",
            JobKind::Custom("agent".into()),
            serde_json::json!({
                "kind": "agent",
                "child_id": "child",
                "task": "Write tests",
                "root_session_id": session.as_str(),
                "recovery": {"snapshot": {
                    "child": "child", "parent": session.as_str(), "role": "coder",
                }},
            }),
        )?;
        store.admit(&child)?;
        // Another chat's agent stays out.
        child.job.id = harw_types::WorkId::from_str("other-job");
        child.input["root_session_id"] = "other".into();
        store.admit(&child)?;
        fx.host
            .install_overview(Arc::new(Overview::new(Some(store), None)))?;
        let asked = |after: Option<String>| AgentGraphParams {
            session_id: session.clone(),
            after,
        };

        let observer = |slot| scoped(slot, PermissionTier::Observer, &fx.tenant);
        let (_, alone) = graph_client(&fx, observer(21), &[features::AGENT_GRAPH_V1]).await?;
        assert!(!alone);
        let (older, granted) = graph_client(&fx, observer(22), &[features::OVERVIEW]).await?;
        assert!(!granted);
        assert!(matches!(
            older.agent_graph(asked(None)).await,
            Err(PortError::Denied(_))
        ));
        let foreign = scoped(
            23,
            PermissionTier::Observer,
            &TenantId::try_from_str("tenant-other")?,
        );
        let (foreign, _) = graph_client(&fx, foreign, BOTH).await?;
        assert!(foreign.agent_graph(asked(None)).await.is_err());

        let (caller, granted) = graph_client(&fx, observer(24), BOTH).await?;
        assert!(granted);
        let graph = caller.agent_graph(asked(None)).await?;
        graph.validate(&asked(None))?;
        let tree = graph.tree.as_ref().ok_or("missing tree")?;
        let [root, child] = tree.nodes.as_slice() else {
            return Err("expected the chat and its child".into());
        };
        assert_eq!(root.id, session.as_str());
        assert_eq!((child.id.as_str(), child.depth), ("child", 1));
        assert_eq!(child.kind, AgentRunKind::Durable);
        assert_eq!(child.job_work_id.as_deref(), Some("child-job"));
        assert_eq!(child.role, "coder");
        assert_eq!(graph.jobs.as_ref().map(Vec::len), Some(1));

        let again = caller
            .agent_graph(asked(Some(graph.revision.clone())))
            .await?;
        assert!(again.unchanged && again.tree.is_none());
        assert_eq!(again.revision, graph.revision);
        assert!(matches!(
            caller.agent_graph(asked(Some("x".repeat(129)))).await,
            Err(PortError::Protocol(_))
        ));
        let unknown = AgentGraphParams {
            session_id: SessionId::new(),
            after: None,
        };
        assert!(matches!(
            caller.agent_graph(unknown).await,
            Err(PortError::NotFound)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn dream_rows_require_negotiation_and_do_not_grant_transcript_actions() -> TestResult {
        use harw_protocol::session_wire::{SESSION_WIRE_MINOR, SessionRowPurpose};
        let fx = share_fixture(ShareMode::Continue, 20)?;
        let normal = fx.add_row(ThreadOrigin::Cli, None, "Dream")?;
        // Deliberately attach unredacted private metadata to the mock index
        // row. The wire must redact it independently from the real indexes.
        let dream = fx.add_row(
            ThreadOrigin::System(SystemSessionCategory::Dream),
            None,
            "INTERNAL CONTEXT",
        )?;
        let legacy = connect(
            &fx.host,
            scoped(10, PermissionTier::Operator, &fx.tenant),
            SESSION_WIRE_MINOR,
            true,
        )
        .await?;
        let invalid = legacy
            .page(PageParams {
                include_dreams: true,
                ..PageParams::default()
            })
            .await;
        assert!(matches!(invalid, Err(PortError::Denied(_))));
        assert!(
            legacy
                .page(PageParams::default())
                .await?
                .sessions
                .into_iter()
                .all(|row| row.session_id != dream)
        );

        let caller = fx
            .host
            .connect(scoped(11, PermissionTier::Observer, &fx.tenant))?;
        let ack = caller
            .hello(HelloParams {
                client_label: "Dream metadata fixture".into(),
                wire_minor: SESSION_WIRE_MINOR,
                features: vec![
                    features::PROJECTS.into(),
                    features::SESSION_DREAM_ROWS_V1.into(),
                ],
                requested_caps: None,
            })
            .await?;
        assert!(
            ack.features
                .iter()
                .any(|feature| feature == features::SESSION_DREAM_ROWS_V1)
        );
        let rows = caller
            .page(PageParams {
                include_dreams: true,
                ..PageParams::default()
            })
            .await?
            .sessions;
        assert!(
            rows.iter()
                .any(|row| row.session_id == normal && row.purpose == SessionRowPurpose::Unknown)
        );
        let row = rows
            .iter()
            .find(|row| row.session_id == dream)
            .ok_or("missing Dream row")?;
        assert_eq!(row.purpose, SessionRowPurpose::Dream);
        assert_eq!(row.title.as_deref(), Some("Dream"));
        assert_eq!(row.reason, Some(ReadOnlyReason::ForeignOrigin));
        assert!(!row.continuable && row.first_message.is_none() && row.model.is_none());
        assert!(matches!(
            caller.attach(attach(&dream)).await,
            Err(PortError::NotFound)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_connection_without_files_gets_no_files_version() -> TestResult {
        use harw_protocol::cloud_files_v2::{CLOUD_FILES_V2_FEATURE, SealedFileFrame};
        let fx = share_fixture(ShareMode::Read, 20)?;
        let caller = fx
            .host
            .connect(scoped(21, PermissionTier::Owner, &fx.tenant))?;
        let ack = caller
            .hello(HelloParams {
                client_label: "Files fixture".into(),
                wire_minor: harw_protocol::session_wire::SESSION_WIRE_MINOR,
                features: vec![
                    features::CLOUD_FILES_V1.into(),
                    CLOUD_FILES_V2_FEATURE.into(),
                ],
                requested_caps: Some(harw_protocol::ClientCaps::NONE),
            })
            .await?;
        assert!(ack.features.is_empty());
        let frame = SealedFileFrame::new(vec![1])?;
        assert!(caller.cloud_files_frame(frame).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn system_metadata_is_negotiated_redacted_and_profile_scoped() -> TestResult {
        use harw_protocol::session_wire::{SESSION_WIRE_MINOR, SessionRowPurpose};
        let fx = share_fixture(ShareMode::Read, 20)?;
        fx.add_row(ThreadOrigin::Cli, None, "Ledger")?;
        let internal = fx.add_row(
            ThreadOrigin::System(SystemSessionCategory::Ledger),
            None,
            "PRIVATE CONTEXT",
        )?;
        let hello = || HelloParams {
            client_label: "System metadata fixture".into(),
            wire_minor: SESSION_WIRE_MINOR,
            features: vec![
                features::PROJECTS.into(),
                features::SESSION_SYSTEM_ROWS_V1.into(),
            ],
            requested_caps: None,
        };
        let caller = fx
            .host
            .connect(scoped(22, PermissionTier::Observer, &fx.tenant))?;
        let ack = caller.hello(hello()).await?;
        assert!(
            ack.features
                .iter()
                .any(|name| name == features::SESSION_SYSTEM_ROWS_V1)
        );
        assert!(
            caller
                .page(PageParams::default())
                .await?
                .sessions
                .iter()
                .all(|row| row.purpose == SessionRowPurpose::Unknown)
        );
        let params = PageParams {
            include_system: true,
            ..PageParams::default()
        };
        let page = caller.page(params.clone()).await?;
        assert_eq!(page.sessions.len(), 1);
        let row = &page.sessions[0];
        assert_eq!(row.session_id, internal);
        assert_eq!(row.purpose, SessionRowPurpose::Ledger);
        assert_eq!(row.title.as_deref(), Some("Ledger"));
        assert!(row.first_message.is_none() && row.model.is_none() && !row.continuable);
        assert!(matches!(
            caller.attach(attach(&internal)).await,
            Err(PortError::NotFound)
        ));
        let invalid = caller
            .page(PageParams {
                include_dreams: true,
                ..params.clone()
            })
            .await;
        assert!(matches!(invalid, Err(PortError::Protocol(_))));

        let other = TenantId::try_from_str("other-profile")?;
        let foreign = fx
            .host
            .connect(scoped(23, PermissionTier::Observer, &other))?;
        let ack = foreign.hello(hello()).await?;
        assert!(
            !ack.features
                .iter()
                .any(|name| name == features::SESSION_SYSTEM_ROWS_V1)
        );
        assert!(matches!(
            foreign.page(params).await,
            Err(PortError::Denied(_))
        ));
        Ok(())
    }

    fn submit(session: &SessionId) -> SubmitParams {
        SubmitParams {
            files: Vec::new(),
            session_id: session.clone(),
            text: "weiter".into(),
            expect_head: Cursor {
                generation: 0,
                durable: 0,
                live: 0,
            },
            client_msg_id: "msg-1".into(),
            force: true,
            images: Vec::new(),
            rewind_before: None,
        }
    }

    /// Simulates a TUI process holding the lease: its own fd, locked, with
    /// holder JSON (flock is per open file description).
    fn hold_lease_as_tui(root: &Path, id: &SessionId) -> TestResult<std::fs::File> {
        let path = harw_session_store::lease_path(root, id)?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        fs4::FileExt::try_lock(&file).map_err(|_| "lease already locked")?;
        file.set_len(0)?;
        file.write_all(br#"{"holder":"tui","pid":4242,"since":"2026-11-22T10:00:00Z"}"#)?;
        file.sync_data()?;
        Ok(file)
    }

    /// Every file below `dir`, relative, sorted.
    fn files_below(dir: &Path) -> TestResult<Vec<PathBuf>> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(next) = stack.pop() {
            for entry in std::fs::read_dir(&next)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    stack.push(path);
                } else {
                    out.push(path.strip_prefix(dir)?.to_path_buf());
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// Frames already queued, without waiting for more.
    async fn drain(source: &mut Box<dyn FrameSource>) -> TestResult<Vec<SessionFrame>> {
        let mut frames = Vec::new();
        while let Ok(next) = tokio::time::timeout(Duration::from_millis(50), source.next()).await {
            match next? {
                Some(envelope) => frames.push(envelope.frame),
                None => break,
            }
        }
        Ok(frames)
    }

    #[tokio::test]
    async fn manual_cloud_work_lost_ack_resolves_same_blank_session_after_reconnect() -> TestResult
    {
        use harw_protocol::session_wire::{
            ManualCloudWorkCommandV1 as Command, ManualCloudWorkReplyV1 as Reply,
        };
        use harw_types::{
            ApprovalActor, AuthStrength, DeviceId, IngressSurface, NodeId, Principal,
            PrincipalKind, TrustZone,
        };
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let caller = |id, key| -> TestResult<ClientIdentity> {
            let mut identity = scoped(id, PermissionTier::Operator, &fx.tenant);
            let device = DeviceId::try_from_str("work-fixture-phone")?;
            identity.principal = Principal::trusted_ingress(
                PrincipalKind::Human,
                format!("device:{}", device.as_str()),
                IngressSurface::Web,
                PermissionTier::Operator,
            );
            identity.actor = ApprovalActor::Operator {
                id: format!("device:{}", device.as_str()),
            };
            identity.device = Some(device);
            identity.zone = TrustZone::Remote;
            identity.strength = AuthStrength::MutualTls;
            identity.authenticated_node = Some(NodeId::try_from_str("work-fixture-node")?);
            identity.authenticated_key_fingerprint = Some([key; 32]);
            Ok(identity)
        };
        let init = |label| HelloParams {
            client_label: label,
            wire_minor: harw_protocol::session_wire::SESSION_WIRE_MINOR,
            features: vec![features::MANUAL_CLOUD_WORK_V1.into()],
            requested_caps: None,
        };
        let command = Command::CreateEmpty {
            operation_id: "lost-ack-op".into(),
        };
        let remote = fx.host.connect(caller(1001, 1)?)?;
        let ack = remote.hello(init("first".into())).await?;
        assert!(
            ack.features
                .iter()
                .any(|feature| feature == features::MANUAL_CLOUD_WORK_V1)
        );
        let Reply::Created { session: original } =
            remote.manual_cloud_work(command.clone()).await?
        else {
            return Err("create failed".into());
        };
        drop(remote);
        let reconnect = fx.host.connect(caller(1002, 1)?)?;
        reconnect.hello(init("reconnect".into())).await?;
        let resolved = reconnect
            .manual_cloud_work(Command::Resolve {
                operation_id: "lost-ack-op".into(),
            })
            .await?;
        assert!(
            matches!(resolved, Reply::Created { session } if session.session_id == original.session_id)
        );
        assert!(
            matches!(reconnect.manual_cloud_work(command.clone()).await?, Reply::Created { session } if session.session_id == original.session_id)
        );
        let rotated = fx.host.connect(caller(1003, 2)?)?;
        rotated.hello(init("new key".into())).await?;
        assert!(matches!(
            rotated.manual_cloud_work(command).await,
            Err(PortError::Denied(_))
        ));
        assert_eq!(reconnect.list().await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn foreign_tenant_sees_no_profile_rows() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let foreign = TenantId::try_from_str("tenant-other")?;
        let legacy = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &foreign),
            2,
            false,
        )
        .await?;
        assert!(legacy.list().await?.is_empty());
        let modern = connect(
            &fx.host,
            scoped(2, PermissionTier::Operator, &foreign),
            3,
            true,
        )
        .await?;
        let projects = modern.projects(ProjectsParams::default()).await?;
        assert!(projects.projects.is_empty());
        assert_eq!(projects.share.mode, ShareMode::Off);
        assert!(
            modern
                .page(PageParams::default())
                .await?
                .sessions
                .is_empty()
        );
        assert!(matches!(
            modern.attach(attach(&id)).await,
            Err(PortError::NotFound)
        ));
        assert!(matches!(
            modern.adopt(id.clone()).await,
            Err(PortError::NotFound)
        ));

        // Control: the share tenant does see the row.
        let own = connect(
            &fx.host,
            scoped(3, PermissionTier::Operator, &fx.tenant),
            3,
            true,
        )
        .await?;
        let page = own.page(PageParams::default()).await?;
        assert_eq!(page.sessions.len(), 1);
        assert!(
            page.sessions[0].continuable,
            "{:?}",
            page.sessions[0].reason
        );
        Ok(())
    }

    #[tokio::test]
    async fn observer_attach_writes_no_record() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let observer = connect(
            &fx.host,
            scoped(1, PermissionTier::Observer, &fx.tenant),
            3,
            true,
        )
        .await?;
        let state_before = files_below(fx.state.path())?;
        let profile_before = files_below(fx.profile.path())?;

        let (ack, _stream) = observer.attach(attach(&id)).await?;
        assert_eq!(ack.session.session_id, id);
        observer
            .history(HistoryParams {
                session_id: id.clone(),
                before: ack.head,
                limit: 10,
            })
            .await?;
        observer.detach(id.clone()).await?;

        assert_eq!(files_below(fx.state.path())?, state_before);
        assert_eq!(files_below(fx.profile.path())?, profile_before);
        assert!(fx.host.inner.records.load(&id)?.is_none());
        // An observer cannot adopt.
        assert!(matches!(
            observer.adopt(id).await,
            Err(PortError::Denied(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn adopted_record_has_caller_creator_execution() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let identity = scoped(1, PermissionTier::Operator, &fx.tenant);
        let caller = connect(&fx.host, identity.clone(), 3, true).await?;
        let summary = caller.adopt(id.clone()).await?;
        assert_eq!(summary.session_id, id);
        assert_eq!(summary.tenant.as_ref(), Some(&fx.tenant));

        let record = fx.host.inner.records.load(&id)?.ok_or("record missing")?;
        assert_eq!(record.owner_principal, identity.principal.id());
        assert_eq!(record.title.as_deref(), Some("titel"));
        assert_eq!(record.workspace, None);
        let creator = record.creator_execution.ok_or("creator missing")?;
        assert_eq!(
            creator.binding,
            Some(crate::record::CreatorExecutionBinding::from_identity(
                &identity
            ))
        );
        assert_eq!(creator.approval_actor, identity.actor);
        assert_eq!(creator.maximum_tier, identity.principal.tier());
        Ok(())
    }

    #[tokio::test]
    async fn two_devices_adopt_one_record() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let first_identity = scoped(1, PermissionTier::Operator, &fx.tenant);
        let first = connect(&fx.host, first_identity.clone(), 3, true).await?;
        let second = connect(
            &fx.host,
            scoped(2, PermissionTier::Operator, &fx.tenant),
            3,
            true,
        )
        .await?;

        let a = first.adopt(id.clone()).await?;
        let b = second.adopt(id.clone()).await?;
        assert_eq!(a.session_id, b.session_id);
        let records: Vec<_> = fx
            .host
            .inner
            .records
            .list()?
            .into_iter()
            .filter(|record| record.session_id == id)
            .collect();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].owner_principal, first_identity.principal.id());

        // The losing side of a race gets the winner's record unchanged.
        let late = second.new_record(id.clone(), Some("anders"), None, Some(fx.tenant.clone()));
        match fx.host.inner.records.create_if_absent(&late)? {
            CreateOutcome::Existing(existing) => assert_eq!(*existing, records[0]),
            CreateOutcome::Created => return Err("second create must not win".into()),
        }
        Ok(())
    }

    #[tokio::test]
    async fn turn_with_held_lease_is_busy_with_reason() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let caller = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            3,
            true,
        )
        .await?;
        let _tui = hold_lease_as_tui(fx.profile.path(), &id)?;
        match caller.submit(submit(&id)).await {
            Err(PortError::Busy(reason)) => assert_eq!(reason, "Läuft gerade in der TUI"),
            other => return Err(format!("expected busy, got {other:?}").into()),
        }
        Ok(())
    }

    #[tokio::test]
    async fn old_client_gets_denied_instead_of_busy() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let caller = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            2,
            false,
        )
        .await?;
        let _tui = hold_lease_as_tui(fx.profile.path(), &id)?;
        match caller.submit(submit(&id)).await? {
            SubmitResult::Denied { reason } => assert_eq!(reason, "Läuft gerade in der TUI"),
            other => return Err(format!("expected denied, got {other:?}").into()),
        }
        Ok(())
    }

    #[tokio::test]
    async fn read_mode_submit_is_denied() -> TestResult {
        let fx = share_fixture(ShareMode::Read, 100)?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let caller = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            3,
            true,
        )
        .await?;
        match caller.submit(submit(&id)).await {
            Err(PortError::Denied(reason)) => assert_eq!(reason, DENIED_READ_ONLY),
            other => return Err(format!("expected denied, got {other:?}").into()),
        }
        assert!(fx.host.inner.records.load(&id)?.is_none());
        // Reading still works, and the row says why it is read-only.
        let page = caller.page(PageParams::default()).await?;
        assert_eq!(page.sessions[0].reason, Some(ReadOnlyReason::ShareReadOnly));
        caller.attach(attach(&id)).await?;
        Ok(())
    }

    #[tokio::test]
    async fn legacy_list_prefixes_project_and_respects_limit() -> TestResult {
        let fx = share_fixture(ShareMode::Read, 2)?;
        fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel eins")?;
        fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel zwei")?;
        fx.add_row(ThreadOrigin::Cli, None, "titel drei")?;
        let legacy = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            2,
            false,
        )
        .await?;
        let list = legacy.list().await?;
        let titles: Vec<_> = list.iter().filter_map(|s| s.title.as_deref()).collect();
        assert_eq!(titles, vec!["titel drei", "proj · titel zwei"]);
        assert!(list.iter().all(|s| s.tenant.as_ref() == Some(&fx.tenant)));

        // A `projects` client pages instead and gets no legacy rows.
        let modern = connect(
            &fx.host,
            scoped(2, PermissionTier::Operator, &fx.tenant),
            3,
            true,
        )
        .await?;
        assert!(modern.list().await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn projects_feature_only_from_minor_3() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        for (minor, granted) in [(2, false), (3, true)] {
            let connection =
                fx.host
                    .connect(scoped(minor, PermissionTier::Operator, &fx.tenant))?;
            let ack = connection
                .hello(HelloParams {
                    client_label: "test".into(),
                    wire_minor: minor,
                    features: vec![features::PROJECTS.to_owned()],
                    requested_caps: None,
                })
                .await?;
            assert_eq!(
                ack.features.iter().any(|f| f == features::PROJECTS),
                granted,
                "minor {minor}"
            );
            assert_eq!(connection.has_projects(), granted);
        }
        Ok(())
    }

    #[tokio::test]
    async fn holder_frame_only_to_projects_connections() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let modern = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            3,
            true,
        )
        .await?;
        let legacy = connect(
            &fx.host,
            scoped(2, PermissionTier::Operator, &fx.tenant),
            2,
            false,
        )
        .await?;
        let (_, mut modern_stream) = modern.attach(attach(&id)).await?;
        let (_, mut legacy_stream) = legacy.attach(attach(&id)).await?;
        drain(&mut modern_stream).await?;
        drain(&mut legacy_stream).await?;

        let tui = hold_lease_as_tui(fx.profile.path(), &id)?;
        fx.host.poll_profile_heads();
        let seen = drain(&mut modern_stream).await?;
        assert!(
            seen.iter().any(|frame| matches!(
                frame,
                SessionFrame::Holder { holder: Some(info), .. } if info.kind == WireHolderKind::Tui
            )),
            "{seen:?}"
        );
        let legacy_seen = drain(&mut legacy_stream).await?;
        assert!(
            !legacy_seen
                .iter()
                .any(|frame| matches!(frame, SessionFrame::Holder { .. })),
            "{legacy_seen:?}"
        );

        // Unchanged holder: no repeat. Released: `holder: None`.
        fx.host.poll_profile_heads();
        assert!(drain(&mut modern_stream).await?.is_empty());
        drop(tui);
        fx.host.poll_profile_heads();
        let freed = drain(&mut modern_stream).await?;
        assert!(
            freed
                .iter()
                .any(|frame| matches!(frame, SessionFrame::Holder { holder: None, .. })),
            "{freed:?}"
        );
        Ok(())
    }

    /// The `holder` frames a fresh attachment gets.
    async fn attached_holders(
        connection: &HostConnection,
        id: &SessionId,
    ) -> TestResult<Vec<Option<WireHolderKind>>> {
        let (_, mut stream) = connection.attach(attach(id)).await?;
        Ok(drain(&mut stream)
            .await?
            .into_iter()
            .filter_map(|frame| match frame {
                SessionFrame::Holder { holder, .. } => Some(holder.map(|info| info.kind)),
                _ => None,
            })
            .collect())
    }

    #[tokio::test]
    async fn attach_reports_a_free_session_only_to_projects_connections() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let modern = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            3,
            true,
        )
        .await?;
        let legacy = connect(
            &fx.host,
            scoped(2, PermissionTier::Operator, &fx.tenant),
            2,
            false,
        )
        .await?;
        assert_eq!(attached_holders(&modern, &id).await?, vec![None]);
        assert!(attached_holders(&legacy, &id).await?.is_empty());

        let tui = hold_lease_as_tui(fx.profile.path(), &id)?;
        assert_eq!(
            attached_holders(&modern, &id).await?,
            vec![Some(WireHolderKind::Tui)]
        );
        drop(tui);
        assert_eq!(attached_holders(&modern, &id).await?, vec![None]);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn attach_never_reports_an_unreadable_lease_as_free() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        // The lease is opened without following links, so the lookup fails.
        std::os::unix::fs::symlink(
            fx.profile.path().join("elsewhere"),
            harw_session_store::lease_path(fx.profile.path(), &id)?,
        )?;
        let modern = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            3,
            true,
        )
        .await?;
        assert!(attached_holders(&modern, &id).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn page_shows_a_turn_finished_on_the_wire_as_idle() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let caller = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            3,
            true,
        )
        .await?;
        let (_, _frames) = caller.attach(attach(&id)).await?;
        let slot = fx.host.inner.loaded_slot(&id).ok_or("slot missing")?;
        let turn_id = TurnId::new();
        {
            let mut state = slot.lock()?;
            state.set_state(HostedState::Running);
            state.open_turn(&id, &turn_id);
        }
        let page = caller.page(PageParams::default()).await?;
        assert_eq!(page.sessions[0].state, HostedState::Running);

        slot.lock()?.publish(
            &id,
            SessionFrame::Turn(TurnEvent::TurnCompleted {
                turn_id,
                usage: None,
            }),
        );
        let page = caller.page(PageParams::default()).await?;
        assert_eq!(page.sessions[0].state, HostedState::Idle);
        assert_eq!(slot.lock()?.record.state, HostedState::Running);
        Ok(())
    }

    fn submit_at(session: &SessionId, msg: &str, expect_head: Cursor) -> SubmitParams {
        SubmitParams {
            expect_head,
            client_msg_id: msg.into(),
            force: false,
            ..submit(session)
        }
    }

    /// Follow one turn to its settled head, as a client that knows neither
    /// `holder` nor `projects` does. Also returns the terminal frame's cursor.
    async fn settled_head(source: &mut Box<dyn FrameSource>) -> TestResult<(Cursor, Cursor)> {
        let mut terminal = None;
        for _ in 0..64 {
            let envelope = tokio::time::timeout(Duration::from_secs(5), source.next())
                .await??
                .ok_or("stream ended")?;
            match envelope.frame {
                SessionFrame::Turn(TurnEvent::TurnCompleted { .. }) => {
                    terminal = Some(envelope.cursor);
                }
                SessionFrame::Heartbeat => {
                    let terminal = terminal.ok_or("settled head before the terminal frame")?;
                    return Ok((terminal, envelope.cursor));
                }
                _ => {}
            }
        }
        Err("no settled head".into())
    }

    #[tokio::test]
    async fn legacy_client_learns_the_settled_head_and_real_changes_stay_stale() -> TestResult {
        let transcripts = Arc::new(MemoryTranscripts::new());
        let driver = Arc::new(WritingDriver {
            transcripts: Arc::clone(&transcripts),
        });
        let fx = share_fixture_with(ShareMode::Continue, 100, driver, Arc::clone(&transcripts))?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let legacy = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            2,
            false,
        )
        .await?;
        let (ack, mut frames) = legacy.attach(attach(&id)).await?;

        let first = legacy.submit(submit_at(&id, "m1", ack.head)).await?;
        assert!(matches!(first, SubmitResult::Accepted { .. }), "{first:?}");
        let (terminal, head) = settled_head(&mut frames).await?;
        assert!(head.is_durably_ahead_of(&terminal));
        assert_eq!(head.durable, transcripts.head(&id)?);

        // One Enter is enough for the follow-up.
        let second = legacy.submit(submit_at(&id, "m2", head)).await?;
        assert!(
            matches!(second, SubmitResult::Accepted { .. }),
            "{second:?}"
        );
        let (_, head) = settled_head(&mut frames).await?;

        // Another writer appends: the same client must still be refused.
        append_record(&transcripts, &id)?;
        let stale = legacy.submit(submit_at(&id, "m3", head)).await?;
        assert!(
            matches!(stale, SubmitResult::Stale { head: now } if now.is_durably_ahead_of(&head)),
            "{stale:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn settled_head_reaches_every_client_without_sharing() -> TestResult {
        // No sharing means no lease and so no `holder` frame for anyone.
        for (minor, projects) in [(2, false), (3, true)] {
            let state = tempfile::tempdir()?;
            let transcripts = Arc::new(MemoryTranscripts::new());
            let host = SessionHost::open(
                HostConfig::new(state.path().to_path_buf()),
                Arc::new(WritingDriver {
                    transcripts: Arc::clone(&transcripts),
                }),
                transcripts,
                Arc::new(MemoryApprovals::new()),
            )?;
            let caller = connect(
                &host,
                scoped(1, PermissionTier::Operator, &tenant()?),
                minor,
                projects,
            )
            .await?;
            let id = caller.create(CreateParams::default()).await?.session_id;
            let (ack, mut frames) = caller.attach(attach(&id)).await?;
            caller.submit(submit_at(&id, "m1", ack.head)).await?;
            let (_, head) = settled_head(&mut frames).await?;
            let next = caller.submit(submit_at(&id, "m2", head)).await?;
            assert!(
                matches!(next, SubmitResult::Accepted { .. }),
                "minor {minor}: {next:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_turn_without_the_lease_announces_no_settled_head() -> TestResult {
        let transcripts = Arc::new(MemoryTranscripts::new());
        let fx = share_fixture_with(
            ShareMode::Continue,
            100,
            Arc::new(QuietDriver),
            Arc::clone(&transcripts),
        )?;
        let id = fx.add_row(ThreadOrigin::Cli, Some("proj"), "titel")?;
        let legacy = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            2,
            false,
        )
        .await?;
        let (_, mut frames) = legacy.attach(attach(&id)).await?;
        drain(&mut frames).await?;

        // A queued turn failed to take the lease while the TUI was writing.
        append_record(&transcripts, &id)?;
        let slot = fx.host.inner.loaded_slot(&id).ok_or("slot missing")?;
        super::settle(
            &fx.host.inner,
            &slot,
            &TurnOutcome::Failed("lease held elsewhere".into()),
        );
        let seen = drain(&mut frames).await?;
        assert!(
            !seen
                .iter()
                .any(|frame| matches!(frame, SessionFrame::Heartbeat)),
            "{seen:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn web_origin_row_is_not_continuable() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let id = fx.add_row(ThreadOrigin::Web, None, "aus dem web")?;
        let caller = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            3,
            true,
        )
        .await?;
        let page = caller.page(PageParams::default()).await?;
        let row = page.sessions.first().ok_or("row missing")?;
        assert!(!row.continuable);
        assert_eq!(row.reason, Some(ReadOnlyReason::ForeignOrigin));
        assert!(matches!(
            caller.adopt(id.clone()).await,
            Err(PortError::Denied(_))
        ));
        assert!(fx.host.inner.records.load(&id)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn create_in_unknown_key_is_denied() -> TestResult {
        let fx = share_fixture(ShareMode::Continue, 100)?;
        let caller = connect(
            &fx.host,
            scoped(1, PermissionTier::Operator, &fx.tenant),
            3,
            true,
        )
        .await?;
        let before = files_below(fx.state.path())?;
        match caller
            .create_in(CreateInParams {
                project_key: "nirgends-0123456789ab".into(),
                title: None,
            })
            .await
        {
            Err(PortError::Denied(reason)) => assert_eq!(reason, super::DENIED_UNKNOWN_PROJECT),
            other => return Err(format!("expected denied, got {other:?}").into()),
        }
        assert_eq!(files_below(fx.state.path())?, before);
        assert!(files_below(fx.profile.path())?.is_empty());
        Ok(())
    }

    /// What a turn of [`FolderDriver`] does.
    #[derive(Clone, Copy, Debug)]
    enum Leg {
        Complete,
        /// Runs until released, also after a cancellation.
        Hold,
        /// Parks on an approval.
        Park,
    }

    /// Records what the host does with the core of a session: which cores it
    /// drops, and which metadata a new one finds when it is built.
    struct FolderDriver {
        approvals: Arc<MemoryApprovals>,
        leg: Leg,
        release: tokio::sync::Notify,
        /// Journal root. Unset, the driver offers no binding, like the default.
        root: OnceLock<PathBuf>,
        built: Mutex<Vec<Option<SessionMeta>>>,
        forgotten: Mutex<Vec<SessionId>>,
        /// Answer about the driver's own records. Unset, it cannot tell.
        own: Mutex<Option<Option<u64>>>,
        /// Child agents run.
        running: AtomicBool,
        /// Picture store. Unset, the driver offers none, like the default.
        media: OnceLock<harw_media::MediaStore>,
    }

    impl TurnDriver for FolderDriver {
        fn archive_media_store(&self) -> Option<&harw_media::MediaStore> {
            self.media.get()
        }

        fn own_head_since(&self, _: &SessionId, _: u64) -> Result<Option<u64>, HostError> {
            self.own
                .lock()
                .map_err(|_| HostError::Driver("poisoned".into()))?
                .ok_or_else(|| HostError::Storage("scripted failure".into()))
        }

        fn has_running_agents(&self, _: &SessionId) -> bool {
            self.running.load(Ordering::SeqCst)
        }

        fn archive_journal_binding(
            &self,
            _: &SessionId,
        ) -> Result<ArchiveJournalBinding, HostError> {
            let root = self
                .root
                .get()
                .ok_or(HostError::NotImplemented("archive journal binding"))?;
            Ok(ArchiveJournalBinding {
                root: root.clone(),
                thread: ThreadRef::from_str("root"),
            })
        }

        fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn forget_session(&self, id: &SessionId) -> Result<(), HostError> {
            self.forgotten
                .lock()
                .map_err(|_| HostError::Driver("poisoned".into()))?
                .push(id.clone());
            Ok(())
        }

        fn create_session(&self, id: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            let found = match self.root.get() {
                Some(root) => meta::load(root, id).map_err(HostError::from),
                None => Ok(None),
            };
            Box::pin(async move {
                self.built
                    .lock()
                    .map_err(|_| HostError::Driver("poisoned".into()))?
                    .push(found?);
                Ok(())
            })
        }

        fn run_turn(
            &self,
            input: TurnInput,
            _: CancelSignal,
            sink: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async move {
                match self.leg {
                    Leg::Complete => Ok(TurnOutcome::Completed),
                    Leg::Hold => {
                        self.release.notified().await;
                        Ok(TurnOutcome::Completed)
                    }
                    Leg::Park => {
                        let now = jiff::Timestamp::now();
                        let request = ApprovalRequest {
                            id: ApprovalId::new(),
                            work_id: WorkId::new(),
                            kind: ApprovalKind::Exec {
                                turn_id: TurnId::new(),
                                command: vec!["true".into()],
                                cwd: "/".into(),
                                reasoning: None,
                            },
                            summary: "run true".into(),
                            risk: RiskLevel::Low,
                            requested_at: now,
                            timeout_at: ApprovalRequest::default_timeout_at(now),
                            decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
                        };
                        self.approvals.issue(&input.session_id, request.clone())?;
                        sink.emit(DriverEvent::ApprovalRequested(request));
                        Ok(TurnOutcome::AwaitingApproval)
                    }
                }
            })
        }

        fn resume_after_approval(
            &self,
            _: &SessionId,
            _: CancelSignal,
            _: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async { Ok(TurnOutcome::Completed) })
        }

        fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn model_name(&self, _: &SessionId) -> Option<String> {
            None
        }
    }

    /// Sessions with real folders and metadata, and one operator.
    struct Folders {
        fx: Share,
        driver: Arc<FolderDriver>,
        transcripts: Arc<MemoryTranscripts>,
        caller: Arc<HostConnection>,
    }

    impl Folders {
        async fn open(leg: Leg) -> TestResult<Self> {
            let approvals = Arc::new(MemoryApprovals::new());
            let driver = Arc::new(FolderDriver {
                approvals: Arc::clone(&approvals),
                leg,
                release: tokio::sync::Notify::new(),
                root: OnceLock::new(),
                built: Mutex::new(Vec::new()),
                forgotten: Mutex::new(Vec::new()),
                own: Mutex::new(None),
                running: AtomicBool::new(false),
                media: OnceLock::new(),
            });
            let transcripts = Arc::new(MemoryTranscripts::new());
            let fx = share_fixture_over(
                ShareMode::Continue,
                100,
                Arc::clone(&driver) as Arc<dyn TurnDriver>,
                Arc::clone(&transcripts),
                approvals,
            )?;
            let caller = connect(
                &fx.host,
                scoped(1, PermissionTier::Operator, &fx.tenant),
                3,
                true,
            )
            .await?;
            caller
                .existing_project_assignment
                .store(true, Ordering::SeqCst);
            Ok(Self {
                fx,
                driver,
                transcripts,
                caller: Arc::new(caller),
            })
        }

        fn root(&self) -> &Path {
            self.fx.profile.path()
        }

        /// Let the driver write into the profile store.
        fn bind_journal(&self) -> TestResult {
            self.driver
                .root
                .set(self.root().to_path_buf())
                .map_err(|_| "journal root already set".into())
        }

        fn folder(&self, name: &str) -> TestResult<PathBuf> {
            let folder = self.fx.state.path().join(name);
            std::fs::create_dir_all(&folder)?;
            Ok(std::fs::canonicalize(folder)?)
        }

        /// The folder the index admits for `id`.
        fn admit_folder(&self, id: &SessionId, folder: Option<&Path>) -> TestResult {
            let mut workdirs = self.fx.index.workdirs.lock().map_err(|_| "poisoned")?;
            match folder {
                Some(folder) => workdirs.insert(id.clone(), folder.to_path_buf()),
                None => workdirs.remove(id),
            };
            Ok(())
        }

        /// A visible session in `project` (folder and key) with `cwd`.
        fn session_in(&self, cwd: &Path, project: Option<(&Path, &str)>) -> TestResult<SessionId> {
            let id = self.fx.add_row(ThreadOrigin::Cli, None, "titel")?;
            meta::set_project(
                self.root(),
                &id,
                Some(cwd),
                project.map(|(root, _)| root),
                project.map(|(_, key)| key),
            )?;
            self.admit_folder(&id, Some(project.map_or(cwd, |(root, _)| root)))?;
            Ok(id)
        }

        /// The index offers `root` as project `key`.
        fn offer(&self, key: &str, root: &Path) -> TestResult {
            self.fx
                .index
                .projects
                .lock()
                .map_err(|_| "poisoned")?
                .insert(
                    key.to_owned(),
                    ResolvedProject {
                        project_key: key.to_owned(),
                        project_root: root.to_path_buf(),
                        label: key.to_owned(),
                    },
                );
            Ok(())
        }

        /// Change the project on a thread of its own: a self-deadlock then
        /// fails the test instead of hanging it.
        fn change(
            &self,
            id: &SessionId,
            key: &str,
            existing: bool,
        ) -> TestResult<Result<(), PortError>> {
            let params = SetProjectParams {
                session_id: id.clone(),
                project_key: key.to_owned(),
            };
            let caller = Arc::clone(&self.caller);
            let (done, changed) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let result = if existing {
                    caller.set_existing_project_sync(&params)
                } else {
                    caller.set_project_sync(&params).map(drop)
                };
                drop(caller);
                let _ = done.send(result.map_err(PortError::from));
            });
            changed
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| "the project change never returned".into())
        }

        fn slot(&self, id: &SessionId) -> TestResult<Arc<Slot>> {
            Ok(self.fx.host.inner.loaded_slot(id).ok_or("slot missing")?)
        }

        /// A chat after one turn, and the head its client saw then.
        async fn settled_chat(&self) -> TestResult<(SessionId, Cursor)> {
            let folder = self.folder("project")?;
            let id = self.session_in(&folder, Some((&folder, "key")))?;
            self.caller.submit(submit(&id)).await?;
            self.settled(&id).await?;
            let head = self.slot(&id)?.lock()?.head_cursor();
            assert!(self.forgotten()?.is_empty());
            Ok((id, head))
        }

        async fn settled(&self, id: &SessionId) -> TestResult {
            self.until(id, |state| {
                state.lease.is_none() && !state.arbiter.is_running() && state.arbiter.depth() == 0
            })
            .await
        }

        /// `count` records appear after the last turn, and the driver says
        /// about its own ones what `own` says.
        fn grow(&self, id: &SessionId, count: u64, own: Option<Option<u64>>) -> TestResult {
            for _ in 0..count {
                append_record(&self.transcripts, id)?;
            }
            *self.driver.own.lock().map_err(|_| "poisoned")? = own;
            Ok(())
        }

        async fn until(&self, id: &SessionId, reached: impl Fn(&SlotState) -> bool) -> TestResult {
            let slot = self.slot(id)?;
            for _ in 0..200 {
                if reached(&*slot.lock()?) {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err("the session never got there".into())
        }

        /// Whether another writer can take the session now.
        fn is_free(&self, id: &SessionId) -> bool {
            hold_lease_as_tui(self.root(), id).is_ok()
        }

        fn stored(&self, id: &SessionId) -> TestResult<SessionMeta> {
            Ok(meta::load(self.root(), id)?.ok_or("metadata missing")?)
        }

        fn forgotten(&self) -> TestResult<Vec<SessionId>> {
            Ok(self
                .driver
                .forgotten
                .lock()
                .map_err(|_| "poisoned")?
                .clone())
        }

        fn built(&self) -> TestResult<Vec<Option<SessionMeta>>> {
            Ok(self.driver.built.lock().map_err(|_| "poisoned")?.clone())
        }

        async fn row(&self, id: &SessionId) -> TestResult<SessionRow> {
            Ok(self
                .caller
                .page(PageParams::default())
                .await?
                .sessions
                .into_iter()
                .find(|row| &row.session_id == id)
                .ok_or("row missing")?)
        }

        /// Fork `source` without a displayed selection.
        async fn fork(&self, source: &SessionId) -> TestResult<String> {
            match self.caller.create(fork_of(source)).await {
                Err(PortError::Denied(reason)) => Ok(reason),
                other => Err(format!("expected a refusal, got {other:?}").into()),
            }
        }
    }

    fn fork_of(source: &SessionId) -> CreateParams {
        CreateParams {
            fork_from: Some(ForkFrom {
                session_id: source.clone(),
                before_item: "item-1".into(),
                displayed: None,
            }),
            ..CreateParams::default()
        }
    }

    /// Answer of a fork whose source has no write in this process. The driver
    /// has none, so every admitted plain fork ends here, after the new core
    /// was built.
    const NOTHING_TO_FORK: &str = "fork source has no verified completed write in this host";

    #[tokio::test]
    async fn a_project_change_drops_the_idle_core_and_leaves_the_session_free() -> TestResult {
        for existing in [false, true] {
            let t = Folders::open(Leg::Complete).await?;
            let (old, new) = (t.folder("old")?, t.folder("new")?);
            t.offer("new-key", &new)?;
            let id = t.session_in(&old, Some((&old, "old-key")))?;
            t.caller.adopt(id.clone()).await?;
            t.slot(&id)?.lock()?.driver_head = Some(0);

            t.change(&id, "new-key", existing)??;
            let stored = t.stored(&id)?;
            assert_eq!(stored.cwd.as_deref(), Some(new.as_path()));
            assert_eq!(stored.project_root.as_deref(), Some(new.as_path()));
            assert_eq!(stored.project_key.as_deref(), Some("new-key"));
            assert_eq!(t.forgotten()?, [id.clone()]);
            assert_eq!(t.slot(&id)?.lock()?.driver_head, None);
            assert!(t.is_free(&id));
        }
        Ok(())
    }

    #[tokio::test]
    async fn records_about_running_agents_keep_the_core_and_the_clients_head() -> TestResult {
        let t = Folders::open(Leg::Complete).await?;
        let (id, settled) = t.settled_chat().await?;
        t.driver.running.store(true, Ordering::SeqCst);

        // An exact edit is bound to the exact head and stays refused.
        t.grow(&id, 2, Some(Some(2)))?;
        t.caller.exact_rewind.store(true, Ordering::SeqCst);
        let edit = SubmitParams {
            rewind_before: Some("item-1".into()),
            ..submit_at(&id, "edit", settled)
        };
        let refused = t.caller.submit(edit).await?;
        assert!(
            matches!(refused, SubmitResult::Stale { head } if head.durable == 2),
            "{refused:?}"
        );
        assert!(t.is_free(&id));

        // The refused edit moved the head already; one more record follows.
        t.grow(&id, 1, Some(Some(3)))?;
        let next = t.caller.submit(submit_at(&id, "m2", settled)).await?;
        assert!(matches!(next, SubmitResult::Accepted { .. }), "{next:?}");
        t.settled(&id).await?;
        assert!(t.forgotten()?.is_empty());
        assert_eq!(t.slot(&id)?.lock()?.driver_head, Some(3));

        // A client that saw the newer records is as welcome.
        t.grow(&id, 1, Some(Some(4)))?;
        let newer = Cursor {
            durable: 4,
            ..settled
        };
        let next = t.caller.submit(submit_at(&id, "m3", newer)).await?;
        assert!(matches!(next, SubmitResult::Accepted { .. }), "{next:?}");
        t.settled(&id).await?;
        assert!(t.forgotten()?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_change_that_may_be_foreign_drops_the_core_and_is_stale() -> TestResult {
        // No proof, a failed question, a head below the file's.
        for own in [Some(None), None, Some(Some(1))] {
            let t = Folders::open(Leg::Complete).await?;
            let (id, settled) = t.settled_chat().await?;
            t.driver.running.store(true, Ordering::SeqCst);
            t.grow(&id, 2, own)?;
            let stale = t.caller.submit(submit_at(&id, "m2", settled)).await?;
            assert!(
                matches!(stale, SubmitResult::Stale { head } if head.durable == 2),
                "{own:?}: {stale:?}"
            );
            assert_eq!(t.forgotten()?, [id.clone()], "{own:?}");
            assert_eq!(t.slot(&id)?.lock()?.driver_head, None, "{own:?}");
            assert!(t.is_free(&id));
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_own_advance_ends_with_the_next_other_record() -> TestResult {
        let t = Folders::open(Leg::Complete).await?;
        let (id, settled) = t.settled_chat().await?;
        t.grow(&id, 1, Some(Some(1)))?;
        let next = t.caller.submit(submit_at(&id, "m2", settled)).await?;
        assert!(matches!(next, SubmitResult::Accepted { .. }), "{next:?}");
        t.settled(&id).await?;

        t.grow(&id, 1, Some(None))?;
        let stale = t.caller.submit(submit_at(&id, "m3", settled)).await?;
        assert!(matches!(stale, SubmitResult::Stale { .. }), "{stale:?}");
        assert_eq!(t.forgotten()?, [id]);
        Ok(())
    }

    #[tokio::test]
    async fn an_outdated_core_is_dropped_once_its_agents_ended() -> TestResult {
        let t = Folders::open(Leg::Complete).await?;
        let (id, settled) = t.settled_chat().await?;
        t.driver.running.store(true, Ordering::SeqCst);
        t.slot(&id)?.lock()?.core_outdated = true;
        t.caller.submit(submit_at(&id, "m2", settled)).await?;
        t.settled(&id).await?;
        assert!(t.forgotten()?.is_empty(), "its agents still run");
        assert!(t.slot(&id)?.lock()?.core_outdated);

        t.driver.running.store(false, Ordering::SeqCst);
        // Their last records do not make the client stale.
        t.grow(&id, 1, Some(Some(1)))?;
        for msg in ["m3", "m4"] {
            let next = t.caller.submit(submit_at(&id, msg, settled)).await?;
            assert!(matches!(next, SubmitResult::Accepted { .. }), "{next:?}");
            t.settled(&id).await?;
            assert_eq!(t.forgotten()?, [id.clone()], "{msg}");
            assert!(!t.slot(&id)?.lock()?.core_outdated);
        }
        Ok(())
    }

    #[tokio::test]
    async fn running_agents_keep_the_project_until_they_ended() -> TestResult {
        let t = Folders::open(Leg::Complete).await?;
        let (old, new) = (t.folder("old")?, t.folder("new")?);
        t.offer("new-key", &new)?;
        let id = t.session_in(&old, Some((&old, "old-key")))?;
        t.caller.adopt(id.clone()).await?;
        t.driver.running.store(true, Ordering::SeqCst);
        let sidecar = meta::meta_path(t.root(), &id);
        let before = std::fs::read(&sidecar)?;
        for (key, existing) in [
            ("new-key", false),
            (NO_PROJECT_KEY, false),
            ("new-key", true),
        ] {
            let changed = t.change(&id, key, existing)?;
            assert!(
                matches!(changed, Err(PortError::Busy(_))),
                "{key:?} {existing}: {changed:?}"
            );
        }
        assert_eq!(std::fs::read(&sidecar)?, before);
        assert!(t.forgotten()?.is_empty());
        assert!(t.is_free(&id));

        t.driver.running.store(false, Ordering::SeqCst);
        t.slot(&id)?.lock()?.core_outdated = true;
        t.change(&id, "new-key", false)??;
        assert_eq!(t.stored(&id)?.project_key.as_deref(), Some("new-key"));
        assert_eq!(t.forgotten()?, [id.clone()]);
        assert!(!t.slot(&id)?.lock()?.core_outdated);
        Ok(())
    }

    #[derive(Clone, Copy, Debug)]
    enum InUse {
        Running,
        Queued,
        Parked,
        HeldByTui,
    }

    #[tokio::test]
    async fn a_session_in_use_keeps_its_project() -> TestResult {
        for use_of in [
            InUse::Running,
            InUse::Queued,
            InUse::Parked,
            InUse::HeldByTui,
        ] {
            let t = Folders::open(match use_of {
                InUse::Running => Leg::Hold,
                InUse::Parked => Leg::Park,
                InUse::Queued | InUse::HeldByTui => Leg::Complete,
            })
            .await?;
            let (old, new) = (t.folder("old")?, t.folder("new")?);
            t.offer("new-key", &new)?;
            let id = t.session_in(&old, Some((&old, "old-key")))?;
            t.caller.adopt(id.clone()).await?;
            let mut tui = None;
            match use_of {
                InUse::Running => {
                    t.caller.submit(submit(&id)).await?;
                    t.until(&id, |state| state.cancel.is_some()).await?;
                }
                InUse::Parked => {
                    t.caller.submit(submit(&id)).await?;
                    t.until(&id, |state| state.parked).await?;
                }
                // Accepted, but no pump has taken it yet.
                InUse::Queued => {
                    let (result, _) = t.caller.submit_sync(submit(&id))?;
                    assert!(matches!(result, SubmitResult::Accepted { .. }));
                }
                InUse::HeldByTui => tui = Some(hold_lease_as_tui(t.root(), &id)?),
            }
            let sidecar = meta::meta_path(t.root(), &id);
            let before = std::fs::read(&sidecar)?;
            for (key, existing) in [
                ("new-key", false),
                (NO_PROJECT_KEY, false),
                ("new-key", true),
            ] {
                let changed = t.change(&id, key, existing)?;
                assert!(
                    matches!(changed, Err(PortError::Busy(_))),
                    "{use_of:?} {key:?} {existing}: {changed:?}"
                );
            }
            assert_eq!(std::fs::read(&sidecar)?, before, "{use_of:?}");
            assert!(t.forgotten()?.is_empty(), "{use_of:?}");
            drop(tui);
        }
        Ok(())
    }

    #[tokio::test]
    async fn no_project_keeps_only_a_folder_this_host_admits() -> TestResult {
        for (hosted, admitted) in [(true, false), (true, true), (false, false)] {
            let t = Folders::open(Leg::Complete).await?;
            let old = t.folder("old")?;
            let id = t.session_in(&old, Some((&old, "old-key")))?;
            if hosted {
                t.caller.adopt(id.clone()).await?;
            }
            if !admitted {
                t.admit_folder(&id, None)?;
            }
            t.change(&id, NO_PROJECT_KEY, false)??;
            let stored = t.stored(&id)?;
            assert_eq!(stored.project_root, None);
            assert_eq!(stored.project_key, None);
            // An unhosted session loses nothing: it cannot run here anyway.
            let kept = admitted || !hosted;
            assert_eq!(stored.cwd, kept.then_some(old), "{hosted} {admitted}");
            assert_eq!(t.forgotten()?.len(), usize::from(hosted));
            assert_eq!(t.row(&id).await?.continuable, hosted);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_fork_knows_the_folder_of_its_source_before_its_core_is_built() -> TestResult {
        let t = Folders::open(Leg::Complete).await?;
        t.bind_journal()?;
        let project = t.folder("project")?;
        let sub = t.folder("project/sub")?;
        let elsewhere = t.folder("elsewhere")?;

        let inside = t.session_in(&sub, Some((&project, "key")))?;
        assert_eq!(t.fork(&inside).await?, NOTHING_TO_FORK);
        // A working directory outside the project is not taken over.
        let outside = t.session_in(&elsewhere, Some((&project, "key")))?;
        assert_eq!(t.fork(&outside).await?, NOTHING_TO_FORK);
        let bare = t.session_in(&sub, None)?;
        assert_eq!(t.fork(&bare).await?, NOTHING_TO_FORK);

        // The displayed fork prepares the same folder and writes it as early.
        let share = t.caller.profile_target(&bare)?;
        let folder = t.caller.fork_folder(share, t.root(), &bare)?;
        let prepared = (Vec::new(), folder, std::fs::canonicalize(t.root())?);
        let displayed = t
            .caller
            .create_prepared(fork_of(&bare), SessionId::new(), Some(prepared))
            .await;
        assert!(displayed.is_err(), "the fixture selects no displayed rows");

        let built = t.built()?;
        let found: Vec<_> = built
            .iter()
            .flatten()
            .map(|meta| {
                (
                    meta.cwd.as_deref(),
                    meta.project_root.as_deref(),
                    meta.project_key.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                (Some(&*sub), Some(&*project), Some("key")),
                (Some(&*project), Some(&*project), Some("key")),
                (Some(&*sub), None, None),
                (Some(&*sub), None, None),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_fork_never_leaves_an_unusable_source_folder_unnoticed() -> TestResult {
        let t = Folders::open(Leg::Complete).await?;
        t.bind_journal()?;
        let project = t.folder("project")?;
        let deleted = t.session_in(&project, Some((&project, "key")))?;
        t.admit_folder(&deleted, None)?;
        assert_eq!(t.fork(&deleted).await?, super::DENIED_FORK_FOLDER_MISSING);

        let corrupt = t.session_in(&project, Some((&project, "key")))?;
        let sidecar = meta::meta_path(t.root(), &corrupt);
        std::fs::write(&sidecar, b"{ not json")?;
        assert_eq!(t.fork(&corrupt).await?, super::DENIED_FORK_PROJECT_UNKNOWN);
        assert_eq!(std::fs::read(&sidecar)?, b"{ not json");

        let moved = t.session_in(&project, Some((&project, "key")))?;
        t.admit_folder(&moved, Some(&t.folder("other")?))?;
        assert_eq!(t.fork(&moved).await?, super::DENIED_FORK_PROJECT_UNVERIFIED);
        assert!(
            t.built()?.is_empty(),
            "no core was built for a refused fork"
        );

        // The new session would be written to another store.
        let t = Folders::open(Leg::Complete).await?;
        let project = t.folder("project")?;
        t.driver
            .root
            .set(project.clone())
            .map_err(|_| "journal root already set")?;
        let source = t.session_in(&project, Some((&project, "key")))?;
        assert_eq!(t.fork(&source).await?, super::DENIED_FORK_FOREIGN_STORE);
        assert!(t.built()?.is_empty());
        // The same for a displayed fork, before anything is written.
        let new = SessionId::new();
        let prepared = (Vec::new(), None, std::fs::canonicalize(t.root())?);
        let displayed = t
            .caller
            .create_prepared(fork_of(&source), new.clone(), Some(prepared))
            .await;
        assert!(matches!(
            displayed,
            Err(HostError::Denied(reason)) if reason == super::DENIED_FORK_FOREIGN_STORE
        ));
        assert!(!meta::meta_path(t.root(), &new).exists());
        assert!(t.built()?.is_empty());

        // Without a folder the driver needs no journal binding, as before.
        let t = Folders::open(Leg::Complete).await?;
        let plain = t.fx.add_row(ThreadOrigin::Cli, None, "titel")?;
        assert_eq!(t.fork(&plain).await?, NOTHING_TO_FORK);
        assert_eq!(t.built()?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_displayed_fork_keeps_more_than_128_pictures_but_no_missing_one() -> TestResult {
        use harw_protocol::MediaRef;
        use harw_protocol::items::{ContentPart, TurnItem, UserMessageItem};
        use harw_protocol::session_wire::{
            DisplayedForkRoleV1, DisplayedForkRowV1, DisplayedForkV1, displayed_fork_body_v1,
        };
        use harw_types::{ContentDigest, ItemId};

        let t = Folders::open(Leg::Complete).await?;
        t.bind_journal()?;
        let store = harw_media::MediaStore::open_with(
            t.fx.state.path().join("media"),
            harw_media::MediaLimits::default(),
        )?;
        // Distinct one-pixel images, told apart by one palette byte.
        let mut gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\x21\xf9\x04\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x01\x44\x00\x3b".to_vec();
        let mut stored = Vec::new();
        for n in 0..150_u8 {
            gif[13] = n;
            stored.push(store.put(&gif)?);
        }
        let distinct: std::collections::HashSet<_> = stored.iter().collect();
        assert_eq!(distinct.len(), 150);
        let mut with_missing = stored.clone();
        with_missing.push(MediaRef::new(
            ContentDigest::of(b"missing"),
            stored[0].format(),
            1,
            1,
            1,
        )?);
        t.driver
            .media
            .set(store)
            .map_err(|_| "media store already set")?;

        for (pictures, accepted) in [(stored, true), (with_missing, false)] {
            let id = t.fx.add_row(ThreadOrigin::Cli, None, "titel")?;
            let item_id = ItemId::new();
            let mut text = String::from("many pictures");
            let mut content = vec![ContentPart::Text { text: text.clone() }];
            for media in &pictures {
                text.push_str("\n[image]");
                content.push(ContentPart::Media {
                    media: media.clone(),
                    detail: None,
                });
            }
            let item = TurnItem::UserMessage(UserMessageItem {
                files: Vec::new(),
                file_context: String::new(),
                id: item_id.clone(),
                content,
            });
            let record = TranscriptRecord::new(
                id.clone(),
                ThreadRef::from_str("root"),
                0,
                jiff::Timestamp::now(),
                RecordKind::Item,
                serde_json::to_value(&item)?,
            );
            // The fork reads the journal, the host takes its head from memory.
            harw_session_store::TranscriptStore::new(t.root()).append(&record)?;
            t.transcripts.append(record);

            // The fork needs an open attachment.
            let (ack, _frames) = t.caller.attach(attach(&id)).await?;
            let body = displayed_fork_body_v1(&text, &pictures)?;
            let fork = ForkFrom {
                session_id: id,
                before_item: item_id.as_str().to_owned(),
                displayed: Some(DisplayedForkV1 {
                    head: ack.head,
                    rows: vec![DisplayedForkRowV1 {
                        item_id: item_id.as_str().to_owned(),
                        role: DisplayedForkRoleV1::User,
                        body_digest: *ContentDigest::of(&body).as_bytes(),
                    }],
                    durable_receipt: true,
                }),
            };
            match t.caller.prepare_displayed_fork(&fork).await {
                Ok((items, folder, _)) => {
                    assert!(accepted, "a fork with a missing picture was accepted");
                    assert!(folder.is_none());
                    let [TurnItem::UserMessage(message)] = items.as_slice() else {
                        return Err("expected exactly one user message".into());
                    };
                    let kept: Vec<_> = message
                        .content
                        .iter()
                        .filter_map(|part| match part {
                            ContentPart::Media { media, .. } => Some(media.clone()),
                            _ => None,
                        })
                        .collect();
                    assert_eq!(kept, pictures);
                }
                Err(HostError::Denied(reason)) => {
                    assert!(!accepted, "{reason}");
                    assert!(
                        reason.contains("missing or exceeds the fork limit"),
                        "{reason}"
                    );
                }
                Err(other) => return Err(other.into()),
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn closing_a_parked_session_frees_it_and_keeps_the_approval() -> TestResult {
        let t = Folders::open(Leg::Park).await?;
        let folder = t.folder("project")?;
        let id = t.session_in(&folder, None)?;
        t.caller.submit(submit(&id)).await?;
        t.until(&id, |state| state.parked).await?;
        assert!(!t.is_free(&id), "the lease stays through the pause");

        t.caller.close(id.clone()).await?;
        assert!(t.is_free(&id));
        let pending = t.fx.host.inner.approvals.pending(&id)?;
        let [request] = pending.as_slice() else {
            return Err(format!("expected one pending approval, got {pending:?}").into());
        };
        let answer = t
            .caller
            .respond(ApprovalRespondParams {
                request_id: request.id.clone(),
                decision: ReviewDecision::Approved,
                reason: None,
            })
            .await?;
        assert_eq!(answer, RespondResult::Expired);
        assert_eq!(t.fx.host.inner.approvals.pending(&id)?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn closing_frees_the_session_once_no_leg_runs() -> TestResult {
        let t = Folders::open(Leg::Hold).await?;
        let folder = t.folder("project")?;

        // Accepted, but closed before a pump took it.
        let waiting = t.session_in(&folder, None)?;
        t.caller.adopt(waiting.clone()).await?;
        let (_, run) = t.caller.submit_sync(submit(&waiting))?;
        assert!(run.is_some() && !t.is_free(&waiting));
        t.caller.close(waiting.clone()).await?;
        assert!(t.is_free(&waiting));

        // The running leg may still write, so it keeps the lease to its end.
        let running = t.session_in(&folder, None)?;
        t.caller.submit(submit(&running)).await?;
        t.until(&running, |state| state.cancel.is_some()).await?;
        t.caller.close(running.clone()).await?;
        assert!(!t.is_free(&running));
        t.driver.release.notify_one();
        t.until(&running, |state| state.lease.is_none()).await?;
        assert!(t.is_free(&running));
        assert_eq!(t.slot(&running)?.lock()?.record.state, HostedState::Closed);
        Ok(())
    }

    #[tokio::test]
    async fn a_hosted_row_says_when_its_folder_is_lost() -> TestResult {
        let t = Folders::open(Leg::Complete).await?;
        let project = t.folder("project")?;
        let gone = t.folder("gone")?;
        let healthy = t.session_in(&project, Some((&project, "key")))?;
        let deleted = t.session_in(&gone, Some((&gone, "gone-key")))?;
        let corrupt = t.session_in(&project, Some((&project, "key")))?;
        let unnamed = t.fx.add_row(ThreadOrigin::Cli, None, "titel")?;
        for id in [&healthy, &deleted, &corrupt, &unnamed] {
            t.caller.adopt(id.clone()).await?;
        }
        std::fs::remove_dir(&gone)?;
        std::fs::write(meta::meta_path(t.root(), &corrupt), b"{ not json")?;
        // The index knows no folder for a session that never named one.
        t.admit_folder(&unnamed, None)?;

        for (id, reason) in [
            (&healthy, None),
            (&deleted, Some(ReadOnlyReason::NoWorkdir)),
            (&corrupt, Some(ReadOnlyReason::NoWorkdir)),
            (&unnamed, None),
        ] {
            let row = t.row(id).await?;
            assert_eq!(row.reason, reason);
            assert_eq!(row.continuable, reason.is_none());
        }
        Ok(())
    }
}
