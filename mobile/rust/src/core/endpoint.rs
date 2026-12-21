//! Foreground-only remote diagnostics. A visit belongs to one active cloud
//! link. Reconnection, locking, route retirement or loss of the reverse poll
//! terminates it without retry. A separate foreground visit can be a viewer.

use std::{
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use harw_protocol::{
    PortError,
    endpoint::{
        CaptureState, DiagnosticOperation as Op, DiagnosticResult as Reply, DiagnosticStage,
        DiagnosticViewer, EndpointDelivery, EndpointDescriptor, EndpointKind, EndpointRef,
        EndpointRequest as Request, EndpointResponse as Response, MAX_LEASE_SECS, valid_code,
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
}

impl MobileEndpoint {
    fn visible(source: &EndpointDescriptor, viewer: &DiagnosticViewer) -> Self {
        Self {
            node: source.target.node.to_string(),
            runtime_epoch: source.target.runtime_epoch,
            grant_revision: source.target.grant_revision,
            route_epoch: source.target.route_epoch,
            android: source.kind == EndpointKind::Android,
            domain: source.domain.into(),
            allow_capture: source.allow_capture,
            remaining_secs: source.remaining_secs,
            tenant: viewer.tenant.to_string(),
            viewer_revision: viewer.membership_revision,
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
}

#[derive(uniffi::Record)]
pub struct MobileEndpointEvent {
    pub sequence: u64,
    pub elapsed_ms: u64,
    pub stage: MobileEndpointStage,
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

    async fn serve(&self, target: EndpointRef, viewer: DiagnosticViewer) {
        let mut completed = None;
        let mut previous = 0u64;
        loop {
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
    directory: Mutex<Vec<EndpointDescriptor>>,
}

impl Drop for MobileEndpointVisit {
    fn drop(&mut self) {
        self.carrier.stop();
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
    pub fn retire(&self) {
        self.carrier.stop()
    }

    pub fn activity(&self) -> Option<MobileEndpointActivity> {
        if !self.carrier.current() {
            return None;
        }
        let (remaining_secs, captures, subscriptions) = self
            .carrier
            .shared
            .diagnostics
            .remote_activity(self.carrier.revision)?;
        Some(MobileEndpointActivity {
            remaining_secs,
            captures,
            subscriptions,
        })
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
        let answer = carrier
            .rpc(Request::Offer {
                code: pending.code,
                viewer: pending.viewer.clone(),
                runtime_epoch: carrier.epoch,
                grant_revision: carrier.revision,
                domain: domain.into(),
                allow_capture,
                duration_secs,
            })
            .await?;
        let Response::Offered { endpoint } = answer else {
            return Err(MobileError::Disconnected);
        };
        let target = endpoint.target.clone();
        if target.node != carrier.local
            || !carrier.current()
            || Instant::now() >= deadline
            || !carrier
                .shared
                .diagnostics
                .remote_start(endpoint, carrier.stop.clone())
        {
            carrier.stop();
            return Err(MobileError::Disconnected);
        }
        let runtime = carrier.runtime.clone();
        runtime.spawn(async move {
            tokio::select! {
                biased;
                ()=carrier.stop.cancelled()=>{},
                ()=carrier.route.lifetime.retired()=>{},
                ()=tokio::time::sleep_until(deadline)=>{},
                ()=carrier.serve(target,pending.viewer)=>{},
            }
            carrier.stop();
        });
        Ok(())
    }

    pub async fn directory(&self) -> Result<Vec<MobileEndpoint>, MobileError> {
        let Response::Directory { viewer, endpoints } = self.carrier.rpc(Request::Discover).await?
        else {
            return Err(MobileError::Disconnected);
        };
        if viewer.node != self.carrier.local
            || viewer.key_fingerprint != self.carrier.local_key
            || self.viewer.get_or_init(|| viewer.clone()) != &viewer
        {
            self.carrier.stop();
            return Err(MobileError::Revoked);
        }
        let rows = endpoints
            .iter()
            .map(|row| MobileEndpoint::visible(row, &viewer))
            .collect();
        *self
            .directory
            .lock()
            .map_err(|_| MobileError::Disconnected)? = endpoints;
        Ok(rows)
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
        let Some(viewer) = self.viewer.get() else {
            return unavailable();
        };
        let Some(endpoint) = self.directory.lock().ok().and_then(|directory| {
            directory
                .iter()
                .find(|row| MobileEndpoint::visible(row, viewer) == source)
                .cloned()
        }) else {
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
                Op::Inspect { session }
            }
        };
        if !endpoint.allows(&operation) {
            return unavailable();
        }
        let mutating = matches!(
            operation,
            Op::StartCapture { .. }
                | Op::StopCapture { .. }
                | Op::Subscribe { .. }
                | Op::Unsubscribe { .. }
        );
        match self
            .carrier
            .rpc(Request::Query {
                target: endpoint.target,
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
        }
    }
}
