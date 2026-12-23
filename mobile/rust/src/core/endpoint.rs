//! Foreground-only remote diagnostics. A visit belongs to one active cloud
//! link. Reconnection, locking, route retirement or loss of the reverse poll
//! terminates it without retry. A separate foreground visit can be a viewer.
//! Pausing or withdrawing a share removes the local window at once. A v2 relay
//! is then told why in one bounded notice that is never retried.
//!
//! A standing share is the exception. The owner grants it on this phone to one
//! exact owner device. It continues while the app is connected, also in the
//! background, until it is withdrawn. Its leases stay short. A lost connection
//! ends the lease and never the grant, and no sleeping app is woken for it.
//!
//! A share can name one normal chat of this phone, and only its closed state is
//! ever read. A standing grant keeps that name, but the chat is readable only
//! while the app attaches it, that is unlocked and in front.

use std::{
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use harw_protocol::{
    HostedState, PortError,
    endpoint::{
        ApprovalClass, CapturePurpose, CaptureState, CorrelationId, DiagnosticDestination,
        DiagnosticOperation as Op, DiagnosticResult as Reply, DiagnosticRights,
        DiagnosticSensitivity, DiagnosticStage, DiagnosticViewer, EndpointDelivery,
        EndpointDescriptor, EndpointDescriptorV2, EndpointFeature, EndpointKind, EndpointPresence,
        EndpointRef, EndpointRequest as Request, EndpointResponse as Response, GrantTerms,
        MAX_LEASE_SECS, Observed, PendingApproval, ProviderClass, SessionInspect, SessionOwner,
        StandingEnd, StandingGrant, WaitReason, WorkCounts, valid_code,
    },
};
use harw_session_remote::EndpointConnection;
use harw_types::{ContentDigest, NodeId, SessionId, TurnId};
use harwness_sdk::{
    Comparison, Finding, RecoveryAction, RecoveryProposal, RecoveryVerification, SourceState,
    SourceView, merge_sources, propose_recovery, verify_recovery,
};
use tokio::{
    runtime::Handle,
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use super::{
    ConnectionPhase, ConnectionRoute, Domain, Link, LocalNode, MobileCore, MobileError,
    ServerProfile, Shared, ValidatedProfile, local_assistant_sessions::LocalSessionExposure,
    route::OptionalOnionRoute,
};
use crate::{
    MobileSessionState, SessionCursor,
    diagnostics::standing::{Access, AccessKind, Ended, StandingDocument},
};

/// Upper bound for the final notice, including a reverse poll still in flight.
const FAREWELL: Duration = Duration::from_secs(8);

/// The last observation of the server, never a promise that a query succeeds.
#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointPresence {
    Reachable,
    Starting,
    Suspended,
    Offline,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointFeature {
    Snapshot,
    Subscribe,
    Capture,
    Inspect,
    Presence,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct MobileEndpointRights {
    pub read: bool,
    pub subscribe: bool,
    pub capture: bool,
    #[uniffi(default = false)]
    pub export: bool,
    #[uniffi(default = false)]
    pub action: bool,
}

/// Why a recording was requested. A closed name, never free text.
#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointPurpose {
    Stalled,
    Slow,
    Connection,
    Other,
    /// An older viewer did not state one. It cannot be requested.
    Unstated,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointDestination {
    Viewer,
    File,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointSensitivity {
    Status,
    Progress,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileEndpointCapabilities {
    pub protocol: u16,
    pub features: Vec<MobileEndpointFeature>,
    pub rights: MobileEndpointRights,
    pub remaining_secs: u16,
    #[uniffi(default = [])]
    pub destinations: Vec<MobileEndpointDestination>,
    #[uniffi(default = None)]
    pub sensitivity: Option<MobileEndpointSensitivity>,
    /// Both budgets cover the whole grant and are 0 without the capture right.
    #[uniffi(default = 0)]
    pub max_events: u16,
    #[uniffi(default = 0)]
    pub max_bytes: u32,
}

/// For the fields from `issuer` on, None means the server does not report
/// them. A v1 server lists live grants only, so it never means offline.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileEndpoint {
    pub node: String,
    pub runtime_epoch: u64,
    pub grant_revision: u64,
    pub route_epoch: u64,
    pub android: bool,
    pub domain: Domain,
    pub allow_capture: bool,
    pub remaining_secs: u16,
    pub tenant: String,
    pub viewer_revision: u64,
    #[uniffi(default = None)]
    pub issuer: Option<String>,
    #[uniffi(default = None)]
    pub owner: Option<String>,
    /// Also None for the server itself. `presence` tells the two apart.
    #[uniffi(default = None)]
    pub device: Option<String>,
    #[uniffi(default = None)]
    pub protocol: Option<u16>,
    #[uniffi(default = [])]
    pub features: Vec<MobileEndpointFeature>,
    #[uniffi(default = None)]
    pub presence: Option<MobileEndpointPresence>,
    /// Unix milliseconds on the server clock.
    #[uniffi(default = None)]
    pub observed_at_ms: Option<u64>,
    #[uniffi(default = None)]
    pub rights: Option<MobileEndpointRights>,
}

#[derive(uniffi::Record)]
pub struct MobileEndpointDirectory {
    pub endpoints: Vec<MobileEndpoint>,
    pub truncated: bool,
}

/// One directory entry. Only a v2 server supplies the detail.
#[derive(Clone)]
struct Row {
    base: EndpointDescriptor,
    detail: Option<EndpointDescriptorV2>,
}

impl Row {
    fn allows(&self, operation: &Op) -> bool {
        // A v1 descriptor never allows Capabilities, which older hosts reject.
        match &self.detail {
            Some(detail) => detail.allows(operation),
            None => self.base.allows(operation),
        }
    }

    /// A phone whose owner shares the state of one chat.
    fn shares_session(&self) -> bool {
        self.base.kind == EndpointKind::Android
            && self
                .detail
                .as_ref()
                .is_some_and(|detail| detail.features.contains(&EndpointFeature::Inspect))
    }

    /// Chosen from the directory before sending. A v1 host rejects the full
    /// read, and a failed one is never repeated as the short read.
    fn inspect(&self, session: harw_types::SessionId) -> Op {
        let full = Op::InspectV2 {
            session: session.clone(),
        };
        if self.allows(&full) {
            full
        } else {
            Op::Inspect { session }
        }
    }
}

impl MobileEndpoint {
    fn visible(row: &Row, viewer: &DiagnosticViewer) -> Self {
        let source = &row.base;
        let detail = row.detail.as_ref();
        Self {
            node: source.target.node.to_string(),
            runtime_epoch: source.target.runtime_epoch,
            grant_revision: source.target.grant_revision,
            route_epoch: source.target.route_epoch,
            android: source.kind == EndpointKind::Android,
            domain: source.domain.into(),
            allow_capture: source.allow_capture,
            remaining_secs: source.remaining_secs,
            tenant: detail
                .map_or(&viewer.tenant, |detail| &detail.tenant)
                .to_string(),
            viewer_revision: viewer.membership_revision,
            issuer: detail.map(|detail| detail.issuer.to_string()),
            owner: detail.map(|detail| detail.owner.clone()),
            device: detail
                .and_then(|detail| detail.device.as_ref())
                .map(ToString::to_string),
            protocol: detail.map(|detail| detail.protocol),
            features: detail
                .map(|detail| detail.features.iter().copied().map(Into::into).collect())
                .unwrap_or_default(),
            presence: detail.map(|detail| detail.presence.into()),
            observed_at_ms: detail.map(|detail| detail.observed_at),
            rights: detail.map(|detail| detail.rights.into()),
        }
    }
}

#[derive(uniffi::Record)]
pub struct MobileEndpointReview {
    pub review_id: u64,
    pub tenant: String,
    pub node: String,
    pub device: String,
    pub key_fingerprint: String,
    pub membership_revision: u64,
}

impl MobileEndpointReview {
    fn new(review_id: u64, viewer: &DiagnosticViewer) -> Self {
        Self {
            review_id,
            tenant: viewer.tenant.to_string(),
            node: viewer.node.to_string(),
            device: viewer.device.to_string(),
            key_fingerprint: hex::encode(viewer.key_fingerprint),
            membership_revision: viewer.membership_revision,
        }
    }
}

#[derive(uniffi::Record)]
pub struct MobileEndpointActivity {
    pub remaining_secs: u16,
    pub captures: u8,
    pub subscriptions: u8,
    /// Distinct purposes of the running captures.
    #[uniffi(default = [])]
    pub purposes: Vec<MobileEndpointPurpose>,
}

#[derive(Clone, Copy, uniffi::Enum)]
pub enum MobileEndpointOperation {
    Status,
    Snapshot,
    Subscribe,
    Next,
    Unsubscribe,
    StartCapture,
    StopCapture,
    CaptureStatus,
    Inspect,
    Capabilities,
}

#[derive(Clone, Copy, uniffi::Enum)]
pub enum MobileEndpointStatus {
    Ready,
    Unsubscribed,
    Capturing,
    Stopped,
    Expired,
    Exhausted,
    Unavailable,
    Conflict,
    Busy,
    Unconfirmed,
}

#[derive(Clone, Copy, uniffi::Enum)]
pub enum MobileEndpointStage {
    Attached,
    Detached,
    TurnStarted,
    TurnCompleted,
    TurnAborted,
    TurnFailed,
    AnswerProgress,
    ReasoningProgress,
    Reattach,
    Refresh,
    EndOfStream,
    ConnectionError,
    ProtocolError,
    Revoked,
    Connecting,
    Connected,
    Cancelled,
    Disconnected,
    WaitingForApproval,
    WaitingForChild,
    Queued,
    Idle,
    ProviderRequestStarted,
    ProviderFirstByte,
    ProviderStreamFinished,
    ReducerApplied,
    FrameRendered,
    UiStalled,
}

#[derive(uniffi::Record)]
pub struct MobileEndpointEvent {
    pub sequence: u64,
    pub elapsed_ms: u64,
    pub stage: MobileEndpointStage,
}

/// How far one inspected value can be trusted.
#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointCertainty {
    Known,
    Unknown,
    /// Correct as far as it goes, but more may exist.
    Partial,
    /// Belongs to an earlier turn or model round.
    Stale,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct MobileEndpointMark {
    pub certainty: MobileEndpointCertainty,
    /// Unix milliseconds on the source's clock. For Unknown it is the time of
    /// the inspection.
    pub observed_at_ms: u64,
}

/// Where an inspected session runs.
#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointOwner {
    Server,
    Device,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointApprovalKind {
    Command,
    Patch,
    Tool,
    Question,
}

/// Names the exact request, never its text. It cannot be answered here.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileEndpointApproval {
    pub id: String,
    pub kind: MobileEndpointApprovalKind,
}

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct MobileEndpointWork {
    pub running: u16,
    pub waiting: u16,
    pub done: u16,
    /// Includes timed out and cancelled work.
    pub failed: u16,
}

/// Where the model runs, without its name or address.
#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointProvider {
    Local,
    Remote,
}

/// The closed reasons why a session does not move.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointWaitReason {
    Approval,
    Question,
    Child,
    Queue,
    ModelStart,
    ModelOutput,
    NoProgress,
    Connection,
    Interrupted,
    Failed,
    Closed,
}

/// One closed way to help a session which stands still. Nothing runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileRecoveryAction {
    ReconnectViewer,
    InterruptTurn,
    CancelJob,
}

/// What a later read shows. No proof that the suggested step was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileRecoveryVerification {
    Recovered,
    NotRecovered,
    Unverified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileRecoveryProposal {
    pub action: MobileRecoveryAction,
    /// Whether the effect can be undone.
    pub reversible: bool,
}

/// Why one session waits. A value is None if and only if its mark is Unknown,
/// except `approval`, where None with another mark means that no request is
/// pending.
#[derive(uniffi::Record)]
pub struct MobileEndpointInspection {
    pub session: String,
    pub owner: MobileEndpointOwner,
    pub attached: Option<bool>,
    pub attached_mark: MobileEndpointMark,
    pub state: Option<MobileSessionState>,
    pub state_mark: MobileEndpointMark,
    pub stage: Option<MobileEndpointStage>,
    pub stage_mark: MobileEndpointMark,
    pub approval: Option<MobileEndpointApproval>,
    pub approval_mark: MobileEndpointMark,
    pub workers: Option<MobileEndpointWork>,
    pub workers_mark: MobileEndpointMark,
    pub jobs: Option<MobileEndpointWork>,
    pub jobs_mark: MobileEndpointMark,
    pub provider_class: Option<MobileEndpointProvider>,
    pub provider_class_mark: MobileEndpointMark,
    pub provider_stage: Option<MobileEndpointStage>,
    pub provider_stage_mark: MobileEndpointMark,
    /// Waiting inputs. None unless `state` is Queued.
    #[uniffi(default = None)]
    pub queue_depth: Option<u32>,
    /// None is no proof that the session works, see `state`.
    #[uniffi(default = None)]
    pub reason: Option<MobileEndpointWaitReason>,
    /// What this reading supports. None suggests nothing.
    #[uniffi(default = None)]
    pub recovery: Option<MobileRecoveryProposal>,
    /// This reading compared with the last suggestion of this visit.
    #[uniffi(default = None)]
    pub recovery_check: Option<MobileRecoveryVerification>,
}

/// One diagnosis file, complete and exactly as it is saved.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileEndpointFile {
    pub digest: String,
    pub text: String,
    pub events: u32,
    /// Older events which are not in the file.
    pub missing: u64,
    pub gap: bool,
}

#[derive(uniffi::Record)]
pub struct MobileEndpointReply {
    pub status: MobileEndpointStatus,
    pub last_event_age_ms: Option<u64>,
    pub captures: Option<u8>,
    pub subscriptions: Option<u8>,
    pub cursor: Option<u64>,
    pub dropped: Option<u64>,
    pub gap: bool,
    pub remaining_secs: Option<u16>,
    pub events: Vec<MobileEndpointEvent>,
    pub session: Option<MobileSessionState>,
    #[uniffi(default = None)]
    pub capabilities: Option<MobileEndpointCapabilities>,
    /// The full view of a v2 server. A v1 server fills `session` instead.
    #[uniffi(default = None)]
    pub inspection: Option<MobileEndpointInspection>,
    #[uniffi(default = None)]
    pub file: Option<MobileEndpointFile>,
}

/// Where the compared sources show that a chat got stuck. It names a place and
/// never a cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointFinding {
    /// The phone received data and did not show it.
    Phone,
    /// The stream on the phone ended, or steps of the server did not arrive.
    Connection,
    /// The server has reported no new step for a while.
    Server,
    /// The server waits for a person, another agent or new input.
    Waiting,
    /// Steps arrive and are shown.
    Moving,
    /// The phone shows another chat than the one the server shares.
    OtherChat,
    /// The facts do not suffice.
    Unknown,
}

/// The latest step of the display, the stream or the server. `stage` and
/// `age_ms` are None if and only if the certainty is Unknown.
#[derive(Clone, Copy, uniffi::Record)]
pub struct MobileEndpointLane {
    pub stage: Option<MobileEndpointStage>,
    pub certainty: MobileEndpointCertainty,
    /// Counts back from the last answer of the source.
    pub age_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointSourceState {
    /// No recording was requested.
    Waiting,
    Reading,
    Stopped,
    Expired,
    Exhausted,
    /// It cannot be read any more. The recording may still run.
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileEndpointSource {
    pub state: MobileEndpointSourceState,
    /// Events are missing.
    pub gap: bool,
}

/// Times are milliseconds since the comparison began, on this phone's clock.
#[derive(Clone, Copy, uniffi::Record)]
pub struct MobileEndpointComparedEvent {
    /// Recorded by the phone, otherwise by the server.
    pub phone: bool,
    pub stage: MobileEndpointStage,
    /// None means unknown.
    pub earliest_ms: Option<i64>,
    pub latest_ms: i64,
    /// Its place among the events of the other source is proven.
    pub certain: bool,
    /// The same number stands for the same chat or turn.
    pub round: Option<u16>,
}

/// Both sources side by side, each in its own order.
#[derive(Clone, uniffi::Record)]
pub struct MobileEndpointCompared {
    pub finding: MobileEndpointFinding,
    /// None means that this is not proven either way.
    pub same_chat: Option<bool>,
    pub ui: MobileEndpointLane,
    pub stream: MobileEndpointLane,
    pub server: MobileEndpointLane,
    pub phone_source: MobileEndpointSource,
    pub server_source: MobileEndpointSource,
    pub events: Vec<MobileEndpointComparedEvent>,
}

/// Whether each source is known to record no more. False needs another stop
/// or a status read with the same id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileEndpointCompareStop {
    pub phone: bool,
    pub server: bool,
}

impl MobileEndpointReply {
    fn empty(status: MobileEndpointStatus) -> Self {
        Self {
            status,
            last_event_age_ms: None,
            captures: None,
            subscriptions: None,
            cursor: None,
            dropped: None,
            gap: false,
            remaining_secs: None,
            events: Vec::new(),
            session: None,
            capabilities: None,
            inspection: None,
            file: None,
        }
    }

    fn from_reply(reply: Reply) -> Self {
        use MobileEndpointStatus as Status;
        let mut result = Self::empty(Status::Ready);
        match reply {
            Reply::Status {
                last_event_age_ms,
                active_captures,
                subscriptions,
            } => {
                result.last_event_age_ms = last_event_age_ms;
                result.captures = Some(active_captures);
                result.subscriptions = Some(subscriptions);
            }
            Reply::Events {
                cursor,
                dropped,
                gap,
                remaining_secs,
                events,
            } => {
                result.cursor = Some(cursor);
                result.dropped = Some(dropped);
                result.gap = gap;
                result.remaining_secs = remaining_secs;
                result.events = events
                    .into_iter()
                    .map(|event| MobileEndpointEvent {
                        sequence: event.sequence,
                        elapsed_ms: event.elapsed_ms,
                        stage: event.stage.into(),
                    })
                    .collect();
            }
            Reply::Unsubscribed { .. } => result.status = Status::Unsubscribed,
            Reply::Capture {
                state,
                remaining_secs,
                ..
            } => {
                result.remaining_secs = Some(remaining_secs);
                result.status = match state {
                    CaptureState::Active => Status::Capturing,
                    CaptureState::Stopped => Status::Stopped,
                    CaptureState::Expired => Status::Expired,
                    CaptureState::Exhausted => Status::Exhausted,
                };
            }
            Reply::Inspection {
                state,
                last_event_age_ms,
                ..
            } => {
                result.session = Some(crate::types::mobile_state(&state));
                result.last_event_age_ms = last_event_age_ms;
            }
            Reply::InspectionV2 {
                last_event_age_ms,
                inspect,
            } => {
                result.last_event_age_ms = last_event_age_ms;
                result.inspection = Some(inspected(*inspect, last_event_age_ms));
            }
            Reply::Capabilities {
                protocol,
                features,
                terms,
                remaining_secs,
            } => {
                result.capabilities = Some(MobileEndpointCapabilities {
                    protocol,
                    features: features.into_iter().map(Into::into).collect(),
                    rights: terms.rights.into(),
                    remaining_secs,
                    destinations: terms.destinations.into_iter().map(Into::into).collect(),
                    sensitivity: Some(terms.sensitivity.into()),
                    max_events: terms.max_events,
                    max_bytes: terms.max_bytes,
                });
            }
            Reply::Bundle { digest, bundle } => match bundle.document() {
                Some(text) => {
                    result.file = Some(MobileEndpointFile {
                        digest: digest.to_string(),
                        text,
                        // Bounded by the size of a bundle, far below u32::MAX.
                        events: bundle.events.len() as u32,
                        missing: bundle
                            .manifest
                            .dropped
                            .saturating_add(bundle.manifest.omitted),
                        gap: bundle.manifest.gap,
                    });
                }
                None => result.status = Status::Unavailable,
            },
            // Only a comparison asks for a page, and it reads the page itself.
            Reply::Unavailable | Reply::Correlated { .. } => result.status = Status::Unavailable,
            Reply::Busy => result.status = Status::Busy,
            Reply::Conflict => result.status = Status::Conflict,
        }
        result
    }
}

/// The chat which a share may name, and which can be read right now. No other
/// lock is taken while this one is held.
type Exposed = Mutex<Option<Arc<LocalSessionExposure>>>;

struct Pending {
    id: u64,
    code: u64,
    viewer: DiagnosticViewer,
}

#[derive(Clone, Copy)]
enum Farewell {
    Suspended,
    Withdrawn,
}

struct Carrier {
    runtime: Handle,
    shared: Arc<Shared>,
    link: Arc<Link>,
    profile: ServerProfile,
    route: OptionalOnionRoute,
    local: NodeId,
    local_key: [u8; 32],
    stop: CancellationToken,
    connection: EndpointConnection,
    revision: u64,
    epoch: u64,
    serving: AtomicBool,
    leaving: OnceLock<Farewell>,
    /// Independent of `stop`, so that saying goodbye does not cut the carrier.
    parting: CancellationToken,
    /// The relay has answered a poll.
    polled: AtomicBool,
    /// The two visits of the dialog are counted. A standing share is not.
    _permit: Option<OwnedSemaphorePermit>,
}

/// Dial on the already selected and verified cloud route.
async fn dial(
    shared: Arc<Shared>,
    local: LocalNode,
    runtime: Handle,
    link: Arc<Link>,
    profile: ValidatedProfile,
    permit: Option<OwnedSemaphorePermit>,
) -> Result<Arc<Carrier>, MobileError> {
    let route = shared
        .dialer
        .auxiliary_onion_route(&profile)
        .map_err(|_| MobileError::Disconnected)?;
    let stop = link.stop.child_token();
    let deadline = Instant::now() + Duration::from_secs(45);
    let connection = tokio::select! {
        biased;
        () = stop.cancelled() => return Err(MobileError::Disconnected),
        () = route.lifetime.retired() => return Err(MobileError::Disconnected),
        () = tokio::time::sleep_until(deadline) => return Err(MobileError::Disconnected),
        connection = shared.dialer.connect_endpoint(
            &route, &profile, &local, link.backend.managed_rollover(), deadline, &stop,
        ) => connection.map_err(|_| MobileError::Disconnected)?,
    };
    let candidate = nonce()?;
    let epoch = *shared.endpoint_epoch.get_or_init(|| candidate);
    let carrier = Arc::new(Carrier {
        runtime,
        shared,
        link,
        profile: profile.profile,
        route,
        local: local.node_id().clone(),
        local_key: harw_node_transport::node_key_fingerprint(&local.identity.public_key)
            .ok_or(MobileError::Disconnected)?,
        stop,
        connection,
        revision: nonce()?,
        epoch,
        serving: AtomicBool::new(false),
        leaving: OnceLock::new(),
        parting: CancellationToken::new(),
        polled: AtomicBool::new(false),
        _permit: permit,
    });
    if !carrier.current() {
        return Err(MobileError::Disconnected);
    }
    Ok(carrier)
}

impl Carrier {
    fn current(&self) -> bool {
        let state = self.shared.state();
        !self.stop.is_cancelled()
            && !self.route.lifetime.is_retired()
            && state.phase == ConnectionPhase::Connected
            && state.same_link(&self.link)
            && state.route == Some(ConnectionRoute::Onion)
            && state
                .profile
                .as_ref()
                .is_some_and(|profile| profile.profile == self.profile)
    }

    fn stop(&self) {
        self.stop.cancel();
        self.shared.diagnostics.remote_stop(self.revision);
        self.connection.close();
    }

    /// Local access ends here at once. Only a serving visit on a v2 relay stays
    /// open, briefly, to say why. Closing is the revocation for a v1 relay.
    fn leave(&self, reason: Farewell) {
        if self.leaving.get().is_some() {
            return;
        }
        if !self.serving.load(Ordering::Acquire)
            || !self.connection.supports_v2()
            || !self.current()
        {
            self.stop();
            return;
        }
        if self.leaving.set(reason).is_ok() {
            // Cancels the window only after `leaving` is visible to `serve`.
            self.shared.diagnostics.remote_stop(self.revision);
            self.parting.cancel();
        }
    }

    async fn exchange(&self, request: Request) -> Result<Response, PortError> {
        if !self.current() {
            return Err(PortError::Revoked);
        }
        let response = tokio::select! {
            biased;
            ()=self.stop.cancelled()=>return Err(PortError::Revoked),
            ()=self.route.lifetime.retired()=>return Err(PortError::Revoked),
            response=self.connection.exchange(request,&self.stop)=>response?,
        };
        if !self.current() {
            return Err(PortError::Revoked);
        }
        Ok(response)
    }

    async fn rpc(self: &Arc<Self>, request: Request) -> Result<Response, MobileError> {
        self.attempt(request).await.map_err(|error| match error {
            PortError::Revoked => MobileError::Revoked,
            _ => MobileError::Disconnected,
        })
    }

    /// Like [`Self::rpc`], for requests which an older server may not know.
    async fn attempt(self: &Arc<Self>, request: Request) -> Result<Response, PortError> {
        if self.leaving.get().is_some() {
            return Err(PortError::Revoked);
        }
        let lost = || PortError::Transport("endpoint visit lost".into());
        let carrier = Arc::clone(self);
        let task = self
            .runtime
            .spawn(async move { carrier.exchange(request).await });
        let response = AbortOnDropHandle::new(task).await.map_err(|_| lost())??;
        if !self.current() {
            return Err(lost());
        }
        Ok(response)
    }

    fn activity(&self) -> Option<MobileEndpointActivity> {
        if !self.current() {
            return None;
        }
        let (remaining_secs, captures, subscriptions, purposes) =
            self.shared.diagnostics.remote_activity(self.revision)?;
        Some(MobileEndpointActivity {
            remaining_secs,
            captures,
            subscriptions,
            purposes: purposes.into_iter().map(Into::into).collect(),
        })
    }

    /// Serve until the visit ends for any reason. Only the chat in `exposed`
    /// can be inspected.
    async fn hold(
        &self,
        target: EndpointRef,
        viewer: DiagnosticViewer,
        window: &CancellationToken,
        standing: Option<u64>,
        exposed: &Exposed,
    ) -> Option<StandingEnd> {
        tokio::select! {
            biased;
            ()=self.stop.cancelled()=>None,
            ()=self.route.lifetime.retired()=>None,
            ()=async {
                self.parting.cancelled().await;
                tokio::time::sleep(FAREWELL).await;
            }=>None,
            end=self.serve(target,viewer,window,standing,exposed)=>end,
        }
    }

    /// The state of the one shared chat. The share is checked again after the
    /// chat was read.
    async fn inspect(&self, session: &SessionId, exposed: &Exposed) -> Reply {
        let diagnostics = &self.shared.diagnostics;
        if !diagnostics.remote_inspects(self.revision, session) {
            return Reply::Unavailable;
        }
        let exposure = locked(exposed).clone();
        let sample = match exposure {
            Some(exposure) if exposure.session() == session => exposure.sample().await,
            _ => None,
        };
        diagnostics.remote_inspect(self.revision, session, sample, clock())
    }

    /// `standing` is the id of the grant behind a standing share. Each served
    /// poll renews its lease. Only a definite end of that grant is returned.
    async fn serve(
        &self,
        target: EndpointRef,
        viewer: DiagnosticViewer,
        window: &CancellationToken,
        standing: Option<u64>,
        exposed: &Exposed,
    ) -> Option<StandingEnd> {
        let diagnostics = &self.shared.diagnostics;
        if self.connection.supports_v2() {
            let announced = self
                .exchange(Request::Announce {
                    target: target.clone(),
                    presence: EndpointPresence::Starting,
                })
                .await;
            if !matches!(announced, Ok(Response::Announced { .. })) {
                return None;
            }
        }
        let mut completed = None;
        let mut previous = 0u64;
        loop {
            // Read the window first. `leave` sets the reason before ending it.
            let ended = window.is_cancelled();
            if let Some(reason) = self.leaving.get().copied() {
                let notice = match reason {
                    Farewell::Suspended => Request::Announce {
                        target,
                        presence: EndpointPresence::Suspended,
                    },
                    Farewell::Withdrawn => Request::Withdraw { target },
                };
                // Access is already gone. An undelivered notice is not retried.
                let _ = self.exchange(notice).await;
                break;
            }
            if ended {
                break;
            }
            let response = self
                .exchange(Request::Poll {
                    target: target.clone(),
                    completed: completed.take(),
                })
                .await;
            if !self.current() {
                break;
            }
            if matches!(
                response,
                Ok(Response::Idle { .. } | Response::Command { .. })
            ) {
                self.polled.store(true, Ordering::Release);
                if standing.is_some() && !diagnostics.remote_renew(self.revision) {
                    // Withdrawn meanwhile. The next turn says so and leaves.
                    if self.leaving.get().is_some() {
                        continue;
                    }
                    break;
                }
            }
            match response {
                Ok(Response::Idle { .. }) => {}
                Ok(Response::StandingEnded { id, reason }) if standing == Some(id) => {
                    diagnostics.remote_stop(self.revision);
                    return Some(reason);
                }
                Ok(Response::Command {
                    viewer: requester,
                    sequence,
                    operation,
                    ..
                }) if requester == viewer && previous.checked_add(1) == Some(sequence) => {
                    previous = sequence;
                    let result = if let Op::InspectV2 { session } = &operation {
                        self.inspect(session, exposed).await
                    } else {
                        diagnostics.remote_query(self.revision, operation, clock())
                    };
                    completed = Some(EndpointDelivery { sequence, result });
                }
                _ => break,
            }
        }
        None
    }
}

/// No JSON or source identity supplied by the UI is treated as authority.
#[derive(uniffi::Object)]
pub struct MobileEndpointVisit {
    carrier: Arc<Carrier>,
    viewer: OnceLock<DiagnosticViewer>,
    pending: Mutex<Option<Pending>>,
    directory: Mutex<Vec<Row>>,
    /// Whether the server knows comparable phones. Asked once per visit.
    extended: OnceLock<bool>,
    /// The last suggestion, to be checked by a later inspection.
    proposed: Mutex<Option<Proposed>>,
}

/// A suggestion and the reading which led to it.
struct Proposed {
    target: EndpointRef,
    session: SessionId,
    /// `observed_at` of that reading, on the clock of its source.
    before_ms: u64,
    action: RecoveryAction,
}

/// Check the kept suggestion against a new inspection and keep the next one.
/// Any other reply drops it.
fn follow_up(
    kept: &mut Option<Proposed>,
    target: &EndpointRef,
    reply: &Reply,
) -> Option<RecoveryVerification> {
    let previous = kept.take();
    let Reply::InspectionV2 {
        inspect,
        last_event_age_ms,
    } = reply
    else {
        return None;
    };
    let previous = previous.filter(|old| old.target == *target && old.session == inspect.session);
    let check = previous
        .as_ref()
        .map(|old| verify_recovery(old.action, old.before_ms, inspect, *last_event_age_ms));
    *kept = match propose_recovery(inspect, *last_event_age_ms) {
        Some(proposal) => Some(Proposed {
            target: target.clone(),
            session: inspect.session.clone(),
            before_ms: inspect.observed_at,
            action: proposal.action,
        }),
        // Still open, so the next reading compares with the same time.
        None => previous.filter(|_| check != Some(RecoveryVerification::Recovered)),
    };
    check
}

impl Drop for MobileEndpointVisit {
    fn drop(&mut self) {
        // The serving task owns a leaving carrier and stops it within FAREWELL.
        if self.carrier.leaving.get().is_none() {
            self.carrier.stop();
        }
    }
}

fn nonce() -> Result<u64, MobileError> {
    let mut bytes = [0u8; 8];
    aws_lc_rs::rand::fill(&mut bytes).map_err(|_| MobileError::Disconnected)?;
    let value = u64::from_le_bytes(bytes);
    if value == 0 {
        return Err(MobileError::Disconnected);
    }
    Ok(value)
}

#[uniffi::export]
impl MobileCore {
    /// Which chat this app shows, or None while it is hidden. The three calls
    /// for the display carry no content and do nothing while nobody asked for
    /// a diagnosis of the display.
    pub fn diagnostics_ui_shown(&self, session_id: Option<String>) {
        let chat = session_id.and_then(|id| SessionId::try_from_str(id).ok());
        self.shared.diagnostics.ui_shown(chat);
    }

    /// The state of a chat was published to the display. With a ticket, call
    /// `diagnostics_ui_rendered` after the frame which shows it.
    pub fn diagnostics_ui_published(
        &self,
        session_id: String,
        turn_id: Option<String>,
        head: Option<SessionCursor>,
    ) -> Option<u64> {
        let chat = SessionId::try_from_str(session_id).ok()?;
        let turn = turn_id.and_then(|id| TurnId::try_from_str(id).ok());
        self.shared.diagnostics.ui_published(&chat, turn, head)
    }

    pub fn diagnostics_ui_rendered(&self, ticket: u64) {
        self.shared.diagnostics.ui_rendered(ticket);
    }

    /// Dial on the already selected and verified cloud route, never a local,
    /// private, newly selected or fallback network.
    pub async fn open_endpoint(
        &self,
        expected_profile: ServerProfile,
    ) -> Result<Arc<MobileEndpointVisit>, MobileError> {
        let (link, profile) = {
            let state = self.shared.state();
            let link = state.active()?;
            let profile = state
                .profile
                .as_ref()
                .filter(|profile| profile.profile == expected_profile && profile.onion.is_some())
                .ok_or(MobileError::Disconnected)?;
            if state.route != Some(ConnectionRoute::Onion) {
                return Err(MobileError::Disconnected);
            }
            (link, profile.clone())
        };
        let shared = Arc::clone(&self.shared);
        let permit = Arc::clone(
            shared
                .endpoint_visits
                .get_or_init(|| Arc::new(Semaphore::new(2))),
        )
        .try_acquire_owned()
        .map_err(|_| MobileError::Disconnected)?;
        let local = self.local.clone();
        let runtime = self
            .runtime
            .as_ref()
            .ok_or(MobileError::Disconnected)?
            .handle()
            .clone();
        let task = runtime.clone().spawn(async move {
            let carrier = dial(shared, local, runtime, link, profile, Some(permit)).await?;
            Ok(Arc::new(MobileEndpointVisit {
                carrier,
                viewer: OnceLock::new(),
                pending: Mutex::default(),
                directory: Mutex::default(),
                extended: OnceLock::new(),
                proposed: Mutex::default(),
            }))
        });
        AbortOnDropHandle::new(task)
            .await
            .map_err(|_| MobileError::Disconnected)?
    }
}

#[uniffi::export]
impl MobileEndpointVisit {
    /// Close a viewer or explicitly revoke a share. Local access ends before
    /// this returns. A v2 relay removes the entry instead of showing it offline.
    pub fn retire(&self) {
        self.carrier.leave(Farewell::Withdrawn)
    }

    /// End a share because the app leaves the foreground. Local access ends
    /// before this returns and viewers of a v2 relay see it as suspended. The
    /// share cannot be resumed. Sharing again needs a new invitation.
    pub fn pause(&self) {
        self.carrier.leave(Farewell::Suspended)
    }

    pub fn activity(&self) -> Option<MobileEndpointActivity> {
        self.carrier.activity()
    }

    /// End all recordings on this phone. Live views and the share stay.
    pub fn stop_captures(&self) {
        self.carrier
            .shared
            .diagnostics
            .remote_stop_captures(self.carrier.revision)
    }

    /// Request a one-time invitation on the *viewing* device. It is not a
    /// capability. The other enrolled phone has to confirm its own grant.
    pub async fn invite(&self) -> Result<u64, MobileError> {
        if self.viewer.get().is_none() {
            return Err(MobileError::Disconnected);
        }
        let code = 1_000_000_000_000_000 + nonce()? % 9_000_000_000_000_000;
        match self.carrier.rpc(Request::Invite { code }).await? {
            Response::Invited => Ok(code),
            _ => Err(MobileError::Disconnected),
        }
    }

    /// The one-use code only locates an already authenticated requester.
    /// No authority is issued until the local owner confirms the review.
    pub async fn review(&self, code: u64) -> Result<MobileEndpointReview, MobileError> {
        if !valid_code(code) {
            return Err(MobileError::Disconnected);
        }
        *self.pending.lock().map_err(|_| MobileError::Disconnected)? = None;
        let Response::Review { viewer } = self.carrier.rpc(Request::Review { code }).await? else {
            return Err(MobileError::Disconnected);
        };
        let owner = self.viewer.get().ok_or(MobileError::Disconnected)?;
        if viewer.node == self.carrier.local
            || viewer.key_fingerprint == self.carrier.local_key
            || viewer.device == owner.device
            || viewer.tenant != owner.tenant
        {
            return Err(MobileError::Disconnected);
        }
        let id = nonce()?;
        let review = MobileEndpointReview::new(id, &viewer);
        *self.pending.lock().map_err(|_| MobileError::Disconnected)? =
            Some(Pending { id, code, viewer });
        Ok(review)
    }

    /// With `allow_export` the viewer may also save one reviewed diagnosis
    /// file. With `exposure` it may also read the state of that one chat. Only
    /// a v2 relay can state them.
    #[uniffi::method(default(allow_export = false, exposure = None))]
    #[allow(clippy::too_many_arguments)]
    pub async fn share(
        &self,
        review_id: u64,
        domain: Domain,
        allow_capture: bool,
        duration_secs: u16,
        allow_subscribe: bool,
        allow_export: bool,
        exposure: Option<Arc<LocalSessionExposure>>,
    ) -> Result<(), MobileError> {
        let carrier = Arc::clone(&self.carrier);
        // One share per phone. The relay would refuse a second one anyway.
        if carrier.shared.diagnostics.remote_sharing() {
            return Err(MobileError::Disconnected);
        }
        // A v1 relay does not know the display and would lose the share. It
        // cannot state the export right or a chat either.
        if (domain == Domain::Ui || allow_export || exposure.is_some())
            && !carrier.connection.supports_v2()
        {
            return Err(MobileError::Disconnected);
        }
        if exposure
            .as_ref()
            .is_some_and(|exposure| !exposure.eligible())
        {
            return Err(MobileError::Disconnected);
        }
        let pending = self
            .pending
            .lock()
            .map_err(|_| MobileError::Disconnected)?
            .take()
            .filter(|review| review.id == review_id)
            .ok_or(MobileError::Disconnected)?;
        if duration_secs == 0 || duration_secs > MAX_LEASE_SECS {
            return Err(MobileError::Disconnected);
        }
        let deadline = Instant::now() + Duration::from_secs(u64::from(duration_secs));
        let mut terms = GrantTerms::legacy(allow_capture);
        terms.rights.subscribe = allow_subscribe;
        if allow_export {
            terms.rights.export = true;
            terms.destinations.push(DiagnosticDestination::File);
        }
        // An older relay refuses the name. It is never offered without it.
        terms.session = exposure.as_ref().map(|exposure| exposure.session().clone());
        // A v1 relay cannot state every term. The local window enforces them.
        let offer = if carrier.connection.supports_v2() {
            Request::OfferV2 {
                code: pending.code,
                viewer: pending.viewer.clone(),
                runtime_epoch: carrier.epoch,
                grant_revision: carrier.revision,
                domain: domain.into(),
                terms: terms.clone(),
                duration_secs,
            }
        } else {
            Request::Offer {
                code: pending.code,
                viewer: pending.viewer.clone(),
                runtime_epoch: carrier.epoch,
                grant_revision: carrier.revision,
                domain: domain.into(),
                allow_capture,
                duration_secs,
            }
        };
        let answer = carrier.rpc(offer).await?;
        let Response::Offered { endpoint } = answer else {
            return Err(MobileError::Disconnected);
        };
        let target = endpoint.target.clone();
        // A v1 relay cannot parse the stages of v2.
        let milestones = carrier.connection.supports_v2();
        // `remote_stop` cancels this token. The carrier has to outlive it.
        let window = carrier.stop.child_token();
        if target.node != carrier.local
            || !carrier.current()
            || Instant::now() >= deadline
            || !carrier.shared.diagnostics.remote_start(
                endpoint,
                terms,
                milestones,
                window.clone(),
                pending.viewer.device.to_string(),
                false,
            )
            || exposure.as_ref().is_some_and(|exposure| !exposure.expose())
        {
            carrier.stop();
            return Err(MobileError::Disconnected);
        }
        carrier.serving.store(true, Ordering::Release);
        let runtime = carrier.runtime.clone();
        runtime.spawn(async move {
            let exposed = Exposed::new(exposure);
            tokio::select! {
                biased;
                ()=tokio::time::sleep_until(deadline)=>{},
                _=carrier.hold(target,pending.viewer,&window,None,&exposed)=>{},
            }
            carrier.stop();
            hide(&exposed);
        });
        Ok(())
    }

    /// A failed v2 read is an error. It never falls back to a v1 read.
    pub async fn directory(&self) -> Result<MobileEndpointDirectory, MobileError> {
        self.extend().await?;
        let (viewer, rows, truncated) = if self.carrier.connection.supports_v2() {
            let Response::DirectoryV2 {
                viewer,
                endpoints,
                truncated,
            } = self.carrier.rpc(Request::DiscoverV2).await?
            else {
                return Err(MobileError::Disconnected);
            };
            let rows: Vec<Row> = endpoints
                .into_iter()
                .map(|detail| Row {
                    base: detail.to_v1(),
                    detail: Some(detail),
                })
                .collect();
            (viewer, rows, truncated)
        } else {
            let Response::Directory { viewer, endpoints } =
                self.carrier.rpc(Request::Discover).await?
            else {
                return Err(MobileError::Disconnected);
            };
            let rows = endpoints
                .into_iter()
                .map(|base| Row { base, detail: None })
                .collect();
            (viewer, rows, false)
        };
        self.confirm(&viewer)?;
        let endpoints = rows
            .iter()
            .map(|row| MobileEndpoint::visible(row, &viewer))
            .collect();
        *self
            .directory
            .lock()
            .map_err(|_| MobileError::Disconnected)? = rows;
        Ok(MobileEndpointDirectory {
            endpoints,
            truncated,
        })
    }

    /// The caller can only return a row of this live authenticated visit.
    /// Captures and subscriptions have independent IDs. Reconcile a lost
    /// start/stop response with CaptureStatus on the original ID. Inspect on a
    /// phone needs no session. The server names the one which it shares.
    pub async fn query(
        &self,
        source: MobileEndpoint,
        action: MobileEndpointOperation,
        id: u64,
        after: u64,
        duration_secs: u16,
        session: Option<String>,
    ) -> MobileEndpointReply {
        use MobileEndpointOperation as Action;
        use MobileEndpointStatus as Status;
        let unavailable = || MobileEndpointReply::empty(Status::Unavailable);
        let Some(row) = self.known(&source) else {
            return unavailable();
        };
        let operation = match action {
            Action::Status => Op::Status,
            Action::Snapshot => Op::Snapshot { after },
            Action::Subscribe => Op::Subscribe {
                id,
                after,
                duration_secs,
            },
            Action::Next => Op::Next { id, after },
            Action::Unsubscribe => Op::Unsubscribe { id },
            Action::StartCapture => Op::StartCapture { id, duration_secs },
            Action::StopCapture => Op::StopCapture { id },
            Action::CaptureStatus => Op::CaptureStatus { id },
            Action::Inspect if session.is_none() && row.shares_session() => {
                let Some(session) = self.shared_session(&row).await else {
                    *locked(&self.proposed) = None;
                    return unavailable();
                };
                // Never the short read, which no phone answers.
                Op::InspectV2 { session }
            }
            Action::Inspect => {
                let Some(session) =
                    session.and_then(|id| harw_types::SessionId::try_from_str(&id).ok())
                else {
                    *locked(&self.proposed) = None;
                    return unavailable();
                };
                row.inspect(session)
            }
            Action::Capabilities => Op::Capabilities,
        };
        self.send(row, operation).await
    }

    /// Start a recording with a purpose and limits. Only a v2 row accepts it,
    /// and the limits must stay within its capabilities. Reconcile a lost
    /// response with CaptureStatus on the same ID, never with another start.
    pub async fn capture(
        &self,
        source: MobileEndpoint,
        id: u64,
        duration_secs: u16,
        purpose: MobileEndpointPurpose,
        max_events: u16,
        max_bytes: u32,
    ) -> MobileEndpointReply {
        let (Some(purpose), Some(row)) = (purpose.stated(), self.known(&source)) else {
            return MobileEndpointReply::empty(MobileEndpointStatus::Unavailable);
        };
        let operation = Op::StartCaptureV2 {
            id,
            purpose,
            duration_secs,
            max_events,
            max_bytes,
        };
        self.send(row, operation).await
    }

    /// Ask the source to freeze one diagnosis file and read all of it for
    /// review.
    pub async fn preview_file(
        &self,
        source: MobileEndpoint,
        retention_secs: u16,
    ) -> MobileEndpointReply {
        let Some(row) = self.known(&source) else {
            return MobileEndpointReply::empty(MobileEndpointStatus::Unavailable);
        };
        let operation = Op::BundlePreview {
            captures: Vec::new(),
            destination: DiagnosticDestination::File,
            retention_secs,
        };
        self.send(row, operation).await
    }

    /// Read exactly the reviewed file again before it is saved. It is never
    /// built from newer data.
    pub async fn export_file(&self, source: MobileEndpoint, digest: String) -> MobileEndpointReply {
        let (Ok(digest), Some(row)) = (digest.parse::<ContentDigest>(), self.known(&source)) else {
            return MobileEndpointReply::empty(MobileEndpointStatus::Unavailable);
        };
        self.send(row, Op::BundleExport { digest }).await
    }

    /// Prepare the comparison of a phone with a server under one random id.
    /// Both rows need the recording right, and the phone has to share its
    /// display. Nothing is sent before `start`.
    pub fn compare(
        &self,
        phone: MobileEndpoint,
        server: MobileEndpoint,
        id: u64,
        purpose: MobileEndpointPurpose,
        duration_secs: u16,
    ) -> Result<Arc<MobileEndpointComparison>, MobileError> {
        let refused = || MobileError::Disconnected;
        let phone = self.known(&phone).ok_or_else(refused)?;
        let server = self.known(&server).ok_or_else(refused)?;
        let id = CorrelationId::new(id).ok_or_else(refused)?;
        let purpose = purpose.stated().ok_or_else(refused)?;
        if self.extended.get() != Some(&true)
            || phone.base.kind != EndpointKind::Android
            || phone.base.domain != Domain::Ui.into()
            || server.base.kind != EndpointKind::Server
        {
            return Err(refused());
        }
        Ok(Arc::new(MobileEndpointComparison {
            carrier: Arc::clone(&self.carrier),
            phone,
            server,
            purpose,
            duration_secs,
            origin: std::time::Instant::now(),
            views: tokio::sync::Mutex::new((
                SourceView::new(EndpointKind::Android, id),
                SourceView::new(EndpointKind::Server, id),
            )),
        }))
    }

    /// The standing grants which this phone holds as a viewer. `Denied` means
    /// that the server does not offer them.
    pub async fn standing_grants(&self) -> Result<MobileStandingShares, MobileError> {
        self.extend().await?;
        let Response::StandingGrants {
            viewer,
            grants,
            truncated,
        } = self
            .carrier
            .attempt(Request::StandingGrants)
            .await
            .map_err(unoffered)?
        else {
            return Err(MobileError::Disconnected);
        };
        self.confirm(&viewer)?;
        let shares = grants
            .into_iter()
            .map(|row| MobileStandingShare {
                id: row.id,
                node: row.node.to_string(),
                device: row.device.to_string(),
                domain: row.domain.into(),
                since_ms: row.since,
                connected: row.target.is_some(),
            })
            .collect();
        Ok(MobileStandingShares { shares, truncated })
    }

    /// Give up a grant which this phone holds as a viewer. Repeating it is
    /// harmless and needed after an unconfirmed answer.
    pub async fn withdraw_standing(&self, id: u64) -> MobileStandingWithdrawal {
        match self.carrier.attempt(Request::WithdrawStanding { id }).await {
            Ok(Response::StandingWithdrawn {
                confirmed: true, ..
            }) => MobileStandingWithdrawal::Confirmed,
            Err(PortError::NotFound) => MobileStandingWithdrawal::Unavailable,
            _ => MobileStandingWithdrawal::Unconfirmed,
        }
    }
}

impl MobileEndpointVisit {
    /// Tell the server that this visit can read the rows of shared displays.
    /// An older server does not know the request and stays usable without it.
    async fn extend(&self) -> Result<bool, MobileError> {
        if !self.carrier.connection.supports_v2() {
            return Ok(false);
        }
        if let Some(extended) = self.extended.get() {
            return Ok(*extended);
        }
        let extended = match self.carrier.attempt(Request::Extend).await {
            Ok(Response::Extended) => true,
            Err(PortError::NotFound) => false,
            Err(PortError::Revoked) => return Err(MobileError::Revoked),
            _ => return Err(MobileError::Disconnected),
        };
        Ok(*self.extended.get_or_init(|| extended))
    }

    /// The server must name this phone, and always the same membership.
    fn confirm(&self, viewer: &DiagnosticViewer) -> Result<(), MobileError> {
        if viewer.node != self.carrier.local
            || viewer.key_fingerprint != self.carrier.local_key
            || self.viewer.get_or_init(|| viewer.clone()) != viewer
        {
            self.carrier.stop();
            return Err(MobileError::Revoked);
        }
        Ok(())
    }

    /// The row of the last directory of this visit behind a shown endpoint.
    fn known(&self, source: &MobileEndpoint) -> Option<Row> {
        let viewer = self.viewer.get()?;
        self.directory
            .lock()
            .ok()?
            .iter()
            .find(|row| MobileEndpoint::visible(row, viewer) == *source)
            .cloned()
    }

    /// The one chat which the owner of this phone shares.
    async fn shared_session(&self, row: &Row) -> Option<SessionId> {
        let request = Request::SharedSession {
            target: row.base.target.clone(),
        };
        match self.carrier.rpc(request).await {
            Ok(Response::SharedSession { target, session }) if target == row.base.target => session,
            _ => None,
        }
    }

    async fn send(&self, row: Row, operation: Op) -> MobileEndpointReply {
        use MobileEndpointStatus as Status;
        let unavailable = || MobileEndpointReply::empty(Status::Unavailable);
        // Only an inspection may touch the kept suggestion, never the live view.
        let inspecting = matches!(operation, Op::Inspect { .. } | Op::InspectV2 { .. });
        if !row.allows(&operation) {
            if inspecting {
                *locked(&self.proposed) = None;
            }
            return unavailable();
        }
        let mutating = matches!(
            operation,
            Op::StartCapture { .. }
                | Op::StartCaptureV2 { .. }
                | Op::StopCapture { .. }
                | Op::Subscribe { .. }
                | Op::Unsubscribe { .. }
        );
        let target = row.base.target.clone();
        match self
            .carrier
            .rpc(Request::Query {
                target: row.base.target,
                operation,
            })
            .await
        {
            Ok(Response::Result { result, .. }) => {
                let check = inspecting
                    .then(|| follow_up(&mut locked(&self.proposed), &target, &result))
                    .flatten();
                let mut reply = MobileEndpointReply::from_reply(result);
                if let Some(inspection) = reply.inspection.as_mut() {
                    inspection.recovery_check = check.map(Into::into);
                }
                reply
            }
            _ => {
                if inspecting {
                    *locked(&self.proposed) = None;
                }
                if mutating {
                    MobileEndpointReply::empty(Status::Unconfirmed)
                } else {
                    unavailable()
                }
            }
        }
    }
}

/// One comparison of a phone with a server on the visit which prepared it. The
/// visit carries one request at a time, so nothing else may use it meanwhile.
/// A lost or cancelled request is never repeated.
#[derive(uniffi::Object)]
pub struct MobileEndpointComparison {
    carrier: Arc<Carrier>,
    phone: Row,
    server: Row,
    purpose: CapturePurpose,
    duration_secs: u16,
    /// The zero of all times of this comparison.
    origin: std::time::Instant,
    /// First the phone, then the server.
    views: tokio::sync::Mutex<(SourceView, SourceView)>,
}

#[uniffi::export]
impl MobileEndpointComparison {
    /// Start both recordings, one after the other. If one of them fails, the
    /// other one still starts. Calling this again starts nothing.
    pub async fn start(&self) {
        let mut views = self.views.lock().await;
        let (phone, server) = &mut *views;
        self.begin(&self.phone, phone).await;
        self.begin(&self.server, server).await;
    }

    /// Read each running source once and compare what both have told so far.
    pub async fn read(&self) -> MobileEndpointCompared {
        let mut views = self.views.lock().await;
        let (phone, server) = &mut *views;
        self.poll(&self.phone, phone).await;
        self.poll(&self.server, server).await;
        MobileEndpointCompared::new(phone, server)
    }

    /// Stop both recordings. Repeating it is harmless and needed as long as an
    /// end is not confirmed.
    pub async fn stop(&self) -> MobileEndpointCompareStop {
        let mut views = self.views.lock().await;
        let (phone, server) = &mut *views;
        MobileEndpointCompareStop {
            phone: self.end(&self.phone, phone).await,
            server: self.end(&self.server, server).await,
        }
    }
}

impl MobileEndpointComparison {
    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    async fn ask(&self, row: &Row, operation: Op) -> Result<Reply, PortError> {
        if !row.allows(&operation) {
            return Err(PortError::NotFound);
        }
        let request = Request::Query {
            target: row.base.target.clone(),
            operation,
        };
        match self.carrier.attempt(request).await? {
            Response::Result { target, result } if target == row.base.target => Ok(result),
            _ => Err(PortError::Protocol("unexpected answer".into())),
        }
    }

    /// The view stays waiting if no recording was requested.
    async fn begin(&self, row: &Row, view: &mut SourceView) {
        if view.state() != SourceState::Waiting {
            return;
        }
        let Ok(Reply::Capabilities { terms, .. }) = self.ask(row, Op::Capabilities).await else {
            return;
        };
        let start = Op::StartCorrelated {
            id: view.id(),
            purpose: self.purpose,
            duration_secs: self.duration_secs,
            max_events: terms.max_events,
            max_bytes: terms.max_bytes,
        };
        if !row.allows(&start) {
            return;
        }
        // From here on the recording may run, also if this call is cancelled.
        view.lose();
        let sent = self.elapsed_ms();
        let reply = match self.ask(row, start).await {
            Ok(reply) => Ok(reply),
            // The start may have arrived. Only its state is read.
            Err(_) => {
                let id = view.id().get();
                self.ask(row, Op::CaptureStatus { id }).await
            }
        };
        if let Ok(reply @ Reply::Capture { .. }) = reply {
            view.apply(sent, self.elapsed_ms(), reply);
        }
    }

    async fn poll(&self, row: &Row, view: &mut SourceView) {
        if view.state() != SourceState::Reading {
            return;
        }
        let operation = Op::ReadCorrelated {
            id: view.id(),
            after: view.cursor(),
        };
        let sent = self.elapsed_ms();
        match self.ask(row, operation).await {
            Ok(reply) => view.apply(sent, self.elapsed_ms(), reply),
            Err(PortError::Busy(_)) => {}
            Err(_) => view.lose(),
        }
    }

    /// Whether no recording runs there any more.
    async fn end(&self, row: &Row, view: &mut SourceView) -> bool {
        if matches!(view.state(), SourceState::Waiting | SourceState::Ended(_)) {
            return true;
        }
        let sent = self.elapsed_ms();
        let id = view.id().get();
        match self.ask(row, Op::StopCapture { id }).await {
            // The answer to a stop is never an active recording.
            Ok(reply @ Reply::Capture { .. }) => {
                view.apply(sent, self.elapsed_ms(), reply);
                matches!(view.state(), SourceState::Ended(_))
            }
            Ok(Reply::Unavailable) => true,
            _ => false,
        }
    }
}

impl MobileEndpointCompared {
    fn new(phone: &SourceView, server: &SourceView) -> Self {
        let Comparison {
            finding,
            same_chat,
            ui,
            stream,
            server: work,
            events,
        } = merge_sources(phone, server);
        Self {
            finding: finding.into(),
            same_chat,
            ui: ui.into(),
            stream: stream.into(),
            server: work.into(),
            phone_source: phone.into(),
            server_source: server.into(),
            events: events
                .into_iter()
                .map(|event| MobileEndpointComparedEvent {
                    phone: event.source == EndpointKind::Android,
                    stage: event.stage.into(),
                    earliest_ms: event.earliest_ms,
                    latest_ms: event.latest_ms,
                    certain: event.certain,
                    round: event.round,
                })
                .collect(),
        }
    }
}

impl From<Finding> for MobileEndpointFinding {
    fn from(finding: Finding) -> Self {
        match finding {
            Finding::Phone => Self::Phone,
            Finding::Connection => Self::Connection,
            Finding::Server => Self::Server,
            Finding::Waiting => Self::Waiting,
            Finding::Moving => Self::Moving,
            Finding::OtherChat => Self::OtherChat,
            Finding::Unknown => Self::Unknown,
        }
    }
}

impl From<&SourceView> for MobileEndpointSource {
    fn from(view: &SourceView) -> Self {
        Self {
            state: match view.state() {
                SourceState::Waiting => MobileEndpointSourceState::Waiting,
                SourceState::Reading | SourceState::Ended(CaptureState::Active) => {
                    MobileEndpointSourceState::Reading
                }
                SourceState::Ended(CaptureState::Stopped) => MobileEndpointSourceState::Stopped,
                SourceState::Ended(CaptureState::Expired) => MobileEndpointSourceState::Expired,
                SourceState::Ended(CaptureState::Exhausted) => MobileEndpointSourceState::Exhausted,
                SourceState::Lost => MobileEndpointSourceState::Lost,
            },
            gap: view.gap(),
        }
    }
}

impl From<Observed<DiagnosticStage>> for MobileEndpointLane {
    fn from(lane: Observed<DiagnosticStage>) -> Self {
        Self {
            stage: lane.value().map(|stage| (*stage).into()),
            certainty: match lane {
                Observed::Known { .. } => MobileEndpointCertainty::Known,
                Observed::Partial { .. } => MobileEndpointCertainty::Partial,
                Observed::Stale { .. } => MobileEndpointCertainty::Stale,
                Observed::Unknown => MobileEndpointCertainty::Unknown,
            },
            age_ms: lane.age_ms(),
        }
    }
}

/// The first and the longest wait before a standing share is offered again.
const RETRY: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// A changed access journal is stored at most this often.
const FLUSH: Duration = Duration::from_secs(15);
/// How long a shown device can be confirmed, including the lock screen.
const REVIEW: Duration = Duration::from_secs(300);
const MAX_CANDIDATES: usize = 32;

/// Grants which this process has ended. A file that could not be replaced
/// must not bring them back.
static OVER: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// Keeps the one document of this phone. The platform must not back it up.
#[uniffi::export(with_foreign)]
pub trait MobileStandingStore: Send + Sync {
    /// None if there is no readable document.
    fn load(&self) -> Option<String>;
    /// True only after the document is durably stored.
    fn save(&self, document: String) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileStandingPhase {
    /// There is no grant.
    None,
    /// The grant is kept and nothing is shared, because the server, the Onion
    /// route or the only share of this phone is not available.
    Waiting,
    Sharing,
    /// The server does not know standing grants or refuses this one for now.
    Unavailable,
}

/// How the other side ended a grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileStandingEnd {
    Withdrawn,
    DeviceRevoked,
    NotOwnerDevice,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileStandingGrant {
    pub device: String,
    pub node: String,
    pub key_fingerprint: String,
    pub domain: Domain,
    pub allow_subscribe: bool,
    pub allow_capture: bool,
    pub since_ms: u64,
    /// The one chat whose state may be read, too.
    #[uniffi(default = None)]
    pub session: Option<String>,
}

#[derive(uniffi::Record)]
pub struct MobileStandingStatus {
    pub phase: MobileStandingPhase,
    pub grant: Option<MobileStandingGrant>,
    pub activity: Option<MobileEndpointActivity>,
    /// Why the last grant is over, unless it was withdrawn on this phone.
    pub ended: Option<MobileStandingEnd>,
    pub ended_device: Option<String>,
    /// The end of a grant is not stored yet. It is tried again.
    pub unsaved: bool,
    /// The chat of the grant can be read right now.
    #[uniffi(default = false)]
    pub session_readable: bool,
}

#[derive(uniffi::Record)]
pub struct MobileStandingViewers {
    pub viewers: Vec<MobileEndpointReview>,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEndpointAccessKind {
    Status,
    Events,
    LiveView,
    Recording,
    /// A diagnosis file was read.
    File,
}

/// Repeated reads of one device and kind are one entry. A missing time means
/// that the clock of this phone was not readable.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileEndpointAccess {
    pub viewer: String,
    pub kind: MobileEndpointAccessKind,
    pub first_ms: Option<u64>,
    pub last_ms: Option<u64>,
    pub count: u32,
}

/// The latest access comes last. `dropped` counts removed older entries.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileEndpointAccesses {
    pub rows: Vec<MobileEndpointAccess>,
    pub dropped: u64,
}

/// A standing grant which this phone holds as a viewer.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileStandingShare {
    pub id: u64,
    pub node: String,
    pub device: String,
    pub domain: Domain,
    /// Unix milliseconds on the clock of the sharing phone.
    pub since_ms: u64,
    pub connected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileStandingShares {
    pub shares: Vec<MobileStandingShare>,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileStandingWithdrawal {
    /// The sharing phone has removed the grant.
    Confirmed,
    /// Repeat it while the sharing phone is connected.
    Unconfirmed,
    Unavailable,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// No device reads this chat any more.
fn hide(exposed: &Exposed) {
    let exposure = locked(exposed).take();
    if let Some(exposure) = exposure {
        exposure.hide();
    }
}

/// The wall clock, if it is readable.
fn clock() -> Option<u64> {
    Some(super::now_ms()).filter(|now| *now != 0)
}

/// `NotFound` is also the answer of a server without standing grants.
fn unoffered(error: PortError) -> MobileError {
    match error {
        PortError::NotFound => MobileError::Denied {
            detail: "standing diagnosis is not available".into(),
        },
        PortError::Revoked => MobileError::Revoked,
        _ => MobileError::Disconnected,
    }
}

/// Stops its carrier however the visit ends.
struct Closing(Arc<Carrier>);

impl Drop for Closing {
    fn drop(&mut self) {
        self.0.stop();
    }
}

struct Candidate {
    id: u64,
    viewer: DiagnosticViewer,
    server: NodeId,
    until: Instant,
}

struct Held {
    /// Its accesses stay empty. The journal is added when it is stored.
    document: StandingDocument,
    phase: MobileStandingPhase,
    /// Registered before the offer, so that a withdrawal also stops that.
    carrier: Option<Arc<Carrier>>,
    unsaved: bool,
}

impl Held {
    fn holds(&self, id: u64) -> bool {
        self.document
            .grant
            .as_ref()
            .is_some_and(|grant| grant.id == id)
    }
}

struct Saving {
    closed: bool,
    /// Change number of the last stored journal.
    journal: u64,
}

enum Visited {
    /// The other side ended the grant.
    Ended,
    Lost {
        served: bool,
    },
    Unavailable,
}

/// Lock order: `saving`, `held`, then the diagnostic log or the core state.
/// `exposed` is the last one. The store is called with `saving` only.
struct Standing {
    shared: Arc<Shared>,
    local: LocalNode,
    runtime: Handle,
    store: Arc<dyn MobileStandingStore>,
    stop: CancellationToken,
    /// The grant was chosen or withdrawn on this phone.
    changed: Notify,
    /// Something important could not be stored.
    dirty: Notify,
    held: Mutex<Held>,
    saving: Mutex<Saving>,
    candidates: Mutex<Vec<Candidate>>,
    /// One lookup of own devices at a time.
    lookup: Arc<Semaphore>,
    /// The chat of the grant while the app is unlocked and in front.
    exposed: Exposed,
}

impl Standing {
    /// The current verified Onion link, never another or a newly chosen one.
    fn connected(&self) -> Option<(Arc<Link>, ValidatedProfile)> {
        let state = self.shared.state();
        if state.phase != ConnectionPhase::Connected || state.route != Some(ConnectionRoute::Onion)
        {
            return None;
        }
        let link = state.active().ok()?;
        let profile = state
            .profile
            .as_ref()
            .filter(|profile| profile.onion.is_some())?
            .clone();
        Some((link, profile))
    }

    async fn dial(
        &self,
        link: Arc<Link>,
        profile: ValidatedProfile,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<Closing, MobileError> {
        let shared = Arc::clone(&self.shared);
        let (local, runtime) = (self.local.clone(), self.runtime.clone());
        dial(shared, local, runtime, link, profile, permit)
            .await
            .map(Closing)
    }

    async fn peers(self: Arc<Self>) -> Result<MobileStandingViewers, MobileError> {
        let permit = Arc::clone(&self.lookup)
            .acquire_owned()
            .await
            .map_err(|_| MobileError::Disconnected)?;
        let (link, profile) = self.connected().ok_or(MobileError::Disconnected)?;
        let server = profile.expected_node.clone();
        let visit = self.dial(link, profile, Some(permit)).await?;
        let Response::StandingPeers {
            phone,
            peers,
            truncated,
        } = visit
            .0
            .exchange(Request::StandingPeers)
            .await
            .map_err(unoffered)?
        else {
            return Err(MobileError::Disconnected);
        };
        if phone.node != visit.0.local || phone.key_fingerprint != visit.0.local_key {
            return Err(MobileError::Revoked);
        }
        let now = Instant::now();
        let mut viewers = Vec::new();
        let mut found = Vec::new();
        for viewer in peers {
            // The server already checks this. The phone does not rely on it.
            if viewer.tenant != phone.tenant
                || viewer.device == phone.device
                || viewer.node == phone.node
                || viewer.key_fingerprint == phone.key_fingerprint
            {
                continue;
            }
            let id = nonce()?;
            viewers.push(MobileEndpointReview::new(id, &viewer));
            found.push(Candidate {
                id,
                viewer,
                server: server.clone(),
                until: now + REVIEW,
            });
        }
        let mut candidates = locked(&self.candidates);
        candidates.retain(|candidate| candidate.until > now);
        candidates.extend(found);
        let excess = candidates.len().saturating_sub(MAX_CANDIDATES);
        candidates.drain(..excess);
        Ok(MobileStandingViewers { viewers, truncated })
    }

    fn write(&self, saving: &mut Saving, mut document: StandingDocument) -> bool {
        if saving.closed {
            return false;
        }
        let (accesses, dropped, change) = self.shared.diagnostics.accesses();
        document.accesses = accesses;
        document.dropped = dropped;
        let stored = document
            .encode()
            .is_some_and(|document| self.store.save(document));
        if stored {
            saving.journal = change;
        }
        stored
    }

    /// The copy is taken under `saving`, so an older one never comes later.
    /// Without `important` nothing is written if nothing has changed.
    fn save(&self, important: bool) -> bool {
        let mut saving = locked(&self.saving);
        let (document, unsaved) = {
            let held = locked(&self.held);
            (held.document.clone(), held.unsaved)
        };
        let (_, _, change) = self.shared.diagnostics.accesses();
        if !important && !unsaved && change == saving.journal {
            return true;
        }
        let stored = self.write(&mut saving, document);
        if stored {
            locked(&self.held).unsaved = false;
        } else if important {
            locked(&self.held).unsaved = true;
            self.dirty.notify_one();
        }
        stored
    }

    async fn save_blocking(self: &Arc<Self>, important: bool) -> bool {
        let standing = Arc::clone(self);
        tokio::task::spawn_blocking(move || standing.save(important))
            .await
            .unwrap_or(false)
    }

    /// Stored first. The grant takes effect only after that has succeeded.
    fn install(&self, grant: StandingGrant, server: NodeId) -> Result<(), MobileError> {
        let mut saving = locked(&self.saving);
        let mut document = {
            let held = locked(&self.held);
            if held.document.grant.is_some() {
                return Err(MobileError::Denied {
                    detail: "a standing diagnosis grant already exists".into(),
                });
            }
            held.document.clone()
        };
        let id = grant.id;
        document.grant = Some(grant);
        document.server = Some(server);
        document.ended = None;
        let stored = self.write(&mut saving, document.clone());
        {
            let mut held = locked(&self.held);
            if stored {
                held.document = document;
                held.phase = MobileStandingPhase::Waiting;
            }
            held.unsaved = !stored;
        }
        if stored {
            self.changed.notify_one();
            return Ok(());
        }
        // The refused document may have reached the disk. Replace it.
        locked(&OVER).push(id);
        self.dirty.notify_one();
        Err(MobileError::Internal {
            detail: "the standing diagnosis grant could not be stored".into(),
        })
    }

    /// Local access ends first, then the end is stored. The relay is told only
    /// while it serves the share, and is not waited for. Otherwise the grant is
    /// just never offered again, and the relay drops its row by itself.
    fn withdraw(&self) -> bool {
        let carrier = {
            let mut held = locked(&self.held);
            held.document.grant.take().map(|grant| {
                locked(&OVER).push(grant.id);
                held.document.ended = None;
                held.phase = MobileStandingPhase::None;
                held.unsaved = true;
                held.carrier.take()
            })
        };
        let Some(carrier) = carrier else {
            return self.save(false);
        };
        hide(&self.exposed);
        if let Some(carrier) = carrier {
            carrier.leave(Farewell::Withdrawn);
        }
        self.changed.notify_one();
        self.save(true)
    }

    /// The other side ended the grant. True if this phone has stored that.
    async fn finish(self: &Arc<Self>, id: u64, reason: StandingEnd) -> bool {
        {
            let mut held = locked(&self.held);
            let Some(grant) = held.document.grant.take_if(|grant| grant.id == id) else {
                // Withdrawn on this phone at the same time.
                return !held.unsaved;
            };
            held.document.ended = Some(Ended {
                reason,
                device: grant.viewer.device,
                at_ms: clock(),
            });
            held.phase = MobileStandingPhase::None;
            held.carrier = None;
            held.unsaved = true;
        }
        hide(&self.exposed);
        locked(&OVER).push(id);
        self.save_blocking(true).await
    }

    /// Ends the visit, never the grant.
    fn settle(&self, id: u64, phase: MobileStandingPhase) {
        let mut held = locked(&self.held);
        held.carrier = None;
        if held.holds(id) {
            held.phase = phase;
        }
    }

    /// One offer and everything served under it.
    async fn visit(
        self: &Arc<Self>,
        grant: &StandingGrant,
        link: Arc<Link>,
        profile: ValidatedProfile,
    ) -> Visited {
        let lost = Visited::Lost { served: false };
        let Ok(visit) = self.dial(link, profile, None).await else {
            return lost;
        };
        let carrier = &visit.0;
        if !carrier.connection.supports_v2() {
            return Visited::Unavailable;
        }
        {
            let mut held = locked(&self.held);
            if !held.holds(grant.id) {
                return lost;
            }
            held.carrier = Some(Arc::clone(carrier));
        }
        let answer = carrier
            .exchange(Request::OfferStanding {
                runtime_epoch: carrier.epoch,
                grant_revision: carrier.revision,
                grant: grant.clone(),
            })
            .await;
        let endpoint = match answer {
            Ok(Response::Offered { endpoint }) => endpoint,
            Ok(Response::StandingEnded { reason, .. }) => {
                self.finish(grant.id, reason).await;
                return Visited::Ended;
            }
            Err(PortError::NotFound) => return Visited::Unavailable,
            _ => return lost,
        };
        let target = endpoint.target.clone();
        let window = carrier.stop.child_token();
        let started = {
            let mut held = locked(&self.held);
            let started = held.holds(grant.id)
                && target.node == carrier.local
                && self.shared.diagnostics.remote_start(
                    endpoint,
                    grant.terms.clone(),
                    true,
                    window.clone(),
                    grant.viewer.device.to_string(),
                    true,
                );
            if started {
                carrier.serving.store(true, Ordering::Release);
                held.phase = MobileStandingPhase::Sharing;
            }
            started
        };
        if !started {
            return lost;
        }
        let end = carrier
            .hold(
                target.clone(),
                grant.viewer.clone(),
                &window,
                Some(grant.id),
                &self.exposed,
            )
            .await;
        let Some(reason) = end else {
            return Visited::Lost {
                served: carrier.polled.load(Ordering::Acquire),
            };
        };
        // Only a stored end is acknowledged. Otherwise the relay repeats it.
        if self.finish(grant.id, reason).await {
            let farewell = carrier.exchange(Request::Withdraw { target });
            let _ = tokio::time::timeout(FAREWELL, farewell).await;
        }
        Visited::Ended
    }

    /// Offers the grant again and again while it exists. Without a grant this
    /// waits without any timer.
    async fn keep(self: Arc<Self>) {
        let mut wait = RETRY;
        loop {
            let wanted = {
                let held = locked(&self.held);
                let document = &held.document;
                document.grant.clone().zip(document.server.clone())
            };
            let pause = if let Some((grant, server)) = wanted {
                let ready = self.connected().filter(|(_, profile)| {
                    profile.expected_node == server && !self.shared.diagnostics.remote_sharing()
                });
                let visited = match ready {
                    Some((link, profile)) => tokio::select! {
                        biased;
                        ()=self.stop.cancelled()=>return,
                        visited=self.visit(&grant,link,profile)=>Some(visited),
                    },
                    None => None,
                };
                match visited {
                    None => {
                        self.settle(grant.id, MobileStandingPhase::Waiting);
                        wait = RETRY;
                        Some(RETRY)
                    }
                    Some(Visited::Ended) => continue,
                    Some(Visited::Unavailable) => {
                        self.settle(grant.id, MobileStandingPhase::Unavailable);
                        wait = RETRY;
                        Some(RETRY_MAX)
                    }
                    Some(Visited::Lost { served }) => {
                        self.settle(grant.id, MobileStandingPhase::Waiting);
                        if served {
                            wait = RETRY;
                        }
                        let pause = wait;
                        wait = (wait * 2).min(RETRY_MAX);
                        Some(pause)
                    }
                }
            } else {
                None
            };
            let elapsed = async {
                match pause {
                    Some(pause) => tokio::time::sleep(pause).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                ()=self.stop.cancelled()=>return,
                ()=self.changed.notified()=>wait=RETRY,
                ()=elapsed=>{},
            }
        }
    }

    /// Stores the access journal, and repeats whatever could not be stored.
    async fn flush(self: Arc<Self>) {
        loop {
            tokio::select! {
                biased;
                ()=self.stop.cancelled()=>return,
                ()=self.shared.diagnostics.access_recorded()=>{},
                ()=self.dirty.notified()=>{},
            }
            let mut pause = FLUSH;
            loop {
                tokio::select! {
                    biased;
                    ()=self.stop.cancelled()=>return,
                    ()=tokio::time::sleep(pause)=>{},
                }
                if self.save_blocking(false).await {
                    break;
                }
                pause = (pause * 2).min(RETRY_MAX);
            }
        }
    }

    fn halt(&self) {
        self.stop.cancel();
        let carrier = locked(&self.held).carrier.take();
        if let Some(carrier) = carrier {
            carrier.stop();
        }
        hide(&self.exposed);
    }

    /// Replaces the readable chat. A new one needs a grant which names it.
    fn attach(&self, exposure: Option<Arc<LocalSessionExposure>>) -> bool {
        hide(&self.exposed);
        let Some(exposure) = exposure else {
            return true;
        };
        // Nothing can read it before it is in `exposed`.
        if !exposure.expose() {
            return false;
        }
        let named = {
            let held = locked(&self.held);
            let named =
                !self.stop.is_cancelled()
                    && held.document.grant.as_ref().is_some_and(|grant| {
                        grant.terms.session.as_ref() == Some(exposure.session())
                    });
            if named {
                // Under `held`, so that a withdrawal meanwhile finds it.
                *locked(&self.exposed) = Some(Arc::clone(&exposure));
            }
            named
        };
        if !named {
            exposure.hide();
        }
        named
    }
}

/// The owner's standing diagnosis grant on this phone. It is chosen here only,
/// for one exact device from the server's list of own owner devices.
#[derive(uniffi::Object)]
pub struct MobileStandingDiagnosis {
    inner: Arc<Standing>,
}

impl Drop for MobileStandingDiagnosis {
    fn drop(&mut self) {
        self.inner.halt();
        self.inner.shared.diagnostics.release_standing();
    }
}

#[uniffi::export]
impl MobileCore {
    /// One per core. A stored grant continues as soon as its server is
    /// connected over Onion.
    pub fn standing_diagnosis(
        &self,
        store: Arc<dyn MobileStandingStore>,
    ) -> Result<Arc<MobileStandingDiagnosis>, MobileError> {
        let runtime = self
            .runtime
            .as_ref()
            .ok_or(MobileError::Disconnected)?
            .handle()
            .clone();
        let local = self.local.clone();
        let phone = local.node_id().clone();
        let key = harw_node_transport::node_key_fingerprint(&local.identity.public_key)
            .ok_or(MobileError::Disconnected)?;
        let shared = Arc::clone(&self.shared);
        if !shared.diagnostics.claim_standing() {
            return Err(MobileError::Busy {
                detail: "the standing diagnosis grant is already open".into(),
            });
        }
        let mut document = store
            .load()
            .and_then(|text| StandingDocument::decode(&text, &phone, &key))
            .unwrap_or_else(|| StandingDocument::new(phone, key));
        shared.diagnostics.restore_accesses(
            std::mem::take(&mut document.accesses),
            std::mem::take(&mut document.dropped),
        );
        let revived = document
            .grant
            .take_if(|grant| locked(&OVER).contains(&grant.id))
            .is_some();
        let phase = if document.grant.is_some() {
            MobileStandingPhase::Waiting
        } else {
            MobileStandingPhase::None
        };
        let inner = Arc::new(Standing {
            shared,
            local,
            runtime: runtime.clone(),
            store,
            stop: CancellationToken::new(),
            changed: Notify::new(),
            dirty: Notify::new(),
            held: Mutex::new(Held {
                document,
                phase,
                carrier: None,
                unsaved: revived,
            }),
            saving: Mutex::new(Saving {
                closed: false,
                journal: 0,
            }),
            candidates: Mutex::default(),
            lookup: Arc::new(Semaphore::new(1)),
            exposed: Exposed::default(),
        });
        if revived {
            inner.dirty.notify_one();
        }
        runtime.spawn(Arc::clone(&inner).keep());
        runtime.spawn(Arc::clone(&inner).flush());
        Ok(Arc::new(MobileStandingDiagnosis { inner }))
    }
}

#[uniffi::export]
impl MobileStandingDiagnosis {
    /// Other owner devices of the same owner. `Denied` means that the server
    /// does not offer standing grants. A result can be confirmed for five
    /// minutes, also after the dialog was closed by the lock screen.
    pub async fn viewers(&self) -> Result<MobileStandingViewers, MobileError> {
        let task = self.inner.runtime.spawn(Arc::clone(&self.inner).peers());
        AbortOnDropHandle::new(task)
            .await
            .map_err(|_| MobileError::Disconnected)?
    }

    /// Call only after a fresh app PIN or device lock. Export and actions are
    /// never included. This blocks until the grant is stored. With `exposure`
    /// the grant names that chat, see [`Self::attach_session`].
    #[uniffi::method(default(exposure = None))]
    pub fn grant(
        &self,
        review_id: u64,
        domain: Domain,
        allow_capture: bool,
        allow_subscribe: bool,
        exposure: Option<Arc<LocalSessionExposure>>,
    ) -> Result<(), MobileError> {
        if exposure
            .as_ref()
            .is_some_and(|exposure| !exposure.eligible())
        {
            return Err(MobileError::Disconnected);
        }
        let candidate = {
            let mut candidates = locked(&self.inner.candidates);
            let index = candidates
                .iter()
                .position(|candidate| candidate.id == review_id)
                .ok_or(MobileError::Disconnected)?;
            candidates.swap_remove(index)
        };
        if candidate.until <= Instant::now() {
            return Err(MobileError::Disconnected);
        }
        let mut terms = StandingGrant::terms(allow_capture, allow_subscribe);
        terms.session = exposure.map(|exposure| exposure.session().clone());
        let grant = StandingGrant {
            id: nonce()?,
            viewer: candidate.viewer,
            domain: domain.into(),
            terms,
            since: clock().ok_or(MobileError::Disconnected)?,
        };
        if !grant.valid() {
            return Err(MobileError::Disconnected);
        }
        self.inner.install(grant, candidate.server)
    }

    /// Let the granted chat be read while the app is unlocked and in front.
    /// `None` hides it again, and the grant itself stays. False if the chat
    /// does not fit the grant or is gone.
    pub fn attach_session(&self, exposure: Option<Arc<LocalSessionExposure>>) -> bool {
        self.inner.attach(exposure)
    }

    /// Local access has ended when this returns. False means that the end is
    /// not stored yet. It is tried again while the app runs.
    pub fn withdraw(&self) -> bool {
        self.inner.withdraw()
    }

    /// End all recordings on this phone. Live views and the grant stay.
    pub fn stop_captures(&self) {
        let carrier = locked(&self.inner.held).carrier.clone();
        if let Some(carrier) = carrier {
            self.inner
                .shared
                .diagnostics
                .remote_stop_captures(carrier.revision);
        }
    }

    pub fn status(&self) -> MobileStandingStatus {
        let (document, phase, carrier, unsaved) = {
            let held = locked(&self.inner.held);
            (
                held.document.clone(),
                held.phase,
                held.carrier.clone(),
                held.unsaved,
            )
        };
        let activity = carrier
            .filter(|_| phase == MobileStandingPhase::Sharing)
            .and_then(|carrier| carrier.activity());
        let phase = if phase == MobileStandingPhase::Sharing && activity.is_none() {
            MobileStandingPhase::Waiting
        } else {
            phase
        };
        let (ended, ended_device) = document
            .ended
            .map(|ended| (ended.reason.into(), ended.device.to_string()))
            .unzip();
        let exposure = locked(&self.inner.exposed).clone();
        let session_readable = phase == MobileStandingPhase::Sharing
            && exposure.is_some_and(|exposure| exposure.shown());
        MobileStandingStatus {
            phase,
            grant: document.grant.map(Into::into),
            activity,
            ended,
            ended_device,
            unsaved,
            session_readable,
        }
    }

    /// Every read over a share of this phone, also over a timed one.
    pub fn accesses(&self) -> MobileEndpointAccesses {
        let (rows, dropped, _) = self.inner.shared.diagnostics.accesses();
        MobileEndpointAccesses {
            rows: rows.into_iter().map(Into::into).collect(),
            dropped,
        }
    }

    /// Before the core or its storage goes away. The grant stays stored and
    /// nothing is written after this returns.
    pub fn retire(&self) {
        self.inner.halt();
        self.inner.save(false);
        locked(&self.inner.saving).closed = true;
    }
}

impl From<StandingGrant> for MobileStandingGrant {
    fn from(grant: StandingGrant) -> Self {
        Self {
            device: grant.viewer.device.to_string(),
            node: grant.viewer.node.to_string(),
            key_fingerprint: hex::encode(grant.viewer.key_fingerprint),
            domain: grant.domain.into(),
            allow_subscribe: grant.terms.rights.subscribe,
            allow_capture: grant.terms.rights.capture,
            since_ms: grant.since,
            session: grant.terms.session.map(|session| session.to_string()),
        }
    }
}

impl From<StandingEnd> for MobileStandingEnd {
    fn from(end: StandingEnd) -> Self {
        match end {
            StandingEnd::Withdrawn => Self::Withdrawn,
            StandingEnd::DeviceRevoked => Self::DeviceRevoked,
            StandingEnd::NotOwnerDevice => Self::NotOwnerDevice,
        }
    }
}

impl From<Access> for MobileEndpointAccess {
    fn from(access: Access) -> Self {
        let Access {
            viewer,
            kind,
            first_ms,
            last_ms,
            count,
        } = access;
        Self {
            viewer,
            kind: match kind {
                AccessKind::Status => MobileEndpointAccessKind::Status,
                AccessKind::Events => MobileEndpointAccessKind::Events,
                AccessKind::LiveView => MobileEndpointAccessKind::LiveView,
                AccessKind::Recording => MobileEndpointAccessKind::Recording,
                AccessKind::File => MobileEndpointAccessKind::File,
            },
            first_ms,
            last_ms,
            count,
        }
    }
}

impl From<EndpointPresence> for MobileEndpointPresence {
    fn from(presence: EndpointPresence) -> Self {
        match presence {
            EndpointPresence::Reachable => Self::Reachable,
            EndpointPresence::Starting => Self::Starting,
            EndpointPresence::Suspended => Self::Suspended,
            EndpointPresence::Offline => Self::Offline,
            EndpointPresence::Unknown => Self::Unknown,
        }
    }
}

impl From<EndpointFeature> for MobileEndpointFeature {
    fn from(feature: EndpointFeature) -> Self {
        match feature {
            EndpointFeature::Snapshot => Self::Snapshot,
            EndpointFeature::Subscribe => Self::Subscribe,
            EndpointFeature::Capture => Self::Capture,
            EndpointFeature::Inspect => Self::Inspect,
            EndpointFeature::Presence => Self::Presence,
        }
    }
}

impl From<DiagnosticRights> for MobileEndpointRights {
    fn from(rights: DiagnosticRights) -> Self {
        let DiagnosticRights {
            read,
            subscribe,
            capture,
            export,
            action,
        } = rights;
        Self {
            read,
            subscribe,
            capture,
            export,
            action,
        }
    }
}

impl MobileEndpointPurpose {
    fn stated(self) -> Option<CapturePurpose> {
        match self {
            Self::Stalled => Some(CapturePurpose::Stalled),
            Self::Slow => Some(CapturePurpose::Slow),
            Self::Connection => Some(CapturePurpose::Connection),
            Self::Other => Some(CapturePurpose::Other),
            Self::Unstated => None,
        }
    }
}

impl From<Option<CapturePurpose>> for MobileEndpointPurpose {
    fn from(purpose: Option<CapturePurpose>) -> Self {
        match purpose {
            Some(CapturePurpose::Stalled) => Self::Stalled,
            Some(CapturePurpose::Slow) => Self::Slow,
            Some(CapturePurpose::Connection) => Self::Connection,
            Some(CapturePurpose::Other) => Self::Other,
            None => Self::Unstated,
        }
    }
}

impl From<DiagnosticDestination> for MobileEndpointDestination {
    fn from(destination: DiagnosticDestination) -> Self {
        match destination {
            DiagnosticDestination::Viewer => Self::Viewer,
            DiagnosticDestination::File => Self::File,
        }
    }
}

impl From<DiagnosticSensitivity> for MobileEndpointSensitivity {
    fn from(sensitivity: DiagnosticSensitivity) -> Self {
        match sensitivity {
            DiagnosticSensitivity::Status => Self::Status,
            DiagnosticSensitivity::Progress => Self::Progress,
        }
    }
}

impl From<DiagnosticStage> for MobileEndpointStage {
    fn from(stage: DiagnosticStage) -> Self {
        match stage {
            DiagnosticStage::Attached => Self::Attached,
            DiagnosticStage::Detached => Self::Detached,
            DiagnosticStage::TurnStarted => Self::TurnStarted,
            DiagnosticStage::TurnCompleted => Self::TurnCompleted,
            DiagnosticStage::TurnAborted => Self::TurnAborted,
            DiagnosticStage::TurnFailed => Self::TurnFailed,
            DiagnosticStage::AnswerProgress => Self::AnswerProgress,
            DiagnosticStage::ReasoningProgress => Self::ReasoningProgress,
            DiagnosticStage::Reattach => Self::Reattach,
            DiagnosticStage::Refresh => Self::Refresh,
            DiagnosticStage::EndOfStream => Self::EndOfStream,
            DiagnosticStage::ConnectionError => Self::ConnectionError,
            DiagnosticStage::ProtocolError => Self::ProtocolError,
            DiagnosticStage::Revoked => Self::Revoked,
            DiagnosticStage::Connecting => Self::Connecting,
            DiagnosticStage::Connected => Self::Connected,
            DiagnosticStage::Cancelled => Self::Cancelled,
            DiagnosticStage::Disconnected => Self::Disconnected,
            DiagnosticStage::WaitingForApproval => Self::WaitingForApproval,
            DiagnosticStage::WaitingForChild => Self::WaitingForChild,
            DiagnosticStage::Queued => Self::Queued,
            DiagnosticStage::Idle => Self::Idle,
            DiagnosticStage::ProviderRequestStarted => Self::ProviderRequestStarted,
            DiagnosticStage::ProviderFirstByte => Self::ProviderFirstByte,
            DiagnosticStage::ProviderStreamFinished => Self::ProviderStreamFinished,
            DiagnosticStage::ReducerApplied => Self::ReducerApplied,
            DiagnosticStage::FrameRendered => Self::FrameRendered,
            DiagnosticStage::UiStalled => Self::UiStalled,
        }
    }
}

impl From<SessionOwner> for MobileEndpointOwner {
    fn from(owner: SessionOwner) -> Self {
        match owner {
            SessionOwner::Server => Self::Server,
            SessionOwner::Device => Self::Device,
        }
    }
}

impl From<ApprovalClass> for MobileEndpointApprovalKind {
    fn from(kind: ApprovalClass) -> Self {
        match kind {
            ApprovalClass::Command => Self::Command,
            ApprovalClass::Patch => Self::Patch,
            ApprovalClass::Tool => Self::Tool,
            ApprovalClass::Question => Self::Question,
        }
    }
}

impl From<PendingApproval> for MobileEndpointApproval {
    fn from(pending: PendingApproval) -> Self {
        Self {
            id: pending.id.to_string(),
            kind: pending.kind.into(),
        }
    }
}

impl From<WorkCounts> for MobileEndpointWork {
    fn from(counts: WorkCounts) -> Self {
        let WorkCounts {
            running,
            waiting,
            done,
            failed,
        } = counts;
        Self {
            running,
            waiting,
            done,
            failed,
        }
    }
}

impl From<ProviderClass> for MobileEndpointProvider {
    fn from(class: ProviderClass) -> Self {
        match class {
            ProviderClass::Local => Self::Local,
            ProviderClass::Remote => Self::Remote,
        }
    }
}

/// Splits one observation, because UniFFI has no generic records. `at` is the
/// time of the inspection, from which all ages count back.
fn observed<T, U>(
    value: Observed<T>,
    at: u64,
    map: impl FnOnce(T) -> U,
) -> (Option<U>, MobileEndpointMark) {
    use MobileEndpointCertainty as Certainty;
    let (value, certainty, age_ms) = match value {
        Observed::Known { value, age_ms } => (Some(map(value)), Certainty::Known, age_ms),
        Observed::Partial { value, age_ms } => (Some(map(value)), Certainty::Partial, age_ms),
        Observed::Stale { value, age_ms } => (Some(map(value)), Certainty::Stale, age_ms),
        Observed::Unknown => (None, Certainty::Unknown, 0),
    };
    let mark = MobileEndpointMark {
        certainty,
        observed_at_ms: at.saturating_sub(age_ms),
    };
    (value, mark)
}

impl From<WaitReason> for MobileEndpointWaitReason {
    fn from(reason: WaitReason) -> Self {
        match reason {
            WaitReason::Approval => Self::Approval,
            WaitReason::Question => Self::Question,
            WaitReason::Child => Self::Child,
            WaitReason::Queue => Self::Queue,
            WaitReason::ModelStart => Self::ModelStart,
            WaitReason::ModelOutput => Self::ModelOutput,
            WaitReason::NoProgress => Self::NoProgress,
            WaitReason::Connection => Self::Connection,
            WaitReason::Interrupted => Self::Interrupted,
            WaitReason::Failed => Self::Failed,
            WaitReason::Closed => Self::Closed,
        }
    }
}

impl From<RecoveryProposal> for MobileRecoveryProposal {
    fn from(proposal: RecoveryProposal) -> Self {
        Self {
            action: match proposal.action {
                RecoveryAction::ReconnectViewer => MobileRecoveryAction::ReconnectViewer,
                RecoveryAction::InterruptTurn => MobileRecoveryAction::InterruptTurn,
                RecoveryAction::CancelJob => MobileRecoveryAction::CancelJob,
            },
            reversible: proposal.reversible,
        }
    }
}

impl From<RecoveryVerification> for MobileRecoveryVerification {
    fn from(check: RecoveryVerification) -> Self {
        match check {
            RecoveryVerification::Recovered => Self::Recovered,
            RecoveryVerification::NotRecovered => Self::NotRecovered,
            RecoveryVerification::Unverified => Self::Unverified,
        }
    }
}

/// The age belongs to the same answer. It proves that a turn makes no progress.
fn inspected(inspect: SessionInspect, last_event_age_ms: Option<u64>) -> MobileEndpointInspection {
    let reason = inspect.wait_reason(last_event_age_ms).map(Into::into);
    let recovery = propose_recovery(&inspect, last_event_age_ms).map(Into::into);
    // The shown state has no depth.
    let queue_depth = match inspect.state.value() {
        Some(HostedState::Queued { depth }) => Some(*depth),
        _ => None,
    };
    let at = inspect.observed_at;
    let (attached, attached_mark) = observed(inspect.attached, at, |attached| attached);
    let (state, state_mark) = observed(inspect.state, at, |state| {
        crate::types::mobile_state(&state)
    });
    let (stage, stage_mark) = observed(inspect.stage, at, Into::into);
    let (approval, approval_mark) = observed(inspect.approval, at, |pending| {
        pending.map(MobileEndpointApproval::from)
    });
    let (workers, workers_mark) = observed(inspect.workers, at, Into::into);
    let (jobs, jobs_mark) = observed(inspect.jobs, at, Into::into);
    let (provider_class, provider_class_mark) = observed(inspect.provider_class, at, Into::into);
    let (provider_stage, provider_stage_mark) = observed(inspect.provider_stage, at, Into::into);
    MobileEndpointInspection {
        session: inspect.session.to_string(),
        owner: inspect.owner.into(),
        attached,
        attached_mark,
        state,
        state_mark,
        stage,
        stage_mark,
        approval: approval.flatten(),
        approval_mark,
        workers,
        workers_mark,
        jobs,
        jobs_mark,
        provider_class,
        provider_class_mark,
        provider_stage,
        provider_stage_mark,
        queue_depth,
        reason,
        recovery,
        recovery_check: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::local_assistant_sessions::exposure::tests::{exposed, open_chats};
    use harw_protocol::endpoint::{
        BUNDLE_FORMAT, BundleManifest, CorrelatedPage, DiagnosticBundle, DiagnosticDomain,
        DiagnosticEvent, DiagnosticEventV2, LastProgress,
    };
    use harw_types::{ApprovalId, DeviceId, TenantId};

    fn viewer() -> Result<DiagnosticViewer, Box<dyn std::error::Error>> {
        Ok(DiagnosticViewer {
            tenant: TenantId::try_from_str("tenant")?,
            device: DeviceId::try_from_str("viewer-device")?,
            node: NodeId::try_from_str("viewer")?,
            key_fingerprint: [7; 32],
            membership_revision: 9,
        })
    }

    fn target() -> Result<EndpointRef, Box<dyn std::error::Error>> {
        Ok(EndpointRef {
            node: NodeId::try_from_str("phone")?,
            runtime_epoch: 1,
            grant_revision: 2,
            route_epoch: 3,
        })
    }

    #[test]
    fn a_suspended_row_keeps_its_identity_but_accepts_no_query()
    -> Result<(), Box<dyn std::error::Error>> {
        let detail = EndpointDescriptorV2 {
            target: target()?,
            kind: EndpointKind::Android,
            domain: DiagnosticDomain::Stream,
            tenant: TenantId::try_from_str("tenant")?,
            issuer: NodeId::try_from_str("server")?,
            owner: "owner".into(),
            device: Some(DeviceId::try_from_str("phone-device")?),
            protocol: 2,
            features: vec![EndpointFeature::Snapshot, EndpointFeature::Presence],
            presence: EndpointPresence::Suspended,
            observed_at: 1_700_000_000_000,
            remaining_secs: 60,
            rights: DiagnosticRights::default(),
        };
        let row = Row {
            base: detail.to_v1(),
            detail: Some(detail),
        };
        let shown = MobileEndpoint::visible(&row, &viewer()?);
        assert!(shown.presence == Some(MobileEndpointPresence::Suspended));
        assert!(!shown.allow_capture);
        assert_eq!(shown.tenant, "tenant");
        assert_eq!(shown.issuer.as_deref(), Some("server"));
        assert_eq!(shown.owner.as_deref(), Some("owner"));
        assert_eq!(shown.device.as_deref(), Some("phone-device"));
        assert_eq!(shown.protocol, Some(2));
        assert_eq!(shown.observed_at_ms, Some(1_700_000_000_000));
        assert!(
            shown.features
                == [
                    MobileEndpointFeature::Snapshot,
                    MobileEndpointFeature::Presence
                ]
        );
        for operation in [
            Op::Status,
            Op::StartCapture {
                id: 1,
                duration_secs: 10,
            },
            Op::Capabilities,
        ] {
            assert!(!row.allows(&operation));
        }
        Ok(())
    }

    #[test]
    fn a_v1_row_reports_nothing_new_and_stays_usable() -> Result<(), Box<dyn std::error::Error>> {
        let row = Row {
            base: EndpointDescriptor {
                target: target()?,
                kind: EndpointKind::Android,
                domain: DiagnosticDomain::Stream,
                allow_capture: false,
                remaining_secs: 60,
            },
            detail: None,
        };
        let shown = MobileEndpoint::visible(&row, &viewer()?);
        assert_eq!(shown.tenant, "tenant");
        assert!(shown.issuer.is_none() && shown.owner.is_none() && shown.device.is_none());
        assert!(shown.protocol.is_none() && shown.features.is_empty());
        assert!(shown.presence.is_none() && shown.observed_at_ms.is_none());
        assert!(shown.rights.is_none());
        assert!(row.allows(&Op::Status));
        assert!(!row.allows(&Op::Capabilities));
        Ok(())
    }

    #[test]
    fn capabilities_reply_keeps_the_exact_rights() -> Result<(), Box<dyn std::error::Error>> {
        let mut terms = GrantTerms::legacy(true);
        terms.rights.subscribe = false;
        terms.max_events = 40;
        let reply = MobileEndpointReply::from_reply(Reply::Capabilities {
            protocol: 2,
            features: vec![EndpointFeature::Capture],
            terms: terms.clone(),
            remaining_secs: 30,
        });
        assert!(matches!(reply.status, MobileEndpointStatus::Ready));
        assert!(reply.captures.is_none() && reply.remaining_secs.is_none());
        let capabilities = reply.capabilities.ok_or("capabilities missing")?;
        assert_eq!(capabilities.protocol, 2);
        assert_eq!(capabilities.remaining_secs, 30);
        assert!(capabilities.features == [MobileEndpointFeature::Capture]);
        assert!(
            capabilities.rights
                == MobileEndpointRights {
                    read: true,
                    subscribe: false,
                    capture: true,
                    export: false,
                    action: false,
                }
        );
        assert!(capabilities.destinations == [MobileEndpointDestination::Viewer]);
        assert!(capabilities.sensitivity == Some(MobileEndpointSensitivity::Progress));
        assert_eq!(capabilities.max_events, 40);
        assert_eq!(capabilities.max_bytes, terms.max_bytes);
        Ok(())
    }

    fn inspected() -> Result<SessionInspect, Box<dyn std::error::Error>> {
        Ok(SessionInspect {
            session: SessionId::try_from_str("session")?,
            owner: SessionOwner::Server,
            observed_at: 1_700_000_000_000,
            attached: Observed::Known {
                value: false,
                age_ms: 0,
            },
            state: Observed::Known {
                value: HostedState::WaitingForApproval,
                age_ms: 5,
            },
            stage: Observed::Known {
                value: DiagnosticStage::WaitingForApproval,
                age_ms: 5,
            },
            approval: Observed::Known {
                value: Some(PendingApproval {
                    id: ApprovalId::try_from_str("approval")?,
                    kind: ApprovalClass::Patch,
                }),
                age_ms: 300,
            },
            workers: Observed::Unknown,
            jobs: Observed::Partial {
                value: WorkCounts::default(),
                age_ms: 40,
            },
            provider_class: Observed::Known {
                value: ProviderClass::Remote,
                age_ms: 0,
            },
            provider_stage: Observed::Stale {
                value: DiagnosticStage::ProviderStreamFinished,
                age_ms: 1_200,
            },
        })
    }

    fn mark(certainty: MobileEndpointCertainty, observed_at_ms: u64) -> MobileEndpointMark {
        MobileEndpointMark {
            certainty,
            observed_at_ms,
        }
    }

    #[test]
    fn a_full_inspection_keeps_every_certainty_and_its_time()
    -> Result<(), Box<dyn std::error::Error>> {
        use MobileEndpointCertainty::{Known, Partial, Stale, Unknown};
        let at = 1_700_000_000_000;
        let reply = MobileEndpointReply::from_reply(Reply::InspectionV2 {
            last_event_age_ms: Some(5),
            inspect: Box::new(inspected()?),
        });
        assert!(matches!(reply.status, MobileEndpointStatus::Ready));
        assert!(reply.session.is_none());
        assert_eq!(reply.last_event_age_ms, Some(5));
        let shown = reply.inspection.ok_or("inspection missing")?;
        assert_eq!(shown.session, "session");
        assert!(shown.owner == MobileEndpointOwner::Server);
        assert_eq!(shown.attached, Some(false));
        assert!(shown.attached_mark == mark(Known, at));
        assert_eq!(shown.state, Some(MobileSessionState::WaitingForApproval));
        assert!(shown.state_mark == mark(Known, at - 5));
        assert!(matches!(
            shown.stage,
            Some(MobileEndpointStage::WaitingForApproval)
        ));
        assert!(shown.stage_mark == mark(Known, at - 5));
        let approval = shown.approval.ok_or("approval missing")?;
        assert_eq!(approval.id, "approval");
        assert!(approval.kind == MobileEndpointApprovalKind::Patch);
        assert!(shown.approval_mark == mark(Known, at - 300));
        // Unknown work is not zero work, and zero known work is not unknown.
        assert!(shown.workers.is_none());
        assert!(shown.workers_mark == mark(Unknown, at));
        assert!(
            shown.jobs
                == Some(MobileEndpointWork {
                    running: 0,
                    waiting: 0,
                    done: 0,
                    failed: 0,
                })
        );
        assert!(shown.jobs_mark == mark(Partial, at - 40));
        assert!(shown.provider_class == Some(MobileEndpointProvider::Remote));
        assert!(shown.provider_class_mark == mark(Known, at));
        assert!(matches!(
            shown.provider_stage,
            Some(MobileEndpointStage::ProviderStreamFinished)
        ));
        assert!(shown.provider_stage_mark == mark(Stale, at - 1_200));
        Ok(())
    }

    #[test]
    fn the_display_stages_keep_their_names_and_no_page_becomes_a_reply()
    -> Result<(), Box<dyn std::error::Error>> {
        assert!(matches!(
            [
                DiagnosticStage::ReducerApplied,
                DiagnosticStage::FrameRendered,
                DiagnosticStage::UiStalled,
            ]
            .map(MobileEndpointStage::from),
            [
                MobileEndpointStage::ReducerApplied,
                MobileEndpointStage::FrameRendered,
                MobileEndpointStage::UiStalled,
            ]
        ));
        let id = CorrelationId::new(5).ok_or("zero")?;
        let reply = MobileEndpointReply::from_reply(Reply::Correlated {
            page: Box::new(stalled_page(id)),
        });
        assert!(matches!(reply.status, MobileEndpointStatus::Unavailable));
        assert!(reply.events.is_empty() && reply.cursor.is_none());
        Ok(())
    }

    #[test]
    fn a_file_is_shown_exactly_as_it_is_saved() -> Result<(), Box<dyn std::error::Error>> {
        let manifest = BundleManifest {
            format: BUNDLE_FORMAT,
            kind: EndpointKind::Android,
            domain: DiagnosticDomain::Stream,
            runtime_epoch: 1,
            grant_revision: 2,
            created_at: None,
            elapsed_ms: 9_000,
            destination: DiagnosticDestination::File,
            retention_secs: 30,
            captures: Vec::new(),
            dropped: 3,
            omitted: 4,
            gap: false,
        };
        let events = vec![DiagnosticEvent {
            sequence: 8,
            elapsed_ms: 8_500,
            stage: DiagnosticStage::Refresh,
        }];
        let bundle = DiagnosticBundle::fit(manifest, None, events).ok_or("bundle")?;
        let text = bundle.document().ok_or("document")?;
        let digest = bundle.digest().ok_or("digest")?;
        let reply = MobileEndpointReply::from_reply(Reply::Bundle {
            digest,
            bundle: Box::new(bundle),
        });
        assert!(matches!(reply.status, MobileEndpointStatus::Ready));
        assert!(reply.events.is_empty() && reply.dropped.is_none());
        let file = reply.file.ok_or("file missing")?;
        assert_eq!(file.text, text);
        assert_eq!(file.digest.parse::<ContentDigest>()?, digest);
        assert_eq!((file.events, file.missing, file.gap), (1, 7, true));
        Ok(())
    }

    #[test]
    fn only_a_v2_row_with_the_export_right_offers_a_file() -> Result<(), Box<dyn std::error::Error>>
    {
        let detail = EndpointDescriptorV2 {
            target: target()?,
            kind: EndpointKind::Android,
            domain: DiagnosticDomain::Stream,
            tenant: TenantId::try_from_str("tenant")?,
            issuer: NodeId::try_from_str("server")?,
            owner: "owner".into(),
            device: Some(DeviceId::try_from_str("phone-device")?),
            protocol: 2,
            features: vec![EndpointFeature::Snapshot],
            presence: EndpointPresence::Reachable,
            observed_at: 1_700_000_000_000,
            remaining_secs: 60,
            rights: DiagnosticRights {
                read: true,
                export: true,
                ..DiagnosticRights::default()
            },
        };
        let mut unstated = detail.clone();
        unstated.rights.export = false;
        let mut older = detail.clone();
        older.protocol = 1;
        let base = detail.to_v1();
        for (detail, allowed) in [
            (Some(detail), true),
            (Some(unstated), false),
            (Some(older), false),
            (None, false),
        ] {
            let row = Row {
                base: base.clone(),
                detail,
            };
            assert!(row.allows(&Op::Status));
            for operation in [
                Op::BundlePreview {
                    captures: Vec::new(),
                    destination: DiagnosticDestination::File,
                    retention_secs: 30,
                },
                Op::BundleExport {
                    digest: ContentDigest::of(b"file"),
                },
            ] {
                assert_eq!(row.allows(&operation), allowed);
            }
        }
        Ok(())
    }

    /// A phone which received data, showed nothing and knows no event time.
    fn stalled_page(id: CorrelationId) -> CorrelatedPage {
        CorrelatedPage {
            id,
            source_epoch: 3,
            elapsed_ms: 9_000,
            session: None,
            last: LastProgress {
                ui: Observed::Known {
                    value: DiagnosticStage::UiStalled,
                    age_ms: 0,
                },
                stream: Observed::Unknown,
                server: Observed::Unknown,
            },
            cursor: 4,
            gap: true,
            remaining_secs: 20,
            events: vec![DiagnosticEventV2 {
                source_epoch: 3,
                sequence: 4,
                elapsed_ms: 8_500,
                wall_time: None,
                uncertainty_ms: None,
                alias: None,
                stage: DiagnosticStage::UiStalled,
            }],
        }
    }

    #[test]
    fn a_comparison_never_shows_unknown_as_zero() -> Result<(), Box<dyn std::error::Error>> {
        use MobileEndpointCertainty::{Known, Unknown};
        let id = CorrelationId::new(5).ok_or("zero")?;
        let mut phone = SourceView::new(EndpointKind::Android, id);
        let mut server = SourceView::new(EndpointKind::Server, id);
        let page = Box::new(stalled_page(id));
        phone.apply(100, 140, Reply::Correlated { page });
        server.lose();
        let shown = MobileEndpointCompared::new(&phone, &server);
        assert_eq!(shown.finding, MobileEndpointFinding::Phone);
        assert_eq!(shown.same_chat, None);
        assert!(shown.ui.certainty == Known);
        // A known age of zero stays apart from an unknown one.
        assert_eq!(shown.ui.age_ms, Some(0));
        for lane in [shown.stream, shown.server] {
            assert!(lane.stage.is_none() && lane.certainty == Unknown);
            assert_eq!(lane.age_ms, None);
        }
        assert_eq!(
            (shown.phone_source, shown.server_source),
            (
                MobileEndpointSource {
                    state: MobileEndpointSourceState::Reading,
                    gap: true,
                },
                MobileEndpointSource {
                    state: MobileEndpointSourceState::Lost,
                    gap: false,
                },
            )
        );
        assert_eq!(shown.events.len(), 1);
        assert!(shown.events[0].phone);
        assert_eq!(shown.events[0].earliest_ms, None);
        assert_eq!(shown.events[0].round, None);
        Ok(())
    }

    #[test]
    fn no_pending_approval_differs_from_an_unknown_one() -> Result<(), Box<dyn std::error::Error>> {
        let mut inspect = inspected()?;
        inspect.approval = Observed::Known {
            value: None,
            age_ms: 7,
        };
        let at = inspect.observed_at;
        let none = super::inspected(inspect.clone(), None);
        assert!(none.approval.is_none());
        assert!(none.approval_mark == mark(MobileEndpointCertainty::Known, at - 7));
        inspect.approval = Observed::Unknown;
        let unknown = super::inspected(inspect, None);
        assert!(unknown.approval.is_none());
        assert!(unknown.approval_mark == mark(MobileEndpointCertainty::Unknown, at));
        Ok(())
    }

    #[test]
    fn an_inspection_names_its_queue_and_its_reason() -> Result<(), Box<dyn std::error::Error>> {
        use MobileEndpointWaitReason as Reason;
        let state = |state| Observed::Known {
            value: state,
            age_ms: 5,
        };
        let mut inspect = inspected()?;
        let shown = super::inspected(inspect.clone(), None);
        assert_eq!(shown.reason, Some(Reason::Approval));
        assert_eq!(shown.queue_depth, None);

        inspect.approval = Observed::Unknown;
        inspect.stage = Observed::Unknown;
        inspect.state = state(HostedState::Queued { depth: 4 });
        let reply = MobileEndpointReply::from_reply(Reply::InspectionV2 {
            last_event_age_ms: None,
            inspect: Box::new(inspect.clone()),
        });
        let shown = reply.inspection.ok_or("inspection")?;
        assert_eq!(shown.reason, Some(Reason::Queue));
        assert_eq!(shown.queue_depth, Some(4));

        // Without the age of the last step nothing proves that a turn hangs.
        inspect.state = state(HostedState::Running);
        for (age, reason) in [(None, None), (Some(60_000), Some(Reason::NoProgress))] {
            let shown = super::inspected(inspect.clone(), age);
            assert_eq!((shown.reason, shown.queue_depth), (reason, None));
        }
        inspect.state = Observed::Unknown;
        let shown = super::inspected(inspect, Some(60_000));
        assert!(shown.state.is_none() && shown.reason.is_none());
        Ok(())
    }

    #[test]
    fn a_suggestion_is_checked_by_the_next_inspection_only()
    -> Result<(), Box<dyn std::error::Error>> {
        use RecoveryVerification::{NotRecovered, Recovered, Unverified};
        let target = target()?;
        let mut stalled = inspected()?;
        stalled.approval = Observed::Unknown;
        stalled.stage = Observed::Unknown;
        stalled.state = Observed::Known {
            value: HostedState::Running,
            age_ms: 0,
        };
        let at = stalled.observed_at;
        let reply = |inspect: &SessionInspect, last_event_age_ms| Reply::InspectionV2 {
            last_event_age_ms,
            inspect: Box::new(inspect.clone()),
        };
        let mut kept = None;
        let first = reply(&stalled, Some(60_000));
        assert_eq!(follow_up(&mut kept, &target, &first), None);
        assert_eq!(
            MobileEndpointReply::from_reply(first)
                .inspection
                .and_then(|shown| shown.recovery),
            Some(MobileRecoveryProposal {
                action: MobileRecoveryAction::InterruptTurn,
                reversible: false,
            })
        );

        // Without a new suggestion the old one keeps its time.
        let mut later = stalled.clone();
        later.observed_at = at + 1;
        assert_eq!(
            follow_up(&mut kept, &target, &reply(&later, None)),
            Some(Unverified)
        );
        assert_eq!(kept.as_ref().map(|old| old.before_ms), Some(at));
        assert_eq!(
            follow_up(&mut kept, &target, &reply(&later, Some(60_001))),
            Some(NotRecovered)
        );
        assert_eq!(kept.as_ref().map(|old| old.before_ms), Some(at + 1));

        later.observed_at = at + 2;
        later.state = Observed::Known {
            value: HostedState::Idle,
            age_ms: 0,
        };
        assert_eq!(
            follow_up(&mut kept, &target, &reply(&later, None)),
            Some(Recovered)
        );
        assert!(kept.is_none());

        // Another session or a reply without a full inspection drops it.
        let first = reply(&stalled, Some(60_000));
        follow_up(&mut kept, &target, &first);
        let mut other = stalled.clone();
        other.session = SessionId::try_from_str("other")?;
        assert_eq!(follow_up(&mut kept, &target, &reply(&other, None)), None);
        assert!(kept.is_none());
        follow_up(&mut kept, &target, &first);
        assert_eq!(follow_up(&mut kept, &target, &Reply::Unavailable), None);
        assert!(kept.is_none());
        Ok(())
    }

    #[test]
    fn the_short_inspection_of_a_v1_server_stays_as_it_was()
    -> Result<(), Box<dyn std::error::Error>> {
        let reply = MobileEndpointReply::from_reply(Reply::Inspection {
            session: SessionId::try_from_str("session")?,
            state: HostedState::WaitingForChild,
            last_event_age_ms: None,
        });
        assert_eq!(reply.session, Some(MobileSessionState::WaitingForChild));
        assert!(reply.last_event_age_ms.is_none());
        assert!(reply.inspection.is_none());
        Ok(())
    }

    #[test]
    fn the_directory_row_alone_selects_the_full_inspection()
    -> Result<(), Box<dyn std::error::Error>> {
        let session = SessionId::try_from_str("session")?;
        let full = Op::InspectV2 {
            session: session.clone(),
        };
        let short = Op::Inspect {
            session: session.clone(),
        };
        let target = target()?;
        let detail = EndpointDescriptorV2 {
            issuer: target.node.clone(),
            target,
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Stream,
            tenant: TenantId::try_from_str("tenant")?,
            owner: "owner".into(),
            device: None,
            protocol: 2,
            features: vec![EndpointFeature::Inspect],
            presence: EndpointPresence::Reachable,
            observed_at: 1_700_000_000_000,
            remaining_secs: 60,
            rights: DiagnosticRights {
                read: true,
                ..DiagnosticRights::default()
            },
        };
        let v2 = Row {
            base: detail.to_v1(),
            detail: Some(detail.clone()),
        };
        assert!(v2.allows(&full));
        assert_eq!(v2.inspect(session.clone()), full);
        let v1 = Row {
            base: detail.to_v1(),
            detail: None,
        };
        assert!(!v1.allows(&full) && v1.allows(&short));
        assert_eq!(v1.inspect(session.clone()), short);
        let older = Row {
            base: detail.to_v1(),
            detail: Some(EndpointDescriptorV2 {
                protocol: 1,
                ..detail
            }),
        };
        assert_eq!(older.inspect(session), short);
        Ok(())
    }

    #[test]
    fn an_unstated_purpose_is_shown_but_never_requested() {
        for purpose in [
            CapturePurpose::Stalled,
            CapturePurpose::Slow,
            CapturePurpose::Connection,
            CapturePurpose::Other,
        ] {
            assert_eq!(
                MobileEndpointPurpose::from(Some(purpose)).stated(),
                Some(purpose)
            );
        }
        assert!(MobileEndpointPurpose::from(None) == MobileEndpointPurpose::Unstated);
        assert_eq!(MobileEndpointPurpose::Unstated.stated(), None);
    }

    #[derive(Default)]
    struct Memory {
        document: Mutex<Option<String>>,
        broken: AtomicBool,
    }

    impl Memory {
        fn grant(&self, core: &MobileCore) -> Option<StandingGrant> {
            let key = harw_node_transport::node_key_fingerprint(&core.local.identity.public_key)?;
            let text = locked(&self.document).clone()?;
            StandingDocument::decode(&text, core.local.node_id(), &key)?.grant
        }
    }

    impl MobileStandingStore for Memory {
        fn load(&self) -> Option<String> {
            locked(&self.document).clone()
        }

        fn save(&self, document: String) -> bool {
            if self.broken.load(Ordering::Acquire) {
                return false;
            }
            *locked(&self.document) = Some(document);
            true
        }
    }

    fn phone() -> Result<Arc<MobileCore>, Box<dyn std::error::Error>> {
        let material = crate::generate_identity("Phone".into())?;
        Ok(MobileCore::new(material.private_key, "Phone".into())?)
    }

    fn reviewed(
        standing: &MobileStandingDiagnosis,
        id: u64,
        until: Instant,
    ) -> Result<(), Box<dyn std::error::Error>> {
        locked(&standing.inner.candidates).push(Candidate {
            id,
            viewer: viewer()?,
            server: NodeId::try_from_str("server")?,
            until,
        });
        Ok(())
    }

    #[test]
    fn a_withdrawn_grant_never_returns_from_a_file_that_was_not_replaced()
    -> Result<(), Box<dyn std::error::Error>> {
        let core = phone()?;
        let store = Arc::new(Memory::default());
        let standing = core.standing_diagnosis(store.clone())?;
        assert!(core.standing_diagnosis(store.clone()).is_err());
        assert!(standing.status().phase == MobileStandingPhase::None);
        let later = Instant::now() + REVIEW;
        reviewed(&standing, 1, later)?;
        reviewed(&standing, 2, later)?;
        standing.grant(1, Domain::Stream, true, false, None)?;
        let stored = store.grant(&core).ok_or("grant")?;
        assert!(stored.viewer == viewer()? && stored.terms == StandingGrant::terms(true, false));
        let status = standing.status();
        assert!(status.phase == MobileStandingPhase::Waiting && status.activity.is_none());
        let shown = status.grant.ok_or("grant")?;
        assert!(shown.device == "viewer-device" && shown.allow_capture && !shown.allow_subscribe);
        // One grant only, and a review is used once.
        assert!(
            standing
                .grant(2, Domain::Stream, false, false, None)
                .is_err()
        );

        store.broken.store(true, Ordering::Release);
        assert!(!standing.withdraw());
        let status = standing.status();
        assert!(status.grant.is_none() && status.unsaved && status.ended.is_none());
        assert_eq!(store.grant(&core), Some(stored));
        drop(standing);

        let standing = core.standing_diagnosis(store.clone())?;
        let status = standing.status();
        assert!(status.grant.is_none() && status.unsaved);
        store.broken.store(false, Ordering::Release);
        assert!(standing.withdraw());
        assert!(!standing.status().unsaved && store.grant(&core).is_none());
        Ok(())
    }

    #[test]
    fn a_grant_needs_a_fresh_review_and_a_stored_document() -> Result<(), Box<dyn std::error::Error>>
    {
        let core = phone()?;
        let store = Arc::new(Memory::default());
        let standing = core.standing_diagnosis(store.clone())?;
        let now = Instant::now();
        reviewed(&standing, 1, now)?;
        reviewed(&standing, 2, now + REVIEW)?;
        reviewed(&standing, 3, now + REVIEW)?;
        for id in [0, 1, 4] {
            assert!(standing.grant(id, Domain::Chat, false, true, None).is_err());
        }
        store.broken.store(true, Ordering::Release);
        assert!(standing.grant(2, Domain::Chat, false, true, None).is_err());
        let status = standing.status();
        assert!(status.grant.is_none() && status.unsaved);
        store.broken.store(false, Ordering::Release);
        assert!(standing.grant(2, Domain::Chat, false, true, None).is_err());
        standing.grant(3, Domain::Chat, false, true, None)?;
        assert!(!standing.status().unsaved);

        // Storage is not touched after the end of this owner.
        standing.retire();
        *locked(&store.document) = None;
        assert!(!standing.withdraw() && store.load().is_none());
        Ok(())
    }

    #[test]
    fn a_grant_names_one_chat_which_only_the_open_app_attaches()
    -> Result<(), Box<dyn std::error::Error>> {
        let core = phone()?;
        let local = phone()?;
        open_chats(&local, &["chat", "other"])?;
        let chat = exposed(&local, "chat").ok_or("chat")?;
        let other = exposed(&local, "other").ok_or("other")?;
        let store = Arc::new(Memory::default());
        let standing = core.standing_diagnosis(store.clone())?;
        assert!(!standing.attach_session(Some(Arc::clone(&chat))));
        assert!(!chat.inspectable());

        let later = Instant::now() + REVIEW;
        reviewed(&standing, 1, later)?;
        reviewed(&standing, 2, later)?;
        standing.grant(1, Domain::Chat, false, true, Some(Arc::clone(&chat)))?;
        // The grant alone does not make the chat readable.
        assert!(!chat.inspectable());
        let stored = store.grant(&core).ok_or("grant")?;
        assert_eq!(stored.terms.session.as_ref(), Some(chat.session()));
        let shown = standing.status().grant.ok_or("grant")?;
        assert_eq!(shown.session.as_deref(), Some("chat"));

        assert!(!standing.attach_session(Some(Arc::clone(&other))));
        assert!(!other.inspectable());
        assert!(standing.attach_session(Some(Arc::clone(&chat))));
        assert!(chat.inspectable());
        // Attached, but nobody is connected.
        assert!(!standing.status().session_readable);
        // A replacement hides the old object, and None only hides.
        let again = exposed(&local, "chat").ok_or("chat")?;
        assert!(standing.attach_session(Some(Arc::clone(&again))));
        assert!(!chat.inspectable() && again.inspectable());
        assert!(standing.attach_session(None) && !again.inspectable());
        assert!(standing.status().grant.is_some());

        assert!(standing.attach_session(Some(Arc::clone(&again))));
        assert!(standing.withdraw() && !again.inspectable());
        assert!(!standing.attach_session(Some(Arc::clone(&again))));

        // A chat which is gone uses up no review.
        open_chats(&local, &["other"])?;
        let gone = standing.grant(2, Domain::Chat, false, true, Some(again));
        assert!(gone.is_err());
        standing.grant(2, Domain::Chat, false, true, None)?;
        let stored = store.grant(&core).ok_or("grant")?;
        assert_eq!(stored.terms.session, None);
        // Exactly the document of an app which knows no chats.
        let text = locked(&store.document).clone().ok_or("document")?;
        assert!(!text.contains("session"));
        drop(standing);
        let standing = core.standing_diagnosis(store.clone())?;
        let shown = standing.status().grant.ok_or("grant")?;
        assert_eq!(shown.session, None);
        Ok(())
    }

    #[test]
    fn only_a_definite_end_removes_the_grant() -> Result<(), Box<dyn std::error::Error>> {
        let core = phone()?;
        let store = Arc::new(Memory::default());
        let standing = core.standing_diagnosis(store.clone())?;
        reviewed(&standing, 1, Instant::now() + REVIEW)?;
        standing.grant(1, Domain::Onion, false, true, None)?;
        let id = store.grant(&core).ok_or("grant")?.id;
        standing.inner.settle(id, MobileStandingPhase::Waiting);
        assert!(standing.status().grant.is_some());

        let runtime = core.runtime.as_ref().ok_or("runtime")?;
        let end = |id| runtime.block_on(standing.inner.finish(id, StandingEnd::DeviceRevoked));
        end(id.wrapping_add(1));
        assert!(standing.status().grant.is_some() && store.grant(&core).is_some());
        assert!(end(id));
        let status = standing.status();
        assert!(status.grant.is_none() && status.phase == MobileStandingPhase::None);
        assert_eq!(status.ended, Some(MobileStandingEnd::DeviceRevoked));
        assert_eq!(status.ended_device.as_deref(), Some("viewer-device"));
        assert!(store.grant(&core).is_none());
        Ok(())
    }
}
