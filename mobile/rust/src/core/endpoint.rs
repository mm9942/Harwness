//! Foreground-only remote diagnostics. A visit belongs to one active cloud
//! link. Reconnection, locking, route retirement or loss of the reverse poll
//! terminates it without retry. A separate foreground visit can be a viewer.
//! Pausing or withdrawing a share removes the local window at once. A v2 relay
//! is then told why in one bounded notice that is never retried.

use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use harw_protocol::{
    PortError,
    endpoint::{
        ApprovalClass, CapturePurpose, CaptureState, DiagnosticDestination,
        DiagnosticOperation as Op, DiagnosticResult as Reply, DiagnosticRights,
        DiagnosticSensitivity, DiagnosticStage, DiagnosticViewer, EndpointDelivery,
        EndpointDescriptor, EndpointDescriptorV2, EndpointFeature, EndpointKind, EndpointPresence,
        EndpointRef, EndpointRequest as Request, EndpointResponse as Response, GrantTerms,
        MAX_LEASE_SECS, Observed, PendingApproval, ProviderClass, SessionInspect, SessionOwner,
        WorkCounts, valid_code,
    },
};
use harw_session_remote::EndpointConnection;
use tokio::{runtime::Handle, sync::OwnedSemaphorePermit, time::Instant};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use super::{
    ConnectionPhase, ConnectionRoute, Domain, Link, MobileCore, MobileError, ServerProfile, Shared,
    route::OptionalOnionRoute,
};
use crate::MobileSessionState;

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
                result.inspection = Some((*inspect).into());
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
            Reply::Unavailable => result.status = Status::Unavailable,
            Reply::Busy => result.status = Status::Busy,
            Reply::Conflict => result.status = Status::Conflict,
        }
        result
    }
}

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
    local: harw_types::NodeId,
    local_key: [u8; 32],
    stop: CancellationToken,
    connection: EndpointConnection,
    revision: u64,
    epoch: u64,
    serving: AtomicBool,
    leaving: OnceLock<Farewell>,
    /// Independent of `stop`, so that saying goodbye does not cut the carrier.
    parting: CancellationToken,
    _permit: OwnedSemaphorePermit,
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
        if self.leaving.get().is_some() {
            return Err(MobileError::Revoked);
        }
        let carrier = Arc::clone(self);
        let task = self
            .runtime
            .spawn(async move { carrier.exchange(request).await });
        let response = AbortOnDropHandle::new(task)
            .await
            .map_err(|_| MobileError::Disconnected)?
            .map_err(|error| match error {
                PortError::Revoked => MobileError::Revoked,
                _ => MobileError::Disconnected,
            })?;
        if !self.current() {
            return Err(MobileError::Disconnected);
        }
        Ok(response)
    }

    async fn serve(
        &self,
        target: EndpointRef,
        viewer: DiagnosticViewer,
        window: &CancellationToken,
    ) {
        if self.connection.supports_v2() {
            let announced = self
                .exchange(Request::Announce {
                    target: target.clone(),
                    presence: EndpointPresence::Starting,
                })
                .await;
            if !matches!(announced, Ok(Response::Announced { .. })) {
                return;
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
            match response {
                Ok(Response::Idle { .. }) => {}
                Ok(Response::Command {
                    viewer: requester,
                    sequence,
                    operation,
                    ..
                }) if requester == viewer && previous.checked_add(1) == Some(sequence) => {
                    previous = sequence;
                    let result = self
                        .shared
                        .diagnostics
                        .remote_query(self.revision, operation);
                    completed = Some(EndpointDelivery { sequence, result });
                }
                _ => break,
            }
        }
    }
}

/// No JSON or source identity supplied by the UI is treated as authority.
#[derive(uniffi::Object)]
pub struct MobileEndpointVisit {
    carrier: Arc<Carrier>,
    viewer: OnceLock<DiagnosticViewer>,
    pending: Mutex<Option<Pending>>,
    directory: Mutex<Vec<Row>>,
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
                .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2))),
        )
        .try_acquire_owned()
        .map_err(|_| MobileError::Disconnected)?;
        let route = shared
            .dialer
            .auxiliary_onion_route(&profile)
            .map_err(|_| MobileError::Disconnected)?;
        let local = self.local.clone();
        let stop = link.stop.child_token();
        let runtime = self
            .runtime
            .as_ref()
            .ok_or(MobileError::Disconnected)?
            .handle()
            .clone();
        let task = runtime.clone().spawn(async move {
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
                profile: expected_profile,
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
                _permit: permit,
            });
            if !carrier.current() {
                return Err(MobileError::Disconnected);
            }
            Ok(Arc::new(MobileEndpointVisit {
                carrier,
                viewer: OnceLock::new(),
                pending: Mutex::default(),
                directory: Mutex::default(),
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
        if !self.carrier.current() {
            return None;
        }
        let (remaining_secs, captures, subscriptions, purposes) =
            self.carrier
                .shared
                .diagnostics
                .remote_activity(self.carrier.revision)?;
        Some(MobileEndpointActivity {
            remaining_secs,
            captures,
            subscriptions,
            purposes: purposes.into_iter().map(Into::into).collect(),
        })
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
        let review = MobileEndpointReview {
            review_id: id,
            tenant: viewer.tenant.to_string(),
            node: viewer.node.to_string(),
            device: viewer.device.to_string(),
            key_fingerprint: hex::encode(viewer.key_fingerprint),
            membership_revision: viewer.membership_revision,
        };
        *self.pending.lock().map_err(|_| MobileError::Disconnected)? =
            Some(Pending { id, code, viewer });
        Ok(review)
    }

    pub async fn share(
        &self,
        review_id: u64,
        domain: Domain,
        allow_capture: bool,
        duration_secs: u16,
        allow_subscribe: bool,
    ) -> Result<(), MobileError> {
        let carrier = Arc::clone(&self.carrier);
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
        // A v1 relay cannot parse the provider milestones.
        let milestones = carrier.connection.supports_v2();
        // `remote_stop` cancels this token. The carrier has to outlive it.
        let window = carrier.stop.child_token();
        if target.node != carrier.local
            || !carrier.current()
            || Instant::now() >= deadline
            || !carrier
                .shared
                .diagnostics
                .remote_start(endpoint, terms, milestones, window.clone())
        {
            carrier.stop();
            return Err(MobileError::Disconnected);
        }
        carrier.serving.store(true, Ordering::Release);
        let runtime = carrier.runtime.clone();
        runtime.spawn(async move {
            tokio::select! {
                biased;
                ()=carrier.stop.cancelled()=>{},
                ()=carrier.route.lifetime.retired()=>{},
                ()=tokio::time::sleep_until(deadline)=>{},
                ()=async {
                    carrier.parting.cancelled().await;
                    tokio::time::sleep(FAREWELL).await;
                }=>{},
                ()=carrier.serve(target,pending.viewer,&window)=>{},
            }
            carrier.stop();
        });
        Ok(())
    }

    /// A failed v2 read is an error. It never falls back to a v1 read.
    pub async fn directory(&self) -> Result<MobileEndpointDirectory, MobileError> {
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
        if viewer.node != self.carrier.local
            || viewer.key_fingerprint != self.carrier.local_key
            || self.viewer.get_or_init(|| viewer.clone()) != &viewer
        {
            self.carrier.stop();
            return Err(MobileError::Revoked);
        }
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
    /// start/stop response with CaptureStatus on the original ID.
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
            Action::Inspect => {
                let Some(session) =
                    session.and_then(|id| harw_types::SessionId::try_from_str(&id).ok())
                else {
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
}

impl MobileEndpointVisit {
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

    async fn send(&self, row: Row, operation: Op) -> MobileEndpointReply {
        use MobileEndpointStatus as Status;
        let unavailable = || MobileEndpointReply::empty(Status::Unavailable);
        if !row.allows(&operation) {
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
        match self
            .carrier
            .rpc(Request::Query {
                target: row.base.target,
                operation,
            })
            .await
        {
            Ok(Response::Result { result, .. }) => MobileEndpointReply::from_reply(result),
            _ if mutating => MobileEndpointReply::empty(Status::Unconfirmed),
            _ => unavailable(),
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

impl From<SessionInspect> for MobileEndpointInspection {
    fn from(inspect: SessionInspect) -> Self {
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
        let (provider_class, provider_class_mark) =
            observed(inspect.provider_class, at, Into::into);
        let (provider_stage, provider_stage_mark) =
            observed(inspect.provider_stage, at, Into::into);
        Self {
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::{endpoint::DiagnosticDomain, session_wire::HostedState};
    use harw_types::{ApprovalId, DeviceId, NodeId, SessionId, TenantId};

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
    fn no_pending_approval_differs_from_an_unknown_one() -> Result<(), Box<dyn std::error::Error>> {
        let mut inspect = inspected()?;
        inspect.approval = Observed::Known {
            value: None,
            age_ms: 7,
        };
        let at = inspect.observed_at;
        let none = MobileEndpointInspection::from(inspect.clone());
        assert!(none.approval.is_none());
        assert!(none.approval_mark == mark(MobileEndpointCertainty::Known, at - 7));
        inspect.approval = Observed::Unknown;
        let unknown = MobileEndpointInspection::from(inspect);
        assert!(unknown.approval.is_none());
        assert!(unknown.approval_mark == mark(MobileEndpointCertainty::Unknown, at));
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
}
