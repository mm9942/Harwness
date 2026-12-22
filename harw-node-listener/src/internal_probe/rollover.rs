//! Candidate probe and durable staging admitted by the internal peer policy.

use super::*;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::signature::{ML_DSA_87, ParsedPublicKey};
use harw_onion::OnionLocator;
use harw_onion::rotation::LocatorGeneration;
use harw_protocol::onion_rollover::{
    COMMITTED_PATH, CandidateChallenge, CandidateResponse, CommittedAck, DecisionKind, Digest,
    INTERNAL_STAGE_QUERY, INTERNAL_STAGED_QUERY, MAX_ROLLOVER_MESSAGE, ML_DSA_87_SIGNATURE_BYTES,
    PROBE_PATH, RolloverPlane, RouteScope, RouteVersion, STATE_PATH, SignedDecision, SignedOffer,
    VERSION,
};
use http_body_util::Limited;
use tokio::sync::{mpsc, oneshot};

const BUDGET: Duration = Duration::from_secs(15);
const MAX_PROBE_CONNECTIONS: usize = 2;
/// Every recipient of a group may use its connections at the same time. The
/// transport of one intake admits eight connections in total.
const MAX_REQUIRED_ROUTES: usize = 3;
/// A held stage reply of one recipient outlasts the visits of the others.
const GROUP_WINDOW: Duration = Duration::from_secs(120);
type PolicyCurrent = dyn Fn() -> bool + Send + Sync;

pub struct InternalCandidateOwner {
    reservation: Arc<Reservation>,
    withdraw: watch::Sender<bool>,
    stages: mpsc::Receiver<InternalStageRequest>,
    confirmations: mpsc::Receiver<InternalCommitRequest>,
}

#[derive(Clone)]
pub struct InternalCandidateRoute {
    reservation: Arc<Reservation>,
    withdrawn: watch::Receiver<bool>,
    /// Routes of the additional required recipients. They never nest.
    required: Arc<[InternalCandidateRoute]>,
}

struct Reservation {
    offer: SignedOffer,
    digest: Digest,
    checkpoint: Digest,
    anchor: Digest,
    locator: LocatorVersion,
    authority: Vec<u8>,
    recipient: NodeId,
    peers: Arc<PeerPolicy>,
    policy_current: Arc<PolicyCurrent>,
    slots: tokio::sync::Semaphore,
    stages: mpsc::Sender<InternalStageRequest>,
    confirmations: mpsc::Sender<InternalCommitRequest>,
    activation: Mutex<Activation>,
    retained_stage: Mutex<Option<CandidateResponse>>,
    draining: watch::Sender<bool>,
}

enum Activation {
    Pending,
    Committed {
        publication: Option<OnionPublication>,
        acknowledgement: Box<CommittedAck>,
        signed: Box<SignedDecision>,
    },
}

/// Exact commit acknowledgement from the enrolled peer on the active publication.
pub struct InternalCommitRequest {
    route: InternalCandidateRoute,
    channel: OwnerProcessChannelBinding,
    publication: OnionPublication,
    acknowledgement: CommittedAck,
    lookup: bool,
    reply: oneshot::Sender<CommitReply>,
}

enum CommitReply {
    Present,
    Missing,
    Unavailable,
    Denied,
}

impl InternalCommitRequest {
    #[must_use]
    pub fn is_lookup(&self) -> bool {
        self.lookup
    }

    #[must_use]
    pub fn acknowledgement(&self) -> Option<&CommittedAck> {
        (!self.reply.is_closed()
            && self.route.admits(&self.publication, &self.channel)
            && self.route.matches_acknowledgement(&self.acknowledgement))
        .then_some(&self.acknowledgement)
    }

    pub fn finish(self, persisted: bool) {
        let reply = if !self.lookup && persisted && self.acknowledgement().is_some() {
            CommitReply::Present
        } else {
            CommitReply::Denied
        };
        let _ = self.reply.send(reply);
    }

    pub fn finish_lookup(self, persisted: Result<bool, ()>) {
        let reply = if !self.lookup || self.acknowledgement().is_none() {
            CommitReply::Denied
        } else {
            match persisted {
                Ok(true) => CommitReply::Present,
                Ok(false) => CommitReply::Missing,
                Err(()) => CommitReply::Unavailable,
            }
        };
        let _ = self.reply.send(reply);
    }
}

/// A stage operation from an authenticated candidate connection.
/// A missing observation timestamp denotes readback of an existing receipt.
pub struct InternalStageRequest {
    route: InternalCandidateRoute,
    channel: OwnerProcessChannelBinding,
    publication: OnionPublication,
    probe: CandidateResponse,
    observed_at_ms: Option<u64>,
    reply: oneshot::Sender<bool>,
}

/// A durable receipt can be reviewed after its response has been sent.
/// The weak channel witness cannot outlive or revive that authenticated link.
pub struct InternalStageObservation {
    route: InternalCandidateRoute,
    channel: OwnerProcessChannelBinding,
    publication: OnionPublication,
    probe: CandidateResponse,
    observed_at_ms: u64,
}

impl InternalStageObservation {
    pub fn receipt(
        &self,
        offer: Digest,
        publication: &OnionPublication,
    ) -> Option<(Digest, Digest, Option<u64>)> {
        if !publication.same_launch(&self.publication)
            || offer != self.probe.challenge.offer_digest
            || !self.route.admits(publication, &self.channel)
            || !self.route.current(publication)
        {
            return None;
        }
        Some((
            self.probe.challenge.challenge,
            self.probe.challenge.staged_checkpoint,
            Some(self.observed_at_ms),
        ))
    }

    /// Continue the same durable stage on the live channel of an exact
    /// repeated lookup. The original observation time never changes.
    pub fn renew(&mut self, request: &InternalStageRequest) -> bool {
        if request.observed_at_ms.is_some()
            || !same_stage(
                (&self.route.reservation, &self.probe),
                (&request.route.reservation, &request.probe),
            )
            || !request.publication.same_launch(&self.publication)
            || !self.route.admits(&self.publication, &request.channel)
            || !self.route.current(&self.publication)
        {
            return false;
        }
        self.channel = request.channel.clone();
        true
    }
}

/// Exactly the same reservation and challenge, never equal values of another.
fn same_stage(
    held: (&Arc<Reservation>, &CandidateResponse),
    lookup: (&Arc<Reservation>, &CandidateResponse),
) -> bool {
    Arc::ptr_eq(held.0, lookup.0) && held.1 == lookup.1
}

impl InternalStageRequest {
    pub fn observation(&self) -> Option<InternalStageObservation> {
        let observed_at_ms = self.observed_at_ms?;
        self.receipt(self.probe.challenge.offer_digest, &self.publication)?;
        Some(InternalStageObservation {
            route: self.route.clone(),
            channel: self.channel.clone(),
            publication: self.publication.clone(),
            probe: self.probe.clone(),
            observed_at_ms,
        })
    }
    pub fn receipt(
        &self,
        offer: Digest,
        publication: &OnionPublication,
    ) -> Option<(Digest, Digest, Option<u64>)> {
        let proof = &self.probe;
        if self.reply.is_closed()
            || offer != proof.challenge.offer_digest
            || publication.generation() != self.publication.generation()
            || !self.route.admits(&self.publication, &self.channel)
            || !self.route.current(publication)
        {
            return None;
        }
        Some((
            proof.challenge.challenge,
            proof.challenge.staged_checkpoint,
            self.observed_at_ms,
        ))
    }

    pub fn finish(self, persisted: bool) {
        let reservation = &self.route.reservation;
        if persisted && self.observed_at_ms.is_some() {
            let Ok(mut stage) = reservation.retained_stage.lock() else {
                let _ = self.reply.send(false);
                return;
            };
            if stage.as_ref().is_some_and(|record| record != &self.probe) {
                let _ = self.reply.send(false);
                return;
            }
            *stage = Some(self.probe);
        }
        let _ = self
            .reply
            .send(persisted && self.route.admits(&self.publication, &self.channel));
    }
}

impl InternalProbeIntake {
    /// Full public key of the independently configured service identity.
    pub fn local_public_key(&self) -> &[u8] {
        self.transport.local_public_key()
    }

    /// Build the intake for an already verified committed locator. Clones
    /// share the same predecessor fence when the next handover begins.
    pub fn committed_rollover_intake(
        &self,
        route: &InternalCandidateRoute,
    ) -> Result<Self, ListenerError> {
        let reservation = &route.reservation;
        if !Arc::ptr_eq(&self.peers, &reservation.peers)
            || reservation.offer.offer.scope.service != self.service.as_str()
            || !(reservation.policy_current)()
            || !reservation
                .activation
                .lock()
                .is_ok_and(|mode| matches!(*mode, Activation::Committed { .. }))
        {
            return Err(ListenerError::UnknownPeer);
        }
        let mut intake = self.clone();
        intake.expected = reservation.locator.clone();
        intake.draining = reservation.draining.clone();
        Ok(intake)
    }

    /// Authorize exactly one signed reservation against this intake's
    /// independently pinned static peers and current local policy.
    pub fn authorize_rollover_candidate(
        &self,
        scope: &RouteScope,
        authority: &[u8],
        anchor: Digest,
        offer: SignedOffer,
        policy_current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(InternalCandidateOwner, InternalCandidateRoute), ListenerError> {
        self.configure_rollover_candidate(
            scope,
            authority,
            anchor,
            offer,
            None,
            None,
            policy_current,
        )
    }

    /// Authorize the separately signed reservation of one additional required
    /// recipient. It may only name the exact transition of the primary route,
    /// and `recovered` follows whether that route is already committed.
    #[allow(clippy::too_many_arguments)]
    pub fn authorize_required_candidate(
        &self,
        primary: &InternalCandidateRoute,
        scope: &RouteScope,
        authority: &[u8],
        anchor: Digest,
        offer: SignedOffer,
        recovered: Option<&SignedDecision>,
        policy_current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(InternalCandidateOwner, InternalCandidateRoute), ListenerError> {
        self.configure_rollover_candidate(
            scope,
            authority,
            anchor,
            offer,
            recovered,
            Some(primary),
            policy_current,
        )
    }

    /// Reopen an already committed route from the controller's verified journal.
    pub fn recover_rollover_candidate(
        &self,
        scope: &RouteScope,
        authority: &[u8],
        anchor: Digest,
        offer: SignedOffer,
        decision: &SignedDecision,
        policy_current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(InternalCandidateOwner, InternalCandidateRoute), ListenerError> {
        self.configure_rollover_candidate(
            scope,
            authority,
            anchor,
            offer,
            Some(decision),
            None,
            policy_current,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn configure_rollover_candidate(
        &self,
        scope: &RouteScope,
        authority: &[u8],
        anchor: Digest,
        offer: SignedOffer,
        recovered: Option<&SignedDecision>,
        primary: Option<&InternalCandidateRoute>,
        policy_current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(InternalCandidateOwner, InternalCandidateRoute), ListenerError> {
        let recipient =
            NodeId::try_from_str(&scope.recipient_node).map_err(|_| ListenerError::UnknownPeer)?;
        let candidate = offer
            .offer
            .candidate
            .locator
            .parse::<OnionLocator>()
            .map_err(|_| ListenerError::UnknownPeer)?;
        let prior = offer
            .offer
            .prior
            .locator
            .parse::<OnionLocator>()
            .map_err(|_| ListenerError::UnknownPeer)?;
        let configured_prior = offer.offer.prior.generation == self.expected.generation().get()
            && offer.offer.prior.locator == self.expected.locator().to_string()
            && candidate.host() != self.expected.locator().host();
        let configured_candidate = recovered.is_some()
            && offer.offer.candidate.generation == self.expected.generation().get()
            && &candidate == self.expected.locator();
        let configured_genesis = recovered.is_some()
            && self.expected.generation() == LocatorGeneration::FIRST
            && (RouteVersion {
                generation: self.expected.generation().get(),
                locator: self.expected.locator().to_string(),
            })
            .anchor(scope, harw_protocol::onion_rollover::digest(authority))
            .ok()
                == Some(anchor);
        let configured = match primary {
            Some(primary) => {
                Arc::ptr_eq(&self.peers, &primary.reservation.peers)
                    && primary.accepts_required(&offer, &recipient, recovered.is_some())
            }
            None => configured_prior || configured_candidate || configured_genesis,
        };
        if scope.plane != RolloverPlane::Internal
            || anchor == [0; 32]
            || scope.service != self.service.as_str()
            || scope.node != self.local_node_id().as_str()
            || scope.transport_fingerprint != self.local_key_fingerprint()
            || !self.peers.admits(&recipient, scope.recipient_fingerprint)
            || !policy_current()
            || offer.offer.scope != *scope
            || !configured
            || prior.host() == candidate.host()
            || prior.to_string() != offer.offer.prior.locator
            || candidate.to_string() != offer.offer.candidate.locator
            || authority.len() != 2592
            || offer.signature.len() != ML_DSA_87_SIGNATURE_BYTES
        {
            return Err(ListenerError::UnknownPeer);
        }
        let transcript = offer
            .offer
            .transcript()
            .map_err(|_| ListenerError::UnknownPeer)?;
        let key =
            ParsedPublicKey::new(&ML_DSA_87, authority).map_err(|_| ListenerError::UnknownPeer)?;
        key.verify_sig(&transcript, &offer.signature)
            .map_err(|_| ListenerError::UnknownPeer)?;
        let digest = harw_protocol::onion_rollover::digest(&transcript);
        let checkpoint = offer
            .offer
            .staged_checkpoint(anchor)
            .map_err(|_| ListenerError::UnknownPeer)?;
        let generation = LocatorGeneration::new(offer.offer.candidate.generation)
            .map_err(|_| ListenerError::UnknownPeer)?;
        let activation = if let Some(decision) = recovered {
            verify_commit(&offer, digest, &key, decision)?;
            let acknowledgement =
                CommittedAck::from_transition(&offer.offer, &decision.decision, anchor)
                    .map_err(|_| ListenerError::UnknownPeer)?;
            Activation::Committed {
                publication: None,
                acknowledgement: Box::new(acknowledgement),
                signed: Box::new(decision.clone()),
            }
        } else {
            Activation::Pending
        };
        let (stages, requests) = mpsc::channel(MAX_PROBE_CONNECTIONS);
        let (confirmations, commit_requests) = mpsc::channel(MAX_PROBE_CONNECTIONS);
        let reservation = Arc::new(Reservation {
            offer,
            digest,
            checkpoint,
            anchor,
            locator: LocatorVersion::new(generation, candidate),
            authority: authority.to_vec(),
            recipient,
            peers: Arc::clone(&self.peers),
            policy_current: Arc::new(policy_current),
            slots: tokio::sync::Semaphore::new(MAX_PROBE_CONNECTIONS),
            stages,
            confirmations,
            activation: Mutex::new(activation),
            retained_stage: Mutex::new(None),
            draining: watch::channel(false).0,
        });
        let (withdraw, withdrawn) = watch::channel(false);
        Ok((
            InternalCandidateOwner {
                reservation: Arc::clone(&reservation),
                withdraw,
                stages: requests,
                confirmations: commit_requests,
            },
            InternalCandidateRoute {
                reservation,
                withdrawn,
                required: Vec::new().into(),
            },
        ))
    }

    /// Serve candidate control operations and, after durable activation,
    /// independently authorized application traffic on this exact publication.
    pub async fn serve_rollover_candidate(
        &self,
        stream: AcceptedOnionStream,
        route: InternalCandidateRoute,
    ) -> Result<(), ListenerError> {
        let (io, ingress) = stream.into_parts();
        let publication = ingress.publication();
        if !Arc::ptr_eq(&self.peers, &route.reservation.peers) {
            return Err(ListenerError::UnknownPeer);
        }
        if route.active(publication) {
            let active = self.committed_rollover_intake(&route)?;
            return active
                .serve_application(io, publication, Duration::from_secs(8), Some(route))
                .await;
        }
        if !route.current(publication) {
            return Err(ListenerError::UnknownPeer);
        }
        let _slot =
            route.reservation.slots.try_acquire().map_err(|_| {
                ListenerError::Io("Agent Onion candidate probe is at capacity".into())
            })?;
        let until = route.reservation.offer.offer.expires_at_ms;
        let now = now_ms().ok_or(ListenerError::UnknownPeer)?;
        let remaining = Duration::from_millis(until.saturating_sub(now));
        // Only an authenticated peer gains the longer window of a group. The
        // handshake keeps the budget of a single recipient.
        let timeout = BUDGET.min(remaining);
        let window = if route.required.is_empty() {
            timeout
        } else {
            GROUP_WINDOW.min(remaining)
        };
        let service = CandidateService::new(route.clone(), publication.clone());
        let mut withdrawn = route.withdrawn;
        tokio::select! {
            biased;
            _ = withdrawn.wait_for(|closed| *closed) => Ok(()),
            () = publication.retired() => Ok(()),
            () = tokio::time::sleep(window) => Ok(()),
            result = self.transport.serve_io(io, service, timeout) =>
                result.map_err(|_| ListenerError::Io("internal candidate probe ended".into())),
        }
    }
}

impl Drop for InternalCandidateOwner {
    fn drop(&mut self) {
        self.withdraw.send_replace(true);
    }
}

impl InternalCandidateOwner {
    pub async fn next_stage(&mut self) -> Option<InternalStageRequest> {
        self.stages.recv().await
    }

    pub async fn next_confirmation(&mut self) -> Option<InternalCommitRequest> {
        self.confirmations.recv().await
    }

    /// Poll form of [`Self::next_stage`] for a group of owners.
    pub fn poll_stage(&mut self, cx: &mut Context<'_>) -> Poll<Option<InternalStageRequest>> {
        self.stages.poll_recv(cx)
    }

    /// Poll form of [`Self::next_confirmation`] for a group of owners.
    pub fn poll_confirmation(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<InternalCommitRequest>> {
        self.confirmations.poll_recv(cx)
    }

    /// Switch the exact live publisher to the committed application route.
    pub fn activate(
        &self,
        publication: &OnionPublication,
        decision: &SignedDecision,
    ) -> Result<(), ListenerError> {
        let reservation = &self.reservation;
        let key = ParsedPublicKey::new(&ML_DSA_87, &reservation.authority)
            .map_err(|_| ListenerError::UnknownPeer)?;
        verify_commit(&reservation.offer, reservation.digest, &key, decision)?;
        let acknowledgement = CommittedAck::from_transition(
            &reservation.offer.offer,
            &decision.decision,
            reservation.anchor,
        )
        .map_err(|_| ListenerError::UnknownPeer)?;
        let mut mode = reservation
            .activation
            .lock()
            .map_err(|_| ListenerError::UnknownPeer)?;
        if *self.withdraw.borrow()
            || !reservation.matches(publication)
            || !matches!(*mode, Activation::Pending)
        {
            return Err(ListenerError::UnknownPeer);
        }
        *mode = Activation::Committed {
            publication: Some(publication.clone()),
            acknowledgement: Box::new(acknowledgement),
            signed: Box::new(decision.clone()),
        };
        Ok(())
    }
}

impl InternalCandidateRoute {
    /// Serve the additional required recipients on the same publication, each
    /// on its own reservation. Nothing is combined between the recipients.
    pub fn with_required(mut self, required: Vec<Self>) -> Result<Self, ListenerError> {
        if required.is_empty() {
            return Ok(self);
        }
        if !self.required.is_empty() || required.len() > MAX_REQUIRED_ROUTES {
            return Err(ListenerError::UnknownPeer);
        }
        let primary = &self.reservation;
        for (index, route) in required.iter().enumerate() {
            let next = &route.reservation;
            if !route.required.is_empty()
                || !Arc::ptr_eq(&next.peers, &primary.peers)
                || !primary.same_transition(&next.offer)
                || next.recipient == primary.recipient
                || required[..index]
                    .iter()
                    .any(|other| other.reservation.recipient == next.recipient)
            {
                return Err(ListenerError::UnknownPeer);
            }
        }
        self.reservation
            .slots
            .add_permits(MAX_PROBE_CONNECTIONS * required.len());
        self.required = required.into();
        Ok(self)
    }

    /// Whether this primary route may be extended by exactly this offer.
    fn accepts_required(&self, offer: &SignedOffer, recipient: &NodeId, committed: bool) -> bool {
        self.required.is_empty()
            && self.reservation.same_transition(offer)
            && self.reservation.recipient != *recipient
            && self
                .reservation
                .activation
                .lock()
                .is_ok_and(|mode| matches!(*mode, Activation::Committed { .. }) == committed)
    }

    /// The reservation of the authenticated peer. Any other peer keeps the
    /// primary route, which refuses it.
    fn for_recipient(&self, node: &NodeId, key: Option<[u8; 32]>) -> &Self {
        std::iter::once(self)
            .chain(self.required.iter())
            .find(|route| route.serves(node, key))
            .unwrap_or(self)
    }

    fn serves(&self, node: &NodeId, key: Option<[u8; 32]>) -> bool {
        *node == self.reservation.recipient
            && key == Some(self.reservation.offer.offer.scope.recipient_fingerprint)
    }

    pub(super) fn active(&self, publication: &OnionPublication) -> bool {
        if !self.reservation.matches(publication) {
            return false;
        }
        let Ok(mut mode) = self.reservation.activation.lock() else {
            return false;
        };
        let Activation::Committed {
            publication: current,
            ..
        } = &mut *mode
        else {
            return false;
        };
        match current {
            Some(open) if open.generation() == publication.generation() => true,
            Some(open) if open.is_live() => false,
            _ => {
                // An Arti restart can incarnate the same committed locator.
                // No second live incarnation may inherit its application routes.
                *current = Some(publication.clone());
                true
            }
        }
    }

    fn matches_acknowledgement(&self, ack: &CommittedAck) -> bool {
        self.reservation.activation.lock().is_ok_and(|mode| {
            matches!(&*mode, Activation::Committed { acknowledgement, .. } if acknowledgement.as_ref() == ack)
        })
    }

    fn acknowledgement_for(&self, commitment: Digest) -> Option<CommittedAck> {
        let mode = self.reservation.activation.lock().ok()?;
        match &*mode {
            Activation::Committed {
                acknowledgement, ..
            } if acknowledgement.commitment().ok() == Some(commitment) => {
                Some(acknowledgement.as_ref().clone())
            }
            _ => None,
        }
    }

    fn current(&self, publication: &OnionPublication) -> bool {
        self.withdrawn.has_changed().is_ok()
            && !*self.withdrawn.borrow()
            && self.reservation.matches(publication)
            && now_ms().is_some_and(|now| self.reservation.offer.offer.is_live(now))
            && self
                .reservation
                .activation
                .lock()
                .is_ok_and(|mode| matches!(*mode, Activation::Pending))
    }

    fn admits(&self, publication: &OnionPublication, channel: &OwnerProcessChannelBinding) -> bool {
        (self.current(publication) || self.active(publication))
            && channel.is_live()
            && !channel.is_dialer()
            && self.serves(
                &channel.peer().node_id,
                channel.verified_peer_key_fingerprint(),
            )
    }
}

impl Reservation {
    /// Another recipient of the same service and tenant, moving between the
    /// same two locators. The signatures are verified separately.
    fn same_transition(&self, other: &SignedOffer) -> bool {
        let (own, next) = (&self.offer.offer, &other.offer);
        own.prior == next.prior
            && own.candidate == next.candidate
            && own.scope.deployment == next.scope.deployment
            && own.scope.service == next.scope.service
            && own.scope.node == next.scope.node
            && own.scope.tenant == next.scope.tenant
            && own.scope.transport_fingerprint == next.scope.transport_fingerprint
    }

    fn matches(&self, publication: &OnionPublication) -> bool {
        let offer = &self.offer.offer;
        publication.is_live()
            && publication.plane() == OnionPlane::Internal
            && publication.service_id().as_str() == offer.scope.service
            && publication.locator_generation().get() == offer.candidate.generation
            && publication.locator() == self.locator.locator()
            && (self.policy_current)()
            && self
                .peers
                .admits(&self.recipient, offer.scope.recipient_fingerprint)
    }
}

fn verify_commit(
    offer: &SignedOffer,
    digest: Digest,
    authority: &ParsedPublicKey,
    signed: &SignedDecision,
) -> Result<(), ListenerError> {
    let decision = &signed.decision;
    if !matches!(decision.kind, DecisionKind::Commit { .. })
        || decision.offer_digest != digest
        || decision.rotation_id != offer.offer.rotation_id
        || decision.candidate_generation != offer.offer.candidate.generation
        || !offer.offer.is_live(decision.decided_at_ms)
        || signed.signature.len() != ML_DSA_87_SIGNATURE_BYTES
    {
        return Err(ListenerError::UnknownPeer);
    }
    let transcript = decision
        .transcript()
        .map_err(|_| ListenerError::UnknownPeer)?;
    authority
        .verify_sig(&transcript, &signed.signature)
        .map_err(|_| ListenerError::UnknownPeer)
}

#[derive(Clone)]
pub(super) struct CandidateService {
    route: InternalCandidateRoute,
    publication: OnionPublication,
    used: Arc<AtomicBool>,
    probe: Arc<Mutex<Option<(CandidateResponse, u64)>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CandidateOperation {
    Probe,
    Record,
    Lookup,
}

impl tower_service::Service<Request<Incoming>> for CandidateService {
    type Response = Response<NodeBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        let service = self.clone();
        Box::pin(async move { Ok(service.handle(request).await) })
    }
}

impl CandidateService {
    pub(super) fn new(route: InternalCandidateRoute, publication: OnionPublication) -> Self {
        Self {
            route,
            publication,
            used: Arc::new(AtomicBool::new(false)),
            probe: Arc::new(Mutex::new(None)),
        }
    }

    pub(super) async fn handle(&self, request: Request<Incoming>) -> Response<NodeBody> {
        if self.route.required.is_empty() {
            return self.serve(request).await;
        }
        let mut service = self.clone();
        if let Some(channel) = owner_process_channel_binding_of(&request) {
            service.route = self
                .route
                .for_recipient(
                    &channel.peer().node_id,
                    channel.verified_peer_key_fingerprint(),
                )
                .clone();
        }
        service.serve(request).await
    }

    async fn serve(&self, request: Request<Incoming>) -> Response<NodeBody> {
        let refuse = || box_response(status(StatusCode::FORBIDDEN, ""));
        if request.uri().path() == STATE_PATH {
            return self.decision(request);
        }
        if request.uri().path() == COMMITTED_PATH {
            return self.confirm(request).await;
        }
        if request.method() != Method::POST || request.uri().path() != PROBE_PATH {
            return box_response(status(StatusCode::NOT_FOUND, ""));
        }
        let operation = match request.uri().query() {
            None => CandidateOperation::Probe,
            Some(INTERNAL_STAGE_QUERY) => CandidateOperation::Record,
            Some(INTERNAL_STAGED_QUERY) => CandidateOperation::Lookup,
            _ => return box_response(status(StatusCode::NOT_FOUND, "")),
        };
        let Some(channel) = owner_process_channel_binding_of(&request) else {
            return refuse();
        };
        let current = || self.route.admits(&self.publication, &channel);
        if !current()
            || (operation == CandidateOperation::Record && !self.route.current(&self.publication))
            || (operation == CandidateOperation::Probe && self.used.swap(true, Ordering::AcqRel))
        {
            return refuse();
        }
        let Ok(body) = Limited::new(request.into_body(), MAX_ROLLOVER_MESSAGE)
            .collect()
            .await
        else {
            return box_response(status(StatusCode::BAD_REQUEST, ""));
        };
        if operation != CandidateOperation::Probe {
            return self.stage(channel, operation, &body.to_bytes()).await;
        }
        let Ok(incoming) = CandidateChallenge::from_wire(&body.to_bytes()) else {
            return box_response(status(StatusCode::BAD_REQUEST, ""));
        };
        let reply = self.response(incoming.challenge);
        if incoming != reply.challenge || !current() {
            return refuse();
        }
        let Ok(body) = serde_json::to_vec(&reply) else {
            return box_response(status(StatusCode::INTERNAL_SERVER_ERROR, ""));
        };
        let (Ok(mut probe), Some(now)) = (self.probe.lock(), now_ms()) else {
            return refuse();
        };
        if !current() {
            return refuse();
        }
        *probe = Some((reply, now));
        let mut response = Response::new(harw_node_transport::full_body(body));
        response.headers_mut().insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        response
    }

    // The independently staged recipient can recover the exact signed
    // Commit after losing the original delivery or the predecessor. No
    // listing, successor discovery, acknowledgement or grant is implied.
    fn decision(&self, request: Request<Incoming>) -> Response<NodeBody> {
        let refuse = || box_response(status(StatusCode::FORBIDDEN, ""));
        let missing = || box_response(status(StatusCode::NOT_FOUND, ""));
        let Some(channel) = owner_process_channel_binding_of(&request) else {
            return refuse();
        };
        if !self.route.admits(&self.publication, &channel) {
            return refuse();
        }
        if request.method() != Method::GET
            || request
                .uri()
                .query()
                .and_then(harw_protocol::onion_rollover::handover_offer_id)
                != Some(self.route.reservation.digest)
            || !request.body().is_end_stream()
            || request.headers().contains_key(http::header::UPGRADE)
            || request
                .headers()
                .contains_key(http::header::CONTENT_ENCODING)
            || !self.route.active(&self.publication)
        {
            return missing();
        }
        let Ok(mode) = self.route.reservation.activation.lock() else {
            return refuse();
        };
        let Activation::Committed { signed, .. } = &*mode else {
            return missing();
        };
        let Ok(body) = serde_json::to_vec(signed) else {
            return refuse();
        };
        drop(mode);
        if body.len() > MAX_ROLLOVER_MESSAGE || !self.route.admits(&self.publication, &channel) {
            return refuse();
        }
        let mut response = Response::new(harw_node_transport::full_body(body));
        response.headers_mut().insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        response.headers_mut().insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-store"),
        );
        response
    }

    async fn confirm(&self, request: Request<Incoming>) -> Response<NodeBody> {
        let refuse = || box_response(status(StatusCode::FORBIDDEN, ""));
        let missing = || box_response(status(StatusCode::NOT_FOUND, ""));
        let bad_request = || box_response(status(StatusCode::BAD_REQUEST, ""));
        let lookup = match (request.method(), request.uri().query()) {
            (method, Some(query)) if method == Method::GET => {
                let Some(id) = harw_protocol::onion_rollover::committed_receipt_id(query) else {
                    return missing();
                };
                Some(id)
            }
            (method, None) if method == Method::POST => None,
            _ => return missing(),
        };
        let headers = request.headers();
        if (lookup.is_none()
            && headers.get(http::header::CONTENT_TYPE)
                != Some(&http::HeaderValue::from_static("application/json")))
            || headers.contains_key(http::header::CONTENT_ENCODING)
            || headers.contains_key(http::header::UPGRADE)
        {
            return bad_request();
        }
        let Some(channel) = owner_process_channel_binding_of(&request) else {
            return refuse();
        };
        if !self.route.active(&self.publication) || !self.route.admits(&self.publication, &channel)
        {
            return refuse();
        }
        let limit = if lookup.is_some() {
            0
        } else {
            MAX_ROLLOVER_MESSAGE
        };
        let Ok(body) = Limited::new(request.into_body(), limit).collect().await else {
            return bad_request();
        };
        if body.trailers().is_some() {
            return bad_request();
        }
        let acknowledgement = if let Some(id) = lookup {
            let Some(ack) = self.route.acknowledgement_for(id) else {
                return missing();
            };
            ack
        } else {
            let Ok(ack) = CommittedAck::from_wire(&body.to_bytes()) else {
                return bad_request();
            };
            ack
        };
        if !self.route.admits(&self.publication, &channel)
            || !self.route.matches_acknowledgement(&acknowledgement)
        {
            return refuse();
        }
        let (reply, result) = oneshot::channel();
        let request = InternalCommitRequest {
            route: self.route.clone(),
            channel,
            publication: self.publication.clone(),
            acknowledgement,
            lookup: lookup.is_some(),
            reply,
        };
        if self
            .route
            .reservation
            .confirmations
            .try_send(request)
            .is_err()
        {
            return box_response(status(StatusCode::SERVICE_UNAVAILABLE, ""));
        }
        match result.await {
            Ok(CommitReply::Present) => box_response(status(StatusCode::NO_CONTENT, "")),
            Ok(CommitReply::Missing) => missing(),
            Ok(CommitReply::Unavailable) => {
                box_response(status(StatusCode::SERVICE_UNAVAILABLE, ""))
            }
            Ok(CommitReply::Denied) | Err(_) => refuse(),
        }
    }

    fn response(&self, challenge: Digest) -> CandidateResponse {
        let reservation = &self.route.reservation;
        let offer = &reservation.offer.offer;
        CandidateResponse {
            challenge: CandidateChallenge {
                version: VERSION,
                scope: offer.scope.clone(),
                candidate: RouteVersion {
                    generation: self.publication.locator_generation().get(),
                    locator: self.publication.locator().to_string(),
                },
                offer_digest: reservation.digest,
                rotation_id: offer.rotation_id,
                probe_nonce: offer.probe_nonce,
                staged_checkpoint: reservation.checkpoint,
                challenge,
            },
            publication_generation: self.publication.generation(),
        }
    }

    async fn stage(
        &self,
        channel: OwnerProcessChannelBinding,
        operation: CandidateOperation,
        bytes: &[u8],
    ) -> Response<NodeBody> {
        let refuse = || box_response(status(StatusCode::FORBIDDEN, ""));
        let Ok(probe) = serde_json::from_slice::<CandidateResponse>(bytes) else {
            return refuse();
        };
        if probe != self.response(probe.challenge.challenge)
            || probe.challenge.challenge == [0; 32]
            || !self.route.admits(&self.publication, &channel)
        {
            return refuse();
        }
        if operation == CandidateOperation::Lookup && self.route.active(&self.publication) {
            let retained = self
                .route
                .reservation
                .retained_stage
                .lock()
                .is_ok_and(|record| record.as_ref() == Some(&probe));
            return if retained && self.route.admits(&self.publication, &channel) {
                box_response(status(StatusCode::NO_CONTENT, ""))
            } else {
                refuse()
            };
        }
        let observed_at_ms = match operation {
            CandidateOperation::Record => {
                let Some((original, now)) = self.probe.lock().ok().and_then(|value| value.clone())
                else {
                    return refuse();
                };
                if original != probe {
                    return refuse();
                }
                Some(now)
            }
            CandidateOperation::Lookup => None,
            CandidateOperation::Probe => return refuse(),
        };
        let (reply, result) = oneshot::channel();
        let request = InternalStageRequest {
            route: self.route.clone(),
            channel,
            publication: self.publication.clone(),
            probe,
            observed_at_ms,
            reply,
        };
        if self.route.reservation.stages.try_send(request).is_err() {
            return box_response(status(StatusCode::SERVICE_UNAVAILABLE, ""));
        }
        if matches!(result.await, Ok(true)) {
            box_response(status(StatusCode::NO_CONTENT, ""))
        } else {
            refuse()
        }
    }
}

fn now_ms() -> Option<u64> {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
    use harw_protocol::onion_rollover::{RouteDecision, RouteOffer};

    #[test]
    fn signed_commit_requires_the_exact_live_offer_and_candidate()
    -> Result<(), Box<dyn std::error::Error>> {
        let signer = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
        let authority = ParsedPublicKey::new(&ML_DSA_87, signer.public_key().as_ref())?;
        let scope = RouteScope {
            deployment: "test".into(),
            service: "agent-internal".into(),
            plane: RolloverPlane::Internal,
            node: "host".into(),
            transport_fingerprint: [1; 32],
            tenant: "tenant".into(),
            recipient_node: "peer".into(),
            recipient_fingerprint: [2; 32],
            enrollment_revision: 1,
            policy_revision: 1,
            authority_id: "agent".into(),
            authority_version: 1,
        };
        let offer = SignedOffer {
            offer: RouteOffer {
                version: VERSION,
                scope,
                prior: RouteVersion {
                    generation: 1,
                    locator: "prior.onion:443".into(),
                },
                prior_record: [3; 32],
                prior_lineage: [4; 32],
                prior_high_water: 1,
                candidate: RouteVersion {
                    generation: 2,
                    locator: "candidate.onion:443".into(),
                },
                rotation_id: [5; 16],
                probe_nonce: [6; 32],
                not_before_ms: 100,
                expires_at_ms: 200,
            },
            signature: Vec::new(),
        };
        let digest = offer.offer.commitment()?;
        let decision = RouteDecision {
            version: VERSION,
            offer_digest: digest,
            rotation_id: offer.offer.rotation_id,
            candidate_generation: 2,
            decided_at_ms: 150,
            decision_epoch: 1,
            kind: DecisionKind::Commit {
                drain_until_ms: 210,
            },
        };
        let sign = |decision: RouteDecision| -> Result<SignedDecision, Box<dyn std::error::Error>> {
            let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
            signer.sign(&decision.transcript()?, &mut signature)?;
            Ok(SignedDecision {
                decision,
                signature,
            })
        };
        assert!(verify_commit(&offer, digest, &authority, &sign(decision.clone())?).is_ok());
        for wrong in [
            RouteDecision {
                candidate_generation: 3,
                ..decision.clone()
            },
            RouteDecision {
                decided_at_ms: 200,
                ..decision.clone()
            },
            RouteDecision {
                kind: DecisionKind::Abort,
                ..decision
            },
        ] {
            assert!(verify_commit(&offer, digest, &authority, &sign(wrong)?).is_err());
        }
        Ok(())
    }

    const PRIOR: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const NEXT: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
    const OTHER: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443";
    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn peers(ids: &[u8]) -> TestResult<Arc<PeerPolicy>> {
        let mut pinned = HashMap::new();
        for id in ids {
            pinned.insert(node(*id)?, [*id; 32]);
        }
        Ok(Arc::new(PeerPolicy {
            pinned,
            current: Arc::new(|_, _| true),
        }))
    }

    fn node(id: u8) -> TestResult<NodeId> {
        Ok(NodeId::try_from_str(&format!("peer-{id}"))?)
    }

    fn offer(id: u8, candidate: &str) -> SignedOffer {
        SignedOffer {
            offer: RouteOffer {
                version: VERSION,
                scope: RouteScope {
                    deployment: "test".into(),
                    service: "agent-internal".into(),
                    plane: RolloverPlane::Internal,
                    node: "host".into(),
                    transport_fingerprint: [99; 32],
                    tenant: "tenant".into(),
                    recipient_node: format!("peer-{id}"),
                    recipient_fingerprint: [id; 32],
                    enrollment_revision: u64::from(id),
                    policy_revision: 1,
                    authority_id: format!("agent-{id}"),
                    authority_version: 1,
                },
                prior: RouteVersion {
                    generation: 1,
                    locator: PRIOR.into(),
                },
                prior_record: [3; 32],
                prior_lineage: [4; 32],
                prior_high_water: 1,
                candidate: RouteVersion {
                    generation: 2,
                    locator: candidate.into(),
                },
                rotation_id: [id; 16],
                probe_nonce: [id; 32],
                not_before_ms: 100,
                expires_at_ms: 200,
            },
            signature: Vec::new(),
        }
    }

    fn route(
        peers: &Arc<PeerPolicy>,
        id: u8,
        candidate: &str,
    ) -> TestResult<InternalCandidateRoute> {
        Ok(InternalCandidateRoute {
            reservation: Arc::new(Reservation {
                offer: offer(id, candidate),
                digest: [id; 32],
                checkpoint: [id; 32],
                anchor: [id; 32],
                locator: LocatorVersion::new(LocatorGeneration::new(2)?, candidate.parse()?),
                authority: Vec::new(),
                recipient: node(id)?,
                peers: Arc::clone(peers),
                policy_current: Arc::new(|| true),
                slots: tokio::sync::Semaphore::new(MAX_PROBE_CONNECTIONS),
                stages: mpsc::channel(1).0,
                confirmations: mpsc::channel(1).0,
                activation: Mutex::new(Activation::Pending),
                retained_stage: Mutex::new(None),
                draining: watch::channel(false).0,
            }),
            withdrawn: watch::channel(false).1,
            required: Vec::new().into(),
        })
    }

    #[test]
    fn every_authenticated_recipient_reaches_only_its_own_reservation() -> TestResult {
        let peers = peers(&[1, 2, 3, 4])?;
        let group = route(&peers, 1, NEXT)?
            .with_required(vec![route(&peers, 2, NEXT)?, route(&peers, 3, NEXT)?])?;
        assert_eq!(
            group.reservation.slots.available_permits(),
            3 * MAX_PROBE_CONNECTIONS
        );
        let chosen = |id: u8, key: Option<[u8; 32]>| -> TestResult<Digest> {
            Ok(group.for_recipient(&node(id)?, key).reservation.digest)
        };
        for id in 1..=3 {
            assert_eq!(chosen(id, Some([id; 32]))?, [id; 32]);
        }
        // An optional peer, a foreign key or a missing witness stays on the
        // primary reservation, which does not serve it.
        for (id, key) in [(4, Some([4; 32])), (2, Some([3; 32])), (2, None)] {
            assert_eq!(chosen(id, key)?, [1; 32]);
            assert!(!group.serves(&node(id)?, key));
        }
        Ok(())
    }

    #[test]
    fn required_routes_share_one_transition_and_never_nest() -> TestResult {
        let shared = peers(&[1, 2, 3, 4, 5])?;
        let foreign = peers(&[1, 2, 3, 4, 5])?;
        let primary = route(&shared, 1, NEXT)?;
        let nested = route(&shared, 2, NEXT)?.with_required(vec![route(&shared, 3, NEXT)?])?;
        for refused in [
            vec![route(&foreign, 2, NEXT)?],
            vec![route(&shared, 1, NEXT)?],
            vec![route(&shared, 2, NEXT)?, route(&shared, 2, NEXT)?],
            vec![route(&shared, 2, OTHER)?],
            vec![nested],
            vec![
                route(&shared, 2, NEXT)?,
                route(&shared, 3, NEXT)?,
                route(&shared, 4, NEXT)?,
                route(&shared, 5, NEXT)?,
            ],
        ] {
            assert!(primary.clone().with_required(refused).is_err());
        }
        assert_eq!(
            primary.reservation.slots.available_permits(),
            MAX_PROBE_CONNECTIONS
        );
        assert!(
            primary
                .clone()
                .with_required(Vec::new())?
                .required
                .is_empty()
        );
        assert!(primary.accepts_required(&offer(2, NEXT), &node(2)?, false));
        assert!(!primary.accepts_required(&offer(2, NEXT), &node(2)?, true));
        assert!(!primary.accepts_required(&offer(2, OTHER), &node(2)?, false));
        assert!(!primary.accepts_required(&offer(1, NEXT), &node(1)?, false));
        let mut tenant = offer(2, NEXT);
        tenant.offer.scope.tenant = "other".into();
        assert!(!primary.accepts_required(&tenant, &node(2)?, false));
        Ok(())
    }

    #[test]
    fn only_the_exact_durable_probe_can_renew_a_stage() -> TestResult {
        let peers = peers(&[1, 2])?;
        let (own, equal) = (route(&peers, 1, NEXT)?, route(&peers, 1, NEXT)?);
        let probe = |challenge: Digest| CandidateResponse {
            challenge: CandidateChallenge {
                version: VERSION,
                scope: own.reservation.offer.offer.scope.clone(),
                candidate: own.reservation.offer.offer.candidate.clone(),
                offer_digest: own.reservation.digest,
                rotation_id: own.reservation.offer.offer.rotation_id,
                probe_nonce: own.reservation.offer.offer.probe_nonce,
                staged_checkpoint: own.reservation.checkpoint,
                challenge,
            },
            publication_generation: 7,
        };
        let held = probe([7; 32]);
        let holds = |reservation: &Arc<Reservation>, lookup: &CandidateResponse| {
            same_stage((&own.reservation, &held), (reservation, lookup))
        };
        assert!(holds(&own.reservation, &probe([7; 32])));
        assert!(!holds(&own.reservation, &probe([8; 32])));
        assert!(!holds(&equal.reservation, &held));
        Ok(())
    }
}
