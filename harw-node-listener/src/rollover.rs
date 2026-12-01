//! A probe-only acceptor for an explicitly reserved client publication.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::signature::{ML_DSA_87, ParsedPublicKey};
use bytes::Bytes;
use harw_node_transport::{
    NodeBody, full_body, node_key_fingerprint, owner_process_channel_binding_of,
};
use harw_onion::{AcceptedOnionStream, OnionLocator, OnionPublication};
use harw_protocol::channel::CLIENT_ONION_SERVICE;
use harw_protocol::onion_rollover::{
    CandidateChallenge, CandidateResponse, Digest, MAX_ROLLOVER_MESSAGE, ML_DSA_87_SIGNATURE_BYTES,
    PROBE_PATH, RolloverPlane, RouteScope, RouteVersion, SignedOffer, VERSION,
};
use harw_session_host::{ConnectionId, listeners::ListenerAdmission};
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use tokio::sync::watch;

use crate::{ListenerError, StreamIntake, UpgradeHandler, box_response, map_upgrade_error, status};

const PROBE_BUDGET: Duration = Duration::from_secs(15);
const AUTHORITY_KEY_BYTES: usize = 2592;

/// Scope and decision inputs originate in the local rotation controller.
/// The returned route can answer probes only while this owner is retained.
pub struct RolloverProbeOwner(watch::Sender<bool>);

#[derive(Clone)]
pub struct RolloverProbeRoute {
    reservation: Arc<Reservation>,
    withdrawn: watch::Receiver<bool>,
}

struct Reservation {
    offer: SignedOffer,
    digest: Digest,
    locator: OnionLocator,
}

impl RolloverProbeOwner {
    /// Validate the exact reserved scope and the already provisioned independent
    /// authority key. No request parameter can install a reservation.
    pub fn authorize(
        scope: &RouteScope,
        authority_public_key: &[u8],
        offer: SignedOffer,
    ) -> Result<(Self, RolloverProbeRoute), ListenerError> {
        if &offer.offer.scope != scope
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
            offer,
        });
        let (owner, withdrawn) = watch::channel(false);
        Ok((
            Self(owner),
            RolloverProbeRoute {
                reservation,
                withdrawn,
            },
        ))
    }

    /// Withdraw this candidate's probe and all its accepted handshakes.
    pub fn withdraw(&self) {
        self.0.send_replace(true);
    }
}

impl Drop for RolloverProbeOwner {
    fn drop(&mut self) {
        self.withdraw();
    }
}

impl RolloverProbeRoute {
    fn current(&self, publication: &OnionPublication) -> bool {
        let offer = &self.reservation.offer.offer;
        !*self.withdrawn.borrow()
            && now_ms().is_some_and(|now| offer.is_live(now))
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
        let service = ProbeService {
            route: route.clone(),
            publication: publication.clone(),
            admission: admission.clone(),
            handler: Arc::clone(&self.service.handler),
        };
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
        let live = || self.admission.enabled() && self.route.current(&self.publication);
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
            challenge: incoming.challenge,
        };
        if incoming != expected {
            return refusal();
        }
        let connection = ConnectionId::next();
        let Ok(identity) = self.handler.mapper.map(witness.peer(), connection).await else {
            return refusal();
        };
        if identity.connection != connection
            || identity.tenant.as_ref().map(harw_types::TenantId::as_str)
                != Some(scope.tenant.as_str())
            || identity.authenticated_node.as_ref() != Some(&witness.peer().node_id)
            || identity.authenticated_key_fingerprint != Some(scope.recipient_fingerprint)
            || !self
                .handler
                .host
                .verify_rollover_recipient(&identity, scope.enrollment_revision)
                .await
                .unwrap_or(false)
            || !live()
            || !right_peer()
        {
            return refusal();
        }
        let reply = CandidateResponse {
            challenge: expected,
            publication_generation: self.publication.generation(),
        };
        let Ok(body) = serde_json::to_vec(&reply) else {
            return box_response(status(StatusCode::INTERNAL_SERVER_ERROR, ""));
        };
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
}

fn now_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}
