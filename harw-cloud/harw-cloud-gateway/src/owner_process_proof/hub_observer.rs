//! Fresh process proof for one exact Status Hub observer checkpoint.

use std::time::{Duration, Instant};

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::signature::{ML_DSA_65, UnparsedPublicKey};
use harw_node_transport::{
    ClientOptions, LocalNode, ML_DSA_65_SIGNATURE_LEN, NodeTransportClient,
    OwnerProcessChannelBinding, node_key_fingerprint,
};
#[cfg(feature = "hub-owner-process-custody")]
use harw_node_transport::{NodeBody, owner_process_channel_binding_of};
use harw_onion::{IsolationScope, OnionClient, OnionError, OnionFailureKind};
use harw_protocol::onion_rollover::{
    Digest,
    hub_observer::{HubObserverCheckpoint, HubObserverScope},
};
use http::StatusCode;
#[cfg(feature = "hub-owner-process-custody")]
use http::{Request, Response};
#[cfg(feature = "hub-owner-process-custody")]
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};

use super::{DestinationProcessKeyPin, ProcessProofError};
use crate::owner_direct_link::ConfiguredOwnerDirectLink;
use crate::owner_ingress::HubIngressError;
#[cfg(feature = "hub-owner-process-custody")]
use crate::owner_ingress::placement_json_response;
#[cfg(feature = "hub-owner-process-custody")]
use crate::owner_placement_listener::refusal;
use crate::owner_proof_exchange::json_request;
#[cfg(feature = "hub-owner-process-custody")]
use crate::owner_report::request_len;
use crate::owner_report::{json_len, read_json};

#[cfg(any(test, feature = "hub-owner-process-custody"))]
use harw_protocol::onion_rollover::RouteVersion;

const DOMAIN: &[u8] = b"harw:onion-rollover:hub-observer:owner-successor-proof:v1\0";
const VERSION: u8 = 1;
const REQUEST_CAP: usize = 320;
const RESPONSE_CAP: usize = ML_DSA_65_SIGNATURE_LEN * 4 + 128;
const DIAL_BUDGET: Duration = Duration::from_secs(10);
const PROOF_BUDGET: Duration = Duration::from_secs(4);
#[cfg(feature = "hub-owner-process-custody")]
static INGRESS_CAPACITY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

/// Reserved managed Owner endpoint. The listener must guard the exact publication
/// admitting the request and discard a response if it retires while signing.
pub use harw_protocol::onion_rollover::hub_observer::HUB_SUCCESSOR_PROOF_PATH;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SuccessorRequest {
    version: u8,
    nonce: Digest,
    checkpoint: Digest,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SuccessorResponse {
    version: u8,
    signature: Vec<u8>,
}

/// A non-replayable proof from the exact process on the challenged successor
/// channel. Keep the token live through the durable checkpoint admission.
pub struct VerifiedHubSuccessor<'a> {
    pin: &'a DestinationProcessKeyPin,
    channel: OwnerProcessChannelBinding,
    binding: Digest,
    checkpoint: Digest,
    expires_at: Instant,
    // The witness alone does not retain the connection.
    _client: NodeTransportClient,
}

impl VerifiedHubSuccessor<'_> {
    /// Recheck the proof immediately before advancing the local observer floor.
    /// The floor independently verifies the observer signature and Client lineage.
    ///
    /// # Errors
    /// Refuses a changed enrollment, checkpoint, transport or process pin and
    /// any proof beyond its monotonic deadline.
    pub fn authorizes(
        &self,
        scope: &HubObserverScope,
        candidate: &HubObserverCheckpoint,
    ) -> Result<(), ProcessProofError> {
        ensure_before(self.expires_at)?;
        if checkpoint_for_pin(self.pin, scope, candidate)? != self.checkpoint
            || peer_binding(
                &self.channel,
                true,
                &scope.owner_node,
                scope.owner_transport_key,
            )? != self.binding
        {
            return Err(ProcessProofError::Scope);
        }
        Ok(())
    }
}

// Only retry a transient pre-authentication rendezvous failure. In
// particular, no error from authentication or a proof POST can re-enter
// this loop. Each attempt uses the same pinned isolation scope, the
// existing dial cap and the original selection deadline.
async fn dial_successor<T, F>(
    deadline: Instant,
    mut dial: impl FnMut(Duration) -> F,
) -> Result<(T, Instant), HubIngressError>
where
    F: std::future::Future<Output = Result<T, OnionError>>,
{
    let mut retried = false;
    loop {
        let until =
            limited_deadline(deadline, DIAL_BUDGET).map_err(|_| HubIngressError::Expired)?;
        let budget = until.saturating_duration_since(Instant::now());
        let error = match tokio::time::timeout_at(until.into(), dial(budget)).await {
            Ok(Ok(stream)) => return Ok((stream, until)),
            Ok(Err(err)) => match err.failure_kind() {
                OnionFailureKind::Timeout => HubIngressError::Expired,
                OnionFailureKind::Unavailable => HubIngressError::Unavailable,
                _ => return Err(HubIngressError::Forbidden),
            },
            Err(_) => HubIngressError::Expired,
        };
        let pause = Duration::from_millis(250);
        if retried || deadline.saturating_duration_since(Instant::now()) <= pause {
            return Err(error);
        }
        retried = true;
        tokio::time::sleep(pause).await;
    }
}

// A rendezvous must complete within its own cap. Only then can TLS and
// NodeTransport start their normal handshake timer on that same stream.
// Both phases are bounded by the original shared selection deadline.
fn handshake_deadline(
    now: Instant,
    dial_until: Instant,
    selection_until: Instant,
    options: &ClientOptions,
) -> Result<Instant, HubIngressError> {
    if now >= dial_until || now >= selection_until {
        return Err(HubIngressError::Expired);
    }
    let until = now
        .checked_add(options.handshake_timeout)
        .ok_or(HubIngressError::Expired)?;
    Ok(until.min(selection_until))
}

/// Dial the exact Tor locator selected by trusted Client/observer history
/// verification, then authenticate the independently enrolled process on it.
///
/// # Errors
/// Returns a bounded failure if the pins, route, proof or deadline disagrees
/// with the trusted inputs. The caller must establish the signed Client
/// lineage and the observer checkpoint signature before choosing the link.
pub async fn prove_hub_successor<'a>(
    tor: &OnionClient,
    local: &LocalNode,
    pin: &'a DestinationProcessKeyPin,
    link: &ConfiguredOwnerDirectLink,
    scope: &HubObserverScope,
    candidate: &HubObserverCheckpoint,
    deadline: Instant,
) -> Result<VerifiedHubSuccessor<'a>, HubIngressError> {
    let refused = |_| HubIngressError::Forbidden;
    let checkpoint = checkpoint_for_pin(pin, scope, candidate).map_err(refused)?;
    let (locator, identity, verifier) = link.onion_target().ok_or(HubIngressError::Forbidden)?;
    if local.node_id().as_str() != scope.hub_node
        || node_key_fingerprint(&local.identity.public_key) != Some(scope.hub_transport_key)
        || locator.to_string() != candidate.owner_route.locator
        || identity.node_id.as_str() != scope.owner_node
        || !pin.matches_enrolled_node_key(&identity.public_key)
    {
        return Err(HubIngressError::Forbidden);
    }
    let mut label = b"harw.onion.hub-observer-successor/v1\0".to_vec();
    label.extend_from_slice(&candidate.scope);
    label.extend_from_slice(&checkpoint);
    let isolation = IsolationScope::from_label(&label).map_err(|_| HubIngressError::Forbidden)?;
    let (stream, dial_deadline) = dial_successor(deadline, |budget| {
        tor.dial_isolated(locator, isolation, budget)
    })
    .await?;
    pin.ensure_live().map_err(refused)?;
    let options = ClientOptions::default();
    let authenticate_until = handshake_deadline(Instant::now(), dial_deadline, deadline, &options)?;
    let mut client = tokio::time::timeout_at(
        authenticate_until.into(),
        NodeTransportClient::connect_over(stream, local, &identity.node_id, verifier, &options),
    )
    .await
    .map_err(|_| HubIngressError::Expired)?
    .map_err(|_| HubIngressError::Unauthenticated)?;
    // A ready future may win a timeout poll. Recheck both the effective
    // deadline and the exact process pin before constructing the challenge.
    ensure_before(authenticate_until).map_err(|_| HubIngressError::Expired)?;
    pin.ensure_live().map_err(refused)?;
    let channel = client
        .owner_process_channel_binding()
        .ok_or(HubIngressError::Unauthenticated)?;
    let binding = peer_binding(&channel, true, &scope.owner_node, scope.owner_transport_key)
        .map_err(refused)?;
    let mut nonce = [0; 32];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| HubIngressError::Unavailable)?;
    let transcript =
        proof_transcript(pin, &nonce, &binding, &candidate.scope, &checkpoint).map_err(refused)?;
    let expires_at =
        limited_deadline(deadline, PROOF_BUDGET).map_err(|_| HubIngressError::Unavailable)?;
    let request = json_request(
        HUB_SUCCESSOR_PROOF_PATH,
        &SuccessorRequest {
            version: VERSION,
            nonce,
            checkpoint,
        },
        REQUEST_CAP,
    )?;
    let signature = tokio::time::timeout_at(expires_at.into(), async {
        let mut response = client
            .send_request(request)
            .await
            .map_err(|_| HubIngressError::Unavailable)?;
        if response.status() != StatusCode::OK {
            return Err(HubIngressError::Forbidden);
        }
        let len = json_len(response.headers(), RESPONSE_CAP)?;
        let bytes = read_json(response.body_mut(), len, RESPONSE_CAP).await?;
        let proof: SuccessorResponse =
            serde_json::from_slice(&bytes).map_err(|_| HubIngressError::InvalidReport)?;
        if proof.version != VERSION {
            return Err(HubIngressError::Forbidden);
        }
        Ok(proof.signature)
    })
    .await
    .map_err(|_| HubIngressError::Unavailable)??;
    verify_proof(pin, &transcript, &signature).map_err(refused)?;
    let proof = VerifiedHubSuccessor {
        pin,
        channel,
        binding,
        checkpoint,
        expires_at,
        _client: client,
    };
    proof.authorizes(scope, candidate).map_err(refused)?;
    Ok(proof)
}

/// Authenticated, bounded Owner endpoint adapter. The caller supplies the
/// local policy for this accepted managed publication and guards retirement
/// through the release of the response. Request bytes cannot select a route.
#[cfg(feature = "hub-owner-process-custody")]
pub async fn owner_hub_successor_response<B>(
    mut request: Request<B>,
    custody: &super::OwnerProcessCustody,
    policy: LocalHubSuccessorPolicy<'_>,
) -> Response<NodeBody>
where
    B: BodyExt + Unpin + Send,
    B::Data: AsRef<[u8]> + Send,
{
    let work = async {
        let channel =
            owner_process_channel_binding_of(&request).ok_or(HubIngressError::Unauthenticated)?;
        peer_binding(
            &channel,
            false,
            &policy.scope.hub_node,
            policy.scope.hub_transport_key,
        )
        .map_err(|_| HubIngressError::Unauthenticated)?;
        let len = request_len(&request, HUB_SUCCESSOR_PROOF_PATH, REQUEST_CAP)?;
        let _slot = INGRESS_CAPACITY
            .try_acquire()
            .map_err(|_| HubIngressError::Busy)?;
        let bytes = read_json(request.body_mut(), len, REQUEST_CAP).await?;
        let proof: SuccessorRequest =
            serde_json::from_slice(&bytes).map_err(|_| HubIngressError::InvalidReport)?;
        if proof.version != VERSION {
            return Err(HubIngressError::Forbidden);
        }
        let signature = custody
            .sign_hub_successor(&channel, &policy, proof.nonce, proof.checkpoint)
            .map_err(|_| HubIngressError::Forbidden)?;
        let response = serde_json::to_vec(&SuccessorResponse {
            version: VERSION,
            signature: signature.to_vec(),
        })
        .map_err(|_| HubIngressError::Unavailable)?;
        if !channel.is_live() || !policy.is_current() {
            return Err(HubIngressError::Forbidden);
        }
        Ok(response)
    };
    match tokio::time::timeout(PROOF_BUDGET, work).await {
        Ok(Ok(response)) => placement_json_response(response),
        _ => refusal(),
    }
}

/// Independently verified Owner policy for one accepted, committed Client
/// publication. The listener derives the active record and route from its
/// live publication and verified journal. Enrollment and checkpoint come
/// from the local operator-controlled observer store.
#[cfg(feature = "hub-owner-process-custody")]
pub struct LocalHubSuccessorPolicy<'a> {
    pub scope: &'a HubObserverScope,
    pub candidate: &'a HubObserverCheckpoint,
    pub active_client_scope: &'a harw_protocol::onion_rollover::RouteScope,
    pub active_client_authority: Digest,
    pub active_route: &'a RouteVersion,
    pub active_client_record: Digest,
    pub expires_at: Instant,
    pub publication_current: &'a (dyn Fn() -> bool + Sync),
}

#[cfg(feature = "hub-owner-process-custody")]
impl LocalHubSuccessorPolicy<'_> {
    pub(super) fn is_current(&self) -> bool {
        Instant::now() < self.expires_at
            && self
                .scope
                .matches_client(self.active_client_scope, self.active_client_authority)
                .is_ok()
            && self.active_route == &self.candidate.owner_route
            && self.active_client_record == self.candidate.client_record
            && (self.publication_current)()
    }
}

pub(super) fn checkpoint_for_pin(
    pin: &DestinationProcessKeyPin,
    scope: &HubObserverScope,
    candidate: &HubObserverCheckpoint,
) -> Result<Digest, ProcessProofError> {
    pin.ensure_live()?;
    if pin.node != scope.owner_node
        || pin.enrolled_key_fingerprint() != Some(scope.owner_transport_key)
        || node_key_fingerprint(&pin.process_key) != Some(scope.owner_process_key)
    {
        return Err(ProcessProofError::Scope);
    }
    candidate
        .commitment(scope)
        .map_err(|_| ProcessProofError::Scope)
}

pub(super) fn peer_binding(
    channel: &OwnerProcessChannelBinding,
    dialer: bool,
    node: &str,
    key: Digest,
) -> Result<Digest, ProcessProofError> {
    let peer = &channel.peer().node_id;
    if channel.is_dialer() != dialer
        || peer.as_str() != node
        || key == [0; 32]
        || channel.verified_peer_key_fingerprint() != Some(key)
    {
        return Err(ProcessProofError::Scope);
    }
    channel
        .export_for_peer(peer)
        .filter(|binding| *binding != [0; 32])
        .ok_or(ProcessProofError::Scope)
}

pub(super) fn proof_transcript(
    pin: &DestinationProcessKeyPin,
    nonce: &Digest,
    binding: &Digest,
    scope: &Digest,
    checkpoint: &Digest,
) -> Result<Vec<u8>, ProcessProofError> {
    if [nonce, binding, scope, checkpoint].contains(&&[0; 32]) {
        return Err(ProcessProofError::Scope);
    }
    let len = u16::try_from(pin.instance.len()).map_err(|_| ProcessProofError::Scope)?;
    let mut transcript = DOMAIN.to_vec();
    for field in [nonce, binding, scope, checkpoint] {
        transcript.extend_from_slice(field);
    }
    transcript.extend_from_slice(&len.to_be_bytes());
    transcript.extend_from_slice(pin.instance.as_bytes());
    transcript.extend_from_slice(&pin.owner_epoch.get().to_be_bytes());
    Ok(transcript)
}

fn verify_proof(
    pin: &DestinationProcessKeyPin,
    transcript: &[u8],
    signature: &[u8],
) -> Result<(), ProcessProofError> {
    pin.ensure_live()?;
    if signature.len() != ML_DSA_65_SIGNATURE_LEN {
        return Err(ProcessProofError::InvalidSignature);
    }
    UnparsedPublicKey::new(&ML_DSA_65, pin.process_key.as_slice())
        .verify(transcript, signature)
        .map_err(|_| ProcessProofError::InvalidSignature)?;
    pin.ensure_live()
}

fn limited_deadline(deadline: Instant, cap: Duration) -> Result<Instant, ProcessProofError> {
    ensure_before(deadline)?;
    let capped = Instant::now()
        .checked_add(cap)
        .ok_or(ProcessProofError::Unavailable)?;
    Ok(deadline.min(capped))
}

fn ensure_before(deadline: Instant) -> Result<(), ProcessProofError> {
    if Instant::now() >= deadline {
        Err(ProcessProofError::Expired)
    } else {
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
    use harw_protocol::onion_rollover::hub_observer::HUB_OBSERVER_VERSION;
    use std::num::NonZeroU64;

    #[tokio::test]
    async fn successor_retries_only_transient_dials_under_one_deadline() {
        let mut calls = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        let got = dial_successor(deadline, |budget| {
            calls += 1;
            assert!(budget <= DIAL_BUDGET);
            std::future::ready(if calls == 1 {
                Err(OnionError::ConnectTimeout(budget))
            } else {
                Ok(42)
            })
        })
        .await;
        assert!(matches!(got, Ok((42, end)) if end <= deadline));
        assert_eq!(calls, 2);
        calls = 0;
        let refused = dial_successor(Instant::now() + Duration::from_secs(5), |_| {
            calls += 1;
            std::future::ready(Err::<(), _>(OnionError::InvalidLocator("fixture")))
        })
        .await;
        assert_eq!(refused, Err(HubIngressError::Forbidden));
        assert_eq!(calls, 1);
        let expired = dial_successor(Instant::now(), |_| {
            calls += 1;
            std::future::ready(Ok(()))
        })
        .await;
        assert_eq!(expired, Err(HubIngressError::Expired));
        assert_eq!(calls, 1);
        calls = 0;
        let timed_out = dial_successor(Instant::now() + Duration::from_secs(5), |budget| {
            calls += 1;
            std::future::ready(Err::<(), _>(OnionError::ConnectTimeout(budget)))
        })
        .await;
        assert_eq!(timed_out, Err(HubIngressError::Expired));
        assert_eq!(calls, 2);
    }

    #[test]
    fn slow_successor_dial_leaves_a_separate_bounded_handshake() {
        let options = ClientOptions::default();
        let start = Instant::now();
        let selection = start + Duration::from_secs(30);
        let dial = start + DIAL_BUDGET;
        let connected = dial - Duration::from_millis(1);
        assert_eq!(
            handshake_deadline(connected, dial, selection, &options),
            Ok(connected + options.handshake_timeout)
        );
        // A second rendezvous still shares the original selection budget.
        let second = dial + Duration::from_millis(250) + DIAL_BUDGET;
        assert_eq!(
            handshake_deadline(
                second - Duration::from_millis(1),
                second,
                selection,
                &options
            ),
            Ok(selection)
        );
        for (now, dial, selection) in [
            (dial, dial, selection),
            (selection, selection, selection),
            (selection, selection + DIAL_BUDGET, selection),
        ] {
            assert_eq!(
                handshake_deadline(now, dial, selection, &options),
                Err(HubIngressError::Expired)
            );
        }
    }

    #[test]
    fn successor_signature_commits_to_nonce_channel_scope_and_candidate()
    -> Result<(), ProcessProofError> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[7; 32])
            .map_err(|_| ProcessProofError::Unavailable)?;
        let process_key = key.public_key().as_ref();
        let node_key = [4; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
        let pin = DestinationProcessKeyPin::new(
            "owner",
            "instance",
            NonZeroU64::MIN,
            process_key,
            &node_key,
        )?;
        let mut scope = HubObserverScope {
            deployment: "test".into(),
            client_scope: [1; 32],
            client_authority_key: [2; 32],
            owner_node: "owner".into(),
            owner_transport_key: node_key_fingerprint(&node_key).ok_or(ProcessProofError::Scope)?,
            owner_process_key: node_key_fingerprint(process_key).ok_or(ProcessProofError::Scope)?,
            hub_node: "hub".into(),
            hub_transport_key: [5; 32],
            hub_onion: format!("{}.onion:443", "a".repeat(56)),
            observer_authority_id: "observer".into(),
            observer_authority_version: 1,
            observer_authority_key: [6; 32],
        };
        let mut candidate = HubObserverCheckpoint {
            version: HUB_OBSERVER_VERSION,
            scope: scope.commitment().map_err(|_| ProcessProofError::Scope)?,
            prior: None,
            owner_route: RouteVersion {
                generation: 1,
                locator: format!("{}.onion:443", "b".repeat(56)),
            },
            client_record: [3; 32],
        };
        let checkpoint = checkpoint_for_pin(&pin, &scope, &candidate)?;
        let transcript = proof_transcript(&pin, &[8; 32], &[9; 32], &candidate.scope, &checkpoint)?;
        let mut signature = [0; ML_DSA_65_SIGNATURE_LEN];
        assert_eq!(
            key.sign(&transcript, &mut signature)
                .map_err(|_| ProcessProofError::Unavailable)?,
            signature.len()
        );
        verify_proof(&pin, &transcript, &signature)?;
        for (nonce, channel) in [([6; 32], [9; 32]), ([8; 32], [6; 32])] {
            let other = proof_transcript(&pin, &nonce, &channel, &candidate.scope, &checkpoint)?;
            assert_eq!(
                verify_proof(&pin, &other, &signature),
                Err(ProcessProofError::InvalidSignature)
            );
        }
        candidate.client_record = [10; 32];
        let other = checkpoint_for_pin(&pin, &scope, &candidate)?;
        let altered = proof_transcript(&pin, &[8; 32], &[9; 32], &candidate.scope, &other)?;
        assert_eq!(
            verify_proof(&pin, &altered, &signature),
            Err(ProcessProofError::InvalidSignature)
        );
        scope.owner_process_key = [11; 32];
        candidate.scope = scope.commitment().map_err(|_| ProcessProofError::Scope)?;
        assert_eq!(
            checkpoint_for_pin(&pin, &scope, &candidate),
            Err(ProcessProofError::Scope)
        );
        assert_eq!(
            proof_transcript(&pin, &[0; 32], &[9; 32], &candidate.scope, &checkpoint),
            Err(ProcessProofError::Scope)
        );
        pin.withdraw();
        assert_eq!(
            verify_proof(&pin, &transcript, &signature),
            Err(ProcessProofError::Scope)
        );
        Ok(())
    }
}
