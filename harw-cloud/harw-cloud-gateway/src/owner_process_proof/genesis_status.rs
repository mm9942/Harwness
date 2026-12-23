//! Offline contract for reserved Owner Status before the first Client Commit.
//! This lane has its own signature domain, stamp and observer record. Neither
//! this lane nor the managed one accepts a proof of the other.
//!
//! The Hub first calls `VerifiedGenesisStatusStamp::verify` with its exact
//! signed observer proof and the route and anchor of its replayed Client
//! history. An admitted reservation then uses `GenesisStatusChallenge::issue`
//! and consumes that challenge with `verify` after the Owner response.
//!
//! The Owner derives the same stamp from its current publication and the
//! locally configured signed observer proof. Process custody reconstructs via
//! `reconstruct_genesis_status_challenge` after the original device's current
//! reservation has been claimed. The caller keeps the missing Commit current:
//! no stamp or returned canonical bytes prove that the lane is still open.

use std::time::Instant;

use aws_lc_rs::signature::{ML_DSA_87, ParsedPublicKey};
use harw_node_transport::{OwnerProcessChannelBinding, node_key_fingerprint};
use harw_onion::OnionLocator;
use harw_protocol::onion_rollover::{
    Digest, ML_DSA_87_SIGNATURE_BYTES, RouteScope, RouteVersion, digest,
    hub_observer::{
        HubGenesisProof, HubObserverScope,
        genesis_status::{GenesisStatusClient, GenesisStatusStamp},
    },
};
use harw_protocol::owner_placement::OwnerObservationReservationId;

// The context holds only fence, grant, epoch and device key. It has no lane
// meaning, so both signed lanes share it.
use super::managed_status::{AUTHORITY_KEY_BYTES, ManagedStatusProofContext, reserved_nonce};
use super::{
    DestinationProcessKeyPin, NONCE_BYTES, ProcessChallenge, ProcessProofError,
    hub_observer::peer_binding, observation_transcript,
};

const GENESIS_DOMAIN: &[u8] = b"harw-owner-process-genesis-observe/v1\0";
pub const MAX_GENESIS_STATUS_TRANSCRIPT_BYTES: usize = 2048;

/// Capture only from the live generation-one publication on the Owner, or
/// from the replayed Client history without a signed Commit on the Hub.
/// Request JSON and the genesis proof itself must never populate this value.
pub struct CurrentGenesisStatus<'a> {
    pub client_scope: &'a RouteScope,
    pub client_authority: Digest,
    pub genesis_route: &'a RouteVersion,
    pub genesis_record: Digest,
    pub expected_observer_proof: Digest,
}

/// Observer signature and exact scope/anchor match at one observation.
/// This is not a lifetime, reservation, grant or route selection handle.
pub struct VerifiedGenesisStatusStamp<'a> {
    pin: &'a DestinationProcessKeyPin,
    scope: &'a HubObserverScope,
    proof: &'a HubGenesisProof,
    tenant: String,
    recipient: String,
    recipient_key: Digest,
    stamp: GenesisStatusStamp,
}

impl<'a> VerifiedGenesisStatusStamp<'a> {
    /// Verify the independently pinned observer authority using the genesis
    /// transcript. The active route and its anchor are required inputs, not
    /// inferred from that signature.
    pub fn verify(
        pin: &'a DestinationProcessKeyPin,
        scope: &'a HubObserverScope,
        proof: &'a HubGenesisProof,
        observer_key: &[u8],
        signature: &[u8],
        current: &CurrentGenesisStatus<'_>,
    ) -> Result<Self, ProcessProofError> {
        let stamp =
            GenesisStatusStamp::from_proof(scope, proof).map_err(|_| ProcessProofError::Scope)?;
        let verified = Self {
            pin,
            scope,
            proof,
            stamp,
            tenant: current.client_scope.tenant.clone(),
            recipient: current.client_scope.recipient_node.clone(),
            recipient_key: current.client_scope.recipient_fingerprint,
        };
        verified.revalidate(current)?;
        for locator in [&proof.genesis_route.locator, &scope.hub_onion] {
            let parsed = locator
                .parse::<OnionLocator>()
                .map_err(|_| ProcessProofError::Scope)?;
            if parsed.to_string() != locator.as_str() {
                return Err(ProcessProofError::Scope);
            }
        }
        if observer_key.len() != AUTHORITY_KEY_BYTES
            || digest(observer_key) != scope.observer_authority_key
        {
            return Err(ProcessProofError::Scope);
        }
        if signature.len() != ML_DSA_87_SIGNATURE_BYTES {
            return Err(ProcessProofError::InvalidSignature);
        }
        let authority = ParsedPublicKey::new(&ML_DSA_87, observer_key)
            .map_err(|_| ProcessProofError::InvalidPin)?;
        let transcript = proof
            .transcript(scope)
            .map_err(|_| ProcessProofError::Scope)?;
        authority
            .verify_sig(&transcript, signature)
            .map_err(|_| ProcessProofError::InvalidSignature)?;
        verified.revalidate(current)?;
        Ok(verified)
    }

    pub const fn stamp(&self) -> GenesisStatusStamp {
        self.stamp
    }

    /// The caller must recapture the current publication or history after
    /// every asynchronous boundary and before releasing a proof/reply.
    pub fn revalidate(&self, current: &CurrentGenesisStatus<'_>) -> Result<(), ProcessProofError> {
        self.scope
            .matches_client(current.client_scope, current.client_authority)
            .map_err(|_| ProcessProofError::Scope)?;
        let client = GenesisStatusClient::from_publication(
            current.client_scope,
            current.genesis_route,
            current.genesis_record,
        )
        .map_err(|_| ProcessProofError::Scope)?;
        if self.proof.genesis_route != *current.genesis_route
            || self.proof.genesis_record != current.genesis_record
            || self.stamp.client() != client
            || self.stamp.observer_proof() != current.expected_observer_proof
            || proof_for_pin(self.pin, self.scope, self.proof)? != current.expected_observer_proof
        {
            return Err(ProcessProofError::Scope);
        }
        Ok(())
    }
}

fn proof_for_pin(
    pin: &DestinationProcessKeyPin,
    scope: &HubObserverScope,
    proof: &HubGenesisProof,
) -> Result<Digest, ProcessProofError> {
    pin.ensure_live()?;
    if pin.node != scope.owner_node
        || pin.enrolled_key_fingerprint() != Some(scope.owner_transport_key)
        || node_key_fingerprint(&pin.process_key) != Some(scope.owner_process_key)
    {
        return Err(ProcessProofError::Scope);
    }
    proof
        .commitment(scope)
        .map_err(|_| ProcessProofError::Scope)
}

pub struct GenesisStatusChallenge<'a> {
    verified: VerifiedGenesisStatusStamp<'a>,
    channel: OwnerProcessChannelBinding,
    challenge: ProcessChallenge,
}

impl<'a> GenesisStatusChallenge<'a> {
    /// Hub side. The original genesis reservation and current grant are
    /// authenticated by the existing placement path before calling this.
    pub fn issue(
        verified: VerifiedGenesisStatusStamp<'a>,
        current: &CurrentGenesisStatus<'_>,
        channel: &OwnerProcessChannelBinding,
        context: &ManagedStatusProofContext<'_>,
        reservation: &OwnerObservationReservationId,
        expires_at: Instant,
    ) -> Result<Self, ProcessProofError> {
        verified.revalidate(current)?;
        let exporter = peer_binding(
            channel,
            true,
            &verified.scope.owner_node,
            verified.scope.owner_transport_key,
        )?;
        let mut challenge = ProcessChallenge::issue_bound(
            verified.pin,
            context.fence,
            context.grant,
            context.active_epoch,
            exporter,
            expires_at,
            Some(*reservation.as_bytes()),
        )?;
        let nonce = reserved_nonce(challenge.transcript())?;
        challenge.transcript =
            genesis_transcript(&verified, &nonce, exporter, context, reservation)?;
        Ok(Self {
            verified,
            channel: channel.clone(),
            challenge,
        })
    }

    pub fn transcript(&self) -> &[u8] {
        self.challenge.transcript()
    }

    /// Consume on success or failure. Wrong carrier, a changed anchor, pin
    /// withdrawal, modified signed fields and expiry refuse the proof.
    pub fn verify(
        self,
        current: &CurrentGenesisStatus<'_>,
        channel: &OwnerProcessChannelBinding,
        signature: &[u8],
    ) -> Result<GenesisStatusStamp, ProcessProofError> {
        self.verified.revalidate(current)?;
        if !self.channel.same_live_channel(channel) {
            return Err(ProcessProofError::Scope);
        }
        let exporter = peer_binding(
            channel,
            true,
            &self.verified.scope.owner_node,
            self.verified.scope.owner_transport_key,
        )?;
        self.challenge
            .verify(self.verified.pin, exporter, signature)?;
        self.verified.revalidate(current)?;
        Ok(self.verified.stamp())
    }
}

/// Owner-side comparison for private custody. The signing adapter must
/// independently authorize and claim the original device reservation,
/// check replay and deadlines, and keep the request/visit current before
/// releasing a signature. This function never signs untrusted wire bytes.
pub fn reconstruct_genesis_status_challenge(
    verified: &VerifiedGenesisStatusStamp<'_>,
    current: &CurrentGenesisStatus<'_>,
    hub_channel: &OwnerProcessChannelBinding,
    context: &ManagedStatusProofContext<'_>,
    reservation: &OwnerObservationReservationId,
    wire_challenge: &[u8],
) -> Result<Vec<u8>, ProcessProofError> {
    verified.revalidate(current)?;
    let exporter = peer_binding(
        hub_channel,
        false,
        &verified.scope.hub_node,
        verified.scope.hub_transport_key,
    )?;
    compare_genesis_transcript(verified, exporter, context, reservation, wire_challenge)
}

/// Read the nonce from the canonical genesis domain for the shared replay cache.
pub(crate) fn genesis_status_nonce(
    stamp: &GenesisStatusStamp,
    wire: &[u8],
) -> Result<[u8; NONCE_BYTES], ProcessProofError> {
    let stamp_len = stamp
        .canonical_bytes()
        .map_err(|_| ProcessProofError::Scope)?
        .len();
    let reserved = wire
        .strip_prefix(GENESIS_DOMAIN)
        .and_then(|body| body.get(stamp_len + std::mem::size_of::<Digest>()..))
        .ok_or(ProcessProofError::Scope)?;
    reserved_nonce(reserved)
}

fn compare_genesis_transcript(
    verified: &VerifiedGenesisStatusStamp<'_>,
    exporter: Digest,
    context: &ManagedStatusProofContext<'_>,
    reservation: &OwnerObservationReservationId,
    wire: &[u8],
) -> Result<Vec<u8>, ProcessProofError> {
    if wire.len() > MAX_GENESIS_STATUS_TRANSCRIPT_BYTES {
        return Err(ProcessProofError::Scope);
    }
    let nonce = genesis_status_nonce(&verified.stamp, wire)?;
    let expected = genesis_transcript(verified, &nonce, exporter, context, reservation)?;
    if wire != expected.as_slice() {
        return Err(ProcessProofError::Scope);
    }
    Ok(expected)
}

fn genesis_transcript(
    verified: &VerifiedGenesisStatusStamp<'_>,
    nonce: &[u8; NONCE_BYTES],
    exporter: Digest,
    context: &ManagedStatusProofContext<'_>,
    reservation: &OwnerObservationReservationId,
) -> Result<Vec<u8>, ProcessProofError> {
    let fence = context.fence;
    let grant = context.grant;
    if exporter == [0; 32]
        || context.original_device_key == [0; 32]
        || verified.pin.node != fence.node_id
        || verified.pin.instance != fence.host_instance
        || verified.pin.owner_epoch.get() != fence.owner_epoch
        || fence.tenant != grant.tenant
        || fence.session_id != grant.session_id
        || !grant.may_observe
        || fence.tenant != verified.tenant
        || context.original_device_key != verified.recipient_key
        || grant.authenticated_node != verified.recipient
    {
        return Err(ProcessProofError::Scope);
    }
    let stamp = verified
        .stamp
        .canonical_bytes()
        .map_err(|_| ProcessProofError::Scope)?;
    let reserved = observation_transcript(
        nonce,
        exporter,
        fence,
        grant,
        context.active_epoch,
        Some(*reservation.as_bytes()),
    )?;
    let mut result = Vec::with_capacity(GENESIS_DOMAIN.len() + stamp.len() + 32 + reserved.len());
    result.extend_from_slice(GENESIS_DOMAIN);
    result.extend_from_slice(&stamp);
    result.extend_from_slice(&context.original_device_key);
    result.extend_from_slice(&reserved);
    if result.len() > MAX_GENESIS_STATUS_TRANSCRIPT_BYTES {
        return Err(ProcessProofError::Scope);
    }
    Ok(result)
}

#[cfg(test)]
pub(crate) use tests::{SignedGenesisFixture, signed_genesis_for_keys};

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU64, time::Duration};

    use aws_lc_rs::signature::{ML_DSA_65_SIGNING, ML_DSA_87_SIGNING, PqdsaKeyPair};
    use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, ML_DSA_65_SIGNATURE_LEN};
    use harw_protocol::onion_rollover::hub_observer::{
        HUB_GENESIS_PROOF_VERSION, managed_status::ManagedStatusStamp,
    };

    use super::*;
    use crate::owner_process_proof::managed_status::{managed_status_nonce, signed_status_for_keys};
    use crate::route_admission::{CallerGrant, OwnerFence};

    const GENESIS: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const MANAGED_DOMAIN: &[u8] = b"harw-owner-process-managed-observe/v1\0";

    pub(crate) struct SignedGenesisFixture {
        process_key: PqdsaKeyPair,
        pub(crate) pin: DestinationProcessKeyPin,
        pub(crate) client_scope: RouteScope,
        pub(crate) scope: HubObserverScope,
        pub(crate) proof: HubGenesisProof,
        pub(crate) observer_public: Vec<u8>,
        pub(crate) observer_signature: Vec<u8>,
    }

    /// The managed fixture's enrollment with the same process and observer
    /// keys, so only the lane differs between both fixtures.
    pub(crate) fn signed_genesis_for_keys(
        node_key: [u8; ML_DSA_65_PUBLIC_KEY_LEN],
        hub_transport_key: Digest,
        recipient_fingerprint: Digest,
    ) -> Result<SignedGenesisFixture, ProcessProofError> {
        let scope_error = |_| ProcessProofError::Scope;
        let enrolled = signed_status_for_keys(node_key, hub_transport_key, recipient_fingerprint)?;
        let process_key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[7; 32])
            .map_err(|_| ProcessProofError::Unavailable)?;
        let observer_key = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &[8; 32])
            .map_err(|_| ProcessProofError::Unavailable)?;
        let scope = enrolled.scope;
        let proof = HubGenesisProof {
            version: HUB_GENESIS_PROOF_VERSION,
            scope: scope.commitment().map_err(scope_error)?,
            genesis_route: RouteVersion {
                generation: 1,
                locator: GENESIS.into(),
            },
            genesis_record: [12; 32],
            owner_transport_key: scope.owner_transport_key,
            client_authority_key: scope.client_authority_key,
        };
        let mut observer_signature = [0; ML_DSA_87_SIGNATURE_BYTES];
        let written = observer_key
            .sign(
                &proof.transcript(&scope).map_err(scope_error)?,
                &mut observer_signature,
            )
            .map_err(|_| ProcessProofError::Unavailable)?;
        assert_eq!(written, observer_signature.len());
        Ok(SignedGenesisFixture {
            process_key,
            pin: enrolled.pin,
            client_scope: enrolled.client_scope,
            scope,
            proof,
            observer_public: enrolled.observer_public,
            observer_signature: observer_signature.to_vec(),
        })
    }

    fn fixture() -> Result<SignedGenesisFixture, ProcessProofError> {
        signed_genesis_for_keys([4; ML_DSA_65_PUBLIC_KEY_LEN], [5; 32], [6; 32])
    }

    fn placement() -> (OwnerFence, CallerGrant) {
        let fence = OwnerFence {
            tenant: "tenant".into(),
            session_id: "session".into(),
            node_id: "owner".into(),
            host_instance: "instance".into(),
            generation: NonZeroU64::MIN,
            owner_epoch: 1,
        };
        let grant = CallerGrant {
            tenant: fence.tenant.clone(),
            session_id: fence.session_id.clone(),
            device_id: "device".into(),
            authenticated_node: "phone".into(),
            policy_revision: 1,
            may_observe: true,
            may_control: false,
        };
        (fence, grant)
    }

    #[test]
    fn genesis_proof_requires_the_signed_current_anchor() -> Result<(), ProcessProofError> {
        let SignedGenesisFixture {
            pin,
            client_scope,
            scope,
            proof,
            observer_public,
            observer_signature,
            ..
        } = fixture()?;
        let current = |genesis_route, genesis_record, expected_observer_proof| {
            CurrentGenesisStatus {
                client_scope: &client_scope,
                client_authority: scope.client_authority_key,
                genesis_route,
                genesis_record,
                expected_observer_proof,
            }
        };
        let id = proof
            .commitment(&scope)
            .map_err(|_| ProcessProofError::Scope)?;
        let exact = current(&proof.genesis_route, proof.genesis_record, id);
        assert!(matches!(
            VerifiedGenesisStatusStamp::verify(
                &pin,
                &scope,
                &proof,
                &observer_public,
                &[0; ML_DSA_87_SIGNATURE_BYTES],
                &exact,
            ),
            Err(ProcessProofError::InvalidSignature)
        ));
        let verified = VerifiedGenesisStatusStamp::verify(
            &pin,
            &scope,
            &proof,
            &observer_public,
            &observer_signature,
            &exact,
        )?;

        // A changed anchor, address, generation or proof id refuses.
        let managed = signed_status_for_keys([4; ML_DSA_65_PUBLIC_KEY_LEN], [5; 32], [6; 32])?;
        let other = RouteVersion {
            generation: 1,
            locator: managed.checkpoint.owner_route.locator.clone(),
        };
        for stale in [
            current(&proof.genesis_route, [11; 32], id),
            current(&other, proof.genesis_record, id),
            current(&managed.checkpoint.owner_route, proof.genesis_record, id),
            current(&proof.genesis_route, proof.genesis_record, [11; 32]),
        ] {
            assert_eq!(verified.revalidate(&stale), Err(ProcessProofError::Scope));
            assert!(
                VerifiedGenesisStatusStamp::verify(
                    &pin,
                    &scope,
                    &proof,
                    &observer_public,
                    &observer_signature,
                    &stale,
                )
                .is_err()
            );
        }
        // The same observer key signed the managed checkpoint, not this proof.
        assert!(matches!(
            VerifiedGenesisStatusStamp::verify(
                &pin,
                &scope,
                &proof,
                &observer_public,
                &managed.observer_signature,
                &exact,
            ),
            Err(ProcessProofError::InvalidSignature)
        ));
        verified.revalidate(&exact)?;
        pin.withdraw();
        assert_eq!(verified.revalidate(&exact), Err(ProcessProofError::Scope));
        Ok(())
    }

    #[test]
    fn genesis_transcript_is_exact_and_excludes_the_other_lanes() -> Result<(), ProcessProofError> {
        let SignedGenesisFixture {
            process_key,
            pin,
            client_scope,
            scope,
            proof,
            observer_public,
            observer_signature,
        } = fixture()?;
        let current = CurrentGenesisStatus {
            client_scope: &client_scope,
            client_authority: scope.client_authority_key,
            genesis_route: &proof.genesis_route,
            genesis_record: proof.genesis_record,
            expected_observer_proof: proof
                .commitment(&scope)
                .map_err(|_| ProcessProofError::Scope)?,
        };
        let verified = VerifiedGenesisStatusStamp::verify(
            &pin,
            &scope,
            &proof,
            &observer_public,
            &observer_signature,
            &current,
        )?;
        let (fence, grant) = placement();
        let device_key = client_scope.recipient_fingerprint;
        let mut context = ManagedStatusProofContext {
            fence: &fence,
            grant: &grant,
            active_epoch: NonZeroU64::MIN,
            original_device_key: device_key,
        };
        let reservation =
            OwnerObservationReservationId::from_bytes([13; 32]).ok_or(ProcessProofError::Scope)?;
        let binding = [14; 32];
        let until = Instant::now() + Duration::from_secs(30);
        let issue = || {
            ProcessChallenge::issue_bound(
                &pin,
                &fence,
                &grant,
                NonZeroU64::MIN,
                binding,
                until,
                Some(*reservation.as_bytes()),
            )
        };
        let mut challenge = issue()?;
        let reserved = challenge.transcript.clone();
        let nonce = reserved_nonce(&reserved)?;
        let genesis = genesis_transcript(&verified, &nonce, binding, &context, &reservation)?;
        let stamp = verified.stamp();
        let stamp_bytes = stamp
            .canonical_bytes()
            .map_err(|_| ProcessProofError::Scope)?;
        assert_eq!(stamp_bytes.len(), 128);
        assert_eq!(
            genesis,
            [
                b"harw-owner-process-genesis-observe/v1\0".as_slice(),
                &stamp_bytes,
                &device_key,
                &reserved,
            ]
            .concat()
        );
        assert_eq!(genesis_status_nonce(&stamp, &genesis)?, nonce);
        assert_eq!(
            compare_genesis_transcript(&verified, binding, &context, &reservation, &genesis)?,
            genesis,
        );

        // Same process, device, reservation and nonce, but another lane.
        let enrolled = signed_status_for_keys([4; ML_DSA_65_PUBLIC_KEY_LEN], [5; 32], [6; 32])?;
        let managed_stamp = ManagedStatusStamp::from_checkpoint(&scope, &enrolled.checkpoint)
            .map_err(|_| ProcessProofError::Scope)?;
        let managed_bytes = managed_stamp
            .canonical_bytes()
            .map_err(|_| ProcessProofError::Scope)?;
        let managed = [
            MANAGED_DOMAIN,
            managed_bytes.as_slice(),
            &device_key,
            &reserved,
        ]
        .concat();
        assert_eq!(managed_status_nonce(&managed_stamp, &managed)?, nonce);
        assert!(managed_status_nonce(&managed_stamp, &genesis).is_err());
        // Even the genesis body under the managed domain is refused.
        let relabelled = [MANAGED_DOMAIN, &genesis[GENESIS_DOMAIN.len()..]].concat();
        for foreign in [
            managed.as_slice(),
            &relabelled,
            &reserved,
            &genesis[..GENESIS_DOMAIN.len()],
        ] {
            assert!(genesis_status_nonce(&stamp, foreign).is_err());
            assert!(
                compare_genesis_transcript(&verified, binding, &context, &reservation, foreign)
                    .is_err()
            );
        }

        assert!(
            compare_genesis_transcript(&verified, [15; 32], &context, &reservation, &genesis)
                .is_err()
        );
        let other_reservation =
            OwnerObservationReservationId::from_bytes([15; 32]).ok_or(ProcessProofError::Scope)?;
        assert!(
            compare_genesis_transcript(&verified, binding, &context, &other_reservation, &genesis)
                .is_err()
        );
        let mut changed = genesis.clone();
        changed[GENESIS_DOMAIN.len() + 104] ^= 1;
        assert!(
            compare_genesis_transcript(&verified, binding, &context, &reservation, &changed)
                .is_err()
        );

        let mut signature = [0; ML_DSA_65_SIGNATURE_LEN];
        for foreign in [&managed, &reserved] {
            let written = process_key
                .sign(foreign, &mut signature)
                .map_err(|_| ProcessProofError::Unavailable)?;
            assert_eq!(written, signature.len());
            let mut crossed = issue()?;
            crossed.transcript = genesis.clone();
            assert_eq!(
                crossed.verify(&pin, binding, &signature),
                Err(ProcessProofError::InvalidSignature)
            );
        }
        let written = process_key
            .sign(&genesis, &mut signature)
            .map_err(|_| ProcessProofError::Unavailable)?;
        assert_eq!(written, signature.len());
        challenge.transcript = genesis;
        challenge.verify(&pin, binding, &signature)?;

        assert!(genesis_transcript(&verified, &nonce, [0; 32], &context, &reservation).is_err());
        for key in [[0; 32], [16; 32]] {
            context.original_device_key = key;
            assert!(
                genesis_transcript(&verified, &nonce, binding, &context, &reservation).is_err()
            );
        }
        Ok(())
    }
}
