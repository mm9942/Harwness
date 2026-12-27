use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak, mpsc};
use std::time::Duration;

use harw_mobile_core::ApprovalRequestIdentity;
use harw_node_transport::{LocalNode, NodeBody, empty_body};
use harw_protocol::channel::DOMAIN_WIRE_MINOR;
use harw_protocol::session_wire::{
    ApprovalRespondParams, ArchiveParams, AttachAck, AttachParams, ClientCaps, CreateInParams,
    CreateParams, Cursor, DEFAULT_TAIL_ITEMS, ForkFrom, FrameEnvelope, HolderInfo, HolderKind,
    HostedState, InterruptParams, MediaGetParams, PageParams, ProjectsParams, RenameParams,
    RespondResult, SessionFrame, SetModelParams, SetProjectParams, StreamProfile, SubmitImage,
    SubmitParams, SubmitResult, features,
};
use harw_protocol::{FrameSource, PortError, PortFuture, SessionEvent, SessionPort, TurnEvent};
use harw_session_remote::{BackoffPolicy, ConnectOptions, RemoteConnection, RemoteError};
use harw_types::{ApprovalId, SessionId, TurnId};
use http::Method;
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::{Notify, Semaphore, oneshot, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::backend::{Backend, BackendKind};
use crate::diagnostics::{
    BaseLevel, DiagnosticLog, DiagnosticSnapshot, Domain, Level, OnionDiagnostic,
    OnionFailureStage, StreamSignal,
};
use crate::identity::{ValidatedProfile, restore_identity};
use crate::listener::{CoreListener, Notifier};
use crate::local::{LOCAL_HOST_UNAVAILABLE, open_local};
use crate::projection::{FrameAction, SessionState, SessionWorker};
use crate::provider::request_provider;
use crate::{
    ApprovalDecision, ApprovalOutcome, ApprovalReceipt, ChatgptProviderCredential,
    ChatgptProviderStatus, ConnectionPhase, ConnectionRoute, ConnectionStatus, DeviceEnrollment,
    HostKind, HostRef, ManageSupport, MobileError, MobileHolder, MobileProject, MobileProjectPage,
    MobileRowOrigin, MobileSession, MobileSessionPage, MobileSessionRow, MobileShareInfo,
    MobileShareMode, MobileTier, PlatformKeystore, PromptImage, RoutePreference, ServerProfile,
    SessionCursor, SessionSnapshot, SubmitOutcome, SubmitReceipt,
};

pub(crate) mod app_owner_visit;
pub(crate) mod archive;
pub(crate) mod auto_title;
pub(crate) mod chat_files;
pub(crate) mod cloud_assistant;
pub(crate) mod cloud_files;
pub(crate) mod cloud_library;
pub(crate) mod device_access;
pub(crate) mod dod_link;
#[cfg(all(unix, feature = "onion", feature = "android-vpn"))]
pub(crate) mod dod_overview;
#[cfg(feature = "onion")]
pub(crate) mod endpoint;
pub(crate) mod local_assistant_sessions;
pub(crate) mod manual_cloud_work;
pub(crate) mod media_preview;
#[cfg(feature = "onion")]
pub(crate) mod operator_command;
mod owner_status;
pub(crate) mod personal_uia;
pub(crate) mod project_memory;
pub(crate) mod prompt_images;
#[cfg(feature = "onion")]
pub(crate) mod remote_terminal;
pub(crate) mod route;
pub(crate) mod session_board;
pub(crate) mod uia_model;
#[cfg(feature = "onion")]
pub(crate) mod workspace;

use route::{Dialer, available_routes, route_label, route_plan};

const MAX_ATTACHMENTS: usize = 32;
/// Upper bound for remembered lease holders (session ids only, no paths or titles).
const MAX_HOLDERS: usize = 4096;
/// Shown when the host predates the `projects` feature (wire minor 2).
const NO_PROJECTS_DETAIL: &str = "Server kennt keine Projekte";
/// Label of the pseudo project that collects sessions without a project.
const NO_PROJECT_LABEL: &str = "Ohne Projekt";
/// Fixed details of `harw-session-remote` for a refused isolated service. Any
/// other text says nothing certain about the server.
const LIST_SERVICE_MISSING: &str = "isolated service not offered by this server";
const LIST_SERVER_UNREACHABLE: &str = "isolated service unreachable";
/// Same text for the shorter limit here and the one of `harw-session-remote`.
const ISOLATED_DEADLINE: &str = "isolated request deadline exceeded";
const MAX_SUBMISSION_BYTES: usize = 256 * 1024;
const MAX_PROCESS_SUBMISSIONS: usize = 8192;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// A message with images waits while the host checks and stores them.
const IMAGE_SUBMIT_TIMEOUT: Duration = Duration::from_secs(120);
const PROBE_INTERVAL: Duration = Duration::from_secs(10);
// The Session gateway sends a WebSocket ping every 15 seconds. Treat only
// the exact bearer as unhealthy after a full idle window.
const SESSION_SILENCE: Duration = Duration::from_secs(60);
/// Bound for reattaching every open chat on a planned successor. No frame of
/// the old connection is applied meanwhile.
const RENEWAL_ATTACH_TIMEOUT: Duration = Duration::from_secs(12);
/// Bound for clearing a refused successor that its channel manager keeps.
const RENEWAL_DETACH_TIMEOUT: Duration = Duration::from_secs(5);
/// Waits between attach attempts of one chat. They never end: the open window
/// cannot start another worker.
const ATTACHMENT_BACKOFF: BackoffPolicy = BackoffPolicy {
    initial: Duration::from_millis(250),
    max: Duration::from_secs(10),
    jitter_permille: 200,
};
/// Wait after replays that stopped at the same position again and again.
const ATTACHMENT_STALL_WAIT: Duration = Duration::from_secs(10);
/// An attachment that lived this long was healthy; its end starts a new backoff.
const ATTACHMENT_HEALTHY: Duration = Duration::from_secs(30);
const MAX_RECONNECT_ATTEMPTS: u32 = 8;
/// Two additional bounded attempts after a transient initial Onion failure.
const MAX_INITIAL_ONION_RETRIES: u32 = 2;
/// Limit for reading what an approval would do on a host.
#[cfg(all(unix, feature = "local-host"))]
const HOST_QUESTION_TIMEOUT: Duration = Duration::from_secs(60);
/// Polls of the previous on-device host while it stops (5 s in total).
const LOCAL_STOP_POLLS: u32 = 100;
const LOCAL_STOP_POLL: Duration = Duration::from_millis(50);

#[derive(uniffi::Object)]
pub struct MobileCore {
    runtime: Option<Runtime>,
    shared: Arc<Shared>,
    local: LocalNode,
    enrollment: DeviceEnrollment,
}

/// What the host answered to a stop of one exact turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileInterruptOutcome {
    /// The host stops the turn; its end arrives in the session stream.
    Accepted,
    /// The turn has ended before.
    AlreadyFinished,
    /// The host runs another turn or none.
    NotActive,
    /// This host or this device cannot stop the turn.
    Refused,
}

/// What is known about a session or project list that did not arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileListFailure {
    /// The verified server answered and does not know the list service.
    ServerOlder,
    /// No answer arrived: no Tor route, no connection or a timeout.
    Unreachable,
    /// Either is possible.
    Unknown,
}

/// Classifies the detail of a transport error of a session or project list.
#[uniffi::export]
pub fn mobile_list_failure(detail: String) -> MobileListFailure {
    match detail.as_str() {
        LIST_SERVICE_MISSING => MobileListFailure::ServerOlder,
        LIST_SERVER_UNREACHABLE | ISOLATED_DEADLINE => MobileListFailure::Unreachable,
        _ => MobileListFailure::Unknown,
    }
}

/// Single-use decision bound to the exact request and attachment displayed before authentication.
#[derive(uniffi::Object)]
pub struct MobileApprovalAuthorization {
    pending: Mutex<Option<PinnedApproval>>,
}

struct PinnedApproval {
    session_id: SessionId,
    approval_id: ApprovalId,
    decision: ApprovalDecision,
    reply: Option<String>,
    source: PinnedApprovalSource,
}

struct PinnedApprovalSource {
    link: Weak<Link>,
    profile_epoch: u64,
    visit: Arc<CancellationToken>,
    request: ApprovalRequestIdentity,
}

#[cfg(all(unix, feature = "fleet-hub-publisher"))]
impl MobileCore {
    pub(crate) fn fleet_phone_node(&self) -> LocalNode {
        self.local.clone()
    }
}

#[derive(Default)]
struct Shared {
    #[cfg(feature = "paired-app-owner")]
    app_owner_pin: Mutex<Weak<app_owner_visit::MobileAppOwnerVisit>>,
    state: Mutex<CoreState>,
    diagnostics: DiagnosticLog,
    dialer: Dialer,
    /// Ends a running backoff pause early when the network returns.
    wake: tokio::sync::Notify,
    /// Workers apply each frame under `read`. A planned renewal holds `write`
    /// while it resumes the chats on the successor. Lock order: approval
    /// replies, frame delivery, `state`.
    frame_delivery: tokio::sync::RwLock<()>,
    /// An approval answer holds `read` from its link choice until it is
    /// reconciled, so a renewal never switches with an answer in flight.
    approval_replies: tokio::sync::RwLock<()>,
    /// Pushes change signals to the platform listener.
    notifier: Notifier,
    /// Platform shell and file access for the on-device agent's device tools.
    device: Mutex<DeviceHandles>,
    /// The owner's hosts for the on-device assistant's `hosts.*` tools.
    host_tools: Arc<crate::host_tools::HostToolsHub>,
    /// Decisions about device requests whose answer is still open or was lost.
    device_decisions: device_access::Decisions,
    /// Upload progress by client message ID, only while its images upload.
    image_uploads: Mutex<HashMap<String, prompt_images::PromptImageProgress>>,
    session_board_active: std::sync::OnceLock<Arc<Semaphore>>,
    #[cfg(feature = "onion")]
    owner_status_active: std::sync::OnceLock<Arc<Semaphore>>,
    #[cfg(all(unix, feature = "onion", feature = "android-vpn"))]
    dod_overview: dod_overview::Visits,
    #[cfg(feature = "onion")]
    personal_uia_reader: std::sync::OnceLock<Arc<Semaphore>>,
    #[cfg(feature = "onion")]
    personal_uia_activity: std::sync::OnceLock<Arc<Semaphore>>,
    #[cfg(feature = "onion")]
    personal_uia_alert: std::sync::OnceLock<Arc<Semaphore>>,
    #[cfg(feature = "onion")]
    personal_uia_carriers: std::sync::OnceLock<Arc<Semaphore>>,
    #[cfg(feature = "onion")]
    remote_terminal_windows: std::sync::OnceLock<Arc<Semaphore>>,
    #[cfg(feature = "onion")]
    endpoint_visits: std::sync::OnceLock<Arc<Semaphore>>,
    #[cfg(feature = "onion")]
    workspace_visits: std::sync::OnceLock<Arc<Semaphore>>,
    #[cfg(feature = "onion")]
    endpoint_epoch: std::sync::OnceLock<u64>,
}

/// Platform implementations registered by Kotlin before the on-device host starts.
#[derive(Default)]
struct DeviceHandles {
    shell: Option<Arc<dyn crate::ShellExecutor>>,
    files: Option<Arc<dyn crate::FileAccess>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NetworkAction {
    Ignore,
    WakeBackoff,
    Restart,
}

fn network_action(
    phase: ConnectionPhase,
    run_active: bool,
    retryable_failure: bool,
) -> NetworkAction {
    match phase {
        ConnectionPhase::Connecting | ConnectionPhase::Reconnecting if run_active => {
            NetworkAction::WakeBackoff
        }
        ConnectionPhase::Failed if retryable_failure => NetworkAction::Restart,
        _ => NetworkAction::Ignore,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_millis().min(u128::from(u64::MAX)) as u64
        })
}

impl Shared {
    /// The registered device-tool handles, for the on-device host assembly.
    fn device_tools(&self) -> crate::device_tools::DeviceHandles {
        let handles = self.device.lock().unwrap_or_else(PoisonError::into_inner);
        (handles.shell.clone(), handles.files.clone())
    }

    fn state(&self) -> MutexGuard<'_, CoreState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Signals a connection change: status plus every open session.
    fn notify_link(&self, state: &CoreState) {
        self.notifier.status();
        for id in state.sessions.keys() {
            self.notifier.session(id.as_str());
        }
    }
}

struct CoreState {
    profile: Option<ValidatedProfile>,
    profile_epoch: u64,
    #[cfg(feature = "onion")]
    owner_status_scope: CancellationToken,
    phase: ConnectionPhase,
    detail: Option<String>,
    run: Option<CancellationToken>,
    link: Option<Arc<Link>>,
    sessions: HashMap<SessionId, SessionState>,
    /// Last known lease holder per session, from `holder` frames and pages.
    holders: HashMap<SessionId, Option<HolderInfo>>,
    detaching: HashSet<SessionId>,
    submissions: HashMap<(SessionId, String), Submission>,
    route_consent: Option<(ValidatedProfile, RoutePreference)>,
    route_policy_epoch: u64,
    route: Option<ConnectionRoute>,
    attempt: u32,
    next_retry_at_ms: Option<u64>,
    retryable_failure: bool,
    /// The last on-device link; it must be gone before a new one opens.
    last_local: Weak<Link>,
}

impl Default for CoreState {
    fn default() -> Self {
        Self {
            profile: None,
            profile_epoch: 0,
            #[cfg(feature = "onion")]
            owner_status_scope: CancellationToken::new(),
            phase: ConnectionPhase::Disconnected,
            detail: None,
            run: None,
            link: None,
            sessions: HashMap::new(),
            holders: HashMap::new(),
            detaching: HashSet::new(),
            submissions: HashMap::new(),
            route_consent: None,
            route_policy_epoch: 0,
            route: None,
            attempt: 0,
            next_retry_at_ms: None,
            retryable_failure: false,
            last_local: Weak::new(),
        }
    }
}

impl CoreState {
    fn preference_for(&self, profile: &ValidatedProfile) -> RoutePreference {
        #[cfg(all(feature = "android-vpn", unix))]
        if crate::android_vpn_jni::hub_is_held() {
            return RoutePreference::Onion;
        }

        self.route_consent
            .as_ref()
            .filter(|(approved, _)| approved.same_route_authority(profile))
            .map_or(RoutePreference::Onion, |(_, preference)| *preference)
    }

    fn active_preference(&self) -> RoutePreference {
        self.profile
            .as_ref()
            .map_or(RoutePreference::Onion, |profile| {
                self.preference_for(profile)
            })
    }

    fn active(&self) -> Result<Arc<Link>, MobileError> {
        if self.phase == ConnectionPhase::Revoked {
            return Err(MobileError::Revoked);
        }
        self.link
            .as_ref()
            .filter(|link| !link.stop.is_cancelled())
            .cloned()
            .ok_or(MobileError::Disconnected)
    }

    /// Whether `link` still belongs to the current visit. A planned successor
    /// keeps the visit ID only for the same host epoch, grants and features,
    /// so a call finishing on the replaced link is still current. Every
    /// ordinary connect starts a new visit.
    fn same_link(&self, link: &Arc<Link>) -> bool {
        !link.stop.is_cancelled()
            && self.link.as_ref().is_some_and(|active| {
                Arc::ptr_eq(active, link)
                    || (!active.stop.is_cancelled() && active.overview_id == link.overview_id)
            })
    }

    fn session(&self, id: &SessionId) -> Result<&SessionState, MobileError> {
        self.sessions.get(id).ok_or_else(unopened)
    }

    fn session_mut(&mut self, id: &SessionId) -> Result<&mut SessionState, MobileError> {
        self.sessions.get_mut(id).ok_or_else(unopened)
    }

    fn clear_link(&mut self, detail: &str) {
        if let Some(link) = self.link.take() {
            link.stop.cancel();
        }
        for session in self.sessions.values_mut() {
            session.offline(detail);
        }
        self.holders.clear();
    }

    fn stop(&mut self, detail: &str) {
        if let Some(run) = self.run.take() {
            run.cancel();
        }
        self.route = None;
        self.clear_link(detail);
    }

    fn revoke(&mut self, detail: String) {
        self.stop(&detail);
        self.phase = ConnectionPhase::Revoked;
        self.next_retry_at_ms = None;
        self.retryable_failure = false;
        self.detail = Some(detail);
        self.sessions.clear();
    }

    /// Applies a revocation the link reported; returns whether it did.
    fn apply_pending_revocation(&mut self) -> bool {
        let revocation = self.link.as_ref().and_then(|link| {
            if link.backend.peer_revoked() {
                return Some(LinkIssue::revoked().detail);
            }
            link.failure
                .borrow()
                .as_ref()
                .filter(|issue| issue.disposition == LinkDisposition::Revoked)
                .map(|issue| issue.detail.clone())
        });
        if let Some(detail) = revocation {
            self.revoke(detail);
            true
        } else {
            false
        }
    }
}

struct Submission {
    fingerprint: blake3::Hash,
    state: SubmissionState,
}

enum SubmissionState {
    InFlight,
    Accepted(SubmitReceipt),
    Uncertain,
}

struct Link {
    overview_id: String,
    backend: Backend,
    stop: CancellationToken,
    failure: watch::Sender<Option<LinkIssue>>,
    attaching: Semaphore,
    dod: Option<Arc<dod_link::DodLink>>,
}

impl Link {
    fn require_visit(&self, expected: Option<&str>) -> Result<(), MobileError> {
        if expected.is_some_and(|id| id != self.overview_id.as_str()) {
            return Err(MobileError::Disconnected);
        }
        Ok(())
    }

    async fn approval_request<T>(
        &self,
        request: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, MobileError> {
        match self
            .request_with_policy(
                REQUEST_TIMEOUT,
                request,
                false,
                Some(unconfirmed_approval()),
            )
            .await
        {
            Err(MobileError::Revoked) if !self.stop.is_cancelled() => Err(MobileError::Denied {
                detail: "The host revoked access to this approval.".into(),
            }),
            Err(MobileError::Disconnected | MobileError::Transport { .. }) => {
                Err(unconfirmed_approval())
            }
            result => result,
        }
    }

    async fn request<T>(
        &self,
        request: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, MobileError> {
        self.request_with_timeout(REQUEST_TIMEOUT, request).await
    }

    async fn domain_request<T>(
        &self,
        request: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, MobileError> {
        self.domain_request_with_timeout(REQUEST_TIMEOUT, request)
            .await
    }

    /// `domain_request` for session and project lists. On an isolated route
    /// the error keeps apart an older server and a lost connection.
    async fn list_request<T>(
        &self,
        request: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, MobileError> {
        let result = self.domain_request(request).await;
        if self.backend.isolated_anchor().is_none() {
            return result;
        }
        result.map_err(|error| {
            list_error(
                error,
                self.backend.ack().wire_minor,
                self.stop.is_cancelled(),
            )
        })
    }

    /// SessionQuery, Attachments, Library and Job domains have independently
    /// retired sockets. Only a failure of the actual Session bearer can
    /// retire the Chat link. Direct and local hosts retain their old policy.
    async fn domain_request_with_timeout<T>(
        &self,
        timeout: Duration,
        request: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, MobileError> {
        let Some(anchor) = self.backend.isolated_anchor() else {
            return self.request_with_timeout(timeout, request).await;
        };
        let outcome = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Err(MobileError::Disconnected),
            result = tokio::time::timeout(timeout, request) => result
                .unwrap_or_else(|_| Err(PortError::Transport(ISOLATED_DEADLINE.into()))),
        };
        if let Err(error) = anchor.check_session_link(SESSION_SILENCE) {
            self.fail(if anchor.peer_revoked() {
                LinkIssue::revoked()
            } else {
                LinkIssue::transport("Session connection ended".into())
            });
            return Err(error.into());
        }
        outcome.map_err(MobileError::from)
    }

    /// Attach, detach or resume of one chat. The caller repeats a failed one,
    /// so the link falls only when its Session connection is gone: it can
    /// still carry a running submit.
    async fn attachment_request<T>(
        &self,
        request: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, MobileError> {
        let outcome = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Err(MobileError::Disconnected),
            result = tokio::time::timeout(REQUEST_TIMEOUT, request) => result,
        };
        let (error, timed_out) = match outcome {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) => (error, false),
            Err(_) => (
                PortError::Transport("Server did not answer in time".into()),
                true,
            ),
        };
        match &error {
            _ if self.backend.peer_revoked() => self.fail(LinkIssue::revoked()),
            PortError::Revoked => self.fail(LinkIssue::revoked()),
            PortError::Transport(detail) => {
                let alive = match (self.backend.isolated_anchor(), self.backend.kind()) {
                    (Some(anchor), _) => anchor.check_session_link(SESSION_SILENCE).is_ok(),
                    // The on-device host reports its internal failures this way.
                    (None, BackendKind::Local) => true,
                    (None, BackendKind::Remote) => timed_out,
                };
                if !alive {
                    self.fail(LinkIssue::transport(detail.clone()));
                }
            }
            _ => {}
        }
        Err(error.into())
    }

    async fn request_with_timeout<T>(
        &self,
        timeout: Duration,
        request: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, MobileError> {
        self.request_with_revocation_policy(timeout, request, true)
            .await
    }

    async fn request_with_revocation_policy<T>(
        &self,
        timeout: Duration,
        request: impl Future<Output = Result<T, PortError>>,
        revoke_link: bool,
    ) -> Result<T, MobileError> {
        self.request_with_policy(timeout, request, revoke_link, None)
            .await
    }

    async fn request_with_policy<T>(
        &self,
        timeout: Duration,
        request: impl Future<Output = Result<T, PortError>>,
        revoke_link: bool,
        on_timeout: Option<MobileError>,
    ) -> Result<T, MobileError> {
        let outcome = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Err(MobileError::Disconnected),
            result = tokio::time::timeout(timeout, request) => result,
        };
        let error = match outcome {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) => error,
            Err(_) => match on_timeout {
                Some(error) => return Err(error),
                None => PortError::Transport("Server did not answer in time".into()),
            },
        };
        match &error {
            // A close revokes the bearer without resolving the outcome of an
            // outstanding request. Keep the port's original delivery error.
            _ if self.backend.peer_revoked() => self.fail(LinkIssue::revoked()),
            PortError::Transport(detail) => self.fail(LinkIssue::transport(detail.clone())),
            // A room-scoped membership denial does not revoke gateway login.
            PortError::Revoked if revoke_link => self.fail(LinkIssue::revoked()),
            _ => {}
        }
        Err(error.into())
    }

    fn fail(&self, issue: LinkIssue) {
        self.failure.send_if_modified(|current| {
            if current.as_ref().is_none_or(|prior| {
                issue.disposition == LinkDisposition::Revoked
                    && prior.disposition != LinkDisposition::Revoked
            }) {
                *current = Some(issue);
                true
            } else {
                false
            }
        });
        self.stop.cancel();
    }
}

#[derive(Clone)]
struct LinkIssue {
    detail: String,
    disposition: LinkDisposition,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkDisposition {
    Retry(Duration),
    Final,
    Revoked,
}

impl LinkIssue {
    fn transport(detail: String) -> Self {
        Self {
            detail,
            disposition: LinkDisposition::Retry(Duration::ZERO),
        }
    }

    fn revoked() -> Self {
        Self {
            detail: "The server withdrew this connection's authority. Reconnect after access is restored.".into(),
            disposition: LinkDisposition::Revoked,
        }
    }

    fn protocol(detail: String) -> Self {
        Self {
            detail,
            disposition: LinkDisposition::Final,
        }
    }
}

#[uniffi::export]
impl MobileCore {
    #[uniffi::constructor]
    pub fn new(private_key: Vec<u8>, label: String) -> Result<Arc<Self>, MobileError> {
        let (enrollment, local) = restore_identity(&Zeroizing::new(private_key), label)?;
        let runtime = Builder::new_multi_thread()
            .worker_threads(4)
            .max_blocking_threads(16)
            .thread_name("harw-mobile")
            .enable_all()
            .build()
            .map_err(|error| internal(format!("Could not create background runtime: {error}")))?;
        Ok(Arc::new(Self {
            runtime: Some(runtime),
            shared: Arc::new(Shared::default()),
            local,
            enrollment,
        }))
    }

    pub fn diagnostics_snapshot(&self) -> DiagnosticSnapshot {
        self.shared.diagnostics.snapshot()
    }

    pub fn diagnostics_clear(&self) {
        self.shared.diagnostics.clear();
    }

    pub fn diagnostics_level(&self, domain: Domain) -> Level {
        self.shared.diagnostics.level(domain)
    }

    pub fn diagnostics_set_level(&self, domain: Domain, level: BaseLevel) {
        self.shared.diagnostics.set_level(domain, level);
    }

    pub fn diagnostics_enable_trace(&self, domain: Domain) {
        self.shared.diagnostics.enable_trace(domain);
    }

    pub fn enrollment(&self) -> DeviceEnrollment {
        self.enrollment.clone()
    }

    pub fn export_enrollment_json(&self) -> Result<String, MobileError> {
        serde_json::to_string_pretty(&self.enrollment)
            .map_err(|_| internal("Could not encode public enrollment"))
    }

    pub fn chatgpt_provider_status(
        &self,
        profile: ServerProfile,
    ) -> Result<ChatgptProviderStatus, MobileError> {
        self.provider_call(profile, Method::GET, empty_body())
    }

    pub fn link_chatgpt_provider(
        &self,
        profile: ServerProfile,
        credential: ChatgptProviderCredential,
    ) -> Result<ChatgptProviderStatus, MobileError> {
        let body = Zeroizing::new(credential).request_body()?;
        self.provider_call(profile, Method::POST, body)
    }

    pub fn unlink_chatgpt_provider(
        &self,
        profile: ServerProfile,
    ) -> Result<ChatgptProviderStatus, MobileError> {
        self.provider_call(profile, Method::DELETE, empty_body())
    }

    pub fn connect(&self, profile: ServerProfile) -> Result<(), MobileError> {
        self.start_connection(Some(ValidatedProfile::new(profile)?), None)
    }

    pub fn reconnect(&self) -> Result<(), MobileError> {
        self.start_connection(None, None)
    }

    pub fn disconnect(&self) {
        let mut state = self.shared.state();
        if state.apply_pending_revocation() {
            self.shared.notifier.status();
            self.shared.notifier.sessions();
        }
        if state.phase == ConnectionPhase::Revoked {
            return;
        }
        state.stop("Disconnected. This view is read-only");
        #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
        self.shared.dialer.retire_managed_network();
        #[cfg(all(feature = "android-vpn", feature = "onion", unix))]
        if crate::android_vpn_jni::hub_is_held() {
            self.shared.dialer.retire_ordinary_tor();
        }

        state.phase = ConnectionPhase::Disconnected;
        state.detail = None;
        state.next_retry_at_ms = None;
        state.retryable_failure = false;
        self.shared.notify_link(&state);
    }

    /// Retires optional channels when the platform default network changes.
    /// The primary link's reconnect policy is independent of this fence.
    pub fn network_route_changed(&self) {
        #[cfg(feature = "onion")]
        self.shared.dialer.retire_platform_optional_routes();
    }

    /// Signals that the platform reports a usable network again.
    /// Never resends mutating calls; never lifts a revocation.
    pub fn network_available(&self) -> Result<(), MobileError> {
        let (action, route_epoch) = {
            let mut state = self.shared.state();
            let revoked = state.apply_pending_revocation();
            let action = network_action(
                state.phase,
                state.run.as_ref().is_some_and(|run| !run.is_cancelled()),
                state.retryable_failure,
            );
            if action == NetworkAction::WakeBackoff {
                state.attempt = 0;
                state.next_retry_at_ms = None;
            }
            if revoked || action != NetworkAction::Ignore {
                self.shared.notifier.status();
            }
            (action, state.route_policy_epoch)
        };
        match action {
            NetworkAction::Ignore => Ok(()),
            NetworkAction::WakeBackoff => {
                self.shared.wake.notify_one();
                Ok(())
            }
            NetworkAction::Restart => self.start_connection(None, Some(route_epoch)),
        }
    }

    /// Sets the absolute Tor state and cache directories (before the first onion dial).
    pub fn set_tor_directories(
        &self,
        state_dir: String,
        cache_dir: String,
    ) -> Result<(), MobileError> {
        self.shared
            .dialer
            .set_tor_directories(PathBuf::from(state_dir), PathBuf::from(cache_dir))
    }

    /// Compatibility entry point. A caller with no exact profile can only
    /// remove route permission; it cannot authorize a direct connection.
    pub fn set_route_preference(&self, _preference: RoutePreference) {
        self.replace_route_consent(None);
    }

    /// Set policy for one exact profile (server key, node and locators). Direct
    /// modes require explicit caller consent; profiles cannot confer it.
    pub fn set_profile_route_preference(
        &self,
        profile: ServerProfile,
        preference: RoutePreference,
    ) -> Result<(), MobileError> {
        let profile = ValidatedProfile::new(profile)?;
        if preference != RoutePreference::Onion {
            self.shared
                .dialer
                .session_routes(preference, &profile, &self.local)?;
        }
        self.replace_route_consent(Some((profile, preference)));
        Ok(())
    }

    pub fn status(&self) -> ConnectionStatus {
        // Read Tor progress before the state lock: the Tor client lock can be
        // held while Tor starts, which must never stall state operations.
        let tor = self.shared.dialer.tor_status();
        let mut state = self.shared.state();
        if state.apply_pending_revocation() {
            self.shared.notifier.status();
            self.shared.notifier.sessions();
        }
        let profile = state.profile.as_ref().map(|profile| &profile.profile);
        let active = state.active().ok();
        let active_caps = active.as_ref().map(|link| link.backend.granted());
        let phase = if state.phase == ConnectionPhase::Connected && active_caps.is_none() {
            ConnectionPhase::Reconnecting
        } else {
            state.phase
        };
        let route = matches!(
            phase,
            ConnectionPhase::Connecting
                | ConnectionPhase::Connected
                | ConnectionPhase::Reconnecting
        )
        .then_some(state.route)
        .flatten();
        ConnectionStatus {
            phase,
            node_id: profile.map(|profile| profile.server_node_id.clone()),
            endpoint: profile.and_then(|profile| {
                (!profile.endpoint.is_empty()).then(|| profile.endpoint.clone())
            }),
            label: profile.map(|profile| profile.label.clone()),
            detail: state.detail.clone(),
            can_create: active_caps.is_some_and(|caps| caps.steer),
            can_submit: active_caps.is_some_and(|caps| caps.steer),
            can_approve: active_caps.is_some_and(|caps| caps.approve),
            route,
            route_preference: state.active_preference(),
            available_routes: state
                .profile
                .as_ref()
                .map(available_routes)
                .unwrap_or_default(),
            tor,
            attempt: state.attempt,
            next_retry_at_ms: state.next_retry_at_ms,
            overview_link: active.as_ref().map(|link| link.overview_id.clone()),
            dod_link_generation: active
                .as_ref()
                .and_then(|link| link.dod.as_ref().map(|dod| dod.generation())),
        }
    }

    pub fn list_sessions(&self) -> Result<Vec<MobileSession>, MobileError> {
        let link = self.shared.state().active()?;
        self.run(async move {
            Ok(link
                .list_request(link.backend.port().list())
                .await?
                .into_iter()
                .map(Into::into)
                .collect())
        })
    }

    /// True when the connected host serves the `projects` feature (wire minor 3).
    pub fn existing_project_assignment_supported(&self) -> bool {
        self.feature_granted(features::EXISTING_PROJECT_ASSIGNMENT_V1)
    }

    pub fn projects_supported(&self) -> bool {
        self.shared
            .state()
            .active()
            .is_ok_and(|link| link_supports_projects(&link))
    }

    pub fn list_projects(
        &self,
        query: Option<String>,
        cursor: Option<String>,
        limit: Option<u32>,
    ) -> Result<MobileProjectPage, MobileError> {
        let link = self.shared.state().active()?;
        self.run(async move {
            if !link_supports_projects(&link) {
                let sessions: Vec<MobileSession> = link
                    .list_request(link.backend.port().list())
                    .await?
                    .into_iter()
                    .map(Into::into)
                    .collect();
                return Ok(legacy_project_page(&sessions));
            }
            let result = link
                .list_request(link.backend.port().projects(ProjectsParams {
                    query,
                    limit,
                    cursor,
                }))
                .await?;
            Ok(MobileProjectPage {
                projects: result
                    .projects
                    .into_iter()
                    .map(MobileProject::from)
                    .collect(),
                next_cursor: result.next_cursor,
                share: result.share.into(),
                legacy: false,
            })
        })
    }

    /// Whether the current scope offers redacted Dream metadata.
    pub fn dream_session_rows_supported(&self) -> bool {
        self.feature_granted(features::SESSION_DREAM_ROWS_V1)
    }

    /// Whether the active profile offers the dedicated internal session page.
    pub fn system_session_rows_supported(&self) -> bool {
        self.feature_granted(features::SESSION_SYSTEM_ROWS_V1)
    }

    #[uniffi::method(default(include_dreams = false, include_system = false))]
    pub fn list_sessions_page(
        &self,
        project_key: Option<String>,
        query: Option<String>,
        include_archived: bool,
        cursor: Option<String>,
        limit: Option<u32>,
        include_dreams: bool,
        include_system: bool,
    ) -> Result<MobileSessionPage, MobileError> {
        if include_system && (project_key.is_some() || include_dreams) {
            return Err(MobileError::Denied {
                detail: "Invalid System session page scope".into(),
            });
        }
        let link = self.shared.state().active()?;
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            if include_system
                && (!link_supports_projects(&link)
                    || !link
                        .backend
                        .features()
                        .iter()
                        .any(|name| name == features::SESSION_SYSTEM_ROWS_V1))
            {
                return Err(MobileError::Denied {
                    detail: "System session metadata is not supported".into(),
                });
            }
            if include_dreams
                && !link
                    .backend
                    .features()
                    .iter()
                    .any(|name| name == features::SESSION_DREAM_ROWS_V1)
            {
                return Err(MobileError::Denied {
                    detail: "Dream session metadata is not supported".into(),
                });
            }
            if !link_supports_projects(&link) {
                let steer = link.backend.granted().steer;
                let sessions: Vec<MobileSession> = link
                    .list_request(link.backend.port().list())
                    .await?
                    .into_iter()
                    .map(Into::into)
                    .collect();
                return Ok(legacy_session_page(sessions, project_key.as_deref(), steer));
            }
            let result = link
                .list_request(link.backend.port().page(PageParams {
                    project_key,
                    query,
                    include_archived,
                    include_dreams,
                    include_system,
                    limit,
                    cursor,
                }))
                .await?;
            {
                let mut state = shared.state();
                if state.same_link(&link) {
                    if !include_system {
                        for row in &result.sessions {
                            remember_holder(&mut state, row.session_id.clone(), row.holder.clone());
                        }
                    }
                }
            }
            Ok(MobileSessionPage {
                sessions: result
                    .sessions
                    .into_iter()
                    .map(MobileSessionRow::from)
                    .collect(),
                next_cursor: result.next_cursor,
                legacy: false,
            })
        })
    }

    pub fn adopt_session(&self, session_id: String) -> Result<MobileSession, MobileError> {
        self.adopt_session_on_link(session_id, None)
    }

    pub fn adopt_session_on_link(
        &self,
        session_id: String,
        expected_link: Option<String>,
    ) -> Result<MobileSession, MobileError> {
        let id = parse_session_id(session_id)?;
        let link = self.projects_link()?;
        link.require_visit(expected_link.as_deref())?;
        self.run(async move {
            link.request(link.backend.port().adopt(id))
                .await
                .map(Into::into)
        })
    }

    pub fn create_in_project(
        &self,
        project_key: String,
        title: Option<String>,
    ) -> Result<MobileSession, MobileError> {
        self.create_in_project_on_link(project_key, title, None)
    }

    pub fn create_in_project_on_link(
        &self,
        project_key: String,
        title: Option<String>,
        expected_link: Option<String>,
    ) -> Result<MobileSession, MobileError> {
        let link = self.projects_link()?;
        link.require_visit(expected_link.as_deref())?;
        self.run(async move {
            link.request(
                link.backend
                    .port()
                    .create_in(CreateInParams { project_key, title }),
            )
            .await
            .map(Into::into)
        })
    }

    pub fn set_project(
        &self,
        session_id: String,
        project_key: String,
    ) -> Result<MobileSessionRow, MobileError> {
        self.set_project_on_link(session_id, project_key, None)
    }

    pub fn set_project_on_link(
        &self,
        session_id: String,
        project_key: String,
        expected_link: Option<String>,
    ) -> Result<MobileSessionRow, MobileError> {
        let session_id = parse_session_id(session_id)?;
        let link = self.projects_link()?;
        link.require_visit(expected_link.as_deref())?;
        self.run(async move {
            link.request(link.backend.port().set_project(SetProjectParams {
                session_id,
                project_key,
            }))
            .await
            .map(Into::into)
        })
    }

    pub fn rename_session(
        &self,
        session_id: String,
        title: String,
    ) -> Result<MobileSessionRow, MobileError> {
        self.rename_session_on_link(session_id, title, None)
    }

    pub fn rename_session_on_link(
        &self,
        session_id: String,
        title: String,
        expected_link: Option<String>,
    ) -> Result<MobileSessionRow, MobileError> {
        let session_id = parse_session_id(session_id)?;
        let link = self.projects_link()?;
        link.require_visit(expected_link.as_deref())?;
        self.run(async move {
            link.request(
                link.backend
                    .port()
                    .rename(RenameParams { session_id, title }),
            )
            .await
            .map(Into::into)
        })
    }

    /// `session.set_model`: `model` is `<provider>/<modell>`; applies from the next message of the session.
    pub fn set_session_model(&self, session_id: String, model: String) -> Result<(), MobileError> {
        self.set_session_model_on_link(session_id, model, None)
    }

    pub fn set_session_model_on_link(
        &self,
        session_id: String,
        model: String,
        expected_link: Option<String>,
    ) -> Result<(), MobileError> {
        let session_id = parse_session_id(session_id)?;
        let link = self.shared.state().active()?;
        link.require_visit(expected_link.as_deref())?;
        self.run(async move {
            link.request(
                link.backend
                    .port()
                    .set_model(SetModelParams { session_id, model }),
            )
            .await
        })
    }

    pub fn archive_session(
        &self,
        session_id: String,
        archived: bool,
    ) -> Result<MobileSessionRow, MobileError> {
        self.archive_session_on_link(session_id, archived, None)
    }

    pub fn archive_session_on_link(
        &self,
        session_id: String,
        archived: bool,
        expected_link: Option<String>,
    ) -> Result<MobileSessionRow, MobileError> {
        let session_id = parse_session_id(session_id)?;
        let link = self.projects_link()?;
        link.require_visit(expected_link.as_deref())?;
        self.run(async move {
            link.request(link.backend.port().archive(ArchiveParams {
                session_id,
                archived,
            }))
            .await
            .map(Into::into)
        })
    }

    /// Last known lease holder from `holder` frames or the last page. No network call.
    pub fn session_holder(&self, session_id: String) -> Result<Option<MobileHolder>, MobileError> {
        let id = parse_session_id(session_id)?;
        Ok(self
            .shared
            .state()
            .holders
            .get(&id)
            .cloned()
            .flatten()
            .map(MobileHolder::from))
    }

    pub fn create_session(&self, title: Option<String>) -> Result<MobileSession, MobileError> {
        self.create_session_on_link(title, None)
    }

    pub fn create_session_on_link(
        &self,
        title: Option<String>,
        expected_link: Option<String>,
    ) -> Result<MobileSession, MobileError> {
        let link = self.shared.state().active()?;
        if !link.backend.granted().steer {
            return Err(MobileError::Denied {
                detail: "This device cannot create sessions".into(),
            });
        }
        let shared = Arc::clone(&self.shared);
        link.require_visit(expected_link.as_deref())?;
        self.run(async move {
            let params = CreateParams {
                workspace: None,
                title,
                fork_from: None,
            };
            let created = link.request(link.backend.port().create(params)).await?;
            shared.notifier.sessions();
            Ok(created.into())
        })
    }

    /// Legt eine neue Session an, die den Verlauf der Quelle bis vor der User-Nachricht `before_item` übernimmt (Fork).
    pub fn fork_session(
        &self,
        source_session_id: String,
        before_item: String,
        title: Option<String>,
    ) -> Result<MobileSession, MobileError> {
        self.fork_session_on_link(source_session_id, before_item, title, None)
    }

    pub fn fork_session_on_link(
        &self,
        source_session_id: String,
        before_item: String,
        title: Option<String>,
        expected_link: Option<String>,
    ) -> Result<MobileSession, MobileError> {
        let source = parse_session_id(source_session_id)?;
        let link = self.shared.state().active()?;
        link.require_visit(expected_link.as_deref())?;
        if !link.backend.granted().steer {
            return Err(MobileError::Denied {
                detail: "This device cannot create sessions".into(),
            });
        }
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            let params = CreateParams {
                workspace: None,
                title,
                fork_from: Some(ForkFrom {
                    session_id: source,
                    before_item,
                    displayed: None,
                }),
            };
            let created = link.request(link.backend.port().create(params)).await?;
            shared.notifier.sessions();
            Ok(created.into())
        })
    }

    /// Creates a new session from the exact conversational prefix the attached UI drew.
    /// Over the wire only send reference IDs and hashes, never client-supplied import content.
    pub fn fork_displayed_session(
        &self,
        source_session_id: String,
        expected: SessionCursor,
        displayed: Vec<crate::TranscriptEntry>,
    ) -> Result<MobileSession, MobileError> {
        use harw_protocol::session_wire::{DISPLAYED_FORK_MAX_ROWS, DisplayedForkV1};
        let source = parse_session_id(source_session_id)?;
        let head: Cursor = expected.into();
        let stale = || MobileError::Denied {
            detail: "Displayed chat changed; refresh it and try Fork again".into(),
        };
        if !(1..=DISPLAYED_FORK_MAX_ROWS).contains(&displayed.len()) {
            return Err(MobileError::Denied {
                detail: "The entire displayed prefix exceeds the fork limit; nothing was copied"
                    .into(),
            });
        }
        let link = {
            let state = self.shared.state();
            let link = state.active()?;
            if !link.backend.granted().steer {
                return Err(MobileError::Denied {
                    detail: "This device cannot create sessions".into(),
                });
            }
            let attachment = state.session(&source)?;
            attachment.require_live()?;
            let actual = attachment.snapshot(&source, true);
            if actual.running_turn_id.is_some()
                || actual
                    .head
                    .is_none_or(|at| (at.generation, at.durable) != (head.generation, head.durable))
            {
                return Err(stale());
            }
            let mut current = actual.transcript.iter();
            for row in &displayed {
                let exact = current
                    .find(|candidate| candidate.id == row.id)
                    .ok_or_else(stale)?;
                if exact.kind != row.kind
                    || exact.text != row.text
                    || exact.images != row.images
                    || exact.files != row.files
                    || row.id.starts_with("mobile-")
                {
                    return Err(stale());
                }
            }
            link
        };
        let rows = displayed_fork_rows(displayed)?;
        let end = rows.last().ok_or_else(stale)?.item_id.clone();
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            if !shared.state().same_link(&link) {
                return Err(MobileError::Disconnected);
            }
            let created = link
                .request(link.backend.port().create(CreateParams {
                    workspace: None,
                    title: None,
                    fork_from: Some(ForkFrom {
                        session_id: source.clone(),
                        before_item: end,
                        displayed: Some(DisplayedForkV1 {
                            head,
                            rows,
                            durable_receipt: true,
                        }),
                    }),
                }))
                .await?;
            if created.session_id == source || !shared.state().same_link(&link) {
                return Err(MobileError::Disconnected);
            }
            shared.notifier.sessions();
            Ok(created.into())
        })
    }

    pub fn open_session(&self, session_id: String) -> Result<SessionSnapshot, MobileError> {
        let id = parse_session_id(session_id)?;
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            let mut state = shared.state();
            let link = match state.active() {
                Ok(link) => link,
                Err(error) => {
                    return state
                        .sessions
                        .get(&id)
                        .map(|session| session.snapshot(&id, false))
                        .ok_or(error);
                }
            };
            if state.detaching.contains(&id) {
                return Err(session_error("Session is being detached"));
            }
            if !state.sessions.contains_key(&id)
                && state.sessions.len() + state.detaching.len() >= MAX_ATTACHMENTS
            {
                return Err(session_error(
                    "This connection already has 32 open sessions",
                ));
            }
            let exact_stop = link
                .backend
                .features()
                .iter()
                .any(|f| f == features::EXACT_TURN_INTERRUPT_V1);
            let session = state.sessions.entry(id.clone()).or_default();
            if session
                .worker
                .as_ref()
                .is_none_or(|worker| worker.task.is_finished())
            {
                start_attachment(&shared, session, id.clone(), link);
            }
            let mut snapshot = session.snapshot(&id, true);
            snapshot.can_interrupt &= exact_stop;
            shared.notifier.session(id.as_str());
            Ok(snapshot)
        })
    }

    pub fn snapshot(&self, session_id: String) -> Result<SessionSnapshot, MobileError> {
        let id = parse_session_id(session_id)?;
        let state = self.shared.state();
        let link = state.active().ok();
        let mut snapshot = state.session(&id)?.snapshot(&id, link.is_some());
        snapshot.can_interrupt &= link.is_some_and(|link| {
            link.backend
                .features()
                .iter()
                .any(|f| f == features::EXACT_TURN_INTERRUPT_V1)
        });
        Ok(snapshot)
    }

    pub fn detach_session(&self, session_id: String) -> Result<(), MobileError> {
        let id = parse_session_id(session_id)?;
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            let (session, link, profile_epoch) = {
                let mut state = shared.state();
                let Some(session) = state.sessions.remove(&id) else {
                    return Ok(());
                };
                state.detaching.insert(id.clone());
                shared.notifier.session(id.as_str());
                (session, state.active().ok(), state.profile_epoch)
            };
            if let Some(worker) = session.worker {
                // Let a pending attach finish before detaching it. Aborting a
                // local future does not cancel an RPC accepted by the server.
                worker.stop.cancel();
                let _ = worker.task.await;
            }
            let result = match link {
                Some(link) => {
                    // The link can still carry a submit of another chat.
                    link.attachment_request(link.backend.port().detach(id.clone()))
                        .await
                }
                None => Ok(()),
            };
            let mut state = shared.state();
            if state.profile_epoch == profile_epoch {
                state.detaching.remove(&id);
                shared.notifier.session(id.as_str());
            }
            result
        })
    }

    pub fn submit(
        &self,
        session_id: String,
        text: String,
        expected_head: SessionCursor,
        client_message_id: String,
    ) -> Result<SubmitReceipt, MobileError> {
        self.submit_with_images(
            session_id,
            text,
            expected_head,
            client_message_id,
            Vec::new(),
        )
    }

    /// Returns only a loaded local GGUF candidate with an exact revision.
    pub fn session_title_local_choices(
        &self,
    ) -> Result<Vec<crate::SessionTitleLocalChoice>, MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            if let Some(model) = &link.backend.hybrid_model {
                return model.session_title_local_choices();
            }
        }
        Ok(Vec::new())
    }

    /// One text-only operation on the exact loaded model. Cannot activate a route.
    pub async fn session_title_generate_local(
        &self,
        choice: crate::SessionTitleLocalChoice,
        turns: Vec<crate::SessionTitleTurn>,
    ) -> Result<String, MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            let model = link
                .backend
                .hybrid_model
                .clone()
                .ok_or_else(|| session_error("Kein lokales Titelmodell geladen."))?;
            crate::session_title::generate_local(model, link.stop.clone(), choice, turns).await
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (choice, turns);
            Err(session_error(
                "Lokale Titelerstellung ist in diesem Build nicht verfügbar.",
            ))
        }
    }

    /// The already loaded, vision-capable GGUF, if its local install is still current.
    pub async fn local_vision_choices(&self) -> Result<Vec<crate::LocalVisionChoice>, MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            if let Some(model) = link.backend.hybrid_model.clone() {
                let runtime = self
                    .runtime
                    .as_ref()
                    .ok_or_else(|| internal("Runtime stopped"))?;
                return runtime
                    .spawn_blocking(move || model.local_vision_choices())
                    .await
                    .map_err(|_| internal("Local vision lookup stopped"))?;
            }
        }
        Ok(Vec::new())
    }

    /// Describe only the user's explicit images with the named already-loaded local model.
    pub async fn local_vision_describe(
        &self,
        choice: crate::LocalVisionChoice,
        images: Vec<crate::LocalVisionImage>,
        progress: Arc<dyn crate::LocalVisionProgress>,
    ) -> Result<(), MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            let model = link.backend.hybrid_model.clone().ok_or_else(|| {
                session_error("Lokale Bildanalyse ist in diesem Host nicht verfügbar.")
            })?;
            crate::local_vision::describe(model, link.stop.clone(), choice, images, progress).await
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (choice, images, progress);
            Err(session_error(
                "Lokale Bildanalyse ist in diesem Build nicht verfügbar.",
            ))
        }
    }

    /// Device-configured API keys only; never uses a gateway or chat account.
    pub fn api_image_edit_choices(&self) -> Result<Vec<crate::ApiImageEditChoice>, MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            if let Some(model) = &link.backend.hybrid_model {
                return crate::image_edit_mobile::binding::choices(model);
            }
        }
        Ok(Vec::new())
    }

    /// Sanitizes one selected source and pins its preview to this exact local host and route.
    /// Preparing an edit never sends anything to a provider.
    pub fn prepare_api_image_edit(
        &self,
        choice: crate::ApiImageEditChoice,
        source_png: Vec<u8>,
        instruction: String,
    ) -> Result<Arc<crate::ApiImageEditDraft>, MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            let model = link
                .backend
                .hybrid_model
                .as_ref()
                .ok_or_else(crate::image_edit_mobile::unavailable)?;
            crate::image_edit_mobile::binding::prepare(model, choice, source_png, instruction)
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (choice, source_png, instruction);
            Err(crate::image_edit_mobile::unavailable())
        }
    }

    /// Send once, after explicit approval of this immutable preview and synchronous mode.
    pub async fn confirm_api_image_edit(
        &self,
        draft: Arc<crate::ApiImageEditDraft>,
        explicitly_synchronous: bool,
    ) -> Result<crate::ApiImageEditAsset, MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            let model = link
                .backend
                .hybrid_model
                .clone()
                .ok_or_else(crate::image_edit_mobile::unavailable)?;
            let stop = link.stop.clone();
            let runtime = self
                .runtime
                .as_ref()
                .ok_or_else(|| internal("Runtime stopped"))?;
            let work = runtime.spawn(async move {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => Err(MobileError::Disconnected),
                    result = crate::image_edit_mobile::binding::confirm(model, draft, explicitly_synchronous) => result,
                }
            });
            tokio_util::task::AbortOnDropHandle::new(work)
                .await
                .map_err(|_| internal("Image edit task stopped"))?
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (draft, explicitly_synchronous);
            Err(crate::image_edit_mobile::unavailable())
        }
    }

    /// Explicit on-device API route selection, independent of the chat and GGUF model.
    pub fn api_vision_choices(&self) -> Result<Vec<crate::ApiVisionChoice>, MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            if let Some(model) = &link.backend.hybrid_model {
                return crate::hybrid::api_choices(model);
            }
        }
        Ok(Vec::new())
    }

    /// Describe exactly one approved image without the chat prompt or transcript.
    pub async fn api_vision_describe(
        &self,
        choice: crate::ApiVisionChoice,
        image: PromptImage,
    ) -> Result<String, MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            let model = link.backend.hybrid_model.clone().ok_or_else(|| {
                session_error("Die API-Bildanalyse ist in diesem Host nicht konfiguriert")
            })?;
            let stop = link.stop.clone();
            let runtime = self
                .runtime
                .as_ref()
                .ok_or_else(|| internal("Runtime stopped"))?;
            let work = runtime.spawn(async move {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => Err(MobileError::Disconnected),
                    result = crate::hybrid::api_describe(model, choice, image) => result,
                }
            });
            tokio_util::task::AbortOnDropHandle::new(work)
                .await
                .map_err(|_| internal("Vision task stopped"))?
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (choice, image);
            Err(session_error(
                "API-Bildanalyse ist in diesem Build nicht verfügbar",
            ))
        }
    }

    /// Describe exactly one approved image without the chat prompt or transcript.
    pub async fn api_vision_observe(
        &self,
        choice: crate::ApiVisionChoice,
        image: PromptImage,
    ) -> Result<crate::ApiVisionObservation, MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            let model = link.backend.hybrid_model.clone().ok_or_else(|| {
                session_error("Die API-Bildanalyse ist in diesem Host nicht konfiguriert")
            })?;
            let stop = link.stop.clone();
            let runtime = self
                .runtime
                .as_ref()
                .ok_or_else(|| internal("Runtime stopped"))?;
            let work = runtime.spawn(async move {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => Err(MobileError::Disconnected),
                    result = crate::hybrid::api_observe(model, choice, image) => result,
                }
            });
            tokio_util::task::AbortOnDropHandle::new(work)
                .await
                .map_err(|_| internal("Vision task stopped"))?
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (choice, image);
            Err(session_error(
                "API-Bildanalyse ist in diesem Build nicht verfügbar",
            ))
        }
    }

    /// Sichtbare exakte Cloud-Modellrouten für ein einmaliges Opt-in, nur lokal.
    pub fn hybrid_vision_choices(&self) -> Result<Vec<crate::HybridVisionChoice>, MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            if let Some(model) = &link.backend.hybrid_model {
                return crate::hybrid::choices(model);
            }
        }
        Ok(Vec::new())
    }

    /// One-shot: the named cloud route only sees the approved images. The
    /// question and final generation remain on the pinned local Qwen.
    pub async fn hybrid_vision_reply(
        &self,
        choice: crate::HybridVisionChoice,
        images: Vec<PromptImage>,
        question: String,
        progress: Arc<dyn crate::HybridVisionProgress>,
    ) -> Result<String, MobileError> {
        #[cfg(feature = "local-host")]
        {
            let link = self.shared.state().active()?;
            let model = link.backend.hybrid_model.clone().ok_or_else(|| {
                session_error("Cloud-Bildanalyse ist nur im lokalen Chat verfügbar")
            })?;
            let stop = link.stop.clone();
            let runtime = self
                .runtime
                .as_ref()
                .ok_or_else(|| internal("Runtime stopped"))?;
            let work = runtime.spawn(async move {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => Err(MobileError::Disconnected),
                    result = crate::hybrid::reply(model, choice, images, question, progress) => result,
                }
            });
            tokio_util::task::AbortOnDropHandle::new(work)
                .await
                .map_err(|_| internal("Vision task stopped"))?
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (choice, images, question, progress);
            Err(session_error(
                "Cloud-Bildanalyse ist in diesem Build nicht verfügbar",
            ))
        }
    }

    /// Wie `submit`, mit Bildern am Prompt. Ohne Host-Feature `images` wird das ohne Anfrage abgelehnt.
    pub fn submit_with_images(
        &self,
        session_id: String,
        text: String,
        expected_head: SessionCursor,
        client_message_id: String,
        images: Vec<PromptImage>,
    ) -> Result<SubmitReceipt, MobileError> {
        self.submit_edit(
            session_id,
            text,
            expected_head,
            client_message_id,
            images,
            None,
        )
    }

    /// Sendet `text` neu und ersetzt dabei die frühere User-Nachricht `rewind_before` samt allem danach
    /// (Verlauf wird vor ihr abgeschnitten), statt eine zweite Nachricht anzuhängen. Ohne `rewind_before` wie `submit_with_images`.
    pub fn submit_edit(
        &self,
        session_id: String,
        text: String,
        expected_head: SessionCursor,
        client_message_id: String,
        images: Vec<PromptImage>,
        rewind_before: Option<String>,
    ) -> Result<SubmitReceipt, MobileError> {
        if let Some(target) = &rewind_before {
            if target.is_empty()
                || target.len() > 128
                || !target.bytes().all(|b| b.is_ascii_graphic())
            {
                return Err(session_error("Ungültige Nachrichten-Id"));
            }
        }
        let id = parse_session_id(session_id)?;
        if rewind_before.is_some() && !images.is_empty() {
            return Err(session_error(
                "Exact edit reuses the original stored images",
            ));
        }
        validate_submission(
            if rewind_before.is_some() && text.is_empty() {
                "retry"
            } else {
                &text
            },
            &client_message_id,
        )?;
        let images = validate_images(images)?;
        if !images.is_empty() && !self.supports_images() {
            return Err(MobileError::Denied {
                detail: NO_IMAGES_DETAIL.into(),
            });
        }
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            submit(
                shared,
                id,
                text,
                images,
                expected_head.into(),
                client_message_id,
                SubmitRoute::Normal { rewind_before },
            )
            .await
        })
    }

    /// Asks the host once more about a message with an unknown delivery, after a tap of the user.
    ///
    /// Id, draft and `original_head` are those of the first attempt, so a host that took the message
    /// answers from its receipt, and one that did not refuses it once the chat moved on. Nothing is
    /// forced, resumed or shown early. Every answer except `Accepted` keeps the message uncertain.
    pub fn recheck_submit(
        &self,
        session_id: String,
        text: String,
        original_head: SessionCursor,
        client_message_id: String,
        images: Vec<PromptImage>,
    ) -> Result<SubmitReceipt, MobileError> {
        let id = parse_session_id(session_id)?;
        validate_submission(&text, &client_message_id)?;
        let images = validate_images(images)?;
        if !images.is_empty() && !self.supports_images() {
            return Err(MobileError::Denied {
                detail: NO_IMAGES_DETAIL.into(),
            });
        }
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            submit(
                shared,
                id,
                text,
                images,
                original_head.into(),
                client_message_id,
                SubmitRoute::Recheck,
            )
            .await
        })
    }

    /// Ob der aktive Host Bilder am Prompt annimmt (Feature `images`). Ohne Verbindung `false`.
    pub fn supports_images(&self) -> bool {
        self.shared.state().active().is_ok_and(|link| {
            link.backend
                .features()
                .iter()
                .any(|f| f == features::IMAGES)
        })
    }

    /// Whether the current authority negotiated exact durable prompt rewrite.
    pub fn supports_exact_rewind(&self) -> bool {
        self.shared.state().active().is_ok_and(|link| {
            link.backend
                .features()
                .iter()
                .any(|f| f == features::EXACT_REWIND_V1)
        })
    }

    /// Whether this exact link can return a matching historical rewrite receipt.
    pub fn supports_exact_rewrite_receipts(&self) -> bool {
        self.shared.state().active().is_ok_and(|link| {
            link.backend
                .features()
                .iter()
                .any(|f| f == features::EXACT_REWIND_RECEIPT_V1)
        })
    }

    /// Setzt eine durch einen Host-Neustart unterbrochene Session fort (`session.resume`) und laedt den Verlauf neu.
    pub fn resume_session(&self, session_id: String) -> Result<(), MobileError> {
        let id = parse_session_id(session_id)?;
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            let link = shared.state().active()?;
            link.request(link.backend.port().resume(id.clone())).await?;
            let mut state = shared.state();
            if state.same_link(&link)
                && let Ok(session) = state.session_mut(&id)
            {
                session.mark_resumed();
                shared.notifier.session(id.as_str());
            }
            Ok(())
        })
    }

    /// Ob der aktive Host gespeicherte Prompt-Bilder ausliefert (Feature `media`). Ohne Verbindung `false`.
    pub fn supports_media(&self) -> bool {
        self.shared
            .state()
            .active()
            .is_ok_and(|link| link.backend.features().iter().any(|f| f == features::MEDIA))
    }

    /// Holt ein gespeichertes Prompt-Bild (`image_ref` aus `TranscriptEntry.images`) vom Host.
    /// Die Bytes sind das gespeicherte Bild; die App verkleinert beim Dekodieren.
    pub fn media_thumbnail(
        &self,
        session_id: String,
        image_ref: String,
    ) -> Result<PromptImage, MobileError> {
        let id = parse_session_id(session_id)?;
        let media: harw_protocol::MediaRef =
            serde_json::from_str(&image_ref).map_err(|_| MobileError::Denied {
                detail: "Ungueltige Bildreferenz".into(),
            })?;
        if !self.supports_media() {
            return Err(MobileError::Denied {
                detail: "Dieser Host liefert keine Bilder aus".into(),
            });
        }
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            let link = shared.state().active()?;
            let result = link
                .domain_request(link.backend.port().media_get(MediaGetParams {
                    session_id: id,
                    media,
                }))
                .await?;
            Ok(PromptImage {
                mime: result.mime,
                data_b64: result.data_b64,
            })
        })
    }

    pub fn interrupt(&self, session_id: String, turn_id: String) -> Result<(), MobileError> {
        let id = parse_session_id(session_id)?;
        let turn_id =
            TurnId::try_from_str(turn_id).map_err(|_| session_error("Invalid turn ID"))?;
        let link = {
            let state = self.shared.state();
            let link = state.active()?;
            if !link
                .backend
                .features()
                .iter()
                .any(|f| f == features::EXACT_TURN_INTERRUPT_V1)
            {
                return Err(MobileError::Denied {
                    detail: "This host does not support stopping an exact turn".into(),
                });
            }
            let session = state.session(&id)?;
            session.require_live()?;
            if !session.can_submit() || session.running_turn_id() != Some(&turn_id) {
                return Err(MobileError::Denied {
                    detail: "The displayed turn is no longer interruptible".into(),
                });
            }
            link
        };
        self.run(async move {
            let params = InterruptParams {
                session_id: id,
                turn_id: Some(turn_id),
            };
            link.request(link.backend.port().interrupt(params)).await
        })
    }

    /// Stops exactly `turn_id`. The host decides, also when this phone shows another turn or none.
    /// A lost answer is `Ambiguous`; the connection stays.
    pub fn interrupt_turn(
        &self,
        session_id: String,
        turn_id: String,
    ) -> Result<MobileInterruptOutcome, MobileError> {
        let id = parse_session_id(session_id)?;
        let turn_id =
            TurnId::try_from_str(turn_id).map_err(|_| session_error("Invalid turn ID"))?;
        self.run(interrupt_exact_turn(Arc::clone(&self.shared), id, turn_id))
    }

    pub fn decide(
        &self,
        session_id: String,
        approval_id: String,
        decision: ApprovalDecision,
    ) -> Result<ApprovalReceipt, MobileError> {
        self.respond_to_approval(
            parse_session_id(session_id)?,
            parse_approval_id(approval_id)?,
            decision,
            None,
            None,
        )
    }

    /// Answer the exact question displayed on this attached session visit.
    pub fn answer_question(
        &self,
        session_id: String,
        approval_id: String,
        reply: String,
        approval_visit: String,
    ) -> Result<ApprovalReceipt, MobileError> {
        let authorization = self.pin_approval_authorization_for_visit(
            session_id,
            approval_id,
            ApprovalDecision::Approved,
            Some(reply),
            approval_visit,
        )?;
        self.respond_pinned_approval(authorization)
    }

    /// Retain the displayed approval and its attachment during platform authentication.
    pub fn pin_approval_authorization_for_visit(
        &self,
        session_id: String,
        approval_id: String,
        decision: ApprovalDecision,
        reply: Option<String>,
        approval_visit: String,
    ) -> Result<Arc<MobileApprovalAuthorization>, MobileError> {
        if reply.as_ref().is_some_and(|text| text.len() > 32 * 1024) {
            return Err(MobileError::Denied {
                detail: "The response is too long.".into(),
            });
        }
        let session_id = parse_session_id(session_id)?;
        let approval_id = parse_approval_id(approval_id)?;
        let state = self.shared.state();
        let link = state.active()?;
        let session = state.session(&session_id)?;
        let visit = session.pin_approval_visit(
            &approval_id,
            decision.into(),
            reply.is_some(),
            &approval_visit,
        )?;
        let request = approval_identity(session, &approval_id)?;
        Ok(Arc::new(MobileApprovalAuthorization {
            pending: Mutex::new(Some(PinnedApproval {
                session_id,
                approval_id,
                decision,
                reply,
                source: PinnedApprovalSource {
                    link: Arc::downgrade(&link),
                    profile_epoch: state.profile_epoch,
                    visit,
                    request,
                },
            })),
        }))
    }

    /// Consume one authorization. An ambiguous reply requires a fresh review.
    pub fn respond_pinned_approval(
        &self,
        authorization: Arc<MobileApprovalAuthorization>,
    ) -> Result<ApprovalReceipt, MobileError> {
        let pending = authorization
            .pending
            .lock()
            .map_err(|_| internal("Approval authorization unavailable"))?
            .take()
            .ok_or_else(|| session_error("Select the approval again before responding"))?;
        self.respond_to_approval(
            pending.session_id,
            pending.approval_id,
            pending.decision,
            pending.reply,
            Some(pending.source),
        )
    }

    /// Registers the platform shell and file access used by the on-device agent's device
    /// tools. Call it before `connect_local`; `None` removes a handle.
    pub fn set_device_tools(
        &self,
        shell: Option<Arc<dyn crate::ShellExecutor>>,
        files: Option<Arc<dyn crate::FileAccess>>,
    ) {
        let mut handles = self
            .shared
            .device
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        handles.shell = shell;
        handles.files = files;
    }

    /// Gives the on-device assistant the owner's hosts; `None` takes them away. Every call ends
    /// the open visits, so call it again whenever profiles, pins or the identity change.
    /// `directory` is the private directory of the stored transfers.
    pub fn set_host_sources(
        &self,
        sources: Option<Arc<dyn crate::HostSources>>,
        directory: String,
    ) {
        self.shared
            .host_tools
            .set(sources, PathBuf::from(directory));
    }

    /// Whether this waiting approval is about the owner's hosts. Never blocks for long.
    pub fn is_host_approval(&self, session_id: String, approval_id: String) -> bool {
        self.host_approval(session_id, approval_id)
            .is_ok_and(|call| call.is_some())
    }

    /// What this waiting approval would do on the owner's hosts, with the difference of a text
    /// change. `None` for any other approval. It asks the host; call it off the main thread.
    pub fn host_question(
        &self,
        session_id: String,
        approval_id: String,
    ) -> Result<Option<crate::MobileHostReview>, MobileError> {
        let Some((tool, arguments)) = self.host_approval(session_id, approval_id)? else {
            return Ok(None);
        };
        #[cfg(all(unix, feature = "local-host"))]
        {
            let hub = Arc::clone(&self.shared.host_tools);
            self.run(async move {
                let review = crate::host_tools::review(hub, tool, arguments);
                Ok(tokio::time::timeout(HOST_QUESTION_TIMEOUT, review)
                    .await
                    .unwrap_or_else(|_| {
                        Some(crate::MobileHostReview::Refused {
                            detail: String::new(),
                        })
                    }))
            })
        }
        #[cfg(not(all(unix, feature = "local-host")))]
        {
            drop((tool, arguments));
            Ok(None)
        }
    }

    /// Registers the listener that hears pushed change signals.
    pub fn set_listener(&self, listener: Arc<dyn CoreListener>) {
        self.shared.notifier.set(listener);
    }

    /// Removes the listener; it is never called again once this returns.
    pub fn clear_listener(&self) {
        self.shared.notifier.clear();
    }

    /// Switches from any server to the on-device host kept under `files_dir`.
    pub fn connect_local(
        &self,
        files_dir: String,
        keystore: Arc<dyn PlatformKeystore>,
    ) -> Result<(), MobileError> {
        if !cfg!(feature = "local-host") {
            return Err(MobileError::Session {
                detail: LOCAL_HOST_UNAVAILABLE.into(),
            });
        }
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            let run = {
                let mut state = shared.state();
                let _ = state.apply_pending_revocation();
                state.stop("Switching to the on-device host");
                state.profile = None;
                state.profile_epoch = state.profile_epoch.wrapping_add(1);
                state.sessions.clear();
                state.detaching.clear();
                state.submissions.clear();
                let run = CancellationToken::new();
                state.run = Some(run.clone());
                state.phase = ConnectionPhase::Connecting;
                state.detail = Some("Starting the on-device host".into());
                state.attempt = 0;
                state.next_retry_at_ms = None;
                state.retryable_failure = false;
                state.route = None;
                shared.notify_link(&state);
                shared.notifier.sessions();
                run
            };
            let mut polls = 0_u32;
            loop {
                let stopping = shared.state().last_local.strong_count() > 0;
                if run.is_cancelled() {
                    return Err(MobileError::Disconnected);
                }
                if !stopping {
                    break;
                }
                if polls >= LOCAL_STOP_POLLS {
                    let detail = "the previous on-device host is still stopping";
                    fail_local(&shared, &run, detail.into());
                    return Err(session_error(detail));
                }
                polls += 1;
                tokio::time::sleep(LOCAL_STOP_POLL).await;
            }
            #[cfg(all(unix, feature = "local-host"))]
            shared
                .host_tools
                .set_chat_files(Arc::new(LocalChatFiles(Arc::downgrade(&shared))));
            let backend = match open_local(
                PathBuf::from(files_dir),
                keystore,
                requested_features(),
                shared.device_tools(),
                Arc::clone(&shared.host_tools),
            )
            .await
            {
                Ok(backend) => backend,
                Err(error) => {
                    fail_local(&shared, &run, error.to_string());
                    return Err(error);
                }
            };
            let (link, failure_rx) = {
                let mut state = shared.state();
                if run.is_cancelled() {
                    return Err(MobileError::Disconnected);
                }
                let (failure, failure_rx) = watch::channel(None);
                let link = Arc::new(Link {
                    overview_id: harw_types::SessionId::new().to_string(),
                    backend,
                    stop: run.child_token(),
                    failure,
                    attaching: Semaphore::new(4),
                    dod: None,
                });
                state.link = Some(Arc::clone(&link));
                state.last_local = Arc::downgrade(&link);
                state.phase = ConnectionPhase::Connected;
                state.route = None;
                state.detail = Some("On-device host".into());
                state.attempt = 0;
                state.next_retry_at_ms = None;
                state.retryable_failure = false;
                shared.notifier.status();
                shared.notifier.sessions();
                (link, failure_rx)
            };
            tokio::spawn(supervise_local(Arc::clone(&shared), link, failure_rx, run));
            Ok(())
        })
    }

    /// The host the phone currently talks to, if any.
    pub fn active_host(&self) -> Option<HostRef> {
        let state = self.shared.state();
        match state.active() {
            Ok(link) if link.backend.kind() == BackendKind::Local => Some(HostRef {
                id: "local".into(),
                kind: HostKind::Local,
                label: "Phone".into(),
                reachable: true,
            }),
            active => state.profile.as_ref().map(|profile| HostRef {
                id: "remote".into(),
                kind: HostKind::Server,
                label: profile.profile.label.clone(),
                reachable: active.is_ok(),
            }),
        }
    }
}

impl Drop for MobileCore {
    fn drop(&mut self) {
        self.shared.state().stop("Mobile core stopped");
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl MobileCore {
    /// The model of the on-device host if the active link leads to it.
    #[cfg(feature = "local-host")]
    pub(crate) fn on_device_model(
        &self,
        expected_link: Option<&str>,
    ) -> Result<Option<Arc<crate::local::SwitchingModel>>, MobileError> {
        let link = self.shared.state().active()?;
        link.require_visit(expected_link)?;
        Ok(link.backend.hybrid_model.clone())
    }

    /// One step of a hand-over to a server. The visit, the host, the right and
    /// all `needed` features are checked before it. The flag tells whether the
    /// request was started; only then can its outcome be unknown. Never repeated.
    pub(crate) fn hand_off_step<T, F>(
        &self,
        expected_link: &str,
        needed: &[&'static str],
        call: F,
    ) -> (Result<T, MobileError>, bool)
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn SessionPort) -> PortFuture<'a, T> + Send + 'static,
    {
        use std::sync::atomic::{AtomicBool, Ordering};

        let link = match self.hand_off_link(expected_link, needed) {
            Ok(link) => link,
            Err(error) => return (Err(error), false),
        };
        let shared = Arc::clone(&self.shared);
        let started = Arc::new(AtomicBool::new(false));
        let sending = Arc::clone(&started);
        let result = self.run(async move {
            if link.stop.is_cancelled() {
                return Err(MobileError::Disconnected);
            }
            sending.store(true, Ordering::SeqCst);
            let value = link.request(call(link.backend.port())).await?;
            shared.notifier.sessions();
            Ok(value)
        });
        (result, started.load(Ordering::SeqCst))
    }

    fn hand_off_link(
        &self,
        expected: &str,
        needed: &[&'static str],
    ) -> Result<Arc<Link>, MobileError> {
        let link = self.shared.state().active()?;
        link.require_visit(Some(expected))?;
        let denied = |detail: &str| MobileError::Denied {
            detail: detail.into(),
        };
        if link.backend.kind() != BackendKind::Remote {
            return Err(denied("A job can only be handed to a server"));
        }
        if !link.backend.granted().steer {
            return Err(denied("This device cannot create sessions"));
        }
        for feature in needed {
            if !link.backend.features().iter().any(|have| have == feature) {
                return Err(if *feature == features::PROJECTS {
                    denied(NO_PROJECTS_DETAIL)
                } else {
                    denied("This server does not support choosing an agent")
                });
            }
        }
        Ok(link)
    }

    fn respond_to_approval(
        &self,
        id: SessionId,
        approval: ApprovalId,
        decision: ApprovalDecision,
        reason: Option<String>,
        pinned: Option<PinnedApprovalSource>,
    ) -> Result<ApprovalReceipt, MobileError> {
        let shared = Arc::clone(&self.shared);
        self.run(async move {
            let _reply = shared.approval_replies.read().await;
            let decision = decision.into();
            let (link, visit, request_identity, attempt, profile_epoch) = {
                let mut state = shared.state();
                let link = state.active()?;
                let session = state.session(&id)?;
                let visit = session.approval_visit().clone();
                let request = session
                    .approval_request(&approval)
                    .ok_or_else(approval_unavailable)?;
                let request_identity = ApprovalRequestIdentity::from_request(request)
                    .ok_or_else(approval_unavailable)?;
                if pinned.as_ref().is_some_and(|source| {
                    source.profile_epoch != state.profile_epoch
                        || !Weak::ptr_eq(&source.link, &Arc::downgrade(&link))
                        || !Arc::ptr_eq(&source.visit, &visit)
                        || request_identity != source.request
                }) || (pinned.is_none() && request.kind.question_arguments().is_some())
                {
                    return Err(MobileError::Denied {
                        detail: "Select the approval on its current attachment before responding."
                            .into(),
                    });
                }
                let attempt = state.session_mut(&id)?.begin_decision(
                    &approval,
                    decision,
                    reason.is_some(),
                )?;
                shared.notifier.session(id.as_str());
                (link, visit, request_identity, attempt, state.profile_epoch)
            };
            let result = tokio::select! {
                biased;
                () = visit.cancelled() => Err(unconfirmed_approval()),
                reply = link.approval_request(link.backend.port().respond(ApprovalRespondParams {
                    request_id: approval.clone(),
                    decision,
                    reason,
                })) => reply,
            };
            {
                let mut state = shared.state();
                let same_visit = state.same_link(&link);
                if state.profile_epoch == profile_epoch
                    && state.active().is_ok_and(|active| {
                        active.backend.host_epoch() == link.backend.host_epoch()
                    })
                    && let Ok(session) = state.session_mut(&id)
                {
                    let same_visit = same_visit && Arc::ptr_eq(&visit, session.approval_visit());
                    if same_visit {
                        session.release_decision(&approval, &attempt);
                    }
                    let terminal = matches!(
                        &result,
                        Ok(RespondResult::Resolved
                            | RespondResult::AlreadyResolved { .. }
                            | RespondResult::Expired)
                    );
                    let ambiguous = matches!(&result, Err(MobileError::Ambiguous { .. }));
                    if terminal {
                        session.reconcile_confirmed_approval(&id, request_identity);
                    } else if ambiguous {
                        session.reconcile_uncertain_approval(&id, &request_identity);
                    }
                    if same_visit || terminal || ambiguous {
                        shared.notifier.session(id.as_str());
                    }
                }
            }
            let (outcome, detail) = match result? {
                RespondResult::Resolved => (ApprovalOutcome::Resolved, None),
                RespondResult::AlreadyResolved { by } => {
                    (ApprovalOutcome::AlreadyResolved, Some(by))
                }
                RespondResult::Expired => (ApprovalOutcome::Expired, None),
                RespondResult::Denied { reason } => (ApprovalOutcome::Denied, Some(reason)),
            };
            Ok(ApprovalReceipt { outcome, detail })
        })
    }

    fn replace_route_consent(&self, consent: Option<(ValidatedProfile, RoutePreference)>) {
        let mut state = self.shared.state();
        let prior = state.active_preference();
        let replacing_profile = consent.as_ref().is_some_and(|(selection, _)| {
            state
                .profile
                .as_ref()
                .is_some_and(|active| !active.same_route_authority(selection))
        });
        state.route_consent = consent;
        state.route_policy_epoch = state.route_policy_epoch.wrapping_add(1);
        #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
        if state.run.is_none() || replacing_profile || state.active_preference() != prior {
            self.shared.dialer.retire_managed_network();
        }
        if state.profile.is_some()
            && (state.run.is_some() || state.retryable_failure)
            && (replacing_profile || state.active_preference() != prior)
        {
            // Invalidate cached fallback plans and independent control requests
            // before a new policy is reported to the UI.
            state.stop("Gateway route policy changed; reconnect explicitly");
            state.phase = ConnectionPhase::Disconnected;
            state.retryable_failure = false;
            state.next_retry_at_ms = None;
            state.detail = Some("Gateway route policy changed; reconnect explicitly".into());
            self.shared.notify_link(&state);
            self.shared.notifier.sessions();
        }
        self.shared.notifier.status();
    }

    fn provider_call(
        &self,
        profile: ServerProfile,
        method: Method,
        body: NodeBody,
    ) -> Result<ChatgptProviderStatus, MobileError> {
        let consent = ValidatedProfile::new(profile)?;
        let (stop, route, selected) = {
            let state = self.shared.state();
            let link = state.active()?;
            if !state
                .profile
                .as_ref()
                .is_some_and(|selected| selected.same_route_authority(&consent))
            {
                return Err(MobileError::InvalidProfile {
                    detail: "The selected server changed after ChatGPT authorization".into(),
                });
            }
            let selected = state
                .profile
                .clone()
                .ok_or_else(|| MobileError::InvalidProfile {
                    detail: "The selected server changed after ChatGPT authorization".into(),
                })?;
            let route = state.route.ok_or(MobileError::Disconnected)?;
            if !route_plan(state.preference_for(&selected), &selected)?.contains(&route) {
                return Err(MobileError::Denied {
                    detail: "Gateway route is no longer authorized".into(),
                });
            }
            (link.stop.clone(), route, selected)
        };
        self.run(request_provider(
            self.shared.dialer.clone(),
            route,
            self.local.clone(),
            selected,
            stop,
            method,
            body,
        ))
    }

    fn start_connection(
        &self,
        profile: Option<ValidatedProfile>,
        automatic_route_epoch: Option<u64>,
    ) -> Result<(), MobileError> {
        let shared = Arc::clone(&self.shared);
        let local = self.local.clone();
        let label = self.enrollment.label.clone();
        self.run(async move {
            let explicit_reconnect = profile.is_none();
            let (run, profile) = {
                let mut state = shared.state();
                if state.apply_pending_revocation() {
                    shared.notifier.status();
                    shared.notifier.sessions();
                }
                if automatic_route_epoch.is_some_and(|epoch| {
                    epoch != state.route_policy_epoch
                        || state.phase != ConnectionPhase::Failed
                        || !state.retryable_failure
                }) {
                    return Ok(());
                }
                let profile = profile.or_else(|| state.profile.clone()).ok_or_else(|| {
                    MobileError::InvalidProfile {
                        detail: "Select a server profile before connecting".into(),
                    }
                })?;
                if local.node_id() == &profile.expected_node {
                    return Err(MobileError::InvalidProfile {
                        detail: "Server and phone must have different node identities".into(),
                    });
                }
                let routes = shared.dialer.session_routes(
                    state.preference_for(&profile),
                    &profile,
                    &local,
                )?;
                let same_profile = state
                    .profile
                    .as_ref()
                    .is_some_and(|old| old.same_route_authority(&profile));
                if same_profile
                    && !explicit_reconnect
                    && state.active().is_ok()
                    && state.route.is_some_and(|route| routes.contains(&route))
                {
                    #[cfg(feature = "onion")]
                    if state
                        .profile
                        .as_ref()
                        .is_none_or(|old| old.profile != profile.profile)
                    {
                        state.owner_status_scope.cancel();
                        state.owner_status_scope = CancellationToken::new();
                    }
                    state.profile = Some(profile);
                    shared.notifier.status();
                    return Ok(());
                }
                state.stop("Connection is being restarted");
                #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
                shared.dialer.retire_managed_network();
                if !same_profile {
                    state.sessions.clear();
                    state.detaching.clear();
                    state.submissions.clear();
                    state.profile_epoch = state.profile_epoch.wrapping_add(1);
                }
                let run = CancellationToken::new();
                state.run = Some(run.clone());
                state.profile = Some(profile.clone());
                state.phase = if explicit_reconnect {
                    ConnectionPhase::Reconnecting
                } else {
                    ConnectionPhase::Connecting
                };
                state.detail = None;
                state.attempt = 0;
                state.next_retry_at_ms = None;
                state.retryable_failure = false;
                shared.notify_link(&state);
                if !same_profile {
                    shared.notifier.sessions();
                }
                (run, profile)
            };
            let (first_tx, first_rx) = oneshot::channel();
            tokio::spawn(drive_connection(
                shared, local, label, profile, run, first_tx,
            ));
            first_rx
                .await
                .map_err(|_| internal("Connection task stopped"))?
        })
    }

    /// Active link for a project mutation; a minor-2 host is refused without a request.
    fn projects_link(&self) -> Result<Arc<Link>, MobileError> {
        let link = self.shared.state().active()?;
        if link_supports_projects(&link) {
            Ok(link)
        } else {
            Err(MobileError::Denied {
                detail: NO_PROJECTS_DETAIL.into(),
            })
        }
    }

    /// Bruecke fuer crate::manage: aktive Verbindung, Feature-Pruefung ohne Anfrage, Anfrage mit Timeout/Revocation.
    pub(crate) fn manage_call<T, F>(&self, feature: &'static str, call: F) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn SessionPort) -> PortFuture<'a, T> + Send + 'static,
    {
        self.manage_call_routed(feature, false, None, call)
    }

    pub(crate) fn manage_call_routed<T, F>(
        &self,
        feature: &'static str,
        isolated: bool,
        expected_link: Option<&str>,
        call: F,
    ) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn SessionPort) -> PortFuture<'a, T> + Send + 'static,
    {
        // The check and the request share this exact Arc. Reconnecting after
        // the UI captured a row cannot retarget it to another host or session.
        let link = self.shared.state().active()?;
        link.require_visit(expected_link)?;
        if !link.backend.features().iter().any(|f| f == feature) {
            let detail = if feature == features::STEPUP {
                crate::manage::NO_STEPUP_DETAIL
            } else {
                crate::manage::NO_MANAGE_DETAIL
            };
            return Err(MobileError::Denied {
                detail: detail.into(),
            });
        }
        self.run(async move {
            let request = call(link.backend.port());
            if isolated {
                link.domain_request(request).await
            } else {
                link.request(request).await
            }
        })
    }

    /// Hat der Host `feature` bei `session.hello` gewaehrt? Ohne Verbindung `false`. Nie ein Fehler.
    pub(crate) fn feature_granted(&self, feature: &str) -> bool {
        self.shared
            .state()
            .active()
            .is_ok_and(|link| link.backend.features().iter().any(|f| f == feature))
    }

    /// Features/Caps der aktiven Verbindung, ohne Verbindung Default. Nie ein Fehler.
    pub(crate) fn manage_support_now(&self) -> ManageSupport {
        let Ok(link) = self.shared.state().active() else {
            return ManageSupport::default();
        };
        let has = |f: &str| link.backend.features().iter().any(|x| x == f);
        let caps = link.backend.granted();
        ManageSupport {
            manage: has(features::MANAGE),
            stepup: has(features::MANAGE) && has(features::STEPUP),
            observe: caps.observe,
            steer: caps.steer,
            approve: caps.approve,
            control: caps.control,
        }
    }

    /// Tool and arguments of a waiting approval about the owner's hosts.
    fn host_approval(
        &self,
        session_id: String,
        approval_id: String,
    ) -> Result<Option<(String, serde_json::Value)>, MobileError> {
        let session = parse_session_id(session_id)?;
        let approval = parse_approval_id(approval_id)?;
        let state = self.shared.state();
        let request = state.session(&session)?.approval_request(&approval);
        Ok(match request.map(|request| &request.kind) {
            Some(harw_protocol::ApprovalKind::DynamicTool {
                tool_name,
                arguments,
                ..
            }) if tool_name.starts_with("hosts.") => Some((tool_name.clone(), arguments.clone())),
            _ => None,
        })
    }

    fn run<T, F>(&self, operation: F) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, MobileError>> + Send + 'static,
    {
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| internal("Runtime stopped"))?;
        if Handle::try_current().is_ok_and(|handle| handle.id() == runtime.handle().id()) {
            return Err(internal(
                "Call synchronous mobile methods from a platform thread",
            ));
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        runtime.spawn(async move {
            let _ = sender.send(operation.await);
        });
        receiver
            .recv()
            .map_err(|_| internal("Background task stopped"))?
    }
}

/// The one file of this name that a person attached to a chat: item, index and file.
/// `Err`: different files share the name.
#[cfg(all(unix, feature = "local-host"))]
fn attached_file(
    rows: Vec<crate::TranscriptEntry>,
    name: &str,
) -> Result<Option<(String, usize, crate::MobileChatFile)>, ()> {
    let mut found: Option<(String, usize, crate::MobileChatFile)> = None;
    for row in rows {
        if row.kind != crate::TranscriptKind::User {
            continue;
        }
        for (index, file) in row.files.into_iter().enumerate() {
            if file.name != name {
                continue;
            }
            if found
                .as_ref()
                .is_some_and(|(_, _, other)| other.sha256 != file.sha256)
            {
                return Err(());
            }
            found = Some((row.id.clone(), index, file));
        }
    }
    Ok(found)
}

/// Attachments of the open on-device chats, for `hosts.copy`.
#[cfg(all(unix, feature = "local-host"))]
struct LocalChatFiles(Weak<Shared>);

#[cfg(all(unix, feature = "local-host"))]
impl LocalChatFiles {
    const NOT_FOUND: &str = "This chat has no attached file with exactly this name, or the chat \
        is not open now. Nothing was started. The owner attaches the file to this chat with the \
        picker.";
    const AMBIGUOUS: &str = "Different files of this name are attached to this chat. Nothing was \
        started. The owner attaches the wanted file again under another name.";
    const UNREADABLE: &str = "The attached file cannot be read now. Nothing was started. Try \
        again later.";
    const BUSY_TRIES: u32 = 5;
    const BUSY_PAUSE: Duration = Duration::from_millis(200);

    async fn read(
        &self,
        session: SessionId,
        name: String,
        to: PathBuf,
    ) -> Result<(), harw_tool_hosts::HostFail> {
        use aws_lc_rs::digest::{Context, SHA256};
        use base64::Engine as _;
        use harw_protocol::session_wire::{
            FileReadParams, MAX_SESSION_FILE_BYTES, SESSION_FILE_CHUNK_BYTES, SessionFileRef,
        };
        use tokio::io::AsyncWriteExt as _;

        use crate::host_tools::notice;

        let unreadable = || notice(Self::UNREADABLE);
        let missing = || notice(Self::NOT_FOUND);
        let shared = self.0.upgrade().ok_or_else(missing)?;
        let (link, item_id, index, file) = {
            let state = shared.state();
            let link = state.active().map_err(|_| missing())?;
            if link.backend.kind() != BackendKind::Local {
                return Err(missing());
            }
            let chat = state.session(&session).map_err(|_| missing())?;
            let rows = chat.snapshot(&session, true).transcript;
            let (item, index, file) = attached_file(rows, &name)
                .map_err(|()| notice(Self::AMBIGUOUS))?
                .ok_or_else(missing)?;
            let item = harw_types::ItemId::try_from_str(item).map_err(|_| missing())?;
            (link, item, index, SessionFileRef::from(file))
        };
        let current = || {
            let state = shared.state();
            state.same_link(&link)
                && state
                    .session(&session)
                    .is_ok_and(|chat| chat.contains_chat_file(&session, &item_id, index, &file))
        };
        if !current() {
            return Err(missing());
        }
        let attachment_index = u32::try_from(index).map_err(|_| missing())?;
        if file.size_bytes > MAX_SESSION_FILE_BYTES || file.file_id.is_empty() {
            return Err(unreadable());
        }
        let mut output = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&to)
            .await
            .map_err(|_| unreadable())?;
        let mut digest = Context::new(&SHA256);
        let mut offset = 0_u64;
        let mut busy = 0;
        loop {
            let part = link
                .domain_request_with_timeout(
                    chat_files::FILE_REQUEST_TIMEOUT,
                    link.backend.port().file_read(FileReadParams {
                        session_id: session.clone(),
                        item_id: item_id.clone(),
                        attachment_index,
                        offset,
                    }),
                )
                .await;
            let part = match part {
                Ok(part) => part,
                // The running turn moved the chat on; reading has no effect.
                Err(MobileError::Busy { .. }) if busy < Self::BUSY_TRIES => {
                    busy += 1;
                    tokio::time::sleep(Self::BUSY_PAUSE).await;
                    continue;
                }
                Err(_) => return Err(unreadable()),
            };
            busy = 0;
            let left = file.size_bytes - offset;
            if part.offset != offset
                || part.file != file
                || part.data_b64.len() > SESSION_FILE_CHUNK_BYTES.div_ceil(3) * 4
            {
                return Err(unreadable());
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(part.data_b64)
                .map_err(|_| unreadable())?;
            if (bytes.is_empty() && left != 0)
                || bytes.len() > SESSION_FILE_CHUNK_BYTES
                || bytes.len() as u64 > left
            {
                return Err(unreadable());
            }
            output.write_all(&bytes).await.map_err(|_| unreadable())?;
            digest.update(&bytes);
            offset += bytes.len() as u64;
            if offset == file.size_bytes {
                break;
            }
        }
        if hex::encode(digest.finish().as_ref()) != file.sha256 {
            return Err(unreadable());
        }
        output.sync_all().await.map_err(|_| unreadable())?;
        if !current() {
            return Err(missing());
        }
        Ok(())
    }
}

#[cfg(all(unix, feature = "local-host"))]
impl crate::host_tools::ChatFiles for LocalChatFiles {
    fn fetch(
        &self,
        session: SessionId,
        name: String,
        to: PathBuf,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), harw_tool_hosts::HostFail>> + Send + '_>>
    {
        Box::pin(self.read(session, name, to))
    }
}

/// Handshake options of the visible link and of its planned successor.
fn session_options(label: &str) -> ConnectOptions {
    let mut options = ConnectOptions::new(label);
    options.requested_caps = Some(ClientCaps::ALL);
    options.features = requested_features();
    options = options.with_uia_models_stepup();
    options
        .features
        .push(features::CLOUD_ASSISTANT_V1.to_owned());
    options
        .features
        .push(features::CLOUD_ASSISTANT_RECALL_V1.to_owned());
    options
        .features
        .push(features::CLOUD_ASSISTANT_MODELS_V1.to_owned());
    options
        .features
        .push(features::CLOUD_ASSISTANT_SHARED_V1.to_owned());
    options
        .features
        .push(features::CLOUD_ASSISTANT_CANCEL_V1.to_owned());
    options
        .features
        .push(harw_protocol::device_access::FEATURE.to_owned());
    options
}

/// The connection behind the visible link, as its driver owns it.
struct Primary<'a> {
    link: Arc<Link>,
    /// Set for unmanaged routes; see [`Dialer::connect_session`].
    connection: Option<Arc<RemoteConnection>>,
    failure: watch::Receiver<Option<LinkIssue>>,
    /// Records the end of an Onion route when it drops.
    _onion: Option<OnionDiagnostic<'a>>,
}

/// The Session connection of `backend`; `None` for the on-device host.
fn session_connection<'a>(
    backend: &'a Backend,
    held: Option<&'a RemoteConnection>,
) -> Option<&'a RemoteConnection> {
    held.or_else(|| backend.isolated_anchor())
}

async fn drive_connection(
    shared: Arc<Shared>,
    local: LocalNode,
    label: String,
    profile: ValidatedProfile,
    run: CancellationToken,
    first: oneshot::Sender<Result<(), MobileError>>,
) {
    let mut first = Some(first);
    let mut retry = 0_u32;
    let mut initial_retries = 0_u32;
    let mut delay = Duration::ZERO;
    let mut entropy = [0_u8; 8];
    let _ = aws_lc_rs::rand::fill(&mut entropy);
    let entropy = u64::from_ne_bytes(entropy);
    loop {
        if !delay.is_zero() {
            {
                let mut state = shared.state();
                if run.is_cancelled() {
                    break;
                }
                state.attempt = retry;
                state.next_retry_at_ms = Some(
                    now_ms().saturating_add(delay.as_millis().min(u128::from(u64::MAX)) as u64),
                );
                shared.notifier.status();
            }
            let woken = tokio::select! {
                () = run.cancelled() => break,
                () = tokio::time::sleep(delay) => false,
                () = shared.wake.notified() => true,
            };
            if woken {
                retry = 0;
            }
            delay = Duration::ZERO;
            let mut state = shared.state();
            if run.is_cancelled() {
                break;
            }
            state.attempt = retry;
            state.next_retry_at_ms = None;
            shared.notifier.status();
        } else if run.is_cancelled() {
            break;
        }
        let options = session_options(&label);
        let plan = {
            let preference = shared.state().preference_for(&profile);
            shared.dialer.session_routes(preference, &profile, &local)
        };
        let routes = match plan {
            Ok(routes) => routes,
            Err(error) => {
                let detail = match error {
                    MobileError::InvalidProfile { detail } => detail,
                    other => other.to_string(),
                };
                let mut state = shared.state();
                if run.is_cancelled() {
                    break;
                }
                state.detail = Some(detail.clone());
                state.phase = ConnectionPhase::Failed;
                state.retryable_failure = false;
                state.next_retry_at_ms = None;
                shared.notifier.status();
                if let Some(first) = first.take() {
                    let _ = first.send(Err(MobileError::Connect { detail }));
                }
                return;
            }
        };
        let mut failures: Vec<(ConnectionRoute, RemoteError)> = Vec::new();
        let mut connected = None;
        let mut cancelled = false;
        for route in routes {
            {
                let mut state = shared.state();
                if run.is_cancelled() {
                    cancelled = true;
                    break;
                }
                state.route = Some(route);
                shared.notifier.status();
            }
            let mut onion = if route == ConnectionRoute::Onion {
                shared.diagnostics.begin_onion()
            } else {
                None
            };
            let attempt = tokio::select! {
                biased;
                () = run.cancelled() => None,
                result = shared.dialer.connect_session(route, &profile, &local, options.clone()) => Some(result),
            };
            match attempt {
                Some(Ok(connection)) => {
                    if let Some(diagnostic) = &mut onion {
                        diagnostic.connected();
                    }
                    connected = Some((connection, onion, route));
                    break;
                }
                Some(Err(error)) => {
                    let disposition = dial_failure(&error);
                    if let Some(diagnostic) = &mut onion {
                        diagnostic.failed(
                            onion_failure_stage(&error),
                            disposition == DialFailure::Retry,
                        );
                    }
                    let stop = disposition == DialFailure::Final;
                    failures.push((route, error));
                    if stop {
                        break;
                    }
                }
                None => {
                    if let Some(diagnostic) = &mut onion {
                        diagnostic.cancelled();
                    }
                    cancelled = true;
                    break;
                }
            }
        }
        if cancelled {
            break;
        }
        let ((backend, connection), onion, route) = match connected {
            Some(connection) => connection,
            None => {
                let detail = failure_detail(&failures);
                let kind = attempt_failure(&failures);
                let mut state = shared.state();
                if run.is_cancelled() {
                    break;
                }
                state.detail = Some(detail.clone());
                shared.notifier.status();
                if !should_retry_dial(first.is_some(), initial_retries, retry, &failures, &kind) {
                    state.phase = ConnectionPhase::Failed;
                    state.retryable_failure = kind == DialFailure::Retry;
                    state.next_retry_at_ms = None;
                    if let Some(first) = first.take() {
                        let _ = first.send(Err(MobileError::Connect { detail }));
                    }
                    return;
                }
                if first.is_some() {
                    initial_retries = initial_retries.saturating_add(1);
                }
                delay = retry_delay(retry, entropy);
                retry = retry.saturating_add(1);
                continue;
            }
        };
        let dod = dod_link::DodLink::new(route, &profile, &backend).map(Arc::new);
        let (failure, failure_rx) = watch::channel(None);
        let link = Arc::new(Link {
            overview_id: harw_types::SessionId::new().to_string(),
            backend,
            stop: run.child_token(),
            failure,
            // Bulk reattachment leaves request capacity for user actions.
            attaching: Semaphore::new(4),
            dod,
        });
        {
            let mut state = shared.state();
            if run.is_cancelled() {
                break;
            }
            state.phase = ConnectionPhase::Connected;
            state.attempt = 0;
            state.next_retry_at_ms = None;
            state.retryable_failure = false;
            state.detail = fallback_note(&failures, state.route);
            state.link = Some(Arc::clone(&link));
            for (id, session) in &mut state.sessions {
                start_attachment(&shared, session, id.clone(), Arc::clone(&link));
            }
            shared.notifier.status();
            shared.notifier.sessions();
        }
        if let Some(first) = first.take() {
            let _ = first.send(Ok(()));
        }
        let mut primary = Primary {
            link,
            connection,
            failure: failure_rx,
            _onion: onion,
        };
        let issue = loop {
            // The monitor goes first: a dying link drops a running renewal and
            // takes the ordinary reconnect below.
            let next = tokio::select! {
                biased;
                issue = monitor_connection(&primary.link, &mut primary.failure, &run) => break issue,
                next = renew_connection(
                    &shared,
                    &local,
                    &label,
                    &profile,
                    route,
                    &run,
                    &primary.link,
                    session_connection(&primary.link.backend, primary.connection.as_deref()),
                ) => next,
            };
            primary = next;
        };
        let Some(issue) = issue else {
            break;
        };
        drop(primary);
        {
            let mut state = shared.state();
            if run.is_cancelled() {
                break;
            }
            if issue.disposition == LinkDisposition::Revoked {
                state.revoke(issue.detail);
                shared.notifier.status();
                shared.notifier.sessions();
                return;
            }
            state.clear_link(&issue.detail);
            state.detail = Some(issue.detail);
            if issue.disposition == LinkDisposition::Final {
                state.phase = ConnectionPhase::Failed;
                state.retryable_failure = false;
                state.next_retry_at_ms = None;
                shared.notify_link(&state);
                return;
            }
            state.phase = ConnectionPhase::Reconnecting;
            shared.notify_link(&state);
        }
        if let LinkDisposition::Retry(retry_after) = issue.disposition {
            delay = retry_delay(0, entropy).max(retry_after);
        }
        retry = 1;
    }
    if let Some(first) = first.take() {
        let _ = first.send(Err(MobileError::Disconnected));
    }
}

fn dial_detail(error: &RemoteError) -> String {
    match error {
        RemoteError::Connect(detail)
            if detail == "upgrade: peer did not switch protocols (status 403)" =>
        {
            "The server refused this device (status 403). Check the enrollment and server device registry.".into()
        }
        _ => error.to_string(),
    }
}

/// Joins every route failure of one dial attempt into a user-facing detail.
fn failure_detail(failures: &[(ConnectionRoute, RemoteError)]) -> String {
    failures
        .iter()
        .map(|(route, error)| format!("{}: {}", route_label(*route), dial_detail(error)))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Visible note for a link that only came up after earlier routes failed.
fn fallback_note(
    failures: &[(ConnectionRoute, RemoteError)],
    route: Option<ConnectionRoute>,
) -> Option<String> {
    let route = route?;
    if failures.is_empty() {
        return None;
    }
    let via = match route {
        ConnectionRoute::Direct => "directly".to_owned(),
        ConnectionRoute::Onion => format!("via {}", route_label(route)),
    };
    Some(format!(
        "{} unavailable, connected {via} ({})",
        failures
            .iter()
            .map(|(failed, _)| route_label(*failed))
            .collect::<Vec<_>>()
            .join(", "),
        failure_detail(failures)
    ))
}

/// Initial Onion recovery is bounded independently of network wakeups, which
/// may reset the ordinary reconnect backoff counter. Direct-only initial
/// connections retain their previous fail-fast behavior.
fn should_retry_dial(
    initial: bool,
    initial_retries: u32,
    retry: u32,
    failures: &[(ConnectionRoute, RemoteError)],
    disposition: &DialFailure,
) -> bool {
    if *disposition != DialFailure::Retry {
        return false;
    }
    if initial {
        return initial_retries < MAX_INITIAL_ONION_RETRIES
            && failures.iter().any(|(route, error)| {
                *route == ConnectionRoute::Onion && dial_failure(error) == DialFailure::Retry
            });
    }
    retry < MAX_RECONNECT_ATTEMPTS
}

/// Until the remote transport exposes typed stages, report only known
/// prefixes and never export the error string itself.
fn onion_failure_stage(error: &RemoteError) -> OnionFailureStage {
    let RemoteError::Connect(detail) = error else {
        return OnionFailureStage::Unknown;
    };
    if detail.starts_with("tor: tor bootstrap") {
        OnionFailureStage::TorBootstrap
    } else if detail.starts_with("tor: onion connect") {
        OnionFailureStage::OnionStream
    } else if detail.starts_with("node transport:") {
        OnionFailureStage::NodeTransport
    } else if detail.starts_with("upgrade:") {
        OnionFailureStage::Upgrade
    } else if detail.starts_with("session.hello") {
        OnionFailureStage::SessionHello
    } else {
        OnionFailureStage::Unknown
    }
}

/// Whether a dial attempt whose every route failed is worth retrying later.
fn attempt_failure(failures: &[(ConnectionRoute, RemoteError)]) -> DialFailure {
    let mut retry = false;
    for (_, error) in failures {
        match dial_failure(error) {
            DialFailure::Final => return DialFailure::Final,
            DialFailure::Retry => retry = true,
            DialFailure::Unavailable => {}
        }
    }
    if retry {
        DialFailure::Retry
    } else {
        DialFailure::Final
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DialFailure {
    /// Transient; a later attempt over this route may succeed.
    Retry,
    /// This route cannot work in the current setup; try the next route but
    /// do not schedule a retry for it.
    Unavailable,
    /// The server refused this device (node handshake, TLS configuration,
    /// hello denied, HTTP 4xx); stop trying further routes. Tor setup errors
    /// are never `Final` for a route: they are `Unavailable`, so Auto still
    /// falls back to the direct route.
    Final,
}

/// Tor setup failures that no retry can fix without user or build changes.
const TOR_SETUP_FAILURES: [&str; 5] = [
    "tor: Tor storage is not configured",
    "tor: tor configuration:",
    "tor: no rustls crypto provider",
    "tor: invalid onion locator:",
    "tor: this build's Tor",
];

fn dial_failure(error: &RemoteError) -> DialFailure {
    // The transport authenticates the host before upgrade. Its current
    // RemoteError flattens auth and HTTP failures into stable messages.
    let RemoteError::Connect(detail) = error else {
        return DialFailure::Final;
    };
    if TOR_SETUP_FAILURES
        .iter()
        .any(|prefix| detail.starts_with(prefix))
    {
        return DialFailure::Unavailable;
    }
    // An upgrade refusal is terminal for this dial. HTTP 403 can also
    // represent a missing/invalid registry; it is not a revocation signal.
    if detail.starts_with("node transport: node handshake:")
        || detail.starts_with("node transport: tls configuration:")
        || detail == "session.hello failed: session access revoked"
        || detail.starts_with("session.hello failed: session call denied:")
        || detail.starts_with("upgrade: peer did not switch protocols (status 4")
            && !detail.ends_with("429)")
    {
        DialFailure::Final
    } else {
        DialFailure::Retry
    }
}

async fn monitor_connection(
    link: &Link,
    failure: &mut watch::Receiver<Option<LinkIssue>>,
    run: &CancellationToken,
) -> Option<LinkIssue> {
    loop {
        tokio::select! {
            biased;
            () = run.cancelled() => return None,
            () = link.backend.wait_for_peer_revocation() => return Some(LinkIssue::revoked()),
            changed = failure.changed() => {
                changed.ok()?;
                if let Some(issue) = failure.borrow_and_update().clone() {
                    return Some(issue);
                }
            }
            () = tokio::time::sleep(PROBE_INTERVAL) => {
                if let Some(anchor) = link.backend.isolated_anchor() {
                    if anchor.check_session_link(SESSION_SILENCE).is_err() {
                        return Some(if anchor.peer_revoked() {
                            LinkIssue::revoked()
                        } else {
                            LinkIssue::transport("Session connection ended".into())
                        });
                    }
                } else if let Err(MobileError::Session { detail }) =
                    link.request(link.backend.port().list()).await
                {
                    link.fail(LinkIssue::protocol(detail));
                }
            }
        }
    }
}

/// Waits until the Session connection is due for renewal and returns its
/// successor once every open chat runs there. A failed attempt only postpones
/// the next one; the pause is kept by the connection itself.
#[allow(clippy::too_many_arguments)]
async fn renew_connection<'a>(
    shared: &'a Arc<Shared>,
    local: &LocalNode,
    label: &str,
    profile: &ValidatedProfile,
    route: ConnectionRoute,
    run: &CancellationToken,
    old: &Arc<Link>,
    connection: Option<&RemoteConnection>,
) -> Primary<'a> {
    let Some(connection) = connection else {
        return std::future::pending().await;
    };
    loop {
        connection.wait_for_renewal().await;
        if let Some(next) =
            open_successor(shared, local, label, profile, route, run, old, connection).await
        {
            return next;
        }
        connection.renewal_failed();
    }
}

/// The diagnostics of a successor's Onion dial. A dying link drops the whole
/// renewal, so a dial without an outcome is recorded as cancelled on drop.
struct SuccessorDial<'a>(Option<OnionDiagnostic<'a>>);

impl Drop for SuccessorDial<'_> {
    fn drop(&mut self) {
        if let Some(diagnostic) = &mut self.0 {
            // Without effect once the dial has connected or failed.
            diagnostic.cancelled();
        }
    }
}

/// Dials a successor over the same route while `old` stays in service, and
/// moves the chats to it. `None` says nothing about the live connection, so
/// no error of the candidate is shown or treated as a revocation.
#[allow(clippy::too_many_arguments)]
async fn open_successor<'a>(
    shared: &'a Arc<Shared>,
    local: &LocalNode,
    label: &str,
    profile: &ValidatedProfile,
    route: ConnectionRoute,
    run: &CancellationToken,
    old: &Arc<Link>,
    connection: &RemoteConnection,
) -> Option<Primary<'a>> {
    let preference = shared.state().preference_for(profile);
    if !shared
        .dialer
        .session_routes(preference, profile, local)
        .is_ok_and(|routes| routes.contains(&route))
    {
        return None;
    }
    let mut onion = SuccessorDial(if route == ConnectionRoute::Onion {
        shared.diagnostics.begin_onion()
    } else {
        None
    });
    let dialled = shared
        .dialer
        .connect_session(route, profile, local, session_options(label))
        .await;
    let (backend, held) = match dialled {
        Ok(dialled) => dialled,
        Err(error) => {
            if let Some(diagnostic) = &mut onion.0 {
                diagnostic.failed(onion_failure_stage(&error), true);
            }
            return None;
        }
    };
    // The channel manager answers with the live connection when its own
    // candidate failed. An attach there would replace the live subscriptions.
    if !session_connection(&backend, held.as_deref()).is_some_and(|candidate| {
        !std::ptr::eq(candidate, connection)
            && candidate.authenticated_node() == connection.authenticated_node()
            && backend.host_epoch() == old.backend.host_epoch()
    }) {
        return None;
    }
    // Only now: the live connection handed out again is not a new route.
    if let Some(diagnostic) = &mut onion.0 {
        diagnostic.connected();
    }
    let same_visit =
        backend.granted() == old.backend.granted() && backend.features() == old.backend.features();
    let dod = dod_link::DodLink::renewed(old.dod.as_ref(), route, profile, &backend);
    let (failure, failure_rx) = watch::channel(None);
    let next = Arc::new(Link {
        overview_id: if same_visit {
            old.overview_id.clone()
        } else {
            SessionId::new().to_string()
        },
        backend,
        stop: run.child_token(),
        failure,
        attaching: Semaphore::new(4),
        dod,
    });
    // No await may follow a successful move: dropping this future then would
    // lose the owner of a link that is already active.
    if !move_sessions(shared, run, old, &next).await {
        next.stop.cancel();
        return None;
    }
    Some(Primary {
        link: next,
        connection: held,
        failure: failure_rx,
        _onion: onion.0.take(),
    })
}

/// Resumes every live chat on `next` from its last cursor and then switches
/// to it at once. Only attachments are opened there; no submission, approval
/// or command is sent again. On `false` nothing visible has changed.
async fn move_sessions(
    shared: &Arc<Shared>,
    run: &CancellationToken,
    old: &Arc<Link>,
    next: &Arc<Link>,
) -> bool {
    let replies = shared.approval_replies.write().await;
    let delivery = shared.frame_delivery.write().await;
    let live = {
        let mut state = shared.state();
        if !state
            .link
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, old))
        {
            return false;
        }
        state
            .sessions
            .iter_mut()
            .filter_map(|(id, session)| {
                let worker = session.worker.as_ref()?.task.id();
                session.require_live().ok()?;
                // The epoch is unchanged, so this only reads the cursor.
                let from = session.resume(next.backend.host_epoch());
                Some((id.clone(), worker, from))
            })
            .collect::<Vec<_>>()
    };
    let mut attaching = JoinSet::new();
    for (id, worker, from) in &live {
        attaching.spawn(resume_attachment(
            Arc::clone(next),
            id.clone(),
            *worker,
            *from,
        ));
    }
    let resumed = tokio::time::timeout(RENEWAL_ATTACH_TIMEOUT, async {
        let mut resumed = HashMap::with_capacity(live.len());
        while let Some(result) = attaching.join_next().await {
            let (id, attachment) = result.ok()??;
            resumed.insert(id, attachment);
        }
        Some(resumed)
    })
    .await
    .ok()
    .flatten();
    if let Some(resumed) = resumed
        && adopt_successor(shared, run, old, next, resumed)
    {
        return true;
    }
    drop(delivery);
    drop(replies);
    // No attach may follow the detach below.
    attaching.shutdown().await;
    if next.backend.managed_rollover() {
        // The channel manager keeps this candidate and hands it out again. Any
        // other candidate closes with its last reference.
        let _ = tokio::time::timeout(RENEWAL_DETACH_TIMEOUT, async {
            for (id, _, _) in live {
                let _ = next.backend.port().detach(id).await;
            }
        })
        .await;
    }
    false
}

/// A chat attached on a successor, with its replay buffered up to `Presence`.
struct ResumedAttachment {
    /// The worker that shows this chat until the switch.
    worker: tokio::task::Id,
    from: Option<Cursor>,
    ack: AttachAck,
    frames: Vec<FrameEnvelope>,
    source: Box<dyn FrameSource>,
}

/// Attaches one chat on a successor without touching its visible state.
async fn resume_attachment(
    link: Arc<Link>,
    id: SessionId,
    worker: tokio::task::Id,
    from: Option<Cursor>,
) -> Option<(SessionId, ResumedAttachment)> {
    let permit = link.attaching.acquire().await.ok()?;
    let params = attach_params(&link, &id, from);
    let (mut ack, mut source) = link
        .request(link.backend.port().attach(params))
        .await
        .ok()?;
    drop(permit);
    if ack.session.session_id != id || ack.host_epoch != link.backend.host_epoch() {
        return None;
    }
    ack.granted = ack.granted.intersect(link.backend.granted());
    let mut frames = Vec::new();
    loop {
        let envelope = source.next().await.ok()??;
        if envelope.session_id != id {
            return None;
        }
        let complete = match &envelope.frame {
            SessionFrame::Presence { .. } => !ack.head.is_durably_ahead_of(&envelope.cursor),
            SessionFrame::Revoked
            | SessionFrame::HostDraining { .. }
            | SessionFrame::Resync { .. }
            | SessionFrame::Lagged { .. }
            | SessionFrame::Session(SessionEvent::SessionClosed { .. }) => return None,
            _ => false,
        };
        frames.push(envelope);
        if complete {
            return Some((
                id,
                ResumedAttachment {
                    worker,
                    from,
                    ack,
                    frames,
                    source,
                },
            ));
        }
    }
}

/// Makes `next` the active link and hands every chat over under one state
/// lock, so no snapshot sees the chats offline. Everything is checked before
/// the first change; `false` leaves the state untouched.
fn adopt_successor(
    shared: &Arc<Shared>,
    run: &CancellationToken,
    old: &Arc<Link>,
    next: &Arc<Link>,
    mut resumed: HashMap<SessionId, ResumedAttachment>,
) -> bool {
    let mut state = shared.state();
    if run.is_cancelled()
        || !state
            .link
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, old))
        || [old, next]
            .iter()
            .any(|link| link.stop.is_cancelled() || link.backend.peer_revoked())
        || !resumed.iter().all(|(id, attachment)| {
            state.sessions.get(id).is_some_and(|session| {
                session.owns_worker(attachment.worker) && session.require_live().is_ok()
            })
        })
    {
        return false;
    }
    state.link = Some(Arc::clone(next));
    let mut moved = Vec::new();
    let mut idle = Vec::new();
    let mut holders = Vec::new();
    for (id, session) in &mut state.sessions {
        // A chat without a worker has ended; a renewal does not revive it.
        let Some(worker) = session.worker.take() else {
            continue;
        };
        worker.stop.cancel();
        worker.task.abort();
        moved.push(id.clone());
        if let Some(attachment) = resumed.remove(id) {
            if attachment.ack.session.state == HostedState::Idle {
                idle.push(id.clone());
            }
            session.recover_stream();
            session.attached(&attachment.ack, attachment.from.is_none());
            for envelope in &attachment.frames {
                if let SessionFrame::Holder { session_id, holder } = &envelope.frame {
                    holders.push((session_id.clone(), holder.clone()));
                }
                if !matches!(session.observe(envelope), FrameAction::Continue) {
                    break;
                }
            }
            spawn_attachment(
                shared,
                session,
                id.clone(),
                Arc::clone(next),
                attachment.from,
                Some((attachment.ack, attachment.source)),
            );
            if session.require_live().is_err()
                && let Some(worker) = &session.worker
            {
                // The replay asked for another one: reattach the ordinary way.
                worker.refresh.notify_one();
            }
        } else {
            // This chat was still loading or refreshing. Its pending rebuild
            // needs the fresh tail, so it must not resume from the cursor.
            session.begin_worker();
            session.resume(next.backend.host_epoch());
            spawn_attachment(shared, session, id.clone(), Arc::clone(next), None, None);
        }
        shared.notifier.session(id.as_str());
    }
    for id in &idle {
        forget_gateway_holder(&mut state, id);
    }
    for (id, holder) in holders {
        remember_holder(&mut state, id, holder);
    }
    shared.notifier.status();
    if next.overview_id != old.overview_id {
        shared.notifier.sessions();
    }
    tokio::spawn(drain_link(
        Arc::clone(old),
        moved,
        Arc::downgrade(next),
        next.stop.clone(),
    ));
    true
}

/// Lets running requests finish on a replaced link. Remote terminals and
/// operator commands hold only its stop token, so that stays open until the
/// successor ends; nothing may outlive the successor.
async fn drain_link(
    old: Arc<Link>,
    moved: Vec<SessionId>,
    next: Weak<Link>,
    next_stop: CancellationToken,
) {
    let stop = old.stop.clone();
    let mut failure = old.failure.subscribe();
    // Directly on the port: a failure in `Link::request` would stop `old`.
    let _ = next_stop
        .run_until_cancelled(async {
            for id in moved {
                let detach = old.backend.port().detach(id);
                if !matches!(
                    tokio::time::timeout(REQUEST_TIMEOUT, detach).await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
        })
        .await;
    drop(old);
    let revoked = async {
        let closed = failure
            .wait_for(|issue| {
                issue
                    .as_ref()
                    .is_some_and(|issue| issue.disposition == LinkDisposition::Revoked)
            })
            .await
            .is_err();
        if closed {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        biased;
        () = next_stop.cancelled() => {}
        () = revoked => {
            if let Some(next) = next.upgrade() {
                next.fail(LinkIssue::revoked());
            }
        }
    }
    stop.cancel();
}

/// Marks a failed on-device start, unless the run was replaced meanwhile.
fn fail_local(shared: &Shared, run: &CancellationToken, detail: String) {
    let mut state = shared.state();
    if run.is_cancelled() {
        return;
    }
    run.cancel();
    state.run = None;
    state.phase = ConnectionPhase::Failed;
    state.detail = Some(detail);
    state.retryable_failure = false;
    state.next_retry_at_ms = None;
    shared.notifier.status();
}

/// Watches the on-device link; a failure is final and never reconnects.
async fn supervise_local(
    shared: Arc<Shared>,
    link: Arc<Link>,
    mut failure: watch::Receiver<Option<LinkIssue>>,
    run: CancellationToken,
) {
    let issue = monitor_connection(&link, &mut failure, &run).await;
    drop(link);
    let Some(issue) = issue else {
        return;
    };
    let mut state = shared.state();
    if run.is_cancelled() {
        return;
    }
    state.clear_link(&issue.detail);
    if let Some(active) = state.run.take() {
        active.cancel();
    }
    state.route = None;
    state.phase = ConnectionPhase::Failed;
    state.detail = Some(issue.detail);
    state.retryable_failure = false;
    state.next_retry_at_ms = None;
    shared.notify_link(&state);
}

fn retry_delay(attempt: u32, entropy: u64) -> Duration {
    BackoffPolicy::default()
        .delay(attempt, entropy.rotate_left(attempt % 64))
        .unwrap_or(Duration::from_secs(30))
}

/// Features the phone asks the host for in `session.hello`.
fn requested_features() -> Vec<String> {
    [
        features::BACKGROUND_RESULTS_V1,
        features::PLAN_STATUS_V1,
        features::COMPACT,
        features::CHILD_FRAMES,
        features::COMPACT_REASONING,
        features::JOB_FRAMES,
        features::PROJECTS,
        features::PROJECT_MEMORY_V1,
        harw_protocol::channel::PROJECT_MEMORY_VISITS_V1,
        features::AUTO_TITLE_CAS_V1,
        features::AUTO_TITLE_SEED_V1,
        features::SESSION_DREAM_ROWS_V1,
        features::SESSION_SYSTEM_ROWS_V1,
        features::EXISTING_PROJECT_ASSIGNMENT_V1,
        features::MANAGE,
        features::STEPUP,
        features::IMAGES,
        features::MEDIA,
        features::SESSION_FILES_V1,
        features::STAGED_IMAGES_V1,
        features::SESSION_MEDIA_PREVIEW_V1,
        features::OVERVIEW,
        features::AGENT_SELECT_V1,
        features::AGENT_GRAPH_V1,
        features::ARCHIVE_CHECKPOINT_V1,
        features::ARCHIVE_RETAINED_REWRITE_V1,
        features::EXACT_REWIND_V1,
        features::EXACT_REWIND_RECEIPT_V1,
        features::EXACT_TURN_INTERRUPT_V1,
        features::CLOUD_LIBRARY_V1,
        features::MANUAL_CLOUD_WORK_V1,
    ]
    .into_iter()
    .chain(dod_link::DOD_FEATURES.iter().copied())
    .map(str::to_owned)
    .collect()
}

fn validate_existing_project_key(key: &str) -> Result<(), MobileError> {
    if key.is_empty()
        || key.len() > 128
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(MobileError::Denied {
            detail: "Invalid existing project identifier".into(),
        });
    }
    Ok(())
}

fn link_supports_projects(link: &Link) -> bool {
    link.backend
        .ack()
        .features
        .iter()
        .any(|feature| feature == features::PROJECTS)
}

/// Below the isolated services' schema the client refuses a list before any
/// dial, so that refusal always means an older server.
fn list_error(error: MobileError, wire_minor: u32, link_ended: bool) -> MobileError {
    let detail = match &error {
        MobileError::Denied { .. } if wire_minor < DOMAIN_WIRE_MINOR => LIST_SERVICE_MISSING,
        MobileError::Transport { .. } if link_ended => LIST_SERVER_UNREACHABLE,
        _ => return error,
    };
    MobileError::Transport {
        detail: detail.into(),
    }
}

fn remember_holder(state: &mut CoreState, id: SessionId, holder: Option<HolderInfo>) {
    if state.holders.len() >= MAX_HOLDERS && !state.holders.contains_key(&id) {
        state.holders.clear();
    }
    state.holders.insert(id, holder);
}

/// For a session its host reports as idle: a remembered gateway lease is over
/// and its release was missed. Another holder is not the host's to clear.
fn forget_gateway_holder(state: &mut CoreState, id: &SessionId) {
    if matches!(
        state.holders.get(id),
        Some(Some(HolderInfo {
            kind: HolderKind::Gateway,
            ..
        }))
    ) {
        remember_holder(state, id.clone(), None);
    }
}

/// Minor-2 fallback: one pseudo project built from `session.list`.
fn legacy_project_page(sessions: &[MobileSession]) -> MobileProjectPage {
    let latest = sessions
        .iter()
        .filter_map(|session| session.updated_at.parse::<jiff::Timestamp>().ok())
        .max()
        .map(|timestamp| timestamp.to_string())
        .or_else(|| sessions.first().map(|session| session.updated_at.clone()));
    let projects = latest
        .map(|last_activity| {
            vec![MobileProject {
                project_key: String::new(),
                label: NO_PROJECT_LABEL.into(),
                path_hint: None,
                session_count: u32::try_from(sessions.len()).unwrap_or(u32::MAX),
                active_count: u32::try_from(
                    sessions
                        .iter()
                        .filter(|session| session.attached > 0)
                        .count(),
                )
                .unwrap_or(u32::MAX),
                last_activity,
                memory: None,
            }]
        })
        .unwrap_or_default();
    MobileProjectPage {
        projects,
        next_cursor: None,
        share: MobileShareInfo {
            mode: MobileShareMode::Off,
            tier: MobileTier::Observer,
        },
        legacy: true,
    }
}

/// Minor-2 fallback: rows from `session.list`, only for "all" and "no project".
fn legacy_session_page(
    sessions: Vec<MobileSession>,
    project_key: Option<&str>,
    steer: bool,
) -> MobileSessionPage {
    let rows = if matches!(project_key, None | Some("")) {
        sessions
            .into_iter()
            .map(|session| MobileSessionRow {
                session_id: session.session_id,
                title: session.title,
                project_key: None,
                updated_at: session.updated_at,
                turns: None,
                state: session.state,
                attached: session.attached,
                model: session.model,
                origin: MobileRowOrigin::Hosted,
                purpose: crate::MobileSessionPurpose::Unknown,
                continuable: steer,
                reason: None,
                holder: None,
                last_origin: None,
                first_message: None,
                memory: None,
            })
            .collect()
    } else {
        Vec::new()
    };
    MobileSessionPage {
        sessions: rows,
        next_cursor: None,
        legacy: true,
    }
}

/// Profile for `session.attach`: reasoning-aware only when the host granted it.
/// An older host cannot decode the new profile, so fall back to `Compact`.
fn attach_profile(granted: &[String]) -> StreamProfile {
    if granted
        .iter()
        .any(|feature| feature == features::COMPACT_REASONING)
    {
        StreamProfile::CompactReasoning
    } else {
        StreamProfile::Compact
    }
}

fn attach_params(link: &Link, id: &SessionId, from: Option<Cursor>) -> AttachParams {
    AttachParams {
        session_id: id.clone(),
        // Replay the observed durable suffix. Rebuild the partial answer
        // from the live ring or its snapshot: compact replay can merge an
        // already seen delta and a new delta into the same envelope.
        from: from.map(|cursor| Cursor { live: 0, ..cursor }),
        profile: attach_profile(link.backend.features()),
        tail_items: DEFAULT_TAIL_ITEMS,
    }
}

fn start_attachment(
    shared: &Arc<Shared>,
    session: &mut SessionState,
    id: SessionId,
    link: Arc<Link>,
) {
    session.begin_worker();
    shared.notifier.session(id.as_str());
    let from = session.resume(link.backend.host_epoch());
    spawn_attachment(shared, session, id, link, from, None);
}

/// Starts the worker of one chat. With `resumed` it continues an attachment
/// whose replay is already applied.
fn spawn_attachment(
    shared: &Arc<Shared>,
    session: &mut SessionState,
    id: SessionId,
    link: Arc<Link>,
    from: Option<Cursor>,
    resumed: Option<(AttachAck, Box<dyn FrameSource>)>,
) {
    // Two workers of one chat would detach each other.
    if let Some(previous) = session.worker.take() {
        previous.stop.cancel();
        previous.task.abort();
    }
    let stop = link.stop.child_token();
    let refresh = Arc::new(Notify::new());
    let task = tokio::spawn(drive_attachment(
        Arc::clone(shared),
        id,
        link,
        stop.clone(),
        refresh.clone(),
        from,
        resumed,
    ));
    session.worker = Some(SessionWorker {
        stop,
        task,
        refresh,
    });
}

/// Backoff between the attach attempts of one worker.
struct AttachmentRecovery {
    attempts: u32,
    entropy: u64,
}

impl AttachmentRecovery {
    fn new() -> Self {
        let mut entropy = [0_u8; 8];
        let _ = aws_lc_rs::rand::fill(&mut entropy);
        Self {
            attempts: 0,
            entropy: u64::from_ne_bytes(entropy),
        }
    }

    fn after_failure(&mut self) -> Duration {
        let delay = ATTACHMENT_BACKOFF
            .delay(self.attempts, self.entropy.rotate_left(self.attempts % 64))
            .unwrap_or(ATTACHMENT_BACKOFF.max);
        self.attempts = self.attempts.saturating_add(1);
        delay
    }

    fn made_progress(&mut self) {
        self.attempts = 0;
    }
}

/// Whether the same attach or detach can succeed later without the user.
fn attachment_retries(error: &MobileError) -> bool {
    matches!(
        error,
        MobileError::Transport { .. } | MobileError::Busy { .. }
    )
}

enum AttachStep {
    Attached(Box<AttachAck>, Box<dyn FrameSource>),
    /// Try again later. `uncertain`: the host may have attached this chat.
    Retry {
        uncertain: bool,
    },
    /// The worker has ended.
    Ended,
}

/// Attaches one chat and shows it as attached.
async fn open_attachment(
    shared: &Shared,
    id: &SessionId,
    link: &Arc<Link>,
    stop: &CancellationToken,
    worker: tokio::task::Id,
    from: Option<Cursor>,
) -> AttachStep {
    let Some(Ok(permit)) = stop.run_until_cancelled(link.attaching.acquire()).await else {
        return AttachStep::Ended;
    };
    let params = attach_params(link, id, from);
    // Not raced with `stop`: the host can have accepted the attach already, and
    // `detach_session` waits for this worker before it detaches.
    let attached = link
        .attachment_request(link.backend.port().attach(params))
        .await;
    drop(permit);
    let (mut ack, source) = match attached {
        Ok(attachment) => attachment,
        Err(error) if attachment_retries(&error) => {
            return AttachStep::Retry {
                uncertain: matches!(error, MobileError::Transport { .. }),
            };
        }
        Err(error) => {
            end_attachment(shared, id, link, worker, &error.to_string());
            return AttachStep::Ended;
        }
    };
    if ack.session.session_id != *id || ack.host_epoch != link.backend.host_epoch() {
        end_attachment(
            shared,
            id,
            link,
            worker,
            "The attachment belongs to a different session source",
        );
        return AttachStep::Ended;
    }
    if ack.session.state == HostedState::Idle {
        // Before the frames of this attachment: a holder frame in it wins.
        let mut state = shared.state();
        if state.same_link(link) {
            forget_gateway_holder(&mut state, id);
        }
    }
    ack.granted = ack.granted.intersect(link.backend.granted());
    // A host restart leaves sessions `Interrupted`; the app is not read-only
    // for that, so resume them right away (needs steer) and show them idle.
    if ack.session.state == HostedState::Interrupted
        && ack.granted.steer
        && link
            .attachment_request(link.backend.port().resume(id.clone()))
            .await
            .is_ok()
    {
        ack.session.state = HostedState::Idle;
    }
    match with_attachment_worker(shared, id, link, worker, |session| {
        session.attached(&ack, from.is_none())
    }) {
        Some(()) => AttachStep::Attached(Box::new(ack), source),
        None => AttachStep::Ended,
    }
}

async fn drive_attachment(
    shared: Arc<Shared>,
    id: SessionId,
    link: Arc<Link>,
    stop: CancellationToken,
    refresh: Arc<Notify>,
    mut from: Option<Cursor>,
    mut resumed: Option<(AttachAck, Box<dyn FrameSource>)>,
) {
    let worker = tokio::task::id();
    let mut stalled = 0_u8;
    let mut recovery = AttachmentRecovery::new();
    let mut wait = None;
    // The host may still hold an attachment of this worker.
    let mut attached = false;
    'attach: while !stop.is_cancelled() {
        if let Some(delay) = wait.take() {
            // The chat shows as reconnecting; no permit or lock is held.
            if with_attachment_worker(&shared, &id, &link, worker, SessionState::reconnecting)
                .is_none()
                || stop
                    .run_until_cancelled(tokio::time::sleep(delay))
                    .await
                    .is_none()
            {
                return;
            }
        }
        if attached {
            let detach = link.attachment_request(link.backend.port().detach(id.clone()));
            match stop.run_until_cancelled(detach).await {
                Some(Ok(())) => {}
                Some(Err(error)) if attachment_retries(&error) => {
                    wait = Some(recovery.after_failure());
                    continue;
                }
                Some(Err(error)) => {
                    end_attachment(&shared, &id, &link, worker, &error.to_string());
                    return;
                }
                None => return,
            }
        }
        let (ack, mut source) = match resumed.take() {
            Some(attachment) => attachment,
            None => match open_attachment(&shared, &id, &link, &stop, worker, from).await {
                AttachStep::Attached(ack, source) => (*ack, source),
                AttachStep::Retry { uncertain } => {
                    // `from` stays: `None` is a pending rebuild of the tail.
                    attached = uncertain;
                    wait = Some(recovery.after_failure());
                    continue;
                }
                AttachStep::Ended => return,
            },
        };
        attached = true;
        let since = tokio::time::Instant::now();
        let mut attachment_lifetime = shared
            .diagnostics
            .begin_attachment()
            .map(|log| log.for_session(&id));
        let mut diagnostic_cursor = ack.head;
        let (next_from, refreshed) = loop {
            let frame = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                () = refresh.notified() => break (None, true),
                frame = source.next() => frame,
            };
            let envelope = match frame {
                Ok(Some(envelope)) => envelope,
                Err(PortError::Transport(_)) if link.backend.peer_revoked() => {
                    if let Some(log) = &attachment_lifetime {
                        log.signal(StreamSignal::Revoked);
                    }
                    link.fail(LinkIssue::revoked());
                    return;
                }
                Err(PortError::Transport(detail)) => {
                    if let Some(log) = &attachment_lifetime {
                        log.signal(StreamSignal::ConnectionError);
                    }
                    link.fail(LinkIssue::transport(detail));
                    return;
                }
                Err(PortError::Revoked) => {
                    if let Some(log) = &attachment_lifetime {
                        log.signal(StreamSignal::Revoked);
                    }
                    link.fail(LinkIssue::revoked());
                    return;
                }
                Err(PortError::Protocol(detail)) => {
                    if let Some(log) = &attachment_lifetime {
                        log.signal(StreamSignal::ProtocolError);
                    }
                    link.fail(LinkIssue::protocol(detail));
                    return;
                }
                Ok(None) | Err(PortError::Busy(_)) => {
                    if let Some(log) = &attachment_lifetime {
                        log.signal(StreamSignal::EndOfStream);
                    }
                    drop(attachment_lifetime.take());
                    if ack.session.state == HostedState::Closed {
                        end_attachment(
                            &shared,
                            &id,
                            &link,
                            worker,
                            "The server ended this attachment",
                        );
                        return;
                    }
                    // A frame source can end while the base connection is healthy.
                    // Kotlin still considers the window open, so its snapshot polls
                    // cannot restart a dead worker. Recover here, where the cursor
                    // and attachment cancellation are both available.
                    let Some(resume) = with_attachment_worker(
                        &shared,
                        &id,
                        &link,
                        worker,
                        SessionState::recover_stream,
                    ) else {
                        return;
                    };
                    if since.elapsed() >= ATTACHMENT_HEALTHY {
                        recovery.made_progress();
                    }
                    wait = Some(recovery.after_failure());
                    from = resume;
                    continue 'attach;
                }
                Err(error) => {
                    end_attachment(&shared, &id, &link, worker, &error.to_string());
                    return;
                }
            };
            if envelope.session_id != id {
                end_attachment(
                    &shared,
                    &id,
                    &link,
                    worker,
                    "The stream sent a frame for a different session",
                );
                return;
            }
            // A renewal pauses delivery while it resumes this chat elsewhere.
            // The end of the authority or of the host is never held back.
            let delivery = if matches!(
                &envelope.frame,
                SessionFrame::Revoked | SessionFrame::HostDraining { .. }
            ) {
                None
            } else {
                let Some(delivery) = stop.run_until_cancelled(shared.frame_delivery.read()).await
                else {
                    return;
                };
                Some(delivery)
            };
            // Merely seeing replay or handshake frames is not evidence that a
            // broken stream recovered; let rapid replay-only EOFs back off.
            if envelope.cursor > ack.head
                && !matches!(&envelope.frame, SessionFrame::Presence { .. })
            {
                recovery.made_progress();
            }
            if let SessionFrame::Holder { session_id, holder } = &envelope.frame {
                let mut state = shared.state();
                if state.same_link(&link) {
                    remember_holder(&mut state, session_id.clone(), holder.clone());
                }
            }
            let Some((action, live)) =
                with_attachment_worker(&shared, &id, &link, worker, |session| {
                    let action = session.observe(&envelope);
                    (action, session.require_live().is_ok())
                })
            else {
                return;
            };
            drop(delivery);
            if live {
                // This replay came to its end.
                stalled = 0;
            }
            if envelope.cursor > diagnostic_cursor {
                diagnostic_cursor = envelope.cursor;
                let signal = match &envelope.frame {
                    SessionFrame::Turn(TurnEvent::TurnStarted { .. }) => {
                        Some(StreamSignal::TurnStarted)
                    }
                    SessionFrame::Turn(TurnEvent::TurnCompleted { .. }) => {
                        Some(StreamSignal::TurnCompleted)
                    }
                    SessionFrame::Turn(TurnEvent::TurnAborted { .. }) => {
                        Some(StreamSignal::TurnAborted)
                    }
                    SessionFrame::Turn(TurnEvent::TurnFailed { .. }) => {
                        Some(StreamSignal::TurnFailed)
                    }
                    SessionFrame::Turn(TurnEvent::AssistantDelta { .. }) => {
                        Some(StreamSignal::AnswerDelta)
                    }
                    SessionFrame::Turn(TurnEvent::ReasoningDelta { .. }) => {
                        Some(StreamSignal::ReasoningDelta)
                    }
                    _ => None,
                };
                if let (Some(log), Some(signal)) = (&attachment_lifetime, signal) {
                    log.signal(signal);
                }
                if matches!(&action, FrameAction::Continue)
                    && let (Some(log), SessionFrame::Turn(event)) =
                        (&mut attachment_lifetime, &envelope.frame)
                {
                    log.observe_turn(event);
                }
            }
            match action {
                FrameAction::Continue => {}
                FrameAction::Reattach(cursor) => {
                    if let Some(log) = &attachment_lifetime {
                        log.signal(StreamSignal::Reattach);
                    }
                    break (cursor, false);
                }
                FrameAction::RefreshTranscript => {
                    if let Some(log) = &attachment_lifetime {
                        log.signal(StreamSignal::Refresh);
                    }
                    break (None, true);
                }
                FrameAction::Revoked => {
                    link.fail(LinkIssue::revoked());
                    return;
                }
                FrameAction::Draining(retry_after_ms) => {
                    link.fail(LinkIssue {
                        detail: "Server is draining connections".into(),
                        disposition: LinkDisposition::Retry(Duration::from_millis(
                            retry_after_ms.min(300_000),
                        )),
                    });
                    return;
                }
                FrameAction::Closed => {
                    end_attachment(&shared, &id, &link, worker, "Session closed");
                    return;
                }
            }
        };
        drop(attachment_lifetime);
        stalled = if !refreshed && from == next_from {
            stalled.saturating_add(1)
        } else {
            0
        };
        if stalled >= 3 {
            wait = Some(ATTACHMENT_STALL_WAIT);
        }
        from = next_from;
    }
}

fn with_attachment_worker<T>(
    shared: &Shared,
    id: &SessionId,
    link: &Arc<Link>,
    worker: tokio::task::Id,
    operation: impl FnOnce(&mut SessionState) -> T,
) -> Option<T> {
    let mut state = shared.state();
    if !state.same_link(link) {
        return None;
    }
    let session = state.sessions.get_mut(id)?;
    if !session.owns_worker(worker) {
        return None;
    }
    let result = operation(session);
    shared.notifier.session(id.as_str());
    Some(result)
}

fn end_attachment(
    shared: &Shared,
    id: &SessionId,
    link: &Arc<Link>,
    worker: tokio::task::Id,
    detail: &str,
) {
    with_attachment_worker(shared, id, link, worker, |session| {
        session.worker_ended(detail)
    });
}

/// Reads the host's refusal of an exact interrupt. Hosts name a turn that is
/// not running in two ways, depending on their version.
fn interrupt_refusal(detail: &str) -> MobileInterruptOutcome {
    if detail.contains("already finished") {
        MobileInterruptOutcome::AlreadyFinished
    } else if detail.contains("no longer active") || detail.contains("not the active turn") {
        MobileInterruptOutcome::NotActive
    } else {
        MobileInterruptOutcome::Refused
    }
}

async fn interrupt_exact_turn(
    shared: Arc<Shared>,
    id: SessionId,
    turn_id: TurnId,
) -> Result<MobileInterruptOutcome, MobileError> {
    let link = {
        let state = shared.state();
        let link = state.active()?;
        if !link
            .backend
            .features()
            .iter()
            .any(|f| f == features::EXACT_TURN_INTERRUPT_V1)
        {
            return Ok(MobileInterruptOutcome::Refused);
        }
        let session = state.session(&id)?;
        if session.ended_turn() == Some(&turn_id) {
            return Ok(MobileInterruptOutcome::AlreadyFinished);
        }
        session.require_live()?;
        if !session.can_submit() {
            return Ok(MobileInterruptOutcome::Refused);
        }
        link
    };
    let params = InterruptParams {
        session_id: id.clone(),
        turn_id: Some(turn_id.clone()),
    };
    // A late answer must not end the link that carries a running submit.
    let outcome = match link
        .request_with_policy(
            REQUEST_TIMEOUT,
            link.backend.port().interrupt(params),
            true,
            Some(MobileError::Ambiguous {
                detail: "The host did not confirm the stop".into(),
            }),
        )
        .await
    {
        Ok(()) => MobileInterruptOutcome::Accepted,
        Err(MobileError::Denied { detail }) => interrupt_refusal(&detail),
        Err(error) => return Err(error),
    };
    if outcome == MobileInterruptOutcome::AlreadyFinished {
        let mut state = shared.state();
        if state.same_link(&link)
            && let Ok(session) = state.session_mut(&id)
        {
            session.finish_turn(&turn_id);
            shared.notifier.session(id.as_str());
        }
    }
    Ok(outcome)
}

enum SubmitRoute {
    Normal {
        rewind_before: Option<String>,
    },
    /// The user asks again about an append whose delivery is unknown.
    Recheck,
    CloudLibrary {
        link: Arc<Link>,
    },
    Files {
        scope: Arc<chat_files::MobileChatFileScope>,
        files: Vec<harw_protocol::session_wire::SessionFileRef>,
        library: Option<cloud_library::MobileCloudLibraryScope>,
    },
}

/// Sends one submission. `false` proves that the request was never started.
async fn send_submission(
    link: &Link,
    params: SubmitParams,
    timeout: Duration,
) -> (Result<SubmitResult, MobileError>, bool) {
    let mut started = false;
    let result = link
        .request_with_timeout(timeout, async {
            started = true;
            link.backend.port().submit(params).await
        })
        .await;
    (result, started)
}

async fn submit(
    shared: Arc<Shared>,
    id: SessionId,
    text: String,
    images: Vec<SubmitImage>,
    displayed: Cursor,
    client_message_id: String,
    route: SubmitRoute,
) -> Result<SubmitReceipt, MobileError> {
    let recheck = matches!(&route, SubmitRoute::Recheck);
    let (rewind_before, pinned_cloud_library_link, file_scope, files) = match route {
        SubmitRoute::Normal { rewind_before } => (rewind_before, None, None, Vec::new()),
        SubmitRoute::Recheck => (None, None, None, Vec::new()),
        SubmitRoute::CloudLibrary { link } => (None, Some(link), None, Vec::new()),
        SubmitRoute::Files {
            scope,
            files,
            library,
        } => (None, None, Some((scope, library)), files),
    };
    let submission_id = (id.clone(), client_message_id.clone());
    let fingerprint = {
        let mut hasher = blake3::Hasher::new_derive_key("harw mobile submit receipt v2");
        fn field(hasher: &mut blake3::Hasher, bytes: &[u8]) {
            hasher.update(&(bytes.len() as u64).to_be_bytes());
            hasher.update(bytes);
        }
        if pinned_cloud_library_link.is_some()
            || file_scope
                .as_ref()
                .is_some_and(|(_, library)| library.is_some())
        {
            field(&mut hasher, b"cloud-library");
        } else {
            field(&mut hasher, b"conversation");
        }
        if let Some(target) = &rewind_before {
            field(&mut hasher, b"exact-rewind");
            field(&mut hasher, target.as_bytes());
            hasher.update(&displayed.generation.to_be_bytes());
            hasher.update(&displayed.durable.to_be_bytes());
        } else {
            field(&mut hasher, b"append");
        }
        field(&mut hasher, text.as_bytes());
        for image in &images {
            field(&mut hasher, image.mime.as_bytes());
            field(&mut hasher, image.data_b64.as_bytes());
        }
        if !files.is_empty() {
            field(&mut hasher, b"session-files-v1");
            for file in &files {
                field(&mut hasher, file.file_id.as_bytes());
            }
        }
        hasher.finalize()
    };
    // `current` is the head the chat shows now. A recheck sends the older head
    // of its first attempt; every other route shows what it sends.
    let (mut link, head, current, profile_epoch, may_resume, library) = {
        let mut state = shared.state();
        let link = state.active()?;
        if let Some((scope, library)) = &file_scope {
            scope.check(&state, &link, true)?;
            if library.as_ref().is_some_and(|expected| {
                cloud_library::scope_for(&state, &link).as_ref() != Some(expected)
            }) {
                return Err(session_error("Cloud Library conversation changed"));
            }
        }
        if pinned_cloud_library_link
            .as_ref()
            .is_some_and(|expected| !Arc::ptr_eq(expected, &link))
        {
            return Err(MobileError::Denied {
                detail: "Cloud Library conversation changed".into(),
            });
        }
        if rewind_before.is_some()
            && !link
                .backend
                .ack()
                .features
                .iter()
                .any(|f| f == features::EXACT_REWIND_V1)
        {
            return Err(MobileError::Denied {
                detail: "This host cannot safely edit or retry earlier prompts".into(),
            });
        }
        if let Some(previous) = state.submissions.get(&submission_id) {
            if fingerprint != previous.fingerprint {
                return Err(session_error(
                    "The submission ID is already associated with a different draft",
                ));
            }
            match &previous.state {
                SubmissionState::InFlight => {
                    return Ok(SubmitReceipt::new(SubmitOutcome::InFlight));
                }
                SubmissionState::Accepted(receipt) => return Ok(receipt.clone()),
                SubmissionState::Uncertain if rewind_before.is_none() && !recheck => {
                    return Err(ambiguous());
                }
                // Recheck and exact rewrite only: an explicit retry can use the original
                // ID and fingerprint. Where a durable receipt is negotiated, host
                // arbitration may also resolve an already-committed old fence.
                SubmissionState::Uncertain => {}
            }
        }
        let session = state.session(&id)?;
        let (current, submission_head) = if recheck {
            (session.recheck_head()?, None)
        } else {
            (displayed, Some(session.current_submission_head(displayed)?))
        };
        let (head, may_resume) = match submission_head {
            None => (displayed, false),
            Some(Ok(head)) => (head, true),
            // Only a receipt-aware host can safely resolve a retransmission
            // against a stale view. Preserve the original fence on the wire.
            Some(Err(_))
                if rewind_before.is_some()
                    && link
                        .backend
                        .ack()
                        .features
                        .iter()
                        .any(|feature| feature == features::EXACT_REWIND_RECEIPT_V1) =>
            {
                (displayed, false)
            }
            Some(Err(head)) => return Ok(stale(head)),
        };
        if !state.submissions.contains_key(&submission_id)
            && state.submissions.len() >= MAX_PROCESS_SUBMISSIONS
        {
            return Err(session_error(
                "This process has reached its submission limit",
            ));
        }
        let library = if pinned_cloud_library_link.is_some() {
            let Some(library) = cloud_library::scope_for(&state, &link) else {
                return Err(MobileError::Denied {
                    detail: "Cloud Library conversation changed".into(),
                });
            };
            Some(library)
        } else {
            file_scope.as_ref().and_then(|(_, library)| library.clone())
        };
        state.submissions.insert(
            submission_id.clone(),
            Submission {
                fingerprint,
                state: SubmissionState::InFlight,
            },
        );
        // Files and Library sends stay on their exact conversation.
        let may_resume = may_resume && pinned_cloud_library_link.is_none() && file_scope.is_none();
        (
            link,
            head,
            current,
            state.profile_epoch,
            may_resume,
            library,
        )
    };
    let replacement_item_id = rewind_before
        .as_deref()
        .filter(|_| {
            link.backend
                .ack()
                .features
                .iter()
                .any(|feature| feature == features::EXACT_REWIND_RECEIPT_V1)
        })
        .map(|target| {
            harw_protocol::session_wire::exact_rewrite_item_id(
                &id,
                target,
                head,
                &client_message_id,
            )
            .to_string()
        });
    let mut params = SubmitParams {
        session_id: id.clone(),
        text: text.clone(),
        expect_head: head,
        client_msg_id: client_message_id.clone(),
        force: false,
        images,
        files: files.iter().map(|file| file.file_id.clone()).collect(),
        rewind_before: rewind_before.clone(),
    };
    let carries_images = !params.images.is_empty();
    let upload = prompt_images::UploadScope {
        session: id.clone(),
        link: Arc::clone(&link),
        profile_epoch,
        files: file_scope.as_ref().map(|(scope, _)| Arc::clone(scope)),
        library,
        may_resume,
    };
    let prepared = prompt_images::prepare(&shared, &upload, &mut params, current).await;
    // A replaced link closes with its last reference.
    drop(upload);
    let result = match prepared {
        // Nothing was submitted yet, so this is never an unknown delivery.
        Err(error) => Err(error),
        Ok(prompt_images::Prepared::Stale(head)) => Ok(stale(head)),
        Ok(prompt_images::Prepared::Ready(active)) => {
            link = active;
            let timeout = if carries_images {
                IMAGE_SUBMIT_TIMEOUT
            } else {
                REQUEST_TIMEOUT
            };
            let refused = |reason: String| {
                if carries_images {
                    prompt_images::explain_refusal(&link, reason)
                } else {
                    reason
                }
            };
            let (mut result, mut started) = send_submission(&link, params.clone(), timeout).await;
            // A host restart left the session interrupted: resume it and send once more.
            if may_resume
                && matches!(&result, Ok(SubmitResult::Denied { reason }) if reason.contains("session.resume"))
                && link
                    .request(link.backend.port().resume(id.clone()))
                    .await
                    .is_ok()
            {
                (result, started) = send_submission(&link, params, timeout).await;
            }
            match result {
                Ok(SubmitResult::Accepted { position }) => Ok(SubmitReceipt {
                    position: Some(position),
                    replacement_item_id,
                    ..SubmitReceipt::new(SubmitOutcome::Accepted)
                }),
                Ok(SubmitResult::Stale { head }) => Ok(stale(head)),
                Ok(SubmitResult::QueueFull) => Ok(SubmitReceipt::new(SubmitOutcome::QueueFull)),
                Ok(SubmitResult::Denied { reason }) => Ok(SubmitReceipt {
                    detail: Some(refused(reason)),
                    ..SubmitReceipt::new(SubmitOutcome::Denied)
                }),
                Err(MobileError::Denied { detail }) => Err(MobileError::Denied {
                    detail: refused(detail),
                }),
                Err(MobileError::Revoked) => Err(MobileError::Revoked),
                // The lease is held elsewhere: nothing was written, so this is a plain refusal.
                Err(MobileError::Busy { detail }) => Ok(SubmitReceipt {
                    detail: Some(detail),
                    ..SubmitReceipt::new(SubmitOutcome::Busy)
                }),
                // An exact rewrite may repeat an uncertain one and stays ambiguous.
                Err(_) if !started && rewind_before.is_none() => Err(MobileError::Disconnected),
                Err(_) => Err(ambiguous()),
            }
        }
    };
    {
        let mut state = shared.state();
        if state.profile_epoch == profile_epoch {
            if result
                .as_ref()
                .is_ok_and(|receipt| receipt.outcome == SubmitOutcome::Accepted)
                && state.same_link(&link)
                && let Ok(session) = state.session_mut(&id)
            {
                if recheck {
                    // The first attempt may already show in the chat.
                    session.request_refresh();
                } else if rewind_before.is_none() {
                    session.echo_prompt(&id, displayed, &client_message_id, text, files);
                }
                shared.notifier.session(id.as_str());
            }
            let keep = match &result {
                Ok(receipt) if receipt.outcome == SubmitOutcome::Accepted => {
                    Some(SubmissionState::Accepted(receipt.clone()))
                }
                Err(MobileError::Ambiguous { .. }) => Some(SubmissionState::Uncertain),
                // Only a receipt settles the first attempt.
                _ if recheck => Some(SubmissionState::Uncertain),
                _ => None,
            };
            if let Some(keep) = keep {
                if let Some(submission) = state.submissions.get_mut(&submission_id) {
                    submission.state = keep;
                }
            } else {
                state.submissions.remove(&submission_id);
            }
        }
    }
    result
}

fn stale(head: Cursor) -> SubmitReceipt {
    SubmitReceipt {
        head: Some(head.into()),
        ..SubmitReceipt::new(SubmitOutcome::Stale)
    }
}

const NO_IMAGES_DETAIL: &str = "Dieser Host nimmt keine Bilder am Prompt an";

/// Typ, Base64 und Gesamtgroesse (`MAX_SUBMIT_IMAGE_B64_BYTES`), ohne Anfrage geprueft. Die Anzahl
/// begrenzt nur der Inline-Versand, siehe `prompt_images`.
fn validate_images(images: Vec<PromptImage>) -> Result<Vec<SubmitImage>, MobileError> {
    use harw_protocol::session_wire::MAX_SUBMIT_IMAGE_B64_BYTES;
    let mut total = 0usize;
    let mut out = Vec::with_capacity(images.len());
    for image in images {
        let valid_mime = matches!(
            image.mime.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        );
        let valid_data = !image.data_b64.is_empty()
            && image
                .data_b64
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='));
        if !valid_mime || !valid_data {
            return Err(session_error("Ungueltiges Bild"));
        }
        total = total.saturating_add(image.data_b64.len());
        out.push(SubmitImage::inline(image.mime, image.data_b64));
    }
    if total > MAX_SUBMIT_IMAGE_B64_BYTES {
        return Err(session_error("Bilder sind zusammen zu gross"));
    }
    Ok(out)
}

fn validate_submission(text: &str, id: &str) -> Result<(), MobileError> {
    validate_submission_parts(text, id, false)
}

fn validate_submission_parts(text: &str, id: &str, attached: bool) -> Result<(), MobileError> {
    if (!attached && text.trim().is_empty()) || text.len() > MAX_SUBMISSION_BYTES {
        return Err(session_error(
            "Prompt must contain text and fit within 256 KiB",
        ));
    }
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(session_error("Invalid client message ID"));
    }
    Ok(())
}

fn parse_session_id(id: String) -> Result<SessionId, MobileError> {
    SessionId::try_from_str(id).map_err(|_| session_error("Invalid session ID"))
}

fn parse_approval_id(id: String) -> Result<ApprovalId, MobileError> {
    ApprovalId::try_from_str(id).map_err(|_| session_error("Invalid approval ID"))
}

fn approval_identity(
    session: &SessionState,
    id: &ApprovalId,
) -> Result<ApprovalRequestIdentity, MobileError> {
    session
        .approval_request(id)
        .and_then(ApprovalRequestIdentity::from_request)
        .ok_or_else(approval_unavailable)
}

fn approval_unavailable() -> MobileError {
    MobileError::Denied {
        detail: "Approval is no longer pending or the decision is unavailable".into(),
    }
}

fn unconfirmed_approval() -> MobileError {
    MobileError::Ambiguous {
        detail: "The decision was not confirmed. Check this request before trying again.".into(),
    }
}

fn internal(detail: impl Into<String>) -> MobileError {
    MobileError::Internal {
        detail: detail.into(),
    }
}

fn session_error(detail: impl Into<String>) -> MobileError {
    MobileError::Session {
        detail: detail.into(),
    }
}

fn unopened() -> MobileError {
    session_error("Open this session before requesting its state")
}

fn ambiguous() -> MobileError {
    MobileError::Ambiguous {
        detail: "Check the session transcript before sending the draft again".into(),
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn clean_session_stream_eof_retries_with_a_bounded_backoff() {
        let mut recovery = AttachmentRecovery {
            attempts: 0,
            entropy: 0,
        };
        for expected in [250, 500, 1_000, 2_000, 4_000, 8_000, 10_000, 10_000] {
            assert_eq!(recovery.after_failure(), Duration::from_millis(expected));
        }
        for _ in 0..200 {
            assert_eq!(recovery.after_failure(), Duration::from_secs(10));
        }
        recovery.made_progress();
        assert_eq!(recovery.after_failure(), Duration::from_millis(250));

        // Jitter only shortens the wait.
        let mut jittered = AttachmentRecovery {
            attempts: 0,
            entropy: u64::MAX,
        };
        let first = jittered.after_failure();
        assert!(first >= Duration::from_millis(200) && first <= Duration::from_millis(250));
    }

    #[cfg(feature = "local-host")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retained_session_reattaches_after_its_source_ends()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let backend = crate::local::open_local_with_model(
            crate::home::AppHome::open(dir.path())?,
            Arc::new(harw_core::EchoModelProvider::new("fixture")),
            requested_features(),
        )
        .await?;
        let shared = Arc::new(Shared::default());
        let link = Arc::new(Link {
            overview_id: harw_types::SessionId::new().to_string(),
            backend,
            stop: CancellationToken::new(),
            failure: watch::channel(None).0,
            attaching: Semaphore::new(1),
            dod: None,
        });
        let id = link
            .backend
            .port()
            .create(CreateParams {
                workspace: None,
                title: Some("attachment fixture".into()),
                fork_from: None,
            })
            .await?
            .session_id;
        {
            let mut state = shared.state();
            state.link = Some(Arc::clone(&link));
            let session = state.sessions.entry(id.clone()).or_default();
            start_attachment(&shared, session, id.clone(), Arc::clone(&link));
        }
        let wait_until_online = |online| {
            let shared = Arc::clone(&shared);
            let id = id.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if shared
                            .state()
                            .session(&id)
                            .is_ok_and(|state| state.snapshot(&id, true).online == online)
                        {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
            }
        };
        wait_until_online(true).await?;

        // Inject source EOF without stopping the session, the connection, or
        // the retained Rust worker. Hold reattach until we observe unready.
        let permit = link.attaching.acquire().await?;
        link.backend.port().detach(id.clone()).await?;
        wait_until_online(false).await?;
        drop(permit);

        // The same subscription recovers; no second open_session call.
        let recovered = wait_until_online(true).await;
        link.stop.cancel();
        recovered?;
        Ok(())
    }

    #[test]
    fn attach_profile_follows_the_granted_features() {
        assert!(matches!(attach_profile(&[]), StreamProfile::Compact));
        assert!(matches!(
            attach_profile(&["compact".into(), "child_frames".into()]),
            StreamProfile::Compact
        ));
        assert!(matches!(
            attach_profile(&["compact_reasoning".into()]),
            StreamProfile::CompactReasoning
        ));
        let requested = requested_features();
        assert!(
            requested
                .iter()
                .any(|feature| feature == "compact_reasoning")
        );
        assert!(requested.iter().any(|feature| feature == "job_frames"));
    }
}

#[cfg(test)]
mod renewal_tests {
    use std::sync::OnceLock;

    use harw_protocol::items::{ContentPart, TurnItem, UserMessageItem};
    use harw_protocol::session_wire::{
        HelloAck, HelloParams, HistoryParams, SESSION_WIRE_MINOR, SessionSummary, SetEffortParams,
        SetModeParams,
    };
    use harw_types::ItemId;
    use tokio::sync::mpsc;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const CHAT: &str = "sess-renewal";
    const EPOCH: u64 = 7;
    const WAIT: Duration = Duration::from_secs(5);
    /// Head after the first message, inside a live ring.
    const SHOWN: Cursor = Cursor {
        generation: 0,
        durable: 1,
        live: 2,
    };

    struct Frames(mpsc::UnboundedReceiver<FrameEnvelope>);

    impl FrameSource for Frames {
        fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
            Box::pin(async move { Ok(self.0.recv().await) })
        }
    }

    /// Serves one chat at `head` and records every other call by name.
    struct Port {
        head: Cursor,
        refuses_attach: bool,
        during_attach: OnceLock<Box<dyn Fn() + Send + Sync>>,
        attaches: Mutex<Vec<AttachParams>>,
        calls: Mutex<Vec<&'static str>>,
        frames: Mutex<Option<mpsc::UnboundedSender<FrameEnvelope>>>,
    }

    fn port(head: Cursor, refuses_attach: bool) -> Arc<Port> {
        Arc::new(Port {
            head,
            refuses_attach,
            during_attach: OnceLock::new(),
            attaches: Mutex::default(),
            calls: Mutex::default(),
            frames: Mutex::default(),
        })
    }

    fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
        slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    impl Port {
        fn send(&self, cursor: Cursor, frame: SessionFrame) -> bool {
            lock(&self.frames).as_ref().is_some_and(|frames| {
                frames
                    .send(FrameEnvelope {
                        session_id: SessionId::from_str(CHAT),
                        cursor,
                        frame,
                    })
                    .is_ok()
            })
        }

        fn say(&self, cursor: Cursor, text: &str) -> bool {
            let message = TurnEvent::ItemAdded {
                turn_id: TurnId::from_str("turn-renewal"),
                item: TurnItem::UserMessage(UserMessageItem {
                    id: ItemId::from_str(text),
                    content: vec![ContentPart::Text { text: text.into() }],
                    files: Vec::new(),
                    file_context: String::new(),
                }),
            };
            self.send(cursor, SessionFrame::Turn(message))
        }
    }

    fn row() -> SessionSummary {
        SessionSummary {
            session_id: SessionId::from_str(CHAT),
            title: None,
            tenant: None,
            state: HostedState::Idle,
            attached: 0,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            model: None,
        }
    }

    fn hello() -> HelloAck {
        HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: Vec::new(),
            host_epoch: EPOCH,
            granted: ClientCaps::OPERATE,
        }
    }

    macro_rules! refused {
        ($($name:ident: $params:ty => $reply:ty,)+) => {
            $(fn $name(&self, _: $params) -> PortFuture<'_, $reply> {
                lock(&self.calls).push(stringify!($name));
                Box::pin(async { Err(PortError::NotFound) })
            })+
        };
    }

    impl SessionPort for Port {
        fn hello(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
            Box::pin(async { Ok(hello()) })
        }
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            Box::pin(async { Ok(vec![row()]) })
        }
        fn attach(
            &self,
            params: AttachParams,
        ) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
            Box::pin(async move {
                lock(&self.attaches).push(params);
                if let Some(hook) = self.during_attach.get() {
                    hook();
                }
                if self.refuses_attach {
                    return Err(PortError::Denied("refused by the fixture".into()));
                }
                let (sender, receiver) = mpsc::unbounded_channel();
                *lock(&self.frames) = Some(sender);
                self.send(
                    self.head,
                    SessionFrame::Presence {
                        attached: Vec::new(),
                    },
                );
                let ack = AttachAck {
                    session: row(),
                    granted: ClientCaps::OPERATE,
                    head: self.head,
                    replay_from: self.head,
                    host_epoch: EPOCH,
                };
                Ok((ack, Box::new(Frames(receiver)) as Box<dyn FrameSource>))
            })
        }
        refused! {
            create: CreateParams => SessionSummary,
            detach: SessionId => (),
            history: HistoryParams => Vec<FrameEnvelope>,
            submit: SubmitParams => SubmitResult,
            interrupt: InterruptParams => (),
            resume: SessionId => (),
            close: SessionId => (),
            respond: ApprovalRespondParams => RespondResult,
            set_model: SetModelParams => (),
            set_mode: SetModeParams => (),
            set_effort: SetEffortParams => (),
        }
    }

    fn link(port: &Arc<Port>, run: &CancellationToken, visit: &str) -> Arc<Link> {
        let port: Arc<dyn SessionPort> = port.clone();
        Arc::new(Link {
            overview_id: visit.into(),
            backend: Backend::local(port, hello(), Box::new(())),
            stop: run.child_token(),
            failure: watch::channel(None).0,
            attaching: Semaphore::new(4),
            dod: None,
        })
    }

    fn shown(shared: &Shared) -> Option<SessionSnapshot> {
        let id = SessionId::from_str(CHAT);
        let state = shared.state();
        let connected = state.active().is_ok();
        state
            .session(&id)
            .ok()
            .map(|session| session.snapshot(&id, connected))
    }

    fn texts(shared: &Shared) -> Vec<String> {
        shown(shared)
            .map(|chat| chat.transcript.into_iter().map(|row| row.text).collect())
            .unwrap_or_default()
    }

    fn is_active(shared: &Shared, link: &Arc<Link>) -> bool {
        shared
            .state()
            .active()
            .is_ok_and(|active| Arc::ptr_eq(&active, link))
    }

    async fn eventually(check: impl Fn() -> bool) -> TestResult {
        tokio::time::timeout(WAIT, async {
            while !check() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        Ok(())
    }

    /// One chat, online on `old` and showing the message "first".
    async fn online_chat(shared: &Arc<Shared>, port: &Port, old: &Arc<Link>) -> TestResult {
        let id = SessionId::from_str(CHAT);
        {
            let mut state = shared.state();
            state.phase = ConnectionPhase::Connected;
            state.link = Some(Arc::clone(old));
            let session = state.sessions.entry(id.clone()).or_default();
            start_attachment(shared, session, id, Arc::clone(old));
        }
        eventually(|| shown(shared).is_some_and(|chat| chat.online)).await?;
        assert!(port.say(SHOWN, "first"));
        eventually(|| texts(shared) == ["first"]).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_planned_move_keeps_the_chat_online_and_resends_nothing() -> TestResult {
        let shared = Arc::new(Shared::default());
        let run = CancellationToken::new();
        let (old_port, next_port) = (port(Cursor::start(0), false), port(SHOWN, false));
        let (old, next) = (
            link(&old_port, &run, "visit"),
            link(&next_port, &run, "visit"),
        );
        online_chat(&shared, &old_port, &old).await?;
        let during = Arc::new(Mutex::new(Vec::new()));
        let (seen, observed) = (Arc::clone(&during), Arc::clone(&shared));
        let _ = next_port.during_attach.set(Box::new(move || {
            lock(&seen).push(shown(&observed).is_some_and(|chat| chat.online));
        }));

        assert!(move_sessions(&shared, &run, &old, &next).await);

        // Read at once: the switch itself must not show a loading chat.
        assert!(shown(&shared).is_some_and(|chat| chat.online));
        assert_eq!(*lock(&during), [true]);
        assert!(is_active(&shared, &next));
        assert_eq!(texts(&shared), ["first"]);
        assert!(!old.stop.is_cancelled());
        assert_eq!(
            lock(&next_port.attaches)
                .iter()
                .map(|params| params.from)
                .collect::<Vec<_>>(),
            [Some(Cursor { live: 0, ..SHOWN })]
        );
        let later = Cursor {
            durable: 2,
            live: 0,
            ..SHOWN
        };
        assert!(next_port.say(later, "second"));
        eventually(|| texts(&shared) == ["first", "second"]).await?;
        assert!(lock(&next_port.calls).is_empty());
        run.cancel();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_attach_keeps_the_old_link_and_worker() -> TestResult {
        let shared = Arc::new(Shared::default());
        let run = CancellationToken::new();
        let (old_port, next_port) = (port(Cursor::start(0), false), port(SHOWN, true));
        let (old, next) = (
            link(&old_port, &run, "visit"),
            link(&next_port, &run, "visit"),
        );
        online_chat(&shared, &old_port, &old).await?;

        assert!(!move_sessions(&shared, &run, &old, &next).await);

        assert!(is_active(&shared, &old));
        assert!(shown(&shared).is_some_and(|chat| chat.online));
        let later = Cursor {
            durable: 2,
            live: 0,
            ..SHOWN
        };
        assert!(old_port.say(later, "second"));
        eventually(|| texts(&shared) == ["first", "second"]).await?;
        assert_eq!(lock(&old_port.attaches).len(), 1);
        assert!(lock(&old_port.calls).is_empty());
        run.cancel();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_chat_closed_during_the_attach_postpones_the_move() -> TestResult {
        let shared = Arc::new(Shared::default());
        let run = CancellationToken::new();
        let (old_port, next_port) = (port(Cursor::start(0), false), port(SHOWN, false));
        let (old, next) = (
            link(&old_port, &run, "visit"),
            link(&next_port, &run, "visit"),
        );
        online_chat(&shared, &old_port, &old).await?;
        let closing = Arc::clone(&shared);
        let _ = next_port.during_attach.set(Box::new(move || {
            closing.state().sessions.remove(&SessionId::from_str(CHAT));
        }));

        assert!(!move_sessions(&shared, &run, &old, &next).await);

        assert!(is_active(&shared, &old));
        assert!(shown(&shared).is_none());
        run.cancel();
        Ok(())
    }

    #[test]
    fn only_a_successor_with_the_same_visit_keeps_the_replaced_link_current() {
        let run = CancellationToken::new();
        let port = port(Cursor::start(0), false);
        let (old, next) = (link(&port, &run, "visit"), link(&port, &run, "visit"));
        let mut state = CoreState {
            link: Some(Arc::clone(&next)),
            ..CoreState::default()
        };
        assert!(state.same_link(&next));
        assert!(state.same_link(&old));
        assert!(!state.same_link(&link(&port, &run, "other visit")));
        old.stop.cancel();
        assert!(!state.same_link(&old));

        let replaced = link(&port, &run, "visit");
        next.stop.cancel();
        assert!(!state.same_link(&replaced));
        state.link = None;
        assert!(!state.same_link(&replaced));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_replaced_link_reports_revocation_and_ends_with_its_successor() -> TestResult {
        let run = CancellationToken::new();
        let port = port(Cursor::start(0), false);
        let drained = || {
            let (old, next) = (link(&port, &run, "visit"), link(&port, &run, "visit"));
            tokio::spawn(drain_link(
                Arc::clone(&old),
                Vec::new(),
                Arc::downgrade(&next),
                next.stop.clone(),
            ));
            (old, next)
        };

        let (old, next) = drained();
        old.fail(LinkIssue::revoked());
        tokio::time::timeout(WAIT, next.stop.cancelled()).await?;
        assert!(
            next.failure
                .borrow()
                .as_ref()
                .is_some_and(|issue| issue.disposition == LinkDisposition::Revoked)
        );

        let (old, next) = drained();
        assert!(!old.stop.is_cancelled());
        next.stop.cancel();
        tokio::time::timeout(WAIT, old.stop.cancelled()).await?;
        assert!(old.failure.borrow().is_none());
        Ok(())
    }

    #[test]
    fn a_dropped_successor_dial_is_cancelled_and_an_adopted_one_stays_connected() {
        let log = DiagnosticLog::default();
        log.set_level(Domain::Onion, BaseLevel::Info);
        drop(SuccessorDial(log.begin_onion()));
        let text = log.snapshot().text;
        assert!(text.contains("event=cancelled connection=1 "));
        assert!(!text.contains("event=disconnected"));

        let mut dial = SuccessorDial(log.begin_onion());
        if let Some(diagnostic) = &mut dial.0 {
            diagnostic.connected();
        }
        let adopted = dial.0.take();
        drop(dial);
        let text = log.snapshot().text;
        assert!(text.contains("event=connected connection=2 "));
        assert!(!text.contains("event=cancelled connection=2 "));
        assert!(!text.contains("event=disconnected"));
        drop(adopted);
        assert!(
            log.snapshot()
                .text
                .contains("event=disconnected connection=2\n")
        );
    }
}

#[cfg(test)]
mod attachment_tests {
    use std::collections::VecDeque;

    use harw_protocol::items::{ContentPart, TurnItem, UserMessageItem};
    use harw_protocol::session_wire::{
        HelloAck, HelloParams, HistoryParams, SESSION_WIRE_MINOR, SessionSummary, SetEffortParams,
        SetModeParams,
    };
    use harw_types::{ItemId, ThreadId};
    use tokio::sync::mpsc;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const CHAT: &str = "sess-attachment";
    const EPOCH: u64 = 3;
    const WAIT: Duration = Duration::from_secs(8);
    /// Longer than the first two backoff steps together.
    const QUIET: Duration = Duration::from_millis(900);

    struct Frames(mpsc::UnboundedReceiver<Result<FrameEnvelope, PortError>>);

    impl FrameSource for Frames {
        fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
            Box::pin(async move { self.0.recv().await.transpose() })
        }
    }

    /// Serves one chat. Queued errors answer first; then a call succeeds.
    struct Port {
        hosted: Mutex<HostedState>,
        head: Mutex<Cursor>,
        /// Sent before `Presence` with every attachment.
        holder: Mutex<Option<HolderKind>>,
        attach_errors: Mutex<VecDeque<PortError>>,
        detach_errors: Mutex<VecDeque<PortError>>,
        submit_results: Mutex<VecDeque<Result<SubmitResult, PortError>>>,
        interrupt_results: Mutex<VecDeque<Result<(), PortError>>>,
        attaches: Mutex<Vec<Option<Cursor>>>,
        detaches: Mutex<usize>,
        submits: Mutex<Vec<SubmitParams>>,
        interrupts: Mutex<Vec<InterruptParams>>,
        others: Mutex<Vec<&'static str>>,
        frames: Mutex<Option<mpsc::UnboundedSender<Result<FrameEnvelope, PortError>>>>,
    }

    fn port(hosted: HostedState) -> Arc<Port> {
        Arc::new(Port {
            hosted: Mutex::new(hosted),
            head: Mutex::new(at(1, 0)),
            holder: Mutex::default(),
            attach_errors: Mutex::default(),
            detach_errors: Mutex::default(),
            submit_results: Mutex::default(),
            interrupt_results: Mutex::default(),
            attaches: Mutex::default(),
            detaches: Mutex::default(),
            submits: Mutex::default(),
            interrupts: Mutex::default(),
            others: Mutex::default(),
            frames: Mutex::default(),
        })
    }

    fn at(durable: u64, live: u32) -> Cursor {
        Cursor {
            generation: 0,
            durable,
            live,
        }
    }

    fn id() -> SessionId {
        SessionId::from_str(CHAT)
    }

    fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
        slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    impl Port {
        fn deliver(&self, item: Result<FrameEnvelope, PortError>) -> bool {
            lock(&self.frames)
                .as_ref()
                .is_some_and(|frames| frames.send(item).is_ok())
        }

        fn send(&self, cursor: Cursor, frame: SessionFrame) -> bool {
            self.deliver(Ok(FrameEnvelope {
                session_id: id(),
                cursor,
                frame,
            }))
        }

        /// A stored prompt; the head of the host moves with it.
        fn say(&self, cursor: Cursor, text: &str) -> bool {
            *lock(&self.head) = cursor;
            self.send(
                cursor,
                SessionFrame::Turn(TurnEvent::ItemAdded {
                    turn_id: TurnId::from_str("turn-text"),
                    item: TurnItem::UserMessage(UserMessageItem {
                        id: ItemId::from_str(text),
                        content: vec![ContentPart::Text { text: text.into() }],
                        files: Vec::new(),
                        file_context: String::new(),
                    }),
                }),
            )
        }

        fn start(&self, cursor: Cursor, turn: &str) -> bool {
            self.send(
                cursor,
                SessionFrame::Turn(TurnEvent::TurnStarted {
                    turn_id: TurnId::from_str(turn),
                    thread_id: ThreadId::from_str("thread"),
                }),
            )
        }

        /// The stream of the current attachment ends without an error.
        fn end_stream(&self) {
            *lock(&self.frames) = None;
        }

        fn attaches(&self) -> Vec<Option<Cursor>> {
            lock(&self.attaches).clone()
        }
    }

    fn row(state: HostedState) -> SessionSummary {
        SessionSummary {
            session_id: id(),
            title: None,
            tenant: None,
            state,
            attached: 0,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            model: None,
        }
    }

    fn hello() -> HelloAck {
        HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: vec![features::EXACT_TURN_INTERRUPT_V1.to_owned()],
            host_epoch: EPOCH,
            granted: ClientCaps::OPERATE,
        }
    }

    macro_rules! refused {
        ($($name:ident: $params:ty => $reply:ty,)+) => {
            $(fn $name(&self, _: $params) -> PortFuture<'_, $reply> {
                lock(&self.others).push(stringify!($name));
                Box::pin(async { Err(PortError::NotFound) })
            })+
        };
    }

    impl SessionPort for Port {
        fn hello(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
            Box::pin(async { Ok(hello()) })
        }
        fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
            Box::pin(async { Ok(vec![row(lock(&self.hosted).clone())]) })
        }
        fn attach(
            &self,
            params: AttachParams,
        ) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
            Box::pin(async move {
                lock(&self.attaches).push(params.from);
                let error = lock(&self.attach_errors).pop_front();
                if let Some(error) = error {
                    return Err(error);
                }
                let head = *lock(&self.head);
                let (sender, receiver) = mpsc::unbounded_channel();
                *lock(&self.frames) = Some(sender);
                let holder = *lock(&self.holder);
                if let Some(kind) = holder {
                    self.send(
                        head,
                        SessionFrame::Holder {
                            session_id: id(),
                            holder: Some(held(kind)),
                        },
                    );
                }
                self.send(
                    head,
                    SessionFrame::Presence {
                        attached: Vec::new(),
                    },
                );
                let ack = AttachAck {
                    session: row(lock(&self.hosted).clone()),
                    granted: ClientCaps::OPERATE,
                    head,
                    replay_from: head,
                    host_epoch: EPOCH,
                };
                Ok((ack, Box::new(Frames(receiver)) as Box<dyn FrameSource>))
            })
        }
        fn detach(&self, _: SessionId) -> PortFuture<'_, ()> {
            Box::pin(async move {
                *lock(&self.detaches) += 1;
                let error = lock(&self.detach_errors).pop_front();
                error.map_or(Ok(()), Err)
            })
        }
        fn submit(&self, params: SubmitParams) -> PortFuture<'_, SubmitResult> {
            Box::pin(async move {
                lock(&self.submits).push(params);
                let result = lock(&self.submit_results).pop_front();
                result.unwrap_or(Ok(SubmitResult::Accepted { position: 0 }))
            })
        }
        fn interrupt(&self, params: InterruptParams) -> PortFuture<'_, ()> {
            Box::pin(async move {
                lock(&self.interrupts).push(params);
                let result = lock(&self.interrupt_results).pop_front();
                result.unwrap_or(Ok(()))
            })
        }
        refused! {
            create: CreateParams => SessionSummary,
            history: HistoryParams => Vec<FrameEnvelope>,
            resume: SessionId => (),
            close: SessionId => (),
            respond: ApprovalRespondParams => RespondResult,
            set_model: SetModelParams => (),
            set_mode: SetModeParams => (),
            set_effort: SetEffortParams => (),
        }
    }

    fn held(kind: HolderKind) -> HolderInfo {
        HolderInfo {
            kind,
            since: jiff::Timestamp::UNIX_EPOCH,
        }
    }

    fn link(port: &Arc<Port>) -> Arc<Link> {
        let port: Arc<dyn SessionPort> = port.clone();
        Arc::new(Link {
            overview_id: "visit".into(),
            backend: Backend::local(port, hello(), Box::new(())),
            stop: CancellationToken::new(),
            failure: watch::channel(None).0,
            attaching: Semaphore::new(4),
            dod: None,
        })
    }

    fn select(shared: &Shared, link: &Arc<Link>) {
        let mut state = shared.state();
        state.phase = ConnectionPhase::Connected;
        state.link = Some(Arc::clone(link));
    }

    fn open(shared: &Arc<Shared>, link: &Arc<Link>, id: &SessionId) {
        select(shared, link);
        let mut state = shared.state();
        let session = state.sessions.entry(id.clone()).or_default();
        start_attachment(shared, session, id.clone(), Arc::clone(link));
    }

    fn shown(shared: &Shared, id: &SessionId) -> Option<SessionSnapshot> {
        let state = shared.state();
        let connected = state.active().is_ok();
        state
            .session(id)
            .ok()
            .map(|session| session.snapshot(id, connected))
    }

    fn online(shared: &Shared, id: &SessionId) -> bool {
        shown(shared, id).is_some_and(|chat| chat.online)
    }

    fn has_worker(shared: &Shared) -> bool {
        shared
            .state()
            .session(&id())
            .is_ok_and(|session| session.worker.is_some())
    }

    async fn eventually(check: impl Fn() -> bool) -> TestResult {
        tokio::time::timeout(WAIT, async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await?;
        Ok(())
    }

    /// A chat that is online over a scripted port.
    async fn chat(hosted: HostedState) -> Result<Chat, Box<dyn std::error::Error>> {
        let port = port(hosted);
        let link = link(&port);
        let shared = Arc::new(Shared::default());
        open(&shared, &link, &id());
        eventually(|| online(&shared, &id())).await?;
        Ok(Chat { shared, port, link })
    }

    struct Chat {
        shared: Arc<Shared>,
        port: Arc<Port>,
        link: Arc<Link>,
    }

    impl Chat {
        fn shown(&self) -> Option<SessionSnapshot> {
            shown(&self.shared, &id())
        }

        fn online(&self) -> bool {
            online(&self.shared, &id())
        }

        fn uncertain(&self, client: &str) -> bool {
            matches!(
                self.shared
                    .state()
                    .submissions
                    .get(&(id(), client.to_owned())),
                Some(Submission {
                    state: SubmissionState::Uncertain,
                    ..
                })
            )
        }

        async fn submit(
            &self,
            route: SubmitRoute,
            text: &str,
            displayed: Cursor,
        ) -> Result<SubmitReceipt, MobileError> {
            submit(
                Arc::clone(&self.shared),
                id(),
                text.into(),
                Vec::new(),
                displayed,
                "client-1".into(),
                route,
            )
            .await
        }

        async fn interrupt(&self, turn: &str) -> Result<MobileInterruptOutcome, MobileError> {
            interrupt_exact_turn(Arc::clone(&self.shared), id(), TurnId::from_str(turn)).await
        }
    }

    impl Drop for Chat {
        fn drop(&mut self) {
            self.link.stop.cancel();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_attach_is_repeated_on_the_same_link() -> TestResult {
        let port = port(HostedState::Idle);
        lock(&port.attach_errors).extend([
            PortError::Transport("host error".into()),
            PortError::Busy("no room".into()),
        ]);
        let link = link(&port);
        let shared = Arc::new(Shared::default());
        open(&shared, &link, &id());
        eventually(|| port.attaches().len() == 1).await?;
        assert!(!online(&shared, &id()) && has_worker(&shared));

        eventually(|| online(&shared, &id())).await?;
        assert_eq!(port.attaches(), [None, None, None]);
        // Only the attempt with an unknown outcome is detached.
        assert_eq!(*lock(&port.detaches), 1);
        assert!(!link.stop.is_cancelled());

        // The next loss resumes from what the chat shows.
        assert!(port.say(at(2, 0), "first"));
        eventually(|| shown(&shared, &id()).is_some_and(|chat| chat.transcript.len() == 1)).await?;
        port.end_stream();
        eventually(|| port.attaches().len() == 4).await?;
        assert_eq!(port.attaches()[3], Some(at(2, 0)));
        eventually(|| online(&shared, &id())).await?;

        // A busy stream is no reason to give up either.
        assert!(port.deliver(Err(PortError::Busy("slow reader".into()))));
        eventually(|| port.attaches().len() == 5 && online(&shared, &id())).await?;
        assert!(!link.stop.is_cancelled());
        link.stop.cancel();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_rebuild_of_the_tail_stays_a_rebuild() -> TestResult {
        let chat = chat(HostedState::Idle).await?;
        assert!(chat.port.say(at(2, 0), "first"));
        eventually(|| chat.shown().is_some_and(|chat| chat.transcript.len() == 1)).await?;
        lock(&chat.port.attach_errors).push_back(PortError::Transport("host error".into()));
        lock(&chat.port.detach_errors).push_back(PortError::Transport("host error".into()));
        chat.shared.state().session_mut(&id())?.request_refresh();
        eventually(|| chat.port.attaches().len() == 3 && chat.online()).await?;
        assert_eq!(chat.port.attaches(), [None, None, None]);
        assert!(!chat.link.stop.is_cancelled());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refusal_or_a_release_ends_the_worker() -> TestResult {
        for error in [
            PortError::Denied("not yours".into()),
            PortError::NotFound,
            PortError::Protocol("bad frame".into()),
        ] {
            let port = port(HostedState::Idle);
            lock(&port.attach_errors).push_back(error);
            let link = link(&port);
            let shared = Arc::new(Shared::default());
            open(&shared, &link, &id());
            eventually(|| !has_worker(&shared)).await?;
            tokio::time::sleep(QUIET).await;
            assert_eq!(port.attaches().len(), 1);
            assert!(!link.stop.is_cancelled());
        }

        let port = port(HostedState::Idle);
        lock(&port.attach_errors).push_back(PortError::Revoked);
        let link = link(&port);
        let shared = Arc::new(Shared::default());
        open(&shared, &link, &id());
        tokio::time::timeout(WAIT, link.stop.cancelled()).await?;
        tokio::time::sleep(QUIET).await;
        assert_eq!(port.attaches().len(), 1);
        assert!(
            link.failure
                .borrow()
                .as_ref()
                .is_some_and(|issue| issue.disposition == LinkDisposition::Revoked)
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_released_chat_does_not_come_back_during_the_backoff() -> TestResult {
        let port = port(HostedState::Idle);
        lock(&port.attach_errors).push_back(PortError::Busy("no room".into()));
        let link = link(&port);
        let shared = Arc::new(Shared::default());
        open(&shared, &link, &id());
        eventually(|| port.attaches().len() == 1).await?;
        let worker = {
            let mut state = shared.state();
            state.session_mut(&id())?.worker.take()
        }
        .ok_or("the worker is gone")?;
        worker.stop.cancel();
        tokio::time::timeout(WAIT, worker.task).await??;
        tokio::time::sleep(QUIET).await;
        assert_eq!(port.attaches().len(), 1);
        link.stop.cancel();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_release_of_one_chat_keeps_the_link() -> TestResult {
        let material = crate::generate_identity("Phone".into())?;
        let core = MobileCore::new(material.private_key, "Phone".into())?;
        let port = port(HostedState::Idle);
        let link = link(&port);
        select(&core.shared, &link);
        core.open_session(CHAT.into())?;
        eventually(|| online(&core.shared, &id())).await?;
        lock(&port.detach_errors).push_back(PortError::Transport("host error".into()));
        assert!(matches!(
            core.detach_session(CHAT.into()),
            Err(MobileError::Transport { .. })
        ));
        assert!(!link.stop.is_cancelled() && link.failure.borrow().is_none());

        core.open_session(CHAT.into())?;
        eventually(|| online(&core.shared, &id())).await?;
        assert_eq!(port.attaches(), [None, None]);
        link.stop.cancel();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn opening_a_waiting_chat_again_keeps_one_worker() -> TestResult {
        let material = crate::generate_identity("Phone".into())?;
        let core = MobileCore::new(material.private_key, "Phone".into())?;
        let port = port(HostedState::Idle);
        lock(&port.attach_errors).push_back(PortError::Transport("host error".into()));
        let link = link(&port);
        select(&core.shared, &link);
        core.open_session(CHAT.into())?;
        eventually(|| port.attaches().len() == 1).await?;
        core.open_session(CHAT.into())?;
        core.open_session(CHAT.into())?;
        eventually(|| online(&core.shared, &id())).await?;
        tokio::time::sleep(QUIET).await;
        assert_eq!(port.attaches().len(), 2);

        // A worker that is gone without a word is replaced.
        let task = tokio::spawn(async {});
        eventually(|| task.is_finished()).await?;
        {
            let mut state = core.shared.state();
            let session = state.session_mut(&id())?;
            if let Some(worker) = session.worker.replace(SessionWorker {
                stop: link.stop.child_token(),
                task,
                refresh: Arc::new(Notify::new()),
            }) {
                worker.stop.cancel();
            }
        }
        core.open_session(CHAT.into())?;
        eventually(|| port.attaches().len() == 3 && online(&core.shared, &id())).await?;
        link.stop.cancel();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_idle_chat_drops_only_a_missed_gateway_holder() -> TestResult {
        let kind = |shared: &Shared| {
            shared
                .state()
                .holders
                .get(&id())
                .map(|holder| holder.as_ref().map(|holder| holder.kind))
        };
        for (hosted, remembered, sent, expected) in [
            (HostedState::Idle, HolderKind::Gateway, None, None),
            (
                HostedState::Idle,
                HolderKind::Gateway,
                Some(HolderKind::Job),
                Some(HolderKind::Job),
            ),
            (
                HostedState::Idle,
                HolderKind::Tui,
                None,
                Some(HolderKind::Tui),
            ),
            (
                HostedState::Running,
                HolderKind::Gateway,
                None,
                Some(HolderKind::Gateway),
            ),
        ] {
            let port = port(hosted);
            *lock(&port.holder) = sent;
            let link = link(&port);
            let shared = Arc::new(Shared::default());
            shared.state().holders.insert(id(), Some(held(remembered)));
            open(&shared, &link, &id());
            eventually(|| online(&shared, &id())).await?;
            assert_eq!(kind(&shared), Some(expected));
            link.stop.cancel();
        }

        // A planned move resumes the chat the same way.
        let chat = chat(HostedState::Idle).await?;
        let successor = port(HostedState::Idle);
        let next = link(&successor);
        chat.shared
            .state()
            .holders
            .insert(id(), Some(held(HolderKind::Gateway)));
        let run = CancellationToken::new();
        assert!(move_sessions(&chat.shared, &run, &chat.link, &next).await);
        assert_eq!(kind(&chat.shared), Some(None));
        next.stop.cancel();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_recheck_asks_once_with_the_original_head_and_stays_uncertain() -> TestResult {
        let chat = chat(HostedState::Idle).await?;
        let original = at(1, 0);
        assert!(chat.port.say(at(2, 0), "from another device"));
        eventually(|| {
            chat.shown()
                .is_some_and(|chat| chat.head == Some(at(2, 0).into()))
        })
        .await?;
        lock(&chat.port.submit_results).extend([
            Ok(SubmitResult::Stale { head: at(2, 0) }),
            Ok(SubmitResult::QueueFull),
            Ok(SubmitResult::Denied {
                reason: "session.resume first".into(),
            }),
            Err(PortError::Busy("held elsewhere".into())),
        ]);
        for expected in [
            SubmitOutcome::Stale,
            SubmitOutcome::QueueFull,
            SubmitOutcome::Denied,
            SubmitOutcome::Busy,
        ] {
            let receipt = chat.submit(SubmitRoute::Recheck, "hello", original).await?;
            assert_eq!(receipt.outcome, expected);
            assert!(chat.uncertain("client-1"));
        }
        {
            let submits = lock(&chat.port.submits);
            assert_eq!(submits.len(), 4);
            assert!(submits.iter().all(|sent| {
                sent.expect_head == original
                    && sent.client_msg_id == "client-1"
                    && !sent.force
                    && sent.rewind_before.is_none()
            }));
        }
        assert!(lock(&chat.port.others).is_empty(), "nothing was resumed");

        // The ordinary route still refuses to send this message again.
        let normal = SubmitRoute::Normal {
            rewind_before: None,
        };
        assert!(matches!(
            chat.submit(normal, "hello", at(2, 0)).await,
            Err(MobileError::Ambiguous { .. })
        ));
        assert!(matches!(
            chat.submit(SubmitRoute::Recheck, "another draft", original)
                .await,
            Err(MobileError::Session { .. })
        ));

        // A new attachment does not send it either.
        let attaches = chat.port.attaches().len();
        chat.port.end_stream();
        eventually(|| chat.port.attaches().len() > attaches && chat.online()).await?;
        assert_eq!(lock(&chat.port.submits).len(), 4);

        let attaches = chat.port.attaches().len();
        let receipt = chat.submit(SubmitRoute::Recheck, "hello", original).await?;
        assert_eq!(receipt.outcome, SubmitOutcome::Accepted);
        eventually(|| chat.port.attaches().len() > attaches && chat.online()).await?;
        assert_eq!(chat.port.attaches().last(), Some(&None));
        assert!(
            chat.shown()
                .is_some_and(|chat| chat.transcript.iter().all(|row| row.text != "hello")),
            "only the host shows the message"
        );
        // Settled: the stored receipt answers from now on.
        let again = chat.submit(SubmitRoute::Recheck, "hello", original).await?;
        assert_eq!(again.outcome, SubmitOutcome::Accepted);
        assert_eq!(lock(&chat.port.submits).len(), 5);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_recheck_of_a_loading_chat_sends_nothing_and_keeps_the_entry() -> TestResult {
        let chat = chat(HostedState::Idle).await?;
        lock(&chat.port.submit_results).push_back(Ok(SubmitResult::QueueFull));
        chat.submit(SubmitRoute::Recheck, "hello", at(1, 0)).await?;
        chat.shared
            .state()
            .session_mut(&id())?
            .begin_attach("loading");
        assert!(matches!(
            chat.submit(SubmitRoute::Recheck, "hello", at(1, 0)).await,
            Err(MobileError::Disconnected)
        ));
        assert!(chat.uncertain("client-1"));
        assert_eq!(lock(&chat.port.submits).len(), 1);
        Ok(())
    }

    #[test]
    fn interrupt_refusals_of_old_and_new_hosts_are_understood() {
        for (text, expected) in [
            (
                "The displayed turn has already finished",
                MobileInterruptOutcome::AlreadyFinished,
            ),
            (
                "The displayed turn is no longer active",
                MobileInterruptOutcome::NotActive,
            ),
            (
                "The displayed turn is not the active turn",
                MobileInterruptOutcome::NotActive,
            ),
            (
                "The displayed turn cannot currently be interrupted",
                MobileInterruptOutcome::Refused,
            ),
            (
                "capability `steer` not granted",
                MobileInterruptOutcome::Refused,
            ),
        ] {
            assert_eq!(interrupt_refusal(text), expected, "{text}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_exact_stop_lets_the_host_decide_and_ends_a_finished_turn() -> TestResult {
        let chat = chat(HostedState::Running).await?;
        // No start was seen: the host still gets the exact id.
        assert_eq!(
            chat.interrupt("t1").await?,
            MobileInterruptOutcome::Accepted
        );
        assert_eq!(
            lock(&chat.port.interrupts)
                .iter()
                .map(|sent| sent.turn_id.clone())
                .collect::<Vec<_>>(),
            [Some(TurnId::from_str("t1"))]
        );

        let running = || {
            chat.shown()
                .and_then(|chat| chat.running_turn_id)
                .is_some_and(|turn| turn == "t1")
        };
        assert!(chat.port.start(at(1, 1), "t1"));
        eventually(running).await?;
        lock(&chat.port.interrupt_results).push_back(Err(PortError::Denied(
            "The displayed turn has already finished".into(),
        )));
        let attaches = chat.port.attaches().len();
        assert_eq!(
            chat.interrupt("t1").await?,
            MobileInterruptOutcome::AlreadyFinished
        );
        assert!(!running());
        eventually(|| chat.port.attaches().len() > attaches && chat.online()).await?;

        // The phone knows the end now and sends nothing.
        assert_eq!(
            chat.interrupt("t1").await?,
            MobileInterruptOutcome::AlreadyFinished
        );
        assert_eq!(lock(&chat.port.interrupts).len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_stop_or_attach_answer_keeps_the_link() {
        let port = port(HostedState::Idle);
        let link = link(&port);
        for revoke_link in [true, false] {
            assert!(matches!(
                link.request_with_policy(
                    Duration::from_millis(10),
                    std::future::pending::<Result<(), PortError>>(),
                    revoke_link,
                    Some(ambiguous()),
                )
                .await,
                Err(MobileError::Ambiguous { .. })
            ));
        }
        assert!(matches!(
            link.attachment_request(async {
                Err::<(), _>(PortError::Transport("host error".into()))
            })
            .await,
            Err(MobileError::Transport { .. })
        ));
        assert!(!link.stop.is_cancelled());
        assert!(link.failure.borrow().is_none());

        assert!(matches!(
            link.attachment_request(async { Err::<(), _>(PortError::Revoked) })
                .await,
            Err(MobileError::Revoked)
        ));
        assert!(link.stop.is_cancelled());
    }

    #[test]
    fn only_the_visible_link_asks_for_the_assistant_stop() {
        let wanted = |features: &[String]| {
            features
                .iter()
                .any(|feature| feature == features::CLOUD_ASSISTANT_CANCEL_V1)
        };
        assert!(wanted(&session_options("Phone").features));
        assert!(!wanted(&requested_features()));
    }

    #[cfg(feature = "local-host")]
    mod on_device {
        use super::*;
        use crate::TranscriptKind;

        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Gate {
            Closed,
            Text,
            Finished,
        }

        /// Answers as far as its gate allows.
        struct GatedModel(watch::Sender<Gate>);

        impl harw_core::ModelProvider for GatedModel {
            fn respond<'a>(
                &'a self,
                request: harw_core::ModelRequest,
            ) -> harw_core::ModelFuture<'a> {
                Box::pin(async move {
                    let mut gate = self.0.subscribe();
                    let _ = gate.wait_for(|gate| *gate >= Gate::Text).await;
                    if let Some(stream) = &request.stream {
                        stream.emit(harw_core::ModelStreamEvent::TextDelta("Partial".into()));
                    }
                    let _ = gate.wait_for(|gate| *gate >= Gate::Finished).await;
                    Ok(harw_core::ModelResponse::text("Partial answer"))
                })
            }
        }

        struct Phone {
            _home: tempfile::TempDir,
            model: Arc<GatedModel>,
            shared: Arc<Shared>,
            link: Arc<Link>,
            id: SessionId,
        }

        impl Drop for Phone {
            fn drop(&mut self) {
                self.link.stop.cancel();
            }
        }

        impl Phone {
            async fn open(gate: Gate) -> Result<Self, Box<dyn std::error::Error>> {
                let home = tempfile::tempdir()?;
                let model = Arc::new(GatedModel(watch::Sender::new(gate)));
                let provider: Arc<dyn harw_core::ModelProvider> = model.clone();
                let backend = crate::local::open_local_with_model(
                    crate::home::AppHome::open(home.path())?,
                    provider,
                    requested_features(),
                )
                .await?;
                let link = Arc::new(Link {
                    overview_id: "phone".into(),
                    backend,
                    stop: CancellationToken::new(),
                    failure: watch::channel(None).0,
                    attaching: Semaphore::new(1),
                    dod: None,
                });
                let id = link
                    .backend
                    .port()
                    .create(CreateParams {
                        workspace: None,
                        title: Some("driver fixture".into()),
                        fork_from: None,
                    })
                    .await?
                    .session_id;
                let shared = Arc::new(Shared::default());
                open(&shared, &link, &id);
                eventually(|| online(&shared, &id)).await?;
                Ok(Self {
                    _home: home,
                    model,
                    shared,
                    link,
                    id,
                })
            }

            fn gate(&self, gate: Gate) {
                self.model.0.send_replace(gate);
            }

            fn shown(&self) -> Option<SessionSnapshot> {
                shown(&self.shared, &self.id)
            }

            fn count(&self, kind: TranscriptKind, text: &str) -> usize {
                self.shown().map_or(0, |chat| {
                    chat.transcript
                        .iter()
                        .filter(|row| row.kind == kind && row.text == text)
                        .count()
                })
            }

            fn quiet(&self) -> bool {
                self.shown()
                    .is_some_and(|chat| chat.online && chat.running_turn_id.is_none())
            }

            fn writing(&self) -> bool {
                self.shown().is_some_and(|chat| {
                    chat.online
                        && chat.running_turn_id.is_some()
                        && chat.live_text.as_deref() == Some("Partial")
                })
            }

            async fn send(&self, text: &str, client: &str) -> TestResult {
                tokio::time::timeout(WAIT, self.send_when_ready(text, client)).await?
            }

            /// Sends one message; a head that just moved is read again.
            async fn send_when_ready(&self, text: &str, client: &str) -> TestResult {
                loop {
                    let head = self
                        .shown()
                        .filter(|chat| chat.can_submit)
                        .and_then(|chat| chat.head);
                    if let Some(head) = head {
                        let normal = SubmitRoute::Normal {
                            rewind_before: None,
                        };
                        match submit(
                            Arc::clone(&self.shared),
                            self.id.clone(),
                            text.into(),
                            Vec::new(),
                            head.into(),
                            client.into(),
                            normal,
                        )
                        .await
                        {
                            Ok(receipt) if receipt.outcome == SubmitOutcome::Accepted => {
                                return Ok(());
                            }
                            Ok(receipt) if receipt.outcome == SubmitOutcome::Stale => {}
                            Err(MobileError::Disconnected) => {}
                            Ok(_) => return Err("the message was refused".into()),
                            Err(error) => return Err(error.into()),
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }

            /// Ends the frame source behind the back of the worker.
            async fn lose_reader(&self) -> TestResult {
                self.link.backend.port().detach(self.id.clone()).await?;
                eventually(|| !online(&self.shared, &self.id)).await
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_stop_ends_the_turn_and_the_next_message_is_answered() -> TestResult {
            for gate in [Gate::Closed, Gate::Text] {
                let phone = Phone::open(gate).await?;
                phone.send("first question", "first").await?;
                if gate == Gate::Text {
                    eventually(|| phone.writing()).await?;
                }
                let running = || phone.shown().and_then(|chat| chat.running_turn_id);
                eventually(|| running().is_some()).await?;
                let turn = TurnId::try_from_str(running().ok_or("no running turn")?)?;
                let stop = || {
                    let shared = Arc::clone(&phone.shared);
                    interrupt_exact_turn(shared, phone.id.clone(), turn.clone())
                };
                assert_eq!(stop().await?, MobileInterruptOutcome::Accepted);
                eventually(|| {
                    phone.quiet() && phone.shown().is_some_and(|chat| chat.last_turn_interrupted)
                })
                .await?;
                assert_eq!(stop().await?, MobileInterruptOutcome::AlreadyFinished);

                phone.gate(Gate::Finished);
                phone.send("second question", "second").await?;
                eventually(|| {
                    phone.quiet() && phone.count(TranscriptKind::Assistant, "Partial answer") == 1
                })
                .await?;
                for question in ["first question", "second question"] {
                    assert_eq!(phone.count(TranscriptKind::User, question), 1);
                }
            }
            Ok(())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_lost_reader_returns_without_duplicate_rows() -> TestResult {
            let phone = Phone::open(Gate::Text).await?;
            phone.send("one question", "only").await?;
            eventually(|| phone.writing()).await?;
            phone.lose_reader().await?;
            eventually(|| phone.writing()).await?;
            assert_eq!(phone.count(TranscriptKind::User, "one question"), 1);

            phone.gate(Gate::Finished);
            let answered = || {
                phone.quiet()
                    && phone.count(TranscriptKind::User, "one question") == 1
                    && phone.count(TranscriptKind::Assistant, "Partial answer") == 1
            };
            eventually(answered).await?;
            phone.lose_reader().await?;
            eventually(answered).await
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_queued_message_runs_once() -> TestResult {
            let phone = Phone::open(Gate::Text).await?;
            phone.send("first question", "first").await?;
            eventually(|| phone.writing()).await?;
            phone.send("second question", "second").await?;
            phone.gate(Gate::Finished);
            let settled = || {
                phone.quiet()
                    && phone.count(TranscriptKind::User, "first question") == 1
                    && phone.count(TranscriptKind::User, "second question") == 1
                    && phone.count(TranscriptKind::Assistant, "Partial answer") == 2
            };
            eventually(settled).await?;
            tokio::time::sleep(QUIET).await;
            assert!(settled());
            Ok(())
        }
    }
}

#[cfg(test)]
mod projects_tests {
    use super::*;
    use crate::MobileSessionState;

    fn session(id: &str, updated_at: &str, attached: u32) -> MobileSession {
        MobileSession {
            session_id: id.into(),
            title: None,
            state: MobileSessionState::Idle,
            attached,
            updated_at: updated_at.into(),
            model: None,
        }
    }

    #[cfg(all(unix, feature = "local-host"))]
    #[test]
    fn an_attachment_is_found_by_its_name_unless_that_is_ambiguous() {
        let row = |id: &str, kind, files: &[(&str, &str)]| crate::TranscriptEntry {
            id: id.into(),
            kind,
            text: String::new(),
            tool_state: None,
            images: Vec::new(),
            user_presentation: None,
            files: files
                .iter()
                .map(|(name, sha256)| crate::MobileChatFile {
                    name: (*name).into(),
                    mime: "text/plain".into(),
                    size_bytes: 1,
                    sha256: (*sha256).into(),
                    file_id: "file".into(),
                })
                .collect(),
        };
        let rows = || {
            vec![
                row("1", crate::TranscriptKind::User, &[("a", "x"), ("b", "y")]),
                row("2", crate::TranscriptKind::Tool, &[("c", "z")]),
                row("3", crate::TranscriptKind::User, &[("b", "y"), ("a", "z")]),
            ]
        };
        let found = |name| attached_file(rows(), name).map(|it| it.map(|(id, at, _)| (id, at)));
        assert_eq!(found("b"), Ok(Some(("3".to_owned(), 0))));
        assert_eq!(found("a"), Err(()));
        assert_eq!(found("c"), Ok(None), "not attached by a person");
        assert_eq!(found("d"), Ok(None));
    }

    #[test]
    fn requested_features_include_projects() {
        assert!(requested_features().iter().any(|f| f == features::PROJECTS));
    }

    #[test]
    fn requested_features_include_manage_and_stepup() {
        let requested = requested_features();
        assert!(requested.iter().any(|f| f == features::MANAGE));
        assert!(requested.iter().any(|f| f == features::STEPUP));
    }

    #[test]
    fn clear_link_forgets_holders() {
        let mut state = CoreState::default();
        remember_holder(
            &mut state,
            SessionId::try_from_str("sess-a1").expect("id"),
            None,
        );
        state.clear_link("offline");
        assert!(state.holders.is_empty());
    }

    #[test]
    fn legacy_project_page_from_list() {
        let page = legacy_project_page(&[
            session("sess-a1", "2026-01-02T00:00:00Z", 1),
            session("sess-a2", "2026-03-04T00:00:00Z", 0),
        ]);
        assert!(page.legacy);
        assert_eq!(page.projects.len(), 1);
        let project = &page.projects[0];
        assert_eq!(project.project_key, "");
        assert_eq!(project.label, "Ohne Projekt");
        assert_eq!(project.session_count, 2);
        assert_eq!(project.active_count, 1);
        assert_eq!(project.last_activity, "2026-03-04T00:00:00Z");
        assert_eq!(page.share.mode, MobileShareMode::Off);
        assert_eq!(page.share.tier, MobileTier::Observer);
        assert!(legacy_project_page(&[]).projects.is_empty());
    }

    #[test]
    fn legacy_session_page_filters_by_project() {
        let list = || vec![session("sess-a1", "2026-01-02T00:00:00Z", 0)];
        let all = legacy_session_page(list(), None, true);
        assert!(all.legacy && all.next_cursor.is_none());
        assert_eq!(all.sessions.len(), 1);
        assert!(all.sessions[0].continuable);
        assert!(matches!(all.sessions[0].origin, MobileRowOrigin::Hosted));
        assert_eq!(
            legacy_session_page(list(), Some(""), false).sessions.len(),
            1
        );
        assert!(
            legacy_session_page(list(), Some("proj-x"), true)
                .sessions
                .is_empty()
        );
    }

    // Literal texts on purpose: they are the contract with harw-session-remote.
    #[test]
    fn list_failure_names_an_older_server_only_for_its_exact_answer() {
        assert_eq!(
            mobile_list_failure("isolated service not offered by this server".into()),
            MobileListFailure::ServerOlder
        );
        for detail in [
            "isolated service unreachable",
            "isolated request deadline exceeded",
        ] {
            assert_eq!(
                mobile_list_failure(detail.into()),
                MobileListFailure::Unreachable,
                "{detail}"
            );
        }
        for detail in [
            "isolated service unavailable",
            "",
            "connection closed",
            "isolated service not offered by this server: x",
        ] {
            assert_eq!(
                mobile_list_failure(detail.into()),
                MobileListFailure::Unknown,
                "{detail}"
            );
        }
    }

    #[test]
    fn list_error_translates_only_the_local_refusal_and_a_lost_link() {
        let denied = || MobileError::Denied {
            detail: "a current observation is required".into(),
        };
        let transport = |detail: &str| MobileError::Transport {
            detail: detail.into(),
        };
        let class = |error: MobileError| match error {
            MobileError::Transport { detail } => Some(mobile_list_failure(detail)),
            _ => None,
        };
        let current = DOMAIN_WIRE_MINOR;

        assert_eq!(
            class(list_error(denied(), 4, false)),
            Some(MobileListFailure::ServerOlder)
        );
        assert_eq!(
            class(list_error(transport("connection closed"), current, true)),
            Some(MobileListFailure::Unreachable)
        );
        assert_eq!(
            class(list_error(
                transport("isolated service not offered by this server"),
                current,
                false
            )),
            Some(MobileListFailure::ServerOlder)
        );
        assert!(matches!(
            list_error(transport("isolated service unavailable"), current, false),
            MobileError::Transport { detail } if detail == "isolated service unavailable"
        ));
        for ended in [false, true] {
            assert!(matches!(
                list_error(denied(), current, ended),
                MobileError::Denied { detail } if detail == "a current observation is required"
            ));
            for minor in [4, current] {
                assert!(matches!(
                    list_error(MobileError::Revoked, minor, ended),
                    MobileError::Revoked
                ));
                assert!(matches!(
                    list_error(MobileError::Disconnected, minor, ended),
                    MobileError::Disconnected
                ));
                let busy = MobileError::Busy {
                    detail: "later".into(),
                };
                assert!(matches!(
                    list_error(busy, minor, ended),
                    MobileError::Busy { detail } if detail == "later"
                ));
            }
        }
    }

    #[test]
    fn holder_map_is_bounded() {
        let mut state = CoreState::default();
        for index in 0..=MAX_HOLDERS {
            let id = SessionId::try_from_str(format!("sess-{index}")).expect("id");
            remember_holder(&mut state, id, None);
        }
        assert!(state.holders.len() <= MAX_HOLDERS);
    }
}

#[cfg(test)]
mod route_failure_tests {
    use super::*;

    fn connect(detail: &str) -> RemoteError {
        RemoteError::Connect(detail.into())
    }

    #[test]
    fn initial_onion_retry_is_bounded_even_if_network_wakes_reset_backoff() {
        let failures = [(
            ConnectionRoute::Onion,
            connect("tor: tor bootstrap did not finish within 120s"),
        )];
        let kind = attempt_failure(&failures);
        assert!(should_retry_dial(true, 0, 0, &failures, &kind));
        assert!(should_retry_dial(true, 1, 0, &failures, &kind));
        assert!(!should_retry_dial(true, 2, 0, &failures, &kind));
        assert!(should_retry_dial(false, 0, 7, &failures, &kind));
        assert!(!should_retry_dial(false, 0, 8, &failures, &kind));
    }

    #[test]
    fn initial_retry_never_overrides_refusal_or_direct_only_policy() {
        let direct = [(ConnectionRoute::Direct, connect("tcp connect: refused"))];
        assert!(!should_retry_dial(
            true,
            0,
            0,
            &direct,
            &attempt_failure(&direct)
        ));
        let refused = [
            (
                ConnectionRoute::Onion,
                connect("tor: tor bootstrap failed: x"),
            ),
            (
                ConnectionRoute::Direct,
                connect("upgrade: peer did not switch protocols (status 403)"),
            ),
        ];
        assert!(!should_retry_dial(
            true,
            0,
            0,
            &refused,
            &attempt_failure(&refused)
        ));
    }

    #[test]
    fn diagnostic_stage_uses_fixed_labels_and_unknown_for_unclassified_errors() {
        assert_eq!(
            onion_failure_stage(&connect("tor: tor bootstrap failed: private")),
            OnionFailureStage::TorBootstrap
        );
        assert_eq!(
            onion_failure_stage(&connect("tor: onion connect did not finish within 120s")),
            OnionFailureStage::OnionStream
        );
        assert_eq!(
            onion_failure_stage(&connect("node transport: node handshake: private")),
            OnionFailureStage::NodeTransport
        );
        assert_eq!(
            onion_failure_stage(&connect("upgrade: private")),
            OnionFailureStage::Upgrade
        );
        assert_eq!(
            onion_failure_stage(&connect("session.hello failed: private")),
            OnionFailureStage::SessionHello
        );
        assert_eq!(
            onion_failure_stage(&connect("unclassified")),
            OnionFailureStage::Unknown
        );
    }

    #[test]
    fn tor_setup_errors_skip_to_the_next_route_without_retrying() {
        for detail in [
            "tor: Tor storage is not configured",
            "tor: tor configuration: bad state dir",
            "tor: this build's Tor (arti 0.48) is too old for the current Tor network; update harw",
        ] {
            assert_eq!(dial_failure(&connect(detail)), DialFailure::Unavailable);
        }
        assert_eq!(
            dial_failure(&connect("tor: onion connect did not finish within 120s")),
            DialFailure::Retry
        );
        let unconfigured = || connect("tor: Tor storage is not configured");
        let onion_only = [(ConnectionRoute::Onion, unconfigured())];
        assert_eq!(attempt_failure(&onion_only), DialFailure::Final);
        let auto = [
            (ConnectionRoute::Onion, unconfigured()),
            (ConnectionRoute::Direct, connect("tcp connect: refused")),
        ];
        assert_eq!(attempt_failure(&auto), DialFailure::Retry);
        let refused = [
            (
                ConnectionRoute::Onion,
                connect("tor: tor bootstrap failed: x"),
            ),
            (
                ConnectionRoute::Direct,
                connect("upgrade: peer did not switch protocols (status 403)"),
            ),
        ];
        assert_eq!(attempt_failure(&refused), DialFailure::Final);
        assert_eq!(attempt_failure(&[]), DialFailure::Final);
    }

    #[test]
    fn direct_fallback_keeps_a_visible_note() {
        let failures = [(
            ConnectionRoute::Onion,
            connect("tor: Tor storage is not configured"),
        )];
        let text = fallback_note(&failures, Some(ConnectionRoute::Direct)).unwrap_or_default();
        assert!(text.starts_with("Tor (.onion) unavailable, connected directly (Tor (.onion): "));
        assert!(text.contains("Tor storage is not configured"));
        assert_eq!(fallback_note(&[], Some(ConnectionRoute::Direct)), None);
        assert_eq!(fallback_note(&failures, None), None);
    }

    #[test]
    fn network_action_ignores_revoked() {
        for run in [false, true] {
            for retryable in [false, true] {
                assert_eq!(
                    network_action(ConnectionPhase::Revoked, run, retryable),
                    NetworkAction::Ignore
                );
            }
        }
    }

    #[test]
    fn network_action_ignores_disconnected_and_connected() {
        for phase in [ConnectionPhase::Disconnected, ConnectionPhase::Connected] {
            for run in [false, true] {
                for retryable in [false, true] {
                    assert_eq!(network_action(phase, run, retryable), NetworkAction::Ignore);
                }
            }
        }
    }

    #[test]
    fn network_action_wakes_backoff_while_dialing() {
        for phase in [ConnectionPhase::Connecting, ConnectionPhase::Reconnecting] {
            for retryable in [false, true] {
                assert_eq!(
                    network_action(phase, true, retryable),
                    NetworkAction::WakeBackoff
                );
            }
        }
    }

    #[test]
    fn network_action_ignores_dialing_without_run() {
        for phase in [ConnectionPhase::Connecting, ConnectionPhase::Reconnecting] {
            for retryable in [false, true] {
                assert_eq!(
                    network_action(phase, false, retryable),
                    NetworkAction::Ignore
                );
            }
        }
    }

    #[test]
    fn network_action_restarts_retryable_failure() {
        for run in [false, true] {
            assert_eq!(
                network_action(ConnectionPhase::Failed, run, true),
                NetworkAction::Restart
            );
        }
    }

    #[test]
    fn network_action_ignores_final_failure() {
        for run in [false, true] {
            assert_eq!(
                network_action(ConnectionPhase::Failed, run, false),
                NetworkAction::Ignore
            );
        }
    }

    #[test]
    fn max_reconnect_attempts_unchanged() {
        assert_eq!(MAX_RECONNECT_ATTEMPTS, 8);
    }
}

fn displayed_fork_rows(
    displayed: Vec<crate::TranscriptEntry>,
) -> Result<Vec<harw_protocol::session_wire::DisplayedForkRowV1>, MobileError> {
    use crate::TranscriptKind;
    use harw_protocol::session_wire::{
        DISPLAYED_FORK_MAX_ROWS, DisplayedForkRoleV1, DisplayedForkRowV1,
        displayed_fork_body_with_files_v1,
    };
    let stale = || MobileError::Denied {
        detail: "The displayed rows cannot be verified; nothing was copied".into(),
    };
    if !(1..=DISPLAYED_FORK_MAX_ROWS).contains(&displayed.len()) {
        return Err(stale());
    }
    let mut ids = std::collections::HashSet::with_capacity(displayed.len());
    let total = displayed.iter().try_fold(0usize, |bytes, entry| {
        let bytes = bytes.checked_add(entry.text.len())?;
        let bytes = entry
            .images
            .iter()
            .try_fold(bytes, |bytes, image| bytes.checked_add(image.len()))?;
        entry.files.iter().try_fold(bytes, |n, file| {
            n.checked_add(file.name.len())?
                .checked_add(file.mime.len())?
                .checked_add(file.sha256.len())?
                .checked_add(file.file_id.len())?
                .checked_add(8)
        })
    });
    if total.is_none_or(|bytes| bytes > 2 * 1024 * 1024) {
        return Err(MobileError::Denied {
            detail: "The displayed chat exceeds the fork limit; nothing was copied".into(),
        });
    }
    let mut rows = Vec::with_capacity(displayed.len());
    for entry in displayed {
        if entry.id.is_empty() || entry.id.starts_with("mobile-") || !ids.insert(entry.id.clone()) {
            return Err(stale());
        }
        let role = match entry.kind {
            TranscriptKind::User => DisplayedForkRoleV1::User,
            TranscriptKind::Assistant => DisplayedForkRoleV1::Assistant,
            _ => return Err(stale()),
        };
        let media = entry
            .images
            .iter()
            .map(|reference| serde_json::from_str::<harw_protocol::MediaRef>(reference))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| MobileError::Denied {
                detail: "A displayed attachment could not be verified; nothing was copied".into(),
            })?;
        let files = entry.files.into_iter().map(Into::into).collect::<Vec<_>>();
        let wire =
            displayed_fork_body_with_files_v1(&entry.text, &media, &files).map_err(|_| stale())?;
        rows.push(DisplayedForkRowV1 {
            item_id: entry.id,
            role,
            body_digest: *blake3::hash(&wire).as_bytes(),
        });
    }
    Ok(rows)
}
