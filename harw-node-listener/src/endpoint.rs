//! Ephemeral reverse visits on the authenticated Client plane. This relay
//! has no direct listener, background poller, transcript or diagnostic sink.
//! A phone reviews one live invitation and originates every exchange.
use std::{
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use harw_onion::OnionPublication;
use harw_protocol::{
    PortError, PortFuture,
    endpoint::{
        DiagnosticOperation, DiagnosticResult, DiagnosticViewer, EndpointDelivery,
        EndpointDescriptor, EndpointKind, EndpointRef, EndpointRequest, EndpointResponse,
        INVITATION_SECS, MAX_ENDPOINTS, context,
    },
};
use harw_session_host::{HostConnection, membership::VerifiedUserMembership as Member};
use harw_session_ws::{
    dispatch::CarrierDecisionGate,
    response_guard::{PrivateResponse, PrivateResponseGuard},
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{ClientStreamScope, identity::IdentityMapper};

/// A separately mounted, explicitly authorized local server source.
/// Implementations must read the local grant on every descriptor lookup,
/// recheck it at operation time and remain independent of phone approvals.
pub trait ServerDiagnostics: Send + Sync {
    /// An independent local approval is required for this context-only read.
    fn session_context(
        &self,
        _viewer: &Member,
        _route_epoch: u64,
        _request: &context::Request,
    ) -> Option<context::Reply> {
        None
    }

    /// Revalidate the exact record and grant during guarded delivery.
    fn session_context_current(
        &self,
        _viewer: &Member,
        _route_epoch: u64,
        _request: &context::Request,
        _expected: &context::Reply,
    ) -> bool {
        false
    }

    fn descriptor(&self, viewer: &Member, route_epoch: u64) -> Option<EndpointDescriptor>;
    fn query<'a>(
        &'a self,
        viewer: &'a Member,
        target: &'a EndpointRef,
        operation: DiagnosticOperation,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> PortFuture<'a, DiagnosticResult>;
}

const MAX_OFFERS: usize = 32;
const MAX_INVITES: usize = 32;
const MAX_PENDING: usize = 2;
const POLL: Duration = Duration::from_secs(3);
const QUERY_TIMEOUT: Duration = Duration::from_secs(12);
const HEARTBEAT: Duration = Duration::from_secs(18);
const QUERIES_PER_SECOND: u8 = 4;

#[derive(Default)]
pub(super) struct Relay {
    pub(super) server: OnceLock<Arc<dyn ServerDiagnostics>>,
    state: Mutex<Registry>,
}

#[derive(Default)]
struct Registry {
    invites: Vec<Invitation>,
    grants: Vec<Arc<Grant>>,
}

#[derive(Clone)]
struct Invitation {
    code: u64,
    viewer: Member,
    carrier: Weak<Carrier>,
    expires: Instant,
}

struct Grant {
    descriptor: EndpointDescriptor,
    viewer: Member,
    target: Member,
    owner: Weak<Carrier>,
    expires: Instant,
    queue: mpsc::Sender<Pending>,
    meter: Mutex<Meter>,
}

struct Meter {
    heartbeat: Instant,
    window: Instant,
    queries: u8,
}

struct Pending {
    requester: Weak<Carrier>,
    operation: DiagnosticOperation,
    reply: oneshot::Sender<DiagnosticResult>,
}

// A trace or subscriber belongs to the exact viewer visit which started
// it. Losing a visitor never cancels another visitor or the owner's local
// baseline. The relay can synthesize only withdrawal of a recorded lease.
struct ViewerLease {
    withdrawal: DiagnosticOperation,
    origin: Weak<Carrier>,
    expires: Instant,
}

fn remember_lease(
    leases: &mut Vec<ViewerLease>,
    pending: &Pending,
    result: &DiagnosticResult,
    now: Instant,
) -> Result<(), PortError> {
    use DiagnosticOperation as Op;
    use DiagnosticResult as Reply;
    use harw_protocol::endpoint::CaptureState;
    let (withdrawal, left) = match (&pending.operation, result) {
        (
            Op::StartCapture { id, .. },
            Reply::Capture {
                state: CaptureState::Active,
                remaining_secs,
                ..
            },
        ) => (Op::StopCapture { id: *id }, *remaining_secs),
        (
            Op::Subscribe { id, .. },
            Reply::Events {
                remaining_secs: Some(remaining),
                ..
            },
        ) => (Op::Unsubscribe { id: *id }, *remaining),
        (_, Reply::Capture { id, state, .. }) if *state != CaptureState::Active => {
            leases.retain(|entry| entry.withdrawal != Op::StopCapture { id: *id });
            return Ok(());
        }
        (_, Reply::Unsubscribed { id }) => {
            leases.retain(|entry| entry.withdrawal != Op::Unsubscribe { id: *id });
            return Ok(());
        }
        _ => return Ok(()),
    };
    if leases.iter().all(|entry| entry.withdrawal != withdrawal) {
        if leases.len() >= 32 {
            return Err(PortError::Revoked);
        }
        leases.push(ViewerLease {
            withdrawal,
            origin: pending.requester.clone(),
            expires: now + Duration::from_secs(u64::from(left)),
        });
    }
    Ok(())
}

struct Published {
    grant: Arc<Grant>,
    inbox: mpsc::Receiver<Pending>,
    in_flight: Option<Pending>,
    leases: Vec<ViewerLease>,
    withdrawing: Option<DiagnosticOperation>,
    sequence: u64,
}

struct Carrier {
    connection: Arc<HostConnection>,
    publication: OnionPublication,
    scope: Arc<ClientStreamScope>,
    mapper: Arc<dyn IdentityMapper>,
    revoked: watch::Receiver<bool>,
    gate: Arc<OnceLock<CarrierDecisionGate>>,
    retired: AtomicBool,
}

pub(super) struct Binding {
    relay: Arc<Relay>,
    carrier: Arc<Carrier>,
    published: tokio::sync::Mutex<Option<Published>>,
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.carrier.retired.store(true, Ordering::Release);
    }
}

fn viewer(member: &Member) -> DiagnosticViewer {
    DiagnosticViewer {
        tenant: member.tenant.clone(),
        device: member.device.clone(),
        node: member.node.clone(),
        key_fingerprint: member.key_fingerprint,
        membership_revision: member.issued_revision,
    }
}

fn same_owner(first: &Member, second: &Member) -> bool {
    first.tenant == second.tenant
        && first.user_id == second.user_id
        && first.device != second.device
        && first.node != second.node
        && first.key_fingerprint != second.key_fingerprint
}

impl Carrier {
    fn live(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
            && self.gate.get().is_some()
            && self.revoked.has_changed().is_ok()
            && !*self.revoked.borrow()
            && self.scope.current()
            && self.publication.is_live()
            && self.connection.identity_is_current()
    }

    fn same_route(&self, other: &Self) -> bool {
        self.publication.same_launch(&other.publication) && self.live() && other.live()
    }

    fn member(&self) -> Result<Member, PortError> {
        let member = self
            .connection
            .endpoint_member()
            .ok_or(PortError::NotFound)?;
        if !self.live() || !viewer(&member).valid() {
            return Err(PortError::Revoked);
        }
        Ok(member)
    }

    fn route_epoch(&self) -> u64 {
        self.publication.generation()
    }

    fn guarded_write(
        &self,
        members: &[Member],
        write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        if !self.live() {
            return Err(PortError::Revoked);
        }
        let gate = self.gate.get().ok_or(PortError::Revoked)?;
        gate(&mut || {
            self.revoked.has_changed().map_err(|_| PortError::Revoked)?;
            let closed = self.revoked.borrow();
            if *closed || self.retired.load(Ordering::Acquire) {
                return Err(PortError::Revoked);
            }
            self.mapper.with_human_policy(&mut || {
                if !self
                    .mapper
                    .personal_uia_submit_identity_current(self.connection.identity())
                {
                    return Err(PortError::Revoked);
                }
                self.connection.with_endpoint_members(members, &mut || {
                    self.scope
                        .with_live_mutation(|| self.publication.with_live(&mut *write))
                        .flatten()
                        .ok_or(PortError::Revoked)?
                })
            })
        })
    }
}

impl Invitation {
    fn live(&self, now: Instant) -> bool {
        now < self.expires && self.carrier.upgrade().is_some_and(|source| source.live())
    }
    fn admits(&self, now: Instant, code: u64, owner: &Member, carrier: &Carrier) -> bool {
        code == self.code
            && now < self.expires
            && same_owner(&self.viewer, owner)
            && self
                .carrier
                .upgrade()
                .is_some_and(|source| source.same_route(carrier))
    }
}

impl Registry {
    fn purge(&mut self, now: Instant) {
        self.invites.retain(|i| i.live(now));
        self.grants.retain(|g| g.live(now));
    }
}

impl Grant {
    fn live(&self, now: Instant) -> bool {
        self.expires > now
            && !self.queue.is_closed()
            && self.owner.upgrade().is_some_and(|source| source.live())
            && self
                .meter
                .lock()
                .is_ok_and(|meter| now.saturating_duration_since(meter.heartbeat) < HEARTBEAT)
    }

    fn visible(&self, viewer: &Member, carrier: &Carrier) -> Option<EndpointDescriptor> {
        let now = Instant::now();
        if self.viewer != *viewer
            || !self.live(now)
            || !self
                .owner
                .upgrade()
                .is_some_and(|owner| owner.same_route(carrier))
            || !carrier.connection.endpoint_member_current(&self.target)
        {
            return None;
        }
        let mut endpoint = self.descriptor.clone();
        endpoint.remaining_secs =
            u16::try_from(self.expires.saturating_duration_since(now).as_secs()).ok()?;
        endpoint.valid().then_some(endpoint)
    }

    fn admit_query(&self, now: Instant) -> bool {
        let Ok(mut meter) = self.meter.lock() else {
            return false;
        };
        meter.admit(now)
    }
}

impl Meter {
    fn admit(&mut self, now: Instant) -> bool {
        if now.saturating_duration_since(self.window) >= Duration::from_secs(1) {
            self.window = now;
            self.queries = 0;
        }
        if self.queries >= QUERIES_PER_SECOND {
            return false;
        }
        self.queries += 1;
        true
    }
}

impl Relay {
    fn directory(&self, now: Instant) -> Result<std::sync::MutexGuard<'_, Registry>, PortError> {
        let mut state = self.state.lock().map_err(|_| PortError::Revoked)?;
        state.purge(now);
        Ok(state)
    }

    fn server_source(&self, member: &Member, route_epoch: u64) -> Option<EndpointDescriptor> {
        self.server
            .get()?
            .descriptor(member, route_epoch)
            .filter(|endpoint| {
                endpoint.valid()
                    && endpoint.kind == EndpointKind::Server
                    && endpoint.target.route_epoch == route_epoch
            })
    }
}

#[derive(Default)]
struct DeliveryProof {
    grants: Vec<Arc<Grant>>,
    peers: Vec<Member>,
    invitation: Option<Invitation>,
    server: Option<EndpointDescriptor>,
    requester: Option<Weak<Carrier>>,
}

impl DeliveryProof {
    fn include(&mut self, grant: &Arc<Grant>, peer: &Member) {
        self.peers.push(peer.clone());
        self.grants.push(grant.clone());
    }

    fn valid(&self, relay: &Relay, carrier: &Carrier, member: &Member) -> bool {
        let now = Instant::now();
        if self.grants.iter().any(|grant| !grant.live(now))
            || self.requester.as_ref().is_some_and(|requester| {
                !requester
                    .upgrade()
                    .is_some_and(|source| source.same_route(carrier))
            })
        {
            return false;
        }
        if let Some(invite) = &self.invitation
            && (!invite.admits(now, invite.code, member, carrier)
                || !relay.directory(now).is_ok_and(|state| {
                    state.invites.iter().any(|row| {
                        row.code == invite.code
                            && row.viewer == invite.viewer
                            && row.carrier.ptr_eq(&invite.carrier)
                    })
                }))
        {
            return false;
        }
        if let Some(expected) = &self.server {
            return relay
                .server_source(member, carrier.route_epoch())
                .is_some_and(|current| {
                    expected.target == current.target
                        && expected.domain == current.domain
                        && expected.allow_capture == current.allow_capture
                });
        }
        true
    }
}

impl Binding {
    pub(super) fn new(
        relay: Arc<Relay>,
        connection: Arc<HostConnection>,
        scope: Arc<ClientStreamScope>,
        mapper: Arc<dyn IdentityMapper>,
        revoked: watch::Receiver<bool>,
        gate: Arc<OnceLock<CarrierDecisionGate>>,
    ) -> Option<Self> {
        let ingress = scope.onion.as_ref()?;
        if !ingress.is_client()
            || !ingress.publication().is_live()
            || ingress.publication().generation() == 0
        {
            return None;
        }
        let publication = ingress.publication().clone();
        Some(Self {
            carrier: Arc::new(Carrier {
                connection,
                publication,
                scope,
                mapper,
                revoked,
                gate,
                retired: AtomicBool::new(false),
            }),
            relay,
            published: tokio::sync::Mutex::new(None),
        })
    }

    pub(super) fn available(&self) -> bool {
        self.carrier.live()
    }

    pub(super) fn context_available(&self) -> bool {
        self.available() && self.relay.server.get().is_some()
    }

    pub(super) fn session_context(
        &self,
        request: context::Request,
    ) -> Result<PrivateResponse<context::Reply>, PortError> {
        if !request.valid() {
            return Err(PortError::NotFound);
        }
        let member = self.carrier.member()?;
        let source = self
            .relay
            .server
            .get()
            .cloned()
            .ok_or(PortError::NotFound)?;
        let carrier = self.carrier.clone();
        let route = carrier.route_epoch();
        let value = source
            .session_context(&member, route, &request)
            .filter(|reply| {
                reply.valid_for(&request)
                    && reply.viewer == viewer(&member)
                    && reply.target.route_epoch == route
            })
            .ok_or(PortError::NotFound)?;
        let expected = value.clone();
        let guard = PrivateResponseGuard::new(move |write| {
            carrier.guarded_write(std::slice::from_ref(&member), &mut || {
                if !source.session_context_current(&member, route, &request, &expected) {
                    return Err(PortError::Revoked);
                }
                write()
            })
        });
        Ok(PrivateResponse { value, guard })
    }

    pub(super) async fn exchange(
        &self,
        request: EndpointRequest,
    ) -> Result<PrivateResponse<EndpointResponse>, PortError> {
        if !request.valid() {
            return Err(PortError::NotFound);
        }
        let member = self.carrier.member()?;
        let mut proof = DeliveryProof::default();
        let now = Instant::now();
        let value = match request {
            EndpointRequest::Discover => {
                let mut endpoints = Vec::new();
                if let Some(endpoint) = self
                    .relay
                    .server_source(&member, self.carrier.route_epoch())
                {
                    proof.server = Some(endpoint.clone());
                    endpoints.push(endpoint);
                }
                let grants = self.relay.directory(now)?.grants.clone();
                for grant in grants {
                    if endpoints.len() >= MAX_ENDPOINTS {
                        break;
                    }
                    if let Some(endpoint) = grant.visible(&member, &self.carrier) {
                        proof.include(&grant, &grant.target);
                        endpoints.push(endpoint);
                    }
                }
                EndpointResponse::Directory {
                    viewer: viewer(&member),
                    endpoints,
                }
            }
            EndpointRequest::Invite { code } => {
                let mut directory = self.relay.directory(now)?;
                if directory.invites.iter().any(|invite| invite.code == code) {
                    return Err(PortError::NotFound);
                }
                directory.invites.retain(|invite| invite.viewer != member);
                if directory.invites.len() >= MAX_INVITES {
                    return Err(PortError::NotFound);
                }
                directory.invites.push(Invitation {
                    viewer: member.clone(),
                    carrier: Arc::downgrade(&self.carrier),
                    code,
                    expires: now + Duration::from_secs(INVITATION_SECS),
                });
                EndpointResponse::Invited
            }
            EndpointRequest::Review { code } => {
                let invite = self
                    .relay
                    .directory(now)?
                    .invites
                    .iter()
                    .find(|row| row.admits(now, code, &member, &self.carrier))
                    .cloned()
                    .ok_or(PortError::NotFound)?;
                let recipient = viewer(&invite.viewer);
                proof.peers.push(invite.viewer.clone());
                proof.invitation = Some(invite);
                EndpointResponse::Review { viewer: recipient }
            }
            EndpointRequest::Offer {
                code,
                viewer: exact,
                runtime_epoch,
                grant_revision,
                domain,
                allow_capture,
                duration_secs,
            } => {
                let mut local = self.published.try_lock().map_err(|_| PortError::NotFound)?;
                if local.is_some() {
                    return Err(PortError::NotFound);
                }
                let mut directory = self.relay.directory(now)?;
                if directory.grants.len() >= MAX_OFFERS
                    || directory.grants.iter().any(|row| row.target == member)
                {
                    return Err(PortError::NotFound);
                }
                let index = directory
                    .invites
                    .iter()
                    .position(|row| {
                        row.admits(now, code, &member, &self.carrier)
                            && viewer(&row.viewer) == exact
                    })
                    .ok_or(PortError::NotFound)?;
                let invite = directory.invites.remove(index);
                if !self
                    .carrier
                    .connection
                    .endpoint_member_current(&invite.viewer)
                {
                    return Err(PortError::NotFound);
                }
                let descriptor = EndpointDescriptor {
                    target: EndpointRef {
                        node: member.node.clone(),
                        runtime_epoch,
                        grant_revision,
                        route_epoch: self.carrier.route_epoch(),
                    },
                    kind: EndpointKind::Android,
                    domain,
                    allow_capture,
                    remaining_secs: duration_secs,
                };
                let (queue, inbox) = mpsc::channel(MAX_PENDING);
                let grant = Arc::new(Grant {
                    descriptor: descriptor.clone(),
                    viewer: invite.viewer,
                    target: member.clone(),
                    owner: Arc::downgrade(&self.carrier),
                    expires: now + Duration::from_secs(u64::from(duration_secs)),
                    queue,
                    meter: Mutex::new(Meter {
                        heartbeat: now,
                        window: now,
                        queries: 0,
                    }),
                });
                proof.include(&grant, &grant.viewer);
                directory.grants.push(grant.clone());
                *local = Some(Published {
                    grant,
                    inbox,
                    in_flight: None,
                    leases: Vec::new(),
                    withdrawing: None,
                    sequence: 0,
                });
                EndpointResponse::Offered {
                    endpoint: descriptor,
                }
            }
            EndpointRequest::Poll { target, completed } => {
                self.poll(&member, target, completed, &mut proof).await?
            }
            EndpointRequest::Query { target, operation } => {
                let result = self.query(&member, &target, operation, &mut proof).await?;
                EndpointResponse::Result { target, result }
            }
        };
        let carrier = Arc::clone(&self.carrier);
        let relay = Arc::clone(&self.relay);
        let mut members = vec![member];
        members.append(&mut proof.peers);
        let guard = PrivateResponseGuard::new(move |write| {
            if !proof.valid(&relay, &carrier, &members[0]) {
                return Err(PortError::Revoked);
            }
            carrier.guarded_write(&members, write)
        });
        Ok(PrivateResponse { value, guard })
    }

    async fn poll(
        &self,
        member: &Member,
        target: EndpointRef,
        completed: Option<EndpointDelivery>,
        proof: &mut DeliveryProof,
    ) -> Result<EndpointResponse, PortError> {
        let mut published = self.published.try_lock().map_err(|_| PortError::NotFound)?;
        let local = published.as_mut().ok_or(PortError::NotFound)?;
        let grant = &local.grant;
        let now = Instant::now();
        if grant.target != *member
            || grant.descriptor.target != target
            || !grant.live(now)
            || !self
                .carrier
                .connection
                .endpoint_member_current(&grant.viewer)
        {
            return Err(PortError::Revoked);
        }
        grant
            .meter
            .lock()
            .map_err(|_| PortError::Revoked)?
            .heartbeat = now;
        proof.include(grant, &grant.viewer);
        match (completed, local.in_flight.take(), local.withdrawing.take()) {
            (None, None, None) => {}
            (Some(answer), None, Some(withdrawal))
                if answer.sequence == local.sequence
                    && answer.result.valid_for(&withdrawal)
                    && matches!(
                        answer.result,
                        DiagnosticResult::Unsubscribed { .. }
                            | DiagnosticResult::Capture { .. }
                            | DiagnosticResult::Unavailable
                    ) => {}
            (Some(answer), Some(pending), None)
                if answer.sequence == local.sequence
                    && answer.result.valid_for(&pending.operation) =>
            {
                remember_lease(&mut local.leases, &pending, &answer.result, now)?;
                // A disconnected requester gets no replay or buffered history.
                let _ = pending.reply.send(answer.result);
            }
            _ => return Err(PortError::Revoked),
        }
        local.leases.retain(|lease| lease.expires > now);
        if let Some(index) = local.leases.iter().position(|lease| {
            !lease
                .origin
                .upgrade()
                .is_some_and(|viewer| viewer.same_route(&self.carrier))
        }) {
            let operation = local.leases.swap_remove(index).withdrawal;
            local.sequence = local.sequence.checked_add(1).ok_or(PortError::Revoked)?;
            local.withdrawing = Some(operation.clone());
            return Ok(EndpointResponse::Command {
                target,
                viewer: viewer(&grant.viewer),
                sequence: local.sequence,
                operation,
            });
        }
        let Ok(Some(pending)) = tokio::time::timeout(POLL, local.inbox.recv()).await else {
            return Ok(EndpointResponse::Idle { target });
        };
        if pending.reply.is_closed()
            || !pending
                .requester
                .upgrade()
                .is_some_and(|source| source.same_route(&self.carrier))
        {
            return Ok(EndpointResponse::Idle { target });
        }
        local.sequence = local.sequence.checked_add(1).ok_or(PortError::Revoked)?;
        let operation = pending.operation.clone();
        proof.requester = Some(pending.requester.clone());
        local.in_flight = Some(pending);
        Ok(EndpointResponse::Command {
            target,
            viewer: viewer(&grant.viewer),
            sequence: local.sequence,
            operation,
        })
    }

    async fn query(
        &self,
        member: &Member,
        target: &EndpointRef,
        operation: DiagnosticOperation,
        proof: &mut DeliveryProof,
    ) -> Result<DiagnosticResult, PortError> {
        if target.route_epoch != self.carrier.route_epoch() {
            return Err(PortError::NotFound);
        }
        if let Some(endpoint) = self.relay.server_source(member, target.route_epoch)
            && endpoint.target == *target
        {
            if !endpoint.allows(&operation) {
                return Err(PortError::NotFound);
            }
            proof.server = Some(endpoint);
            let source = self.relay.server.get().ok_or(PortError::NotFound)?;
            let socket = Arc::downgrade(&self.carrier);
            let viewer = member.clone();
            let current = Arc::new(move || {
                socket.upgrade().is_some_and(|carrier| {
                    carrier
                        .member()
                        .as_ref()
                        .is_ok_and(|candidate| candidate == &viewer)
                        && carrier
                            .mapper
                            .personal_uia_submit_identity_current(carrier.connection.identity())
                })
            });
            return tokio::time::timeout(
                QUERY_TIMEOUT,
                source.query(member, target, operation, current),
            )
            .await
            .map_err(|_| PortError::NotFound)?;
        }
        let now = Instant::now();
        let grant = self
            .relay
            .directory(now)?
            .grants
            .iter()
            .find(|row| row.descriptor.target == *target && row.viewer == *member)
            .cloned()
            .ok_or(PortError::NotFound)?;
        if !grant
            .visible(member, &self.carrier)
            .is_some_and(|source| source.allows(&operation))
        {
            return Err(PortError::NotFound);
        }
        proof.include(&grant, &grant.target);
        let (reply, receiver) = oneshot::channel();
        if !grant.admit_query(now)
            || grant
                .queue
                .try_send(Pending {
                    requester: Arc::downgrade(&self.carrier),
                    operation,
                    reply,
                })
                .is_err()
        {
            return Ok(DiagnosticResult::Busy);
        }
        tokio::time::timeout(QUERY_TIMEOUT, receiver)
            .await
            .map_err(|_| PortError::NotFound)?
            .map_err(|_| PortError::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::endpoint::CaptureState;
    use harw_types::{DeviceId, NodeId, TenantId};

    #[test]
    fn exact_owner_keeps_device_node_key_and_membership_separate()
    -> Result<(), Box<dyn std::error::Error>> {
        let first = Member {
            tenant: TenantId::try_from_str("tenant")?,
            user_id: "owner".into(),
            device: DeviceId::try_from_str("first-device")?,
            node: NodeId::try_from_str("first-node")?,
            key_fingerprint: [1; 32],
            issued_revision: 10,
        };
        let second = Member {
            device: DeviceId::try_from_str("peer-device")?,
            node: NodeId::try_from_str("peer-node")?,
            key_fingerprint: [2; 32],
            ..first.clone()
        };
        assert!(same_owner(&first, &second));
        for other in [
            Member {
                tenant: TenantId::try_from_str("another")?,
                ..second.clone()
            },
            Member {
                user_id: "another".into(),
                ..second.clone()
            },
            Member {
                device: first.device.clone(),
                ..second.clone()
            },
            Member {
                node: first.node.clone(),
                ..second.clone()
            },
            Member {
                key_fingerprint: first.key_fingerprint,
                ..second.clone()
            },
        ] {
            assert!(!same_owner(&first, &other));
        }
        let replaced = Member {
            issued_revision: 11,
            ..second.clone()
        };
        assert_ne!(viewer(&replaced), viewer(&second));
        assert_eq!(viewer(&first).tenant, first.tenant);
        Ok(())
    }

    #[test]
    fn query_limit_has_no_effect_on_target_heartbeat() {
        let now = Instant::now();
        let mut meter = Meter {
            heartbeat: now,
            window: now,
            queries: 0,
        };
        for _ in 0..QUERIES_PER_SECOND {
            assert!(meter.admit(now));
        }
        assert!(!meter.admit(now + Duration::from_millis(999)));
        assert!(meter.admit(now + Duration::from_secs(1)));
        assert_eq!(meter.heartbeat, now);
    }

    #[test]
    fn independent_lease_kinds_survive_one_withdrawal_and_duplicate_start_does_not_extend_time()
    -> Result<(), PortError> {
        use DiagnosticOperation as Op;
        use DiagnosticResult as Reply;
        let pending = |operation| Pending {
            requester: Weak::new(),
            operation,
            reply: oneshot::channel().0,
        };
        let now = Instant::now();
        let mut leases = Vec::new();
        let active = Reply::Capture {
            id: 8,
            state: CaptureState::Active,
            remaining_secs: 31,
        };
        let start = pending(Op::StartCapture {
            id: 8,
            duration_secs: 31,
        });
        remember_lease(&mut leases, &start, &active, now)?;
        remember_lease(&mut leases, &start, &active, now + Duration::from_secs(1))?;
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].expires, now + Duration::from_secs(31));
        let subscribe = pending(Op::Subscribe {
            id: 8,
            after: 0,
            duration_secs: 15,
        });
        remember_lease(
            &mut leases,
            &subscribe,
            &Reply::Events {
                cursor: 0,
                dropped: 0,
                gap: false,
                remaining_secs: Some(15),
                events: Vec::new(),
            },
            now,
        )?;
        assert_eq!(leases.len(), 2);
        remember_lease(
            &mut leases,
            &pending(Op::Unsubscribe { id: 8 }),
            &Reply::Unsubscribed { id: 8 },
            now,
        )?;
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].withdrawal, Op::StopCapture { id: 8 });
        remember_lease(
            &mut leases,
            &pending(Op::CaptureStatus { id: 8 }),
            &Reply::Capture {
                id: 8,
                state: CaptureState::Exhausted,
                remaining_secs: 0,
            },
            now,
        )?;
        assert!(leases.is_empty());
        Ok(())
    }
}
