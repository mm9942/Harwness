//! A probe-only acceptor for an explicitly reserved client publication.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::signature::{ML_DSA_87, ParsedPublicKey};
use bytes::Bytes;
use harw_node_transport::{
    NodeBody, OwnerProcessChannelBinding, full_body, node_key_fingerprint,
    owner_process_channel_binding_of,
};
use harw_onion::{AcceptedOnionStream, OnionLocator, OnionPublication};
use harw_protocol::channel::CLIENT_ONION_SERVICE;
use harw_protocol::onion_rollover::{
    CandidateChallenge, CandidateResponse, Digest, MAX_ROLLOVER_MESSAGE, ML_DSA_87_SIGNATURE_BYTES,
    PROBE_PATH, RolloverPlane, RouteScope, RouteVersion, SignedOffer, VERSION,
};
use harw_session_host::{ClientIdentity, ConnectionId, SessionHost, listeners::ListenerAdmission};
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use tokio::sync::watch;

use crate::{ListenerError, StreamIntake, UpgradeHandler, box_response, map_upgrade_error, status};

mod admission;
pub(crate) mod managed_status;
pub(crate) use admission::ScopedPublication;
pub use admission::{
    AuthenticatedCommitAck, CommitReceiptAction, CommitReceiptRequest, CommittedRoutes,
    RolloverAdmission, RolloverAdmissionOwner,
};
pub use managed_status::{GenesisOwnerStatusHandler, GenesisStatusPublication};

const PROBE_BUDGET: Duration = Duration::from_secs(15);
const AUTHORITY_KEY_BYTES: usize = 2592;

/// Scope and decision inputs originate in the local rotation controller.
/// The returned route can answer probes only while this owner is retained.
pub struct RolloverProbeOwner {
    reservation: Arc<Reservation>,
    withdraw: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct RolloverProbeRoute {
    reservation: Arc<Reservation>,
    withdrawn: watch::Receiver<bool>,
}

struct Reservation {
    offer: SignedOffer,
    digest: Digest,
    locator: OnionLocator,
    staged_checkpoint: Digest,
    staged: Mutex<Option<RolloverStageObservation>>,
    observed: tokio::sync::Notify,
}

/// Exact authenticated stage observation, issued only by the live candidate
/// after revalidating its required enrolled recipient on a fresh handshake.
#[derive(Clone)]
pub struct RolloverStageObservation {
    publication: OnionPublication,
    offer: Digest,
    challenge: Digest,
    checkpoint: Digest,
    observed_at_ms: u64,
    identity: ClientIdentity,
    host: Arc<SessionHost>,
    revision: u64,
    policy_revision: u64,
    roster: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    withdrawn: watch::Receiver<bool>,
}

impl RolloverStageObservation {
    /// The private controller rechecks this exact launch before journal writes.
    pub fn is_live(&self, publication: &OnionPublication) -> bool {
        !*self.withdrawn.borrow()
            && self.publication.same_launch(publication)
            && publication.is_live()
            && !self.host.is_draining()
            && self.roster.as_ref().is_none_or(|check| check())
    }

    /// Receipt inputs for the private controller journal. A restarted or
    /// retired publication cannot supply current evidence for a new decision.
    pub async fn receipt(
        &self,
        offer: Digest,
        publication: &OnionPublication,
    ) -> Option<(Digest, Digest, u64)> {
        if self.offer != offer
            || !self.is_live(publication)
            || !self
                .host
                .verify_rollover_recipient(&self.identity, self.revision, self.policy_revision)
                .await
                .ok()?
            || !self.is_live(publication)
        {
            return None;
        }
        Some((self.challenge, self.checkpoint, self.observed_at_ms))
    }
}

impl RolloverProbeOwner {
    /// Validate the exact reserved scope and the already provisioned independent
    /// authority key. No request parameter can install a reservation.
    pub fn authorize(
        scope: &RouteScope,
        authority_public_key: &[u8],
        genesis_anchor: Digest,
        offer: SignedOffer,
    ) -> Result<(Self, RolloverProbeRoute), ListenerError> {
        if &offer.offer.scope != scope
            || genesis_anchor == [0; 32]
            || scope.plane != RolloverPlane::Client
            || scope.service != CLIENT_ONION_SERVICE
            || authority_public_key.len() != AUTHORITY_KEY_BYTES
            || authority_public_key.iter().all(|byte| *byte == 0)
            || offer.signature.len() != ML_DSA_87_SIGNATURE_BYTES
        {
            return Err(ListenerError::UnknownPeer);
        }
        let transcript = offer
            .offer
            .transcript()
            .map_err(|_| ListenerError::UnknownPeer)?;
        let key = ParsedPublicKey::new(&ML_DSA_87, authority_public_key)
            .map_err(|_| ListenerError::UnknownPeer)?;
        key.verify_sig(&transcript, &offer.signature)
            .map_err(|_| ListenerError::UnknownPeer)?;
        let locator: OnionLocator = offer
            .offer
            .candidate
            .locator
            .parse()
            .map_err(|_| ListenerError::UnknownPeer)?;
        let prior: OnionLocator = offer
            .offer
            .prior
            .locator
            .parse()
            .map_err(|_| ListenerError::UnknownPeer)?;
        if locator.to_string() != offer.offer.candidate.locator
            || prior.to_string() != offer.offer.prior.locator
            || prior.host() == locator.host()
        {
            return Err(ListenerError::UnknownPeer);
        }
        let reservation = Arc::new(Reservation {
            locator,
            digest: harw_protocol::onion_rollover::digest(&transcript),
            staged_checkpoint: offer
                .offer
                .staged_checkpoint(genesis_anchor)
                .map_err(|_| ListenerError::UnknownPeer)?,
            offer,
            staged: Mutex::new(None),
            observed: tokio::sync::Notify::new(),
        });
        let (owner, withdrawn) = watch::channel(false);
        Ok((
            Self {
                reservation: Arc::clone(&reservation),
                withdraw: owner,
            },
            RolloverProbeRoute {
                reservation,
                withdrawn,
            },
        ))
    }

    /// Withdraw this candidate's probe and all its accepted handshakes.
    pub fn withdraw(&self) {
        self.withdraw.send_replace(true);
    }

    pub fn staged(&self) -> Option<RolloverStageObservation> {
        if *self.withdraw.borrow() {
            return None;
        }
        self.reservation.staged.lock().ok()?.clone()
    }

    pub async fn wait_for_probe(&self) {
        self.reservation.observed.notified().await;
    }
}

impl Drop for RolloverProbeOwner {
    fn drop(&mut self) {
        self.withdraw();
    }
}

impl RolloverProbeRoute {
    fn current(&self, publication: &OnionPublication) -> bool {
        self.matches_publication(publication)
            && now_ms().is_some_and(|now| self.reservation.offer.offer.is_live(now))
    }

    fn matches_publication(&self, publication: &OnionPublication) -> bool {
        let offer = &self.reservation.offer.offer;
        !*self.withdrawn.borrow()
            && publication.is_live()
            && publication.plane() == harw_onion::OnionPlane::Client
            && publication.service_id().as_str() == offer.scope.service
            && publication.locator_generation().get() == offer.candidate.generation
            && publication.locator() == &self.reservation.locator
    }

    async fn retired(&self) {
        let mut stop = self.withdrawn.clone();
        let _ = stop.wait_for(|withdrawn| *withdrawn).await;
    }
}

impl StreamIntake {
    /// Serve only the fixed probe on this actual Onion candidate. This port
    /// cannot open a Session, Files, Terminal, command or direct carrier.
    pub async fn serve_rollover_candidate(
        &self,
        stream: AcceptedOnionStream,
        route: RolloverProbeRoute,
        handshake_timeout: Duration,
    ) -> Result<(), ListenerError> {
        let (io, ingress) = stream.into_parts();
        let publication = ingress.publication();
        let offer = &route.reservation.offer.offer;
        let admission = self
            .service
            .admission
            .get()
            .filter(|admission| admission.enabled())
            .ok_or(ListenerError::UnknownPeer)?;
        if !ingress.is_client()
            || !route.current(publication)
            || self.server.node_id().as_str() != offer.scope.node
            || node_key_fingerprint(self.server.local_public_key())
                != Some(offer.scope.transport_fingerprint)
        {
            return Err(ListenerError::UnknownPeer);
        }
        let Some(now) = now_ms() else {
            return Err(ListenerError::UnknownPeer);
        };
        let expiry = Duration::from_millis(offer.expires_at_ms.saturating_sub(now));
        let bound = handshake_timeout.saturating_add(PROBE_BUDGET).min(expiry);
        let service = ProbeService::new(
            route.clone(),
            publication.clone(),
            admission.clone(),
            Arc::clone(&self.service.handler),
            None,
        );
        tokio::select! {
            biased;
            () = route.retired() => Ok(()),
            () = admission.retired() => Ok(()),
            () = publication.retired() => Ok(()),
            () = tokio::time::sleep(bound) => Ok(()),
            result = self.server.serve_upgradable_io(io, service, handshake_timeout) =>
                result.map_err(map_upgrade_error),
        }
    }
}

#[derive(Clone)]
struct ProbeService {
    route: RolloverProbeRoute,
    publication: OnionPublication,
    admission: ListenerAdmission,
    handler: Arc<UpgradeHandler>,
    rollover: Option<RolloverAdmission>,
    responded: Arc<AtomicBool>,
}

impl tower_service::Service<Request<Incoming>> for ProbeService {
    type Response = Response<NodeBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        let service = self.clone();
        Box::pin(async move { Ok(service.probe(request).await) })
    }
}

impl ProbeService {
    fn new(
        route: RolloverProbeRoute,
        publication: OnionPublication,
        admission: ListenerAdmission,
        handler: Arc<UpgradeHandler>,
        rollover: Option<RolloverAdmission>,
    ) -> Self {
        Self {
            route,
            publication,
            admission,
            handler,
            rollover,
            responded: Arc::new(AtomicBool::new(false)),
        }
    }

    async fn probe(&self, request: Request<Incoming>) -> Response<NodeBody> {
        let refusal = || box_response(status(StatusCode::FORBIDDEN, ""));
        if request.method() != Method::POST
            || request
                .uri()
                .path_and_query()
                .is_none_or(|uri| uri.as_str() != PROBE_PATH)
        {
            return box_response(status(StatusCode::NOT_FOUND, ""));
        }
        let committed = || {
            self.rollover.as_ref().is_some_and(|gate| {
                gate.committed_probe(&self.publication, self.route.reservation.digest)
            })
        };
        let staging = || {
            self.route.current(&self.publication)
                && self.rollover.as_ref().is_none_or(|gate| {
                    gate.staged_probe(&self.publication, self.route.reservation.digest)
                })
        };
        let live = || {
            self.admission.enabled()
                && self.route.matches_publication(&self.publication)
                && (staging() || committed())
        };
        let Some(witness) = owner_process_channel_binding_of(&request) else {
            return refusal();
        };
        let scope = &self.route.reservation.offer.offer.scope;
        let right_peer = || {
            witness.is_live()
                && !witness.is_dialer()
                && witness.peer().node_id.as_str() == scope.recipient_node
                && witness.verified_peer_key_fingerprint() == Some(scope.recipient_fingerprint)
        };
        if !live() || !right_peer() {
            return refusal();
        }
        let Ok(body) = Limited::new(request.into_body(), MAX_ROLLOVER_MESSAGE)
            .collect()
            .await
        else {
            return box_response(status(StatusCode::BAD_REQUEST, ""));
        };
        let Ok(incoming) = CandidateChallenge::from_wire(&body.to_bytes()) else {
            return box_response(status(StatusCode::BAD_REQUEST, ""));
        };
        let reservation = &self.route.reservation;
        let offer = &reservation.offer.offer;
        let expected = CandidateChallenge {
            version: VERSION,
            scope: scope.clone(),
            candidate: RouteVersion {
                generation: self.publication.locator_generation().get(),
                locator: self.publication.locator().to_string(),
            },
            offer_digest: reservation.digest,
            rotation_id: offer.rotation_id,
            probe_nonce: offer.probe_nonce,
            staged_checkpoint: reservation.staged_checkpoint,
            challenge: incoming.challenge,
        };
        if incoming != expected {
            return refusal();
        }
        let policy_revision = self
            .rollover
            .as_ref()
            .map_or(scope.policy_revision, |gate| gate.policy_revision);
        let Some(identity) = current_member(&self.handler, scope, &witness, policy_revision).await
        else {
            return refusal();
        };
        if !live() || !right_peer() {
            return refusal();
        }
        let reply = CandidateResponse {
            challenge: expected,
            publication_generation: self.publication.generation(),
        };
        if self.responded.swap(true, Ordering::AcqRel) {
            return refusal();
        }
        if staging() {
            let Some(observed_at_ms) = now_ms() else {
                return refusal();
            };
            let Ok(mut staged) = reservation.staged.lock() else {
                return refusal();
            };
            if !staging() || !live() || !right_peer() {
                return refusal();
            }
            *staged = Some(RolloverStageObservation {
                publication: self.publication.clone(),
                offer: reservation.digest,
                challenge: reply.challenge.challenge,
                checkpoint: reply.challenge.staged_checkpoint,
                observed_at_ms,
                identity,
                host: Arc::clone(&self.handler.host),
                revision: scope.enrollment_revision,
                policy_revision,
                roster: self.rollover.as_ref().and_then(|gate| gate.roster.clone()),
                withdrawn: self.route.withdrawn.clone(),
            });
            reservation.observed.notify_one();
        }
        if !live() || !right_peer() {
            return refusal();
        }
        let Ok(body) = serde_json::to_vec(&reply) else {
            return box_response(status(StatusCode::INTERNAL_SERVER_ERROR, ""));
        };
        json_response(body)
    }
}

async fn member_is_current(
    handler: &UpgradeHandler,
    scope: &RouteScope,
    witness: &OwnerProcessChannelBinding,
    policy_revision: u64,
) -> bool {
    current_member(handler, scope, witness, policy_revision)
        .await
        .is_some()
}

async fn current_member(
    handler: &UpgradeHandler,
    scope: &RouteScope,
    witness: &OwnerProcessChannelBinding,
    policy_revision: u64,
) -> Option<ClientIdentity> {
    let right_peer = || {
        witness.is_live()
            && !witness.is_dialer()
            && witness.peer().node_id.as_str() == scope.recipient_node
            && witness.verified_peer_key_fingerprint() == Some(scope.recipient_fingerprint)
    };
    if !right_peer() {
        return None;
    }
    let connection = ConnectionId::next();
    let identity = handler.mapper.map(witness.peer(), connection).await.ok()?;
    if identity.connection != connection
        || identity.tenant.as_ref().map(harw_types::TenantId::as_str) != Some(scope.tenant.as_str())
        || identity.authenticated_node.as_ref() != Some(&witness.peer().node_id)
        || identity.authenticated_key_fingerprint != Some(scope.recipient_fingerprint)
        || !handler
            .host
            .verify_rollover_recipient(&identity, scope.enrollment_revision, policy_revision)
            .await
            .ok()?
        || !right_peer()
    {
        return None;
    }
    Some(identity)
}

fn json_response(body: Vec<u8>) -> Response<NodeBody> {
    let mut response = Response::new(full_body(Bytes::from(body)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    response
}

fn now_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}
