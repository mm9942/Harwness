//! Offline contract for managed reserved Owner Status. An authenticated
//! listener and a retained-floor owner must supply current route evidence.
//!
//! The Hub first calls `VerifiedManagedStatusStamp::verify` with its exact
//! signed observer policy, current independent floor and verified Client
//! history. An admitted reservation then uses `ManagedStatusChallenge::issue`
//! and consumes that challenge with `verify` after the Owner response.
//! Carry the returned stamp on each one-use placement ticket until redemption.
//!
//! The Owner derives the same stamp from its current publication, exact
//! locally configured signed observer checkpoint and independent Hub pin.
//! Process custody reconstructs via `reconstruct_managed_status_challenge`
//! after the original device's current reservation has been claimed. It must
//! preserve existing signer capacity, nonce replay, grant and deadline checks
//! and revalidate both the publication and the claim before signature release.
//! No decoded stamp or returned canonical bytes alone carry that authority.

use std::{num::NonZeroU64, time::Instant};

use aws_lc_rs::signature::{ML_DSA_87, ParsedPublicKey};
use harw_node_transport::OwnerProcessChannelBinding;
use harw_onion::OnionLocator;
use harw_protocol::onion_rollover::{
    Digest, ML_DSA_87_SIGNATURE_BYTES, RouteScope, RouteVersion, digest,
    hub_observer::{
        HubObserverCheckpoint, HubObserverScope,
        managed_status::{ManagedStatusClient, ManagedStatusStamp},
    },
};
use harw_protocol::owner_placement::OwnerObservationReservationId;

use super::{
    DestinationProcessKeyPin, NONCE_BYTES, ProcessChallenge, ProcessProofError, RESERVED_DOMAIN,
    hub_observer::{checkpoint_for_pin, peer_binding},
    observation_transcript,
};
use crate::route_admission::{CallerGrant, OwnerFence};

const MANAGED_DOMAIN: &[u8] = b"harw-owner-process-managed-observe/v1\0";
pub(super) const AUTHORITY_KEY_BYTES: usize = 2592;
pub const MAX_MANAGED_STATUS_TRANSCRIPT_BYTES: usize = 2048;

/// Capture only from the accepted current managed publication on the Owner
/// plus the independent configured signed policy checkpoint on the Owner.
/// The Hub supplies its verified Client history and actual retained floor.
/// Request JSON must never populate this value or substitute for these checks.
pub struct CurrentManagedStatus<'a> {
    pub client_scope: &'a RouteScope,
    pub client_authority: Digest,
    pub client_route: &'a RouteVersion,
    pub client_commit: Digest,
    pub expected_observer_checkpoint: Digest,
}

/// Observer signature and exact scope/checkpoint match at one observation.
/// This is not a lifetime, reservation, grant or route selection handle.
pub struct VerifiedManagedStatusStamp<'a> {
    pin: &'a DestinationProcessKeyPin,
    scope: &'a HubObserverScope,
    checkpoint: &'a HubObserverCheckpoint,
    tenant: String,
    recipient: String,
    recipient_key: Digest,
    stamp: ManagedStatusStamp,
}

impl<'a> VerifiedManagedStatusStamp<'a> {
    /// Verify the independently pinned observer authority using the existing
    /// checkpoint transcript. The active Client proof and retained-floor
    /// provenance are required inputs, not inferred from that signature.
    pub fn verify(
        pin: &'a DestinationProcessKeyPin,
        scope: &'a HubObserverScope,
        checkpoint: &'a HubObserverCheckpoint,
        observer_key: &[u8],
        signature: &[u8],
        current: &CurrentManagedStatus<'_>,
    ) -> Result<Self, ProcessProofError> {
        let stamp = ManagedStatusStamp::from_checkpoint(scope, checkpoint)
            .map_err(|_| ProcessProofError::Scope)?;
        let verified = Self {
            pin,
            scope,
            checkpoint,
            stamp,
            tenant: current.client_scope.tenant.clone(),
            recipient: current.client_scope.recipient_node.clone(),
            recipient_key: current.client_scope.recipient_fingerprint,
        };
        verified.revalidate(current)?;
        for locator in [&checkpoint.owner_route.locator, &scope.hub_onion] {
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
        let transcript = checkpoint
            .transcript(scope)
            .map_err(|_| ProcessProofError::Scope)?;
        authority
            .verify_sig(&transcript, signature)
            .map_err(|_| ProcessProofError::InvalidSignature)?;
        verified.revalidate(current)?;
        Ok(verified)
    }

    pub const fn stamp(&self) -> ManagedStatusStamp {
        self.stamp
    }

    /// The caller must recapture current publication and floor provenance
    /// after every asynchronous boundary and before releasing a proof/reply.
    pub fn revalidate(&self, current: &CurrentManagedStatus<'_>) -> Result<(), ProcessProofError> {
        self.scope
            .matches_client(current.client_scope, current.client_authority)
            .map_err(|_| ProcessProofError::Scope)?;
        let client = ManagedStatusClient::from_publication(
            current.client_scope,
            current.client_route,
            current.client_commit,
        )
        .map_err(|_| ProcessProofError::Scope)?;
        if self.checkpoint.owner_route != *current.client_route
            || self.stamp.client() != client
            || self.stamp.observer_checkpoint() != current.expected_observer_checkpoint
            || checkpoint_for_pin(self.pin, self.scope, self.checkpoint)?
                != current.expected_observer_checkpoint
        {
            return Err(ProcessProofError::Scope);
        }
        Ok(())
    }
}

/// Same original locally authorized device/fence inputs as reserved Observe,
/// plus the exact device key from the original authenticated connection.
pub struct ManagedStatusProofContext<'a> {
    pub fence: &'a OwnerFence,
    pub grant: &'a CallerGrant,
    pub active_epoch: NonZeroU64,
    pub original_device_key: Digest,
}

pub struct ManagedStatusChallenge<'a> {
    verified: VerifiedManagedStatusStamp<'a>,
    channel: OwnerProcessChannelBinding,
    challenge: ProcessChallenge,
}

impl<'a> ManagedStatusChallenge<'a> {
    /// Hub side. The original managed reservation and current grant are
    /// authenticated by the existing placement path before calling this.
    pub fn issue(
        verified: VerifiedManagedStatusStamp<'a>,
        current: &CurrentManagedStatus<'_>,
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
            managed_transcript(&verified, &nonce, exporter, context, reservation)?;
        Ok(Self {
            verified,
            channel: channel.clone(),
            challenge,
        })
    }

    pub fn transcript(&self) -> &[u8] {
        self.challenge.transcript()
    }

    /// Consume on success or failure. Wrong carrier, stale floor, pin
    /// withdrawal, modified signed fields and expiry refuse the proof.
    pub fn verify(
        self,
        current: &CurrentManagedStatus<'_>,
        channel: &OwnerProcessChannelBinding,
        signature: &[u8],
    ) -> Result<ManagedStatusStamp, ProcessProofError> {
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
pub fn reconstruct_managed_status_challenge(
    verified: &VerifiedManagedStatusStamp<'_>,
    current: &CurrentManagedStatus<'_>,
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
    compare_managed_transcript(verified, exporter, context, reservation, wire_challenge)
}

pub(super) fn reserved_nonce(reserved: &[u8]) -> Result<[u8; NONCE_BYTES], ProcessProofError> {
    reserved
        .strip_prefix(RESERVED_DOMAIN)
        .and_then(|bytes| bytes.get(..NONCE_BYTES))
        .and_then(|nonce| nonce.try_into().ok())
        .filter(|nonce| nonce != &[0; NONCE_BYTES])
        .ok_or(ProcessProofError::Scope)
}

/// Read the nonce from the canonical managed domain for the shared replay cache.
pub(crate) fn managed_status_nonce(
    stamp: &ManagedStatusStamp,
    wire: &[u8],
) -> Result<[u8; NONCE_BYTES], ProcessProofError> {
    let stamp_len = stamp
        .canonical_bytes()
        .map_err(|_| ProcessProofError::Scope)?
        .len();
    let reserved = wire
        .strip_prefix(MANAGED_DOMAIN)
        .and_then(|body| body.get(stamp_len + std::mem::size_of::<Digest>()..))
        .ok_or(ProcessProofError::Scope)?;
    reserved_nonce(reserved)
}

fn compare_managed_transcript(
    verified: &VerifiedManagedStatusStamp<'_>,
    exporter: Digest,
    context: &ManagedStatusProofContext<'_>,
    reservation: &OwnerObservationReservationId,
    wire: &[u8],
) -> Result<Vec<u8>, ProcessProofError> {
    if wire.len() > MAX_MANAGED_STATUS_TRANSCRIPT_BYTES {
        return Err(ProcessProofError::Scope);
    }
    let nonce = managed_status_nonce(&verified.stamp, wire)?;
    let expected = managed_transcript(verified, &nonce, exporter, context, reservation)?;
    if wire != expected.as_slice() {
        return Err(ProcessProofError::Scope);
    }
    Ok(expected)
}

fn managed_transcript(
    verified: &VerifiedManagedStatusStamp<'_>,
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
    let mut result = Vec::with_capacity(MANAGED_DOMAIN.len() + stamp.len() + 32 + reserved.len());
    result.extend_from_slice(MANAGED_DOMAIN);
    result.extend_from_slice(&stamp);
    result.extend_from_slice(&context.original_device_key);
    result.extend_from_slice(&reserved);
    if result.len() > MAX_MANAGED_STATUS_TRANSCRIPT_BYTES {
        return Err(ProcessProofError::Scope);
    }
    Ok(result)
}

#[cfg(test)]
pub(crate) use tests::{signed_status_fixture, signed_status_for_keys};

#[cfg(test)]
mod tests {
    use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, ML_DSA_87_SIGNING, PqdsaKeyPair};
    use harw_node_transport::{
        ML_DSA_65_PUBLIC_KEY_LEN, ML_DSA_65_SIGNATURE_LEN, node_key_fingerprint,
    };
    use harw_protocol::{
        channel::CLIENT_ONION_SERVICE,
        onion_rollover::{RolloverPlane, hub_observer::HUB_OBSERVER_VERSION},
    };

    use super::*;

    pub(crate) struct SignedStatusFixture {
        process_key: PqdsaKeyPair,
        pub(crate) node_key: [u8; ML_DSA_65_PUBLIC_KEY_LEN],
        pub(crate) pin: DestinationProcessKeyPin,
        pub(crate) client_scope: RouteScope,
        pub(crate) scope: HubObserverScope,
        pub(crate) checkpoint: HubObserverCheckpoint,
        pub(crate) observer_public: Vec<u8>,
        pub(crate) observer_signature: Vec<u8>,
    }

    pub(crate) fn signed_status_fixture() -> Result<SignedStatusFixture, ProcessProofError> {
        signed_status_for_keys([4; ML_DSA_65_PUBLIC_KEY_LEN], [5; 32], [6; 32])
    }

    pub(crate) fn signed_status_for_keys(
        node_key: [u8; ML_DSA_65_PUBLIC_KEY_LEN],
        hub_transport_key: Digest,
        recipient_fingerprint: Digest,
    ) -> Result<SignedStatusFixture, ProcessProofError> {
        let scope_error = |_| ProcessProofError::Scope;
        let process_key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[7; 32])
            .map_err(|_| ProcessProofError::Unavailable)?;
        let observer_key = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &[8; 32])
            .map_err(|_| ProcessProofError::Unavailable)?;
        let pin = DestinationProcessKeyPin::new(
            "owner",
            "instance",
            NonZeroU64::MIN,
            process_key.public_key().as_ref(),
            &node_key,
        )?;
        let client_scope = RouteScope {
            deployment: "test".into(),
            service: CLIENT_ONION_SERVICE.into(),
            plane: RolloverPlane::Client,
            node: "owner".into(),
            transport_fingerprint: node_key_fingerprint(&node_key)
                .ok_or(ProcessProofError::Scope)?,
            tenant: "tenant".into(),
            recipient_node: "phone".into(),
            recipient_fingerprint,
            enrollment_revision: 1,
            policy_revision: 1,
            authority_id: "client".into(),
            authority_version: 1,
        };
        let scope = HubObserverScope {
            deployment: client_scope.deployment.clone(),
            client_scope: client_scope.commitment().map_err(scope_error)?,
            client_authority_key: [2; 32],
            owner_node: client_scope.node.clone(),
            owner_transport_key: client_scope.transport_fingerprint,
            owner_process_key: node_key_fingerprint(process_key.public_key().as_ref())
                .ok_or(ProcessProofError::Scope)?,
            hub_node: "hub".into(),
            hub_transport_key,
            hub_onion: "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".into(),
            observer_authority_id: "observer".into(),
            observer_authority_version: 1,
            observer_authority_key: digest(observer_key.public_key().as_ref()),
        };
        let checkpoint = HubObserverCheckpoint {
            version: HUB_OBSERVER_VERSION,
            scope: scope.commitment().map_err(scope_error)?,
            prior: Some([9; 32]),
            owner_route: RouteVersion {
                generation: 2,
                locator: "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443"
                    .into(),
            },
            client_record: [10; 32],
        };
        let mut observer_signature = [0; ML_DSA_87_SIGNATURE_BYTES];
        let written = observer_key
            .sign(
                &checkpoint.transcript(&scope).map_err(scope_error)?,
                &mut observer_signature,
            )
            .map_err(|_| ProcessProofError::Unavailable)?;
        assert_eq!(written, observer_signature.len());
        Ok(SignedStatusFixture {
            process_key,
            node_key,
            pin,
            client_scope,
            scope,
            checkpoint,
            observer_public: observer_key.public_key().as_ref().to_vec(),
            observer_signature: observer_signature.to_vec(),
        })
    }

    #[test]
    fn managed_proof_requires_current_signed_checkpoint_and_excludes_static_signature()
    -> Result<(), ProcessProofError> {
        let SignedStatusFixture {
            process_key,
            pin,
            client_scope,
            scope,
            checkpoint,
            observer_public,
            observer_signature,
            ..
        } = signed_status_fixture()?;
        let observer_public = observer_public.as_slice();
        let mut current = CurrentManagedStatus {
            client_scope: &client_scope,
            client_authority: scope.client_authority_key,
            client_route: &checkpoint.owner_route,
            client_commit: checkpoint.client_record,
            expected_observer_checkpoint: checkpoint
                .commitment(&scope)
                .map_err(|_| ProcessProofError::Scope)?,
        };
        assert!(matches!(
            VerifiedManagedStatusStamp::verify(
                &pin,
                &scope,
                &checkpoint,
                observer_public,
                &[0; ML_DSA_87_SIGNATURE_BYTES],
                &current,
            ),
            Err(ProcessProofError::InvalidSignature)
        ));
        let verified = VerifiedManagedStatusStamp::verify(
            &pin,
            &scope,
            &checkpoint,
            observer_public,
            &observer_signature,
            &current,
        )?;
        let exact_floor = current.expected_observer_checkpoint;
        current.expected_observer_checkpoint = [11; 32];
        assert_eq!(verified.revalidate(&current), Err(ProcessProofError::Scope));
        current.expected_observer_checkpoint = exact_floor;
        current.client_commit = [11; 32];
        assert_eq!(verified.revalidate(&current), Err(ProcessProofError::Scope));
        current.client_commit = checkpoint.client_record;
        verified.revalidate(&current)?;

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
        let mut context = ManagedStatusProofContext {
            fence: &fence,
            grant: &grant,
            active_epoch: NonZeroU64::MIN,
            original_device_key: client_scope.recipient_fingerprint,
        };
        let reservation =
            OwnerObservationReservationId::from_bytes([13; 32]).ok_or(ProcessProofError::Scope)?;
        let binding = [14; 32];
        let until = Instant::now() + std::time::Duration::from_secs(30);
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
        let legacy = challenge.transcript.clone();
        let nonce = reserved_nonce(&legacy)?;
        let managed = managed_transcript(&verified, &nonce, binding, &context, &reservation)?;
        assert_eq!(managed_status_nonce(&verified.stamp(), &managed)?, nonce);
        assert!(managed_status_nonce(&verified.stamp(), &legacy).is_err());
        assert!(managed_status_nonce(&verified.stamp(), &managed[..MANAGED_DOMAIN.len()]).is_err());
        let mut signature = [0; ML_DSA_65_SIGNATURE_LEN];
        let written = process_key
            .sign(&legacy, &mut signature)
            .map_err(|_| ProcessProofError::Unavailable)?;
        assert_eq!(written, signature.len());
        challenge.transcript = managed.clone();
        assert_eq!(
            challenge.verify(&pin, binding, &signature),
            Err(ProcessProofError::InvalidSignature)
        );
        assert_eq!(
            compare_managed_transcript(&verified, binding, &context, &reservation, &managed)?,
            managed,
        );
        assert!(
            compare_managed_transcript(&verified, [15; 32], &context, &reservation, &managed)
                .is_err()
        );
        assert!(
            compare_managed_transcript(&verified, binding, &context, &reservation, &legacy)
                .is_err()
        );
        let other_reservation =
            OwnerObservationReservationId::from_bytes([15; 32]).ok_or(ProcessProofError::Scope)?;
        assert!(
            compare_managed_transcript(&verified, binding, &context, &other_reservation, &managed,)
                .is_err()
        );
        // The managed body under the genesis domain, which has the same length.
        let mut genesis = b"harw-owner-process-genesis-observe/v1\0".to_vec();
        genesis.extend_from_slice(&managed[MANAGED_DOMAIN.len()..]);
        assert_eq!(genesis.len(), managed.len());
        assert!(managed_status_nonce(&verified.stamp(), &genesis).is_err());
        assert!(
            compare_managed_transcript(&verified, binding, &context, &reservation, &genesis)
                .is_err()
        );
        let mut changed = managed.clone();
        changed[MANAGED_DOMAIN.len() + 104] ^= 1;
        assert!(
            compare_managed_transcript(&verified, binding, &context, &reservation, &changed)
                .is_err()
        );

        let mut challenge = issue()?;
        let nonce = reserved_nonce(challenge.transcript())?;
        challenge.transcript =
            managed_transcript(&verified, &nonce, binding, &context, &reservation)?;
        let written = process_key
            .sign(challenge.transcript(), &mut signature)
            .map_err(|_| ProcessProofError::Unavailable)?;
        assert_eq!(written, signature.len());
        challenge.verify(&pin, binding, &signature)?;
        context.original_device_key = [16; 32];
        assert!(managed_transcript(&verified, &nonce, binding, &context, &reservation).is_err());
        pin.withdraw();
        assert_eq!(verified.revalidate(&current), Err(ProcessProofError::Scope));
        Ok(())
    }
}
