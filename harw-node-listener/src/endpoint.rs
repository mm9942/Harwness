//! Ephemeral reverse visits on the authenticated Client plane. This relay
//! has no direct listener, background poller, transcript or diagnostic sink.
//! A phone reviews one live invitation and originates every exchange. Only a
//! standing grant, which the phone keeps itself, is offered without one.
use std::{
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use harw_onion::OnionPublication;
use harw_protocol::{
    PortError, PortFuture,
    endpoint::{
        DiagnosticDomain, DiagnosticOperation, DiagnosticRequester, DiagnosticResult,
        DiagnosticRights, DiagnosticViewer, EndpointDelivery, EndpointDescriptor, EndpointDescriptorV2,
        EndpointFeature, EndpointKind, EndpointPresence, EndpointRef, EndpointRequest,
        EndpointResponse, GrantTerms, INVITATION_SECS, MAX_ENDPOINTS, SessionOwner, StandingEnd,
        context,
    },
};
use harw_session_host::{HostConnection, membership::VerifiedUserMembership as Member};
use harw_session_ws::{
    dispatch::CarrierDecisionGate,
    response_guard::{PrivateResponse, PrivateResponseGuard},
};
use harw_types::{NodeId, SessionId};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{ClientStreamScope, identity::IdentityMapper};

mod standing;
use standing::{Standing, owners};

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

    /// The descriptor and the exact terms of the same local grant.
    fn descriptor(
        &self,
        viewer: &Member,
        route_epoch: u64,
    ) -> Option<(EndpointDescriptor, GrantTerms)>;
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
const MAX_SHADOWS: usize = 32;
const MAX_PENDING: usize = 2;
const POLL: Duration = Duration::from_secs(3);
const QUERY_TIMEOUT: Duration = Duration::from_secs(12);
const HEARTBEAT: Duration = Duration::from_secs(18);
const QUERIES_PER_SECOND: u8 = 4;

#[derive(Default)]
pub(super) struct Relay {
    pub(super) server: OnceLock<Arc<dyn ServerDiagnostics>>,
    /// The listener's own transport identity. Without it no verified
    /// identity or presence is reported.
    pub(super) issuer: OnceLock<NodeId>,
    state: Mutex<Registry>,
}

#[derive(Default)]
struct Registry {
    invites: Vec<Invitation>,
    grants: Vec<Arc<Grant>>,
    shadows: Vec<Arc<Shadow>>,
    standing: Vec<Standing>,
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
    terms: GrantTerms,
    viewer: Member,
    target: Member,
    owner: Weak<Carrier>,
    /// The standing grant whose lease this is. `None` for a timed share.
    standing: Option<u64>,
    queue: mpsc::Sender<Pending>,
    meter: Mutex<Meter>,
}

struct Meter {
    /// Fixed for a timed share. Each poll renews the lease of a standing one.
    expires: Instant,
    heartbeat: Instant,
    window: Instant,
    queries: u8,
    /// The owner polls. False after an offer or an announced restart.
    started: bool,
    /// Suspended or revoked by the owner. This grant never returns.
    ended: bool,
    /// Given up by its viewer. No viewer sees or queries it, and it lives
    /// only until the phone has taken the end.
    withheld: bool,
    /// The owner can withdraw explicitly, so a mere loss leaves a status.
    /// Closing the visit is the only revocation of an older owner.
    tracked: bool,
    /// Wall clock of the last heartbeat, if it was readable.
    seen_ms: Option<u64>,
}

/// The status of a share which is no longer reachable. It grants nothing,
/// is never queried and never outlives the original grant.
struct Shadow {
    descriptor: EndpointDescriptor,
    viewer: Member,
    target: Member,
    expires: Instant,
    standing: Option<u64>,
    presence: EndpointPresence,
    seen_ms: u64,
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
            Op::StartCapture { id, .. } | Op::StartCaptureV2 { id, .. },
            Reply::Capture {
                state: CaptureState::Active,
                remaining_secs,
                ..
            },
        ) => (Op::StopCapture { id: *id }, *remaining_secs),
        (
            Op::StartCorrelated { id, .. },
            Reply::Capture {
                state: CaptureState::Active,
                remaining_secs,
                ..
            },
        ) => (Op::StopCapture { id: id.get() }, *remaining_secs),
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

/// An offer of either version, reduced to what the relay needs.
struct Proposal {
    code: u64,
    viewer: DiagnosticViewer,
    runtime_epoch: u64,
    grant_revision: u64,
    domain: DiagnosticDomain,
    terms: GrantTerms,
    duration_secs: u16,
    v2: bool,
}

struct Published {
    grant: Arc<Grant>,
    inbox: mpsc::Receiver<Pending>,
    in_flight: Option<Pending>,
    leases: Vec<ViewerLease>,
    withdrawing: Option<DiagnosticOperation>,
    sequence: u64,
}

impl Published {
    /// Access is over at once. The phone gets the reason, and no viewer is
    /// needed to deliver it.
    fn end_standing(
        &mut self,
        id: u64,
        reason: StandingEnd,
        proof: &mut DeliveryProof,
    ) -> Result<EndpointResponse, PortError> {
        self.in_flight = None;
        self.grant
            .meter
            .lock()
            .map_err(|_| PortError::Revoked)?
            .ended = true;
        *proof = DeliveryProof::default();
        Ok(EndpointResponse::StandingEnded { id, reason })
    }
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
    /// This visit negotiated presence and has used it.
    tracked: AtomicBool,
    /// This visit can read Ui rows and correlated captures.
    extended: AtomicBool,
    /// The assistant for which this visit reads, until it ends. The
    /// authenticated owner device declares it, and it grants nothing.
    requester: OnceLock<DiagnosticRequester>,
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

fn wall_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .filter(|elapsed| *elapsed != 0)
}

/// The descriptor with its remaining time, while there is any.
fn remaining(
    descriptor: &EndpointDescriptor,
    expires: Instant,
    now: Instant,
) -> Option<EndpointDescriptor> {
    let mut endpoint = descriptor.clone();
    endpoint.remaining_secs =
        u16::try_from(expires.saturating_duration_since(now).as_secs()).ok()?;
    endpoint.valid().then_some(endpoint)
}

/// Identity comes only from the verified member and this listener's own
/// node, never from an offer. A server grant is bound to the viewer's user.
fn describe(
    issuer: &NodeId,
    member: &Member,
    endpoint: &EndpointDescriptor,
    protocol: u16,
    presence: EndpointPresence,
    observed_at: u64,
    rights: DiagnosticRights,
) -> Option<EndpointDescriptorV2> {
    let server = endpoint.kind == EndpointKind::Server;
    let mut features = vec![
        EndpointFeature::Snapshot,
        EndpointFeature::Subscribe,
        EndpointFeature::Capture,
    ];
    if server {
        features.push(EndpointFeature::Inspect);
    } else if protocol >= 2 {
        features.push(EndpointFeature::Presence);
    }
    let rights = if presence == EndpointPresence::Reachable {
        rights
    } else {
        DiagnosticRights::default()
    };
    let row = EndpointDescriptorV2 {
        target: endpoint.target.clone(),
        kind: endpoint.kind,
        domain: endpoint.domain,
        tenant: member.tenant.clone(),
        issuer: issuer.clone(),
        owner: member.user_id.clone(),
        device: (!server).then(|| member.device.clone()),
        protocol,
        features,
        presence,
        observed_at,
        remaining_secs: endpoint.remaining_secs,
        rights,
    };
    row.valid().then_some(row)
}

fn describe_server(
    issuer: &NodeId,
    viewer: &Member,
    endpoint: &EndpointDescriptor,
    terms: &GrantTerms,
) -> Option<EndpointDescriptorV2> {
    describe(
        issuer,
        viewer,
        endpoint,
        2,
        EndpointPresence::Reachable,
        wall_ms()?,
        terms.rights,
    )
}

fn capabilities(row: EndpointDescriptorV2, terms: GrantTerms) -> Option<DiagnosticResult> {
    row.allows(&DiagnosticOperation::Capabilities)
        .then_some(DiagnosticResult::Capabilities {
            protocol: row.protocol,
            features: row.features,
            terms,
            remaining_secs: row.remaining_secs,
        })
}

/// The terms as a viewer may see them. An older one refuses the session field
/// and would lose its visit. [`EndpointRequest::SharedSession`] names it.
fn shown_terms(terms: &GrantTerms) -> GrantTerms {
    GrantTerms {
        session: None,
        ..terms.clone()
    }
}

/// The same for the standing grants which a viewer holds.
fn shown_grants(mut response: EndpointResponse) -> EndpointResponse {
    if let EndpointResponse::StandingGrants { grants, .. } = &mut response {
        for row in grants {
            row.terms.session = None;
        }
    }
    response
}

/// A phone describes only a session which runs on it, never one of a server.
fn own_session(result: &DiagnosticResult) -> bool {
    match result {
        DiagnosticResult::InspectionV2 { inspect, .. } => inspect.owner == SessionOwner::Device,
        _ => true,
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
        self.shadows.retain(|shadow| now < shadow.expires);
        let mut lost = Vec::new();
        self.grants.retain(|grant| {
            let live = grant.live(now);
            if !live {
                lost.extend(grant.lost(now));
            }
            live
        });
        for shadow in lost {
            self.remember(shadow);
        }
    }

    fn remember(&mut self, shadow: Shadow) {
        self.shadows
            .retain(|old| old.viewer != shadow.viewer || old.target != shadow.target);
        if self.shadows.len() >= MAX_SHADOWS {
            self.shadows.remove(0);
        }
        self.shadows.push(Arc::new(shadow));
    }

    /// The share is over. Only its status stays, and a new invitation and
    /// review are required for another one.
    fn suspend(&mut self, index: usize) -> Result<(), PortError> {
        let grant = self.grants.remove(index);
        let seen_ms = {
            let mut meter = grant.meter.lock().map_err(|_| PortError::Revoked)?;
            meter.ended = true;
            if meter.withheld {
                None
            } else {
                wall_ms().or(meter.seen_ms)
            }
        };
        if let Some(seen_ms) = seen_ms {
            self.remember(grant.shadow(EndpointPresence::Suspended, seen_ms));
        }
        Ok(())
    }

    /// An explicit revocation leaves nothing behind for any viewer.
    fn withdraw(&mut self, owner: &Member, target: &EndpointRef) {
        self.grants.retain(|grant| {
            let revoked = grant.target == *owner && grant.descriptor.target == *target;
            if revoked && let Ok(mut meter) = grant.meter.lock() {
                meter.ended = true;
            }
            !revoked
        });
        self.shadows
            .retain(|shadow| shadow.target != *owner || shadow.descriptor.target != *target);
        self.confirm(owner, target);
    }
}

impl Shadow {
    fn visible(
        &self,
        viewer: &Member,
        carrier: &Carrier,
        now: Instant,
    ) -> Option<EndpointDescriptor> {
        // The route epoch is unique for each publisher launch.
        if self.viewer != *viewer
            || self.descriptor.target.route_epoch != carrier.route_epoch()
            || !carrier.live()
            || !carrier.connection.endpoint_member_current(&self.target)
        {
            return None;
        }
        remaining(&self.descriptor, self.expires, now)
    }

    fn described(
        &self,
        issuer: &NodeId,
        endpoint: &EndpointDescriptor,
    ) -> Option<EndpointDescriptorV2> {
        describe(
            issuer,
            &self.target,
            endpoint,
            2,
            self.presence,
            self.seen_ms,
            DiagnosticRights::default(),
        )
    }
}

impl Grant {
    fn live(&self, now: Instant) -> bool {
        !self.queue.is_closed()
            && self.owner.upgrade().is_some_and(|source| source.live())
            && self.meter.lock().is_ok_and(|meter| {
                meter.expires > now
                    && !meter.ended
                    && now.saturating_duration_since(meter.heartbeat) < HEARTBEAT
            })
    }

    /// Without a readable meter the share is over.
    fn expires(&self) -> Instant {
        self.meter
            .lock()
            .map_or_else(|_| Instant::now(), |meter| meter.expires)
    }

    /// Whether its viewer gave this share up. An error is no such proof.
    fn given_up(&self) -> Result<bool, PortError> {
        self.meter
            .lock()
            .map(|meter| meter.withheld)
            .map_err(|_| PortError::Revoked)
    }

    fn withheld(&self) -> bool {
        self.given_up().unwrap_or(true)
    }

    fn started(&self) -> bool {
        self.meter.lock().is_ok_and(|meter| meter.started)
    }

    /// An older owner cannot parse a command with limits and would lose its
    /// whole share.
    fn understands(&self, operation: &DiagnosticOperation) -> bool {
        !matches!(operation, DiagnosticOperation::StartCaptureV2 { .. })
            || self.meter.lock().is_ok_and(|meter| meter.tracked)
    }

    /// The caller must not hold the meter.
    fn shadow(&self, presence: EndpointPresence, seen_ms: u64) -> Shadow {
        Shadow {
            descriptor: self.descriptor.clone(),
            viewer: self.viewer.clone(),
            target: self.target.clone(),
            expires: self.expires(),
            standing: self.standing,
            presence,
            seen_ms,
        }
    }

    /// What remains of a grant which died without its owner's word.
    fn lost(&self, now: Instant) -> Option<Shadow> {
        let seen_ms = {
            let meter = self.meter.lock().ok()?;
            if !meter.tracked || meter.ended || meter.withheld || now >= meter.expires {
                return None;
            }
            meter.seen_ms?
        };
        // With a live carrier only the heartbeat lapsed.
        let presence = if self.owner.upgrade().is_some_and(|source| source.live()) {
            EndpointPresence::Unknown
        } else {
            EndpointPresence::Offline
        };
        Some(self.shadow(presence, seen_ms))
    }

    fn described(
        &self,
        issuer: &NodeId,
        endpoint: &EndpointDescriptor,
    ) -> Option<EndpointDescriptorV2> {
        let (tracked, started, seen_ms) = {
            let meter = self.meter.lock().ok()?;
            (meter.tracked, meter.started, meter.seen_ms?)
        };
        let mut row = describe(
            issuer,
            &self.target,
            endpoint,
            if tracked { 2 } else { 1 },
            if started {
                EndpointPresence::Reachable
            } else {
                EndpointPresence::Starting
            },
            seen_ms,
            self.terms.rights,
        )?;
        // Only the grant of a phone can name a session.
        if tracked && self.terms.session.is_some() {
            row.features.push(EndpointFeature::Inspect);
        }
        row.valid().then_some(row)
    }

    /// The session which this viewer may inspect, once the phone serves.
    fn shared_session(&self) -> Option<SessionId> {
        self.terms
            .session
            .clone()
            .filter(|_| self.terms.rights.read && self.started())
    }

    /// Reads the membership registry, so never call it under the relay's own
    /// registry lock.
    fn visible(&self, viewer: &Member, carrier: &Carrier) -> Option<EndpointDescriptor> {
        if self.viewer != *viewer
            || !self.live(Instant::now())
            || self.withheld()
            || !self
                .owner
                .upgrade()
                .is_some_and(|owner| owner.same_route(carrier))
            || !carrier.connection.endpoint_member_current(&self.target)
            || (self.standing.is_some()
                && !carrier
                    .connection
                    .endpoint_user_members()
                    .is_some_and(|rows| owners(&rows, self)))
        {
            return None;
        }
        // Read the clock last. A renewed lease never exceeds its limit then.
        let expires = self.expires();
        remaining(&self.descriptor, expires, Instant::now())
    }

    fn admit_query(&self, now: Instant) -> bool {
        let Ok(mut meter) = self.meter.lock() else {
            return false;
        };
        meter.admit(now)
    }
}

impl Meter {
    /// The offer itself is a verified exchange with the owner. The share is
    /// over unless the caller sets a deadline.
    fn new(now: Instant, tracked: bool) -> Self {
        Self {
            expires: now,
            heartbeat: now,
            window: now,
            queries: 0,
            started: false,
            ended: false,
            withheld: false,
            tracked,
            seen_ms: wall_ms(),
        }
    }

    fn beat(&mut self, now: Instant) {
        self.heartbeat = now;
        self.seen_ms = wall_ms().or(self.seen_ms);
    }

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

    fn server_source(
        &self,
        member: &Member,
        route_epoch: u64,
    ) -> Option<(EndpointDescriptor, GrantTerms)> {
        self.server
            .get()?
            .descriptor(member, route_epoch)
            .filter(|(endpoint, terms)| {
                endpoint.valid()
                    && terms.valid()
                    && endpoint.allow_capture == terms.rights.capture
                    && endpoint.kind == EndpointKind::Server
                    && endpoint.target.route_epoch == route_epoch
            })
    }
}

/// The evidence behind one directory row.
enum Source {
    Server(EndpointDescriptor, GrantTerms),
    Grant(Arc<Grant>),
    Shadow(Arc<Shadow>),
}

#[derive(Default)]
struct DeliveryProof {
    grants: Vec<Arc<Grant>>,
    /// A share which its viewer gave up. Only its phone is still answered, so
    /// the viewer is no peer here.
    closing: Option<Arc<Grant>>,
    shadows: Vec<Arc<Shadow>>,
    peers: Vec<Member>,
    invitation: Option<Invitation>,
    server: Option<(EndpointDescriptor, GrantTerms)>,
    requester: Option<Weak<Carrier>>,
}

impl DeliveryProof {
    fn include(&mut self, grant: &Arc<Grant>, peer: &Member) {
        self.peers.push(peer.clone());
        self.grants.push(grant.clone());
    }

    fn valid(&self, relay: &Relay, carrier: &Carrier, member: &Member) -> bool {
        let now = Instant::now();
        if self
            .grants
            .iter()
            .any(|grant| !grant.live(now) || grant.withheld())
            || self.closing.as_ref().is_some_and(|grant| !grant.live(now))
            || self.requester.as_ref().is_some_and(|requester| {
                !requester
                    .upgrade()
                    .is_some_and(|source| source.same_route(carrier))
            })
        {
            return false;
        }
        // The guarded write checks the memberships, but not their role.
        let mut standing = self
            .grants
            .iter()
            .filter(|grant| grant.standing.is_some())
            .peekable();
        if standing.peek().is_some()
            && !carrier
                .connection
                .endpoint_user_members()
                .is_some_and(|rows| standing.all(|grant| owners(&rows, grant)))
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
        // A revocation or a newer share removes the status before delivery.
        if !self.shadows.is_empty()
            && !relay.directory(now).is_ok_and(|state| {
                self.shadows.iter().all(|shadow| {
                    now < shadow.expires && state.shadows.iter().any(|row| Arc::ptr_eq(row, shadow))
                })
            })
        {
            return false;
        }
        if let Some((expected, terms)) = &self.server {
            return relay
                .server_source(member, carrier.route_epoch())
                .is_some_and(|(current, current_terms)| {
                    expected.target == current.target
                        && expected.domain == current.domain
                        && expected.allow_capture == current.allow_capture
                        && *terms == current_terms
                });
        }
        true
    }
}

/// An older viewer cannot parse a Ui row and would lose its whole list.
fn readable(domain: DiagnosticDomain, extended: bool) -> bool {
    domain != DiagnosticDomain::Ui || extended
}

/// The role of an assistant only takes requests away from a visit. Every
/// check of the member, grant, lease and route follows unchanged.
fn admits(role: &OnceLock<DiagnosticRequester>, request: &EndpointRequest) -> bool {
    role.get().is_none() || request.fits_requester()
}

/// Narrow a visit which has shared nothing itself. The same role again
/// changes nothing, and another one is refused.
fn act_for(
    role: &OnceLock<DiagnosticRequester>,
    requester: DiagnosticRequester,
    shares: bool,
) -> Result<(), PortError> {
    if shares || role.get_or_init(|| requester.clone()) != &requester {
        return Err(PortError::NotFound);
    }
    Ok(())
}

impl Binding {
    fn readable(&self, domain: DiagnosticDomain) -> bool {
        readable(domain, self.extended.load(Ordering::Acquire))
    }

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
            tracked: AtomicBool::new(false),
            extended: AtomicBool::new(false),
            requester: OnceLock::new(),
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
        // The owner allows an assistant no read of a session's context.
        if !request.valid() || self.requester.get().is_some() {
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

    /// Reachable rows come first, so a size limit drops a mere status.
    fn directory_v2(
        &self,
        member: &Member,
        now: Instant,
        proof: &mut DeliveryProof,
    ) -> Result<EndpointResponse, PortError> {
        let issuer = self.relay.issuer.get().ok_or(PortError::NotFound)?;
        self.tracked.store(true, Ordering::Release);
        let mut rows = Vec::new();
        let mut sources = Vec::new();
        if let Some((endpoint, terms)) =
            self.relay.server_source(member, self.carrier.route_epoch())
            && let Some(row) = describe_server(issuer, member, &endpoint, &terms)
        {
            rows.push(row);
            sources.push(Source::Server(endpoint, terms));
        }
        let (grants, shadows) = {
            let state = self.relay.directory(now)?;
            (state.grants.clone(), state.shadows.clone())
        };
        let mut starting = Vec::new();
        for grant in grants {
            let Some(row) = grant
                .visible(member, &self.carrier)
                .filter(|endpoint| self.readable(endpoint.domain))
                .and_then(|endpoint| grant.described(issuer, &endpoint))
            else {
                continue;
            };
            if row.presence == EndpointPresence::Reachable {
                rows.push(row);
                sources.push(Source::Grant(grant));
            } else {
                starting.push((row, Source::Grant(grant)));
            }
        }
        for (row, source) in starting {
            rows.push(row);
            sources.push(source);
        }
        for shadow in shadows {
            if let Some(row) = shadow
                .visible(member, &self.carrier, now)
                .filter(|endpoint| self.readable(endpoint.domain))
                .and_then(|endpoint| shadow.described(issuer, &endpoint))
            {
                rows.push(row);
                sources.push(Source::Shadow(shadow));
            }
        }
        let response = EndpointResponse::directory_v2(viewer(member), rows);
        let EndpointResponse::DirectoryV2 { endpoints, .. } = &response else {
            return Err(PortError::NotFound);
        };
        for source in sources.into_iter().take(endpoints.len()) {
            match source {
                Source::Server(endpoint, terms) => proof.server = Some((endpoint, terms)),
                Source::Grant(grant) => proof.include(&grant, &grant.target),
                Source::Shadow(shadow) => {
                    proof.peers.push(shadow.target.clone());
                    proof.shadows.push(shadow);
                }
            }
        }
        Ok(response)
    }

    /// A share's own word about itself. A concurrent poll may hold the
    /// published share, so this touches only the registry.
    fn announce(
        &self,
        member: &Member,
        target: EndpointRef,
        presence: EndpointPresence,
        now: Instant,
        proof: &mut DeliveryProof,
    ) -> Result<EndpointResponse, PortError> {
        let own = Arc::downgrade(&self.carrier);
        let mut directory = self.relay.directory(now)?;
        let index = directory
            .grants
            .iter()
            .position(|row| {
                row.descriptor.target == target && row.target == *member && row.owner.ptr_eq(&own)
            })
            .ok_or(PortError::NotFound)?;
        match presence {
            EndpointPresence::Starting => {
                let grant = Arc::clone(&directory.grants[index]);
                {
                    let mut meter = grant.meter.lock().map_err(|_| PortError::Revoked)?;
                    meter.started = false;
                    meter.tracked = true;
                    meter.beat(now);
                }
                if grant.withheld() {
                    proof.closing = Some(grant);
                } else {
                    proof.include(&grant, &grant.viewer);
                }
            }
            EndpointPresence::Suspended => directory.suspend(index)?,
            _ => return Err(PortError::NotFound),
        }
        Ok(EndpointResponse::Announced { target, presence })
    }

    /// Publish one reviewed share of this visit's own device.
    fn offer(
        &self,
        member: &Member,
        offer: Proposal,
        now: Instant,
        proof: &mut DeliveryProof,
    ) -> Result<EndpointResponse, PortError> {
        let mut local = self.published.try_lock().map_err(|_| PortError::NotFound)?;
        if local.is_some() {
            return Err(PortError::NotFound);
        }
        let mut directory = self.relay.directory(now)?;
        if directory.grants.len() >= MAX_OFFERS
            || directory.grants.iter().any(|row| row.target == *member)
        {
            return Err(PortError::NotFound);
        }
        let index = directory
            .invites
            .iter()
            .position(|row| {
                row.admits(now, offer.code, member, &self.carrier)
                    && viewer(&row.viewer) == offer.viewer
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
                runtime_epoch: offer.runtime_epoch,
                grant_revision: offer.grant_revision,
                route_epoch: self.carrier.route_epoch(),
            },
            kind: EndpointKind::Android,
            domain: offer.domain,
            allow_capture: offer.terms.rights.capture,
            remaining_secs: offer.duration_secs,
        };
        let (queue, inbox) = mpsc::channel(MAX_PENDING);
        let grant = Arc::new(Grant {
            descriptor: descriptor.clone(),
            terms: offer.terms,
            viewer: invite.viewer,
            target: member.clone(),
            owner: Arc::downgrade(&self.carrier),
            standing: None,
            queue,
            meter: Mutex::new(Meter {
                expires: now + Duration::from_secs(u64::from(offer.duration_secs)),
                ..Meter::new(now, offer.v2 || self.tracked.load(Ordering::Acquire))
            }),
        });
        proof.include(&grant, &grant.viewer);
        directory.shadows.retain(|shadow| shadow.target != *member);
        directory.grants.push(grant.clone());
        *local = Some(Published {
            grant,
            inbox,
            in_flight: None,
            leases: Vec::new(),
            withdrawing: None,
            sequence: 0,
        });
        Ok(EndpointResponse::Offered {
            endpoint: descriptor,
        })
    }

    pub(super) async fn exchange(
        &self,
        request: EndpointRequest,
    ) -> Result<PrivateResponse<EndpointResponse>, PortError> {
        if !request.valid() {
            return Err(PortError::NotFound);
        }
        let member = self.carrier.member()?;
        if !admits(&self.requester, &request) {
            return Err(PortError::NotFound);
        }
        let mut proof = DeliveryProof::default();
        let now = Instant::now();
        let value = match request {
            EndpointRequest::Discover => {
                let mut endpoints = Vec::new();
                if let Some((endpoint, terms)) = self
                    .relay
                    .server_source(&member, self.carrier.route_epoch())
                {
                    proof.server = Some((endpoint.clone(), terms));
                    endpoints.push(endpoint);
                }
                let grants = self.relay.directory(now)?.grants.clone();
                for grant in grants {
                    if endpoints.len() >= MAX_ENDPOINTS {
                        break;
                    }
                    if let Some(endpoint) = grant
                        .visible(&member, &self.carrier)
                        .filter(|endpoint| self.readable(endpoint.domain))
                    {
                        proof.include(&grant, &grant.target);
                        endpoints.push(endpoint);
                    }
                }
                EndpointResponse::Directory {
                    viewer: viewer(&member),
                    endpoints,
                }
            }
            EndpointRequest::DiscoverV2 => self.directory_v2(&member, now, &mut proof)?,
            EndpointRequest::Announce { target, presence } => {
                self.announce(&member, target, presence, now, &mut proof)?
            }
            EndpointRequest::Withdraw { target } => {
                // Another visit of the same member may revoke a lost share.
                self.relay.directory(now)?.withdraw(&member, &target);
                EndpointResponse::Withdrawn { target }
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
                viewer,
                runtime_epoch,
                grant_revision,
                domain,
                allow_capture,
                duration_secs,
            } => {
                let proposal = Proposal {
                    code,
                    viewer,
                    runtime_epoch,
                    grant_revision,
                    domain,
                    terms: GrantTerms::legacy(allow_capture),
                    duration_secs,
                    v2: false,
                };
                self.offer(&member, proposal, now, &mut proof)?
            }
            EndpointRequest::OfferV2 {
                code,
                viewer,
                runtime_epoch,
                grant_revision,
                domain,
                terms,
                duration_secs,
            } => {
                let proposal = Proposal {
                    code,
                    viewer,
                    runtime_epoch,
                    grant_revision,
                    domain,
                    terms,
                    duration_secs,
                    v2: true,
                };
                self.offer(&member, proposal, now, &mut proof)?
            }
            EndpointRequest::Poll { target, completed } => {
                self.poll(&member, target, completed, &mut proof).await?
            }
            EndpointRequest::Query { target, operation } => {
                let result = self.query(&member, &target, operation, &mut proof).await?;
                EndpointResponse::Result { target, result }
            }
            EndpointRequest::Extend => {
                self.extended.store(true, Ordering::Release);
                EndpointResponse::Extended
            }
            EndpointRequest::ActFor { requester } => {
                let published = self.published.try_lock().map_err(|_| PortError::NotFound)?;
                act_for(&self.requester, requester, published.is_some())?;
                EndpointResponse::ActingFor
            }
            EndpointRequest::StandingPeers => self.standing_peers(&member, &mut proof)?,
            EndpointRequest::OfferStanding {
                runtime_epoch,
                grant_revision,
                grant,
            } => self.offer_standing(
                &member,
                runtime_epoch,
                grant_revision,
                grant,
                now,
                &mut proof,
            )?,
            EndpointRequest::StandingGrants => {
                shown_grants(self.standing_grants(&member, now, &mut proof)?)
            }
            EndpointRequest::WithdrawStanding { id } => {
                self.withdraw_standing(&member, id, now).await?
            }
            EndpointRequest::SharedSession { target } => {
                let grant = self.shared_grant(&member, &target, now, &mut proof)?.0;
                EndpointResponse::SharedSession {
                    target,
                    session: grant.shared_session(),
                }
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
        let grant = Arc::clone(&local.grant);
        let now = Instant::now();
        if grant.target != *member
            || grant.descriptor.target != target
            || !grant.live(now)
            || (grant.standing.is_none()
                && !self
                    .carrier
                    .connection
                    .endpoint_member_current(&grant.viewer))
        {
            return Err(PortError::Revoked);
        }
        if let Some(id) = grant.standing
            && let Some(reason) = self.standing_end(&grant, member)?
        {
            return local.end_standing(id, reason, proof);
        }
        let served = grant
            .meter
            .lock()
            .map_err(|_| PortError::Revoked)?
            .poll(now, grant.standing.is_some());
        if !served {
            let id = grant.standing.ok_or(PortError::Revoked)?;
            return local.end_standing(id, StandingEnd::Withdrawn, proof);
        }
        proof.include(&grant, &grant.viewer);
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
                    && answer.result.valid_for(&pending.operation)
                    && own_session(&answer.result) =>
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
        let received = tokio::time::timeout(POLL, local.inbox.recv()).await;
        // Given up during the wait. A queued command must not reach the phone.
        if let Some(id) = grant.standing
            && grant.given_up()?
        {
            return local.end_standing(id, StandingEnd::Withdrawn, proof);
        }
        let Ok(Some(pending)) = received else {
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

    /// The live share of one phone for exactly this viewer.
    fn shared_grant(
        &self,
        member: &Member,
        target: &EndpointRef,
        now: Instant,
        proof: &mut DeliveryProof,
    ) -> Result<(Arc<Grant>, EndpointDescriptor), PortError> {
        if target.route_epoch != self.carrier.route_epoch() {
            return Err(PortError::NotFound);
        }
        let grant = self
            .relay
            .directory(now)?
            .grants
            .iter()
            .find(|row| row.descriptor.target == *target && row.viewer == *member)
            .cloned()
            .ok_or(PortError::NotFound)?;
        let endpoint = grant
            .visible(member, &self.carrier)
            .filter(|endpoint| self.readable(endpoint.domain))
            .ok_or(PortError::NotFound)?;
        proof.include(&grant, &grant.target);
        Ok((grant, endpoint))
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
        // Rights are answered here from verified evidence, never by a phone
        // or by the server's own source.
        let rights_only = matches!(operation, DiagnosticOperation::Capabilities);
        if let Some((endpoint, terms)) = self.relay.server_source(member, target.route_epoch)
            && endpoint.target == *target
        {
            if rights_only {
                let issuer = self.relay.issuer.get().ok_or(PortError::NotFound)?;
                let result = describe_server(issuer, member, &endpoint, &terms)
                    .and_then(|row| capabilities(row, terms.clone()))
                    .ok_or(PortError::NotFound)?;
                proof.server = Some((endpoint, terms));
                return Ok(result);
            }
            let granted = terms.allows(&operation);
            let allowed = endpoint.allows_under(&terms, &operation);
            proof.server = Some((endpoint, terms));
            // A v1 row cannot state every missing right, so this is an answer.
            if !granted {
                return Ok(DiagnosticResult::Unavailable);
            }
            if !allowed {
                return Err(PortError::NotFound);
            }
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
        let (grant, endpoint) = self.shared_grant(member, target, now, proof)?;
        if !grant.admit_query(now) || !grant.started() {
            return Ok(DiagnosticResult::Busy);
        }
        if rights_only {
            let issuer = self.relay.issuer.get().ok_or(PortError::NotFound)?;
            return grant
                .described(issuer, &endpoint)
                .and_then(|row| capabilities(row, shown_terms(&grant.terms)))
                .ok_or(PortError::NotFound);
        }
        if !grant.terms.allows(&operation) || !grant.understands(&operation) {
            return Ok(DiagnosticResult::Unavailable);
        }
        if !endpoint.allows_under(&grant.terms, &operation) {
            return Err(PortError::NotFound);
        }
        let (reply, receiver) = oneshot::channel();
        if grant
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
    use harw_protocol::{
        endpoint::{
            BUNDLE_FORMAT, BundleManifest, CapturePurpose, CaptureState, CorrelationId,
            DiagnosticBundle, DiagnosticDestination, MAX_EVENT_V2_BYTES, Observed, SessionInspect,
            StandingRow,
        },
        uia::AssistantInstanceId,
    };
    use harw_types::{DeviceId, TenantId};

    pub(super) fn member(name: &str, key: u8) -> Result<Member, Box<dyn std::error::Error>> {
        Ok(Member {
            tenant: TenantId::try_from_str("tenant")?,
            user_id: "owner".into(),
            device: DeviceId::try_from_str(format!("{name}-device"))?,
            node: NodeId::try_from_str(format!("{name}-node"))?,
            key_fingerprint: [key; 32],
            issued_revision: 10,
        })
    }

    // Without a carrier the owner counts as gone.
    pub(super) fn grant(
        viewer: &Member,
        target: &Member,
        meter: Meter,
        expires: Instant,
    ) -> Result<Arc<Grant>, Box<dyn std::error::Error>> {
        Ok(Arc::new(Grant {
            descriptor: EndpointDescriptor {
                target: EndpointRef {
                    node: target.node.clone(),
                    runtime_epoch: 1,
                    grant_revision: 2,
                    route_epoch: 3,
                },
                kind: EndpointKind::Android,
                domain: DiagnosticDomain::Stream,
                allow_capture: true,
                remaining_secs: 60,
            },
            terms: GrantTerms::legacy(true),
            viewer: viewer.clone(),
            target: target.clone(),
            owner: Weak::new(),
            standing: None,
            queue: mpsc::channel(MAX_PENDING).0,
            meter: Mutex::new(Meter { expires, ..meter }),
        }))
    }

    #[test]
    fn only_a_tracked_loss_leaves_a_status_until_the_original_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = Instant::now();
        let expires = now + Duration::from_secs(60);
        let (viewer, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let meter = |tracked, ended| Meter {
            seen_ms: Some(77),
            ended,
            ..Meter::new(now, tracked)
        };
        for (tracked, ended) in [(false, false), (true, true), (false, true)] {
            let mut registry = Registry::default();
            registry
                .grants
                .push(grant(&viewer, &phone, meter(tracked, ended), expires)?);
            registry.purge(now);
            assert!(registry.grants.is_empty() && registry.shadows.is_empty());
        }
        let mut registry = Registry::default();
        registry
            .grants
            .push(grant(&viewer, &phone, meter(true, false), expires)?);
        registry.purge(now);
        assert!(registry.grants.is_empty());
        let shadow = registry.shadows.first().ok_or("status")?.clone();
        assert_eq!(shadow.presence, EndpointPresence::Offline);
        assert_eq!(shadow.seen_ms, 77);
        assert_eq!(shadow.expires, expires);
        let issuer = NodeId::try_from_str("gateway")?;
        let endpoint = remaining(&shadow.descriptor, shadow.expires, now).ok_or("time")?;
        let row = shadow.described(&issuer, &endpoint).ok_or("row")?;
        assert_eq!(row.rights, DiagnosticRights::default());
        assert_eq!(row.observed_at, 77);
        assert_eq!(row.device.as_ref(), Some(&phone.device));
        assert_eq!(row.owner, phone.user_id);
        registry.purge(expires);
        assert!(registry.shadows.is_empty());
        Ok(())
    }

    #[test]
    fn statuses_are_replaced_bounded_and_withdrawn() -> Result<(), Box<dyn std::error::Error>> {
        let now = Instant::now();
        let expires = now + Duration::from_secs(60);
        let (viewer, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let source = grant(&viewer, &phone, Meter::new(now, true), expires)?;
        let mut registry = Registry::default();
        registry.remember(source.shadow(EndpointPresence::Unknown, 1));
        registry.remember(source.shadow(EndpointPresence::Offline, 2));
        assert_eq!(registry.shadows.len(), 1);
        assert_eq!(registry.shadows[0].seen_ms, 2);
        for index in 0..MAX_SHADOWS {
            let other = member(&format!("phone-{index}"), 3)?;
            let row = grant(&viewer, &other, Meter::new(now, true), expires)?;
            registry.remember(row.shadow(EndpointPresence::Offline, 3));
        }
        assert_eq!(registry.shadows.len(), MAX_SHADOWS);
        assert!(registry.shadows.iter().all(|row| row.target != phone));

        registry.grants.push(source.clone());
        registry.suspend(0)?;
        assert!(registry.grants.is_empty());
        assert!(registry.shadows.iter().any(|row| {
            row.target == phone
                && row.presence == EndpointPresence::Suspended
                && row.expires == expires
        }));
        assert!(source.meter.lock().is_ok_and(|meter| meter.ended));
        registry.withdraw(&viewer, &source.descriptor.target);
        assert!(registry.shadows.iter().any(|row| row.target == phone));
        registry.withdraw(&phone, &source.descriptor.target);
        assert!(registry.shadows.iter().all(|row| row.target != phone));

        let source = grant(&viewer, &phone, Meter::new(now, true), expires)?;
        registry.grants.push(source.clone());
        registry.withdraw(&phone, &source.descriptor.target);
        registry.purge(now);
        assert!(registry.grants.is_empty());
        assert!(registry.shadows.iter().all(|row| row.target != phone));
        assert!(source.lost(now).is_none());
        Ok(())
    }

    #[test]
    fn a_share_is_starting_until_its_first_poll() -> Result<(), Box<dyn std::error::Error>> {
        let now = Instant::now();
        let (viewer, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let source = grant(
            &viewer,
            &phone,
            Meter::new(now, true),
            now + Duration::from_secs(60),
        )?;
        let issuer = NodeId::try_from_str("gateway")?;
        let row = source
            .described(&issuer, &source.descriptor)
            .ok_or("starting")?;
        assert_eq!(row.presence, EndpointPresence::Starting);
        assert!(!source.started());
        assert!(capabilities(row, source.terms.clone()).is_none());
        source.meter.lock().map_err(|_| "meter")?.started = true;
        let row = source
            .described(&issuer, &source.descriptor)
            .ok_or("reachable")?;
        assert_eq!(row.presence, EndpointPresence::Reachable);
        assert!(row.features.contains(&EndpointFeature::Presence));
        assert!(matches!(
            capabilities(row, source.terms.clone()),
            Some(DiagnosticResult::Capabilities { terms, .. }) if terms.rights.capture
        ));
        Ok(())
    }

    #[test]
    fn a_row_states_the_exact_terms_and_limits_need_a_current_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = Instant::now();
        let (viewer, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let start = DiagnosticOperation::StartCaptureV2 {
            id: 1,
            purpose: CapturePurpose::Slow,
            duration_secs: 5,
            max_events: 10,
            max_bytes: 1280,
        };
        for tracked in [false, true] {
            let source = grant(
                &viewer,
                &phone,
                Meter::new(now, tracked),
                now + Duration::from_secs(60),
            )?;
            assert_eq!(source.understands(&start), tracked);
            assert!(source.understands(&DiagnosticOperation::Status));
        }
        let mut source = Arc::into_inner(grant(
            &viewer,
            &phone,
            Meter {
                started: true,
                ..Meter::new(now, true)
            },
            now + Duration::from_secs(60),
        )?)
        .ok_or("shared")?;
        source.terms.rights.subscribe = false;
        let row = source
            .described(&NodeId::try_from_str("gateway")?, &source.descriptor)
            .ok_or("reachable")?;
        assert_eq!(row.rights, source.terms.rights);
        assert!(!row.rights.subscribe && row.rights.capture);
        assert!(row.allows(&start));
        Ok(())
    }

    #[test]
    fn a_phone_offers_the_inspection_of_its_named_session_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = Instant::now();
        let (viewer, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let issuer = NodeId::try_from_str("gateway")?;
        let session = SessionId::try_from_str("session")?;
        for (tracked, named, offered) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
        ] {
            let mut source = Arc::into_inner(grant(
                &viewer,
                &phone,
                Meter::new(now, tracked),
                now + Duration::from_secs(60),
            )?)
            .ok_or("shared")?;
            source.terms.session = named.then(|| session.clone());
            assert!(source.shared_session().is_none());
            source.meter.lock().map_err(|_| "meter")?.started = true;
            assert_eq!(source.shared_session(), source.terms.session);
            let row = source
                .described(&issuer, &source.descriptor)
                .ok_or("reachable")?;
            assert_eq!(row.features.contains(&EndpointFeature::Inspect), offered);
            assert_eq!(
                row.allows(&DiagnosticOperation::InspectV2 {
                    session: session.clone(),
                }),
                offered
            );
            // No answer names the session inside the terms.
            let answer = capabilities(row, shown_terms(&source.terms)).ok_or("capabilities")?;
            assert!(!serde_json::to_string(&answer)?.contains("session"));
        }
        Ok(())
    }

    #[test]
    fn a_viewer_sees_no_session_in_its_standing_grants() -> Result<(), Box<dyn std::error::Error>> {
        let (laptop, phone) = (member("laptop", 1)?, member("phone", 2)?);
        let shown = shown_grants(EndpointResponse::StandingGrants {
            viewer: viewer(&laptop),
            grants: vec![StandingRow {
                id: 1,
                node: phone.node,
                device: phone.device,
                domain: DiagnosticDomain::Stream,
                terms: GrantTerms {
                    session: Some(SessionId::try_from_str("session")?),
                    ..GrantTerms::legacy(false)
                },
                since: 5,
                target: None,
            }],
            truncated: false,
        });
        assert!(matches!(
            &shown,
            EndpointResponse::StandingGrants { grants, .. }
                if grants.len() == 1 && grants[0].terms == GrantTerms::legacy(false)
        ));
        assert!(shown.valid_for(&EndpointRequest::StandingGrants));
        Ok(())
    }

    #[test]
    fn a_phone_cannot_present_a_session_of_a_server() -> Result<(), Box<dyn std::error::Error>> {
        let inspection = |owner| {
            Ok::<_, Box<dyn std::error::Error>>(DiagnosticResult::InspectionV2 {
                last_event_age_ms: None,
                inspect: Box::new(SessionInspect {
                    session: SessionId::try_from_str("session")?,
                    owner,
                    observed_at: 1,
                    attached: Observed::Unknown,
                    state: Observed::Unknown,
                    stage: Observed::Unknown,
                    approval: Observed::Unknown,
                    workers: Observed::Unknown,
                    jobs: Observed::Unknown,
                    provider_class: Observed::Unknown,
                    provider_stage: Observed::Unknown,
                }),
            })
        };
        assert!(own_session(&inspection(SessionOwner::Device)?));
        assert!(!own_session(&inspection(SessionOwner::Server)?));
        assert!(own_session(&DiagnosticResult::Unavailable));
        Ok(())
    }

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
        let mut meter = Meter::new(now, false);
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
        let limited = pending(Op::StartCaptureV2 {
            id: 8,
            purpose: CapturePurpose::Stalled,
            duration_secs: 31,
            max_events: 10,
            max_bytes: 1280,
        });
        remember_lease(&mut leases, &limited, &active, now + Duration::from_secs(1))?;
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

    #[test]
    fn only_the_ui_domain_needs_an_extended_viewer() {
        use DiagnosticDomain::{Chat, Onion, Stream, Ui};
        for (domain, older) in [(Stream, true), (Chat, true), (Onion, true), (Ui, false)] {
            assert_eq!(readable(domain, false), older);
            assert!(readable(domain, true));
        }
    }

    #[test]
    fn the_role_of_an_assistant_only_narrows_its_visit() -> Result<(), Box<dyn std::error::Error>> {
        let requester = |instance: &str, grant_revision| {
            Ok::<_, Box<dyn std::error::Error>>(DiagnosticRequester {
                instance: AssistantInstanceId::parse(instance)?,
                grant_revision,
            })
        };
        let target = EndpointRef {
            node: NodeId::try_from_str("phone")?,
            runtime_epoch: 1,
            grant_revision: 2,
            route_epoch: 3,
        };
        let query = |operation| EndpointRequest::Query {
            target: target.clone(),
            operation,
        };
        let reads = [
            EndpointRequest::Discover,
            EndpointRequest::DiscoverV2,
            EndpointRequest::StandingGrants,
            query(DiagnosticOperation::Status),
            query(DiagnosticOperation::StopCapture { id: 1 }),
        ];
        let others = [
            EndpointRequest::Invite {
                code: 1_000_000_000_000_000,
            },
            EndpointRequest::OfferV2 {
                code: 1_000_000_000_000_000,
                viewer: viewer(&member("laptop", 1)?),
                runtime_epoch: 1,
                grant_revision: 2,
                domain: DiagnosticDomain::Stream,
                terms: GrantTerms::legacy(false),
                duration_secs: 60,
            },
            EndpointRequest::Withdraw {
                target: target.clone(),
            },
            EndpointRequest::WithdrawStanding { id: 1 },
            EndpointRequest::SharedSession {
                target: target.clone(),
            },
            query(DiagnosticOperation::BundlePreview {
                captures: Vec::new(),
                destination: DiagnosticDestination::File,
                retention_secs: 30,
            }),
        ];
        let role = OnceLock::new();
        assert!(reads.iter().chain(&others).all(|row| admits(&role, row)));

        // A visit with a share of its own keeps all its requests.
        assert!(act_for(&role, requester("helper", 1)?, true).is_err());
        assert!(role.get().is_none());

        for _ in 0..2 {
            act_for(&role, requester("helper", 1)?, false)?;
        }
        assert!(reads.iter().all(|row| admits(&role, row)));
        assert!(others.iter().all(|row| !admits(&role, row)));
        for other in [requester("helper", 2)?, requester("other", 1)?] {
            assert!(act_for(&role, other, false).is_err());
        }
        assert_eq!(role.get(), Some(&requester("helper", 1)?));
        Ok(())
    }

    #[test]
    fn a_lost_viewer_ends_its_correlated_capture() -> Result<(), PortError> {
        use DiagnosticOperation as Op;
        use DiagnosticResult as Reply;
        let pending = |operation| Pending {
            requester: Weak::new(),
            operation,
            reply: oneshot::channel().0,
        };
        let id = CorrelationId::new(8).ok_or(PortError::NotFound)?;
        let now = Instant::now();
        let start = pending(Op::StartCorrelated {
            id,
            purpose: CapturePurpose::Stalled,
            duration_secs: 31,
            max_events: 10,
            max_bytes: MAX_EVENT_V2_BYTES,
        });
        let receipt = |state, remaining_secs| Reply::Capture {
            id: 8,
            state,
            remaining_secs,
        };
        let mut leases = Vec::new();
        remember_lease(&mut leases, &start, &receipt(CaptureState::Exhausted, 0), now)?;
        assert!(leases.is_empty());
        let active = receipt(CaptureState::Active, 31);
        for _ in 0..2 {
            remember_lease(&mut leases, &start, &active, now)?;
        }
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].withdrawal, Op::StopCapture { id: 8 });
        assert_eq!(leases[0].expires, now + Duration::from_secs(31));
        // Its viewer is gone, so the next poll sends this withdrawal.
        assert!(leases[0].origin.upgrade().is_none());
        for (other, remaining) in [(9, 1), (8, 0)] {
            let ended = Reply::Capture {
                id: other,
                state: CaptureState::Stopped,
                remaining_secs: 0,
            };
            let stop = pending(Op::StopCapture { id: other });
            remember_lease(&mut leases, &stop, &ended, now)?;
            assert_eq!(leases.len(), remaining);
        }
        Ok(())
    }

    #[test]
    fn a_bundle_needs_no_lease() -> Result<(), Box<dyn std::error::Error>> {
        let manifest = BundleManifest {
            format: BUNDLE_FORMAT,
            kind: EndpointKind::Android,
            domain: DiagnosticDomain::Stream,
            runtime_epoch: 1,
            grant_revision: 2,
            created_at: None,
            elapsed_ms: 5,
            destination: DiagnosticDestination::File,
            retention_secs: 30,
            captures: Vec::new(),
            dropped: 0,
            omitted: 0,
            gap: false,
        };
        let bundle = DiagnosticBundle::fit(manifest, None, Vec::new()).ok_or("bundle")?;
        let digest = bundle.digest().ok_or("digest")?;
        let result = DiagnosticResult::Bundle {
            digest,
            bundle: Box::new(bundle),
        };
        let mut leases = Vec::new();
        for operation in [
            DiagnosticOperation::BundlePreview {
                captures: Vec::new(),
                destination: DiagnosticDestination::File,
                retention_secs: 30,
            },
            DiagnosticOperation::BundleExport { digest },
        ] {
            assert!(result.valid_for(&operation));
            let pending = Pending {
                requester: Weak::new(),
                operation,
                reply: oneshot::channel().0,
            };
            remember_lease(&mut leases, &pending, &result, Instant::now())?;
        }
        assert!(leases.is_empty());
        Ok(())
    }
}
