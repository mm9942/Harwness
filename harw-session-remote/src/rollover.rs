//! Trusted enrollment, signed locator continuity and the canonical private
//! pin journal. Routine rollover changes only the physical Onion route.

use aws_lc_rs::signature::{ML_DSA_87, ParsedPublicKey};
use harw_node_transport::node_key_fingerprint;
pub use harw_onion::rotation::LocatorGeneration;
use harw_onion::{OnionLocator, OnionServiceId, rotation::LocatorVersion};
use harw_protocol::onion_rollover::{
    DecisionKind, Digest, ML_DSA_87_SIGNATURE_BYTES, RouteScope, RouteVersion, ShapeError,
    SignedDecision, SignedOffer, digest,
};
use harw_types::NodeId;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ConnectionProfile;

pub mod archive;
mod store;
pub use store::{PinCheckpoint, RoutePinStore, VerifiedHubClientHistory};
const HISTORY_LIMIT: usize = harw_protocol::onion_rollover::MAX_RETAINED_DECISIONS;
#[cfg(feature = "onion")]
mod recovery_bundle;
#[cfg(feature = "onion")]
pub use recovery_bundle::{MAX_RECOVERY_BUNDLE_BYTES, RecoveryBundle};
#[cfg(feature = "onion")]
mod managed;
#[cfg(feature = "onion")]
pub(crate) use managed::retain as retain_checkpoint;
#[cfg(feature = "onion")]
pub use managed::{
    CheckpointOwner, ExternalRolloverRoute, MountedRollover, PinMount, RolloverPhase,
    RolloverStatus,
};
#[cfg(feature = "onion")]
pub(crate) use managed::{RolloverMonitor, by_deadline};
#[cfg(feature = "onion")]
mod fleet_hub;
#[cfg(feature = "onion")]
pub use fleet_hub::{HubAddressController, HubAddressPins};

const AUTHORITY_KEY_BYTES: usize = 2592;

/// Local step only. A single-use read must not expose peer responses,
/// reservations, session identifiers or route details through its error chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ManagedStatusStage {
    OwnerAuthentication,
    OwnerHandshakeTimeout,
    OwnerTransport,
    OwnerChannelBinding,
    OwnerUpgrade,
    OwnerHello,
    HubAuthentication,
    HubClosed,
    OwnerReservation,
    PairRequest,
    HubExchange,
    PairVerification,
    OwnerRead,
}

impl std::fmt::Display for ManagedStatusStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OwnerAuthentication => "Owner authentication",
            Self::OwnerHandshakeTimeout => "Owner handshake timeout",
            Self::OwnerTransport => "Owner handshake transport",
            Self::OwnerChannelBinding => "Owner channel binding verification",
            Self::OwnerUpgrade => "Owner WebSocket upgrade",
            Self::OwnerHello => "Owner session negotiation",
            Self::HubAuthentication => "Hub authentication",
            Self::HubClosed => "Hub liveness check before reservation",
            Self::OwnerReservation => "Owner observation reservation",
            Self::PairRequest => "Hub request preparation",
            Self::HubExchange => "Hub placement exchange",
            Self::PairVerification => "Hub placement verification",
            Self::OwnerRead => "final Owner read",
        })
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RolloverError {
    #[error("invalid persisted or received rollover record")]
    Invalid,
    #[error("rollover scope differs from trusted enrollment")]
    Scope,
    #[error("locator authority signature did not verify")]
    Signature,
    #[error("rollover offer or decision is outside its live window")]
    Expired,
    #[error("rollover record lost its compare-and-swap or generation fence")]
    Stale,
    #[error("a different operation already holds this reservation")]
    Conflict,
    #[error("rollover pin storage is unavailable or invalid")]
    Storage,
    #[error("rollover pin write may have taken effect; reconcile the original journal")]
    OutcomeUncertain,
    #[error("signed rollover recovery is waiting for proof on its final candidate")]
    RecoveryPending,
    #[error("the rollover journal reached its retained history limit")]
    Capacity,
    #[error("candidate did not prove the pending publication on its exact authenticated route")]
    Probe,
    #[error("managed Owner status failed during {0}")]
    ManagedStatus(ManagedStatusStage),
    #[error("the controller did not confirm the durable Agent stage receipt")]
    StageUnconfirmed,
    #[error("the Agent commit is durable locally but its controller acknowledgment is unconfirmed")]
    CommitUnconfirmed,
    #[error("the selected transport does not support verified rollover")]
    Unsupported,
    #[error("the independent rollover checkpoint could not be verified and advanced")]
    Checkpoint,
    #[error(transparent)]
    Connect(#[from] crate::ConnectFailure),
    #[cfg(all(feature = "onion", feature = "terminal"))]
    #[error(transparent)]
    Terminal(#[from] crate::terminal::TerminalError),
}

impl From<ShapeError> for RolloverError {
    fn from(_: ShapeError) -> Self {
        Self::Invalid
    }
}

type Result<T> = std::result::Result<T, RolloverError>;

/// The explicitly provisioned locator authority for one typed scope. Its only
/// operation is verifying bounded rollover transcripts with this exact key.
/// Copies of node TLS values cannot provision authority for a different scope.
#[derive(Clone)]
pub struct LocatorAuthority {
    id: String,
    version: u32,
    public_key: ParsedPublicKey,
    fingerprint: Digest,
}

impl LocatorAuthority {
    pub fn from_trusted_key(id: String, version: u32, public_key: Vec<u8>) -> Result<Self> {
        if id.is_empty()
            || id.len() > 128
            || !id.bytes().all(|value| value.is_ascii_graphic())
            || version == 0
            || public_key.len() != AUTHORITY_KEY_BYTES
            || public_key.iter().all(|value| *value == 0)
        {
            return Err(RolloverError::Invalid);
        }
        let fingerprint = digest(&public_key);
        let public_key =
            ParsedPublicKey::new(&ML_DSA_87, public_key).map_err(|_| RolloverError::Invalid)?;
        Ok(Self {
            id,
            version,
            public_key,
            fingerprint,
        })
    }

    fn verify(&self, bytes: &[u8], signature: &[u8]) -> Result<()> {
        if signature.len() != ML_DSA_87_SIGNATURE_BYTES {
            return Err(RolloverError::Signature);
        }
        self.public_key
            .verify_sig(bytes, signature)
            .map_err(|_| RolloverError::Signature)
    }
}

/// Trusted enrollment root. The full remote and local transport keys and
/// exact locator authority are supplied through independent enrollment.
#[derive(Clone)]
pub struct RolloverEnrollment {
    pub(crate) scope: RouteScope,
    pub(crate) peer: NodeId,
    pub(crate) remote_key: Vec<u8>,
    pub(crate) recipient_key: Vec<u8>,
    authority: LocatorAuthority,
    root: RouteVersion,
    pub(crate) root_digest: Digest,
    genesis_high_water: LocatorGeneration,
    minimum_observed: LocatorGeneration,
}

impl RolloverEnrollment {
    #[cfg(feature = "onion")]
    pub(crate) fn matches_trusted_profile(&self, profile: &ConnectionProfile) -> bool {
        profile.node_id() == &self.peer
            && profile.public_key() == self.remote_key.as_slice()
            && profile
                .onion()
                .is_some_and(|onion| onion.to_string() == self.root.locator)
    }

    pub fn from_trusted_profile(
        scope: RouteScope,
        profile: &ConnectionProfile,
        recipient: &harw_node_transport::NodeIdentity,
        authority: LocatorAuthority,
        minimum_observed: LocatorGeneration,
    ) -> Result<Self> {
        Self::from_trusted_profile_at(
            scope,
            profile,
            recipient,
            authority,
            LocatorGeneration::FIRST,
            minimum_observed,
        )
    }

    /// Enroll a fresh recipient directly at an independently approved current
    /// generation. Never infer a root from an offer, a recovery bundle or a
    /// direct enrollment link. Existing recipients keep their original roots.
    ///
    /// # Errors
    /// Refuses a foreign transport or authority, a service of the other plane
    /// for a later genesis, or a retained observation floor below the trusted
    /// root.
    pub fn from_trusted_profile_at(
        scope: RouteScope,
        profile: &ConnectionProfile,
        recipient: &harw_node_transport::NodeIdentity,
        authority: LocatorAuthority,
        genesis_generation: LocatorGeneration,
        minimum_observed: LocatorGeneration,
    ) -> Result<Self> {
        Self::from_trusted_profile_at_floor(
            scope,
            profile,
            recipient,
            authority,
            genesis_generation,
            genesis_generation,
            minimum_observed,
        )
    }

    /// Mount the original active generation and an independently reviewed
    /// reservation floor. Never derive either value from an untrusted offer.
    ///
    /// # Errors
    /// Rejects a floor below the active generation, a foreign service or a
    /// service of the other plane for a later genesis or floor.
    pub fn from_trusted_profile_at_floor(
        scope: RouteScope,
        profile: &ConnectionProfile,
        recipient: &harw_node_transport::NodeIdentity,
        authority: LocatorAuthority,
        genesis_generation: LocatorGeneration,
        genesis_high_water: LocatorGeneration,
        minimum_observed: LocatorGeneration,
    ) -> Result<Self> {
        scope.commitment()?;
        if genesis_high_water < genesis_generation
            || minimum_observed < genesis_generation
            || genesis_generation != LocatorGeneration::FIRST
                && (scope.plane == harw_protocol::onion_rollover::RolloverPlane::Client)
                    != (scope.service == harw_protocol::channel::CLIENT_ONION_SERVICE)
        {
            return Err(RolloverError::Scope);
        }
        let root = RouteVersion {
            generation: genesis_generation.get(),
            locator: profile
                .onion()
                .ok_or(RolloverError::Unsupported)?
                .to_string(),
        };
        if scope.node != profile.node_id().as_str()
            || Some(scope.transport_fingerprint) != node_key_fingerprint(profile.public_key())
            || scope.recipient_node != recipient.node_id.as_str()
            || Some(scope.recipient_fingerprint) != node_key_fingerprint(&recipient.public_key)
            || authority.id != scope.authority_id
            || authority.version != scope.authority_version
            || OnionServiceId::new(scope.service.clone()).is_err()
        {
            return Err(RolloverError::Scope);
        }
        let root_digest =
            root.anchor_at_floor(&scope, authority.fingerprint, genesis_high_water.get())?;
        Ok(Self {
            scope,
            peer: profile.node_id().clone(),
            remote_key: profile.public_key().to_vec(),
            recipient_key: recipient.public_key.clone(),
            authority,
            root,
            root_digest,
            genesis_high_water,
            minimum_observed,
        })
    }

    /// Enroll the Fleet Hub itself at its paired genesis address. The Hub and
    /// every peer of its Fleet build this same root from configured pins, so
    /// one signed chain covers the whole Fleet. The paired address stays the
    /// identity of the Hub; only its dial target may move.
    ///
    /// # Errors
    /// Refuses another service or plane, a foreign Hub, an authority that is
    /// not named after its own key, and the transport key as address key.
    #[cfg(feature = "onion")]
    pub fn for_fleet_hub(
        scope: RouteScope,
        hub: &harw_node_transport::NodeIdentity,
        genesis: &OnionLocator,
        authority: LocatorAuthority,
    ) -> Result<Self> {
        use harw_protocol::onion_rollover::{
            FLEET_HUB_SERVICE, RolloverPlane, fleet_hub_authority_id,
        };
        scope.commitment()?;
        let address_key: &[u8] = authority.public_key.as_ref();
        if scope.plane != RolloverPlane::Internal
            || scope.service != FLEET_HUB_SERVICE
            || scope.node != hub.node_id.as_str()
            || Some(scope.transport_fingerprint) != node_key_fingerprint(&hub.public_key)
            || address_key == hub.public_key.as_slice()
            || authority.id != fleet_hub_authority_id(address_key)
            || authority.id != scope.authority_id
            || authority.version != scope.authority_version
        {
            return Err(RolloverError::Scope);
        }
        let root = RouteVersion {
            generation: LocatorGeneration::FIRST.get(),
            locator: genesis.to_string(),
        };
        let root_digest = root.anchor(&scope, authority.fingerprint)?;
        Ok(Self {
            scope,
            peer: hub.node_id.clone(),
            remote_key: hub.public_key.clone(),
            // The scope names the Fleet, not one recipient. An empty key
            // matches no local node on any single-recipient carrier.
            recipient_key: Vec::new(),
            authority,
            root,
            root_digest,
            genesis_high_water: LocatorGeneration::FIRST,
            minimum_observed: LocatorGeneration::FIRST,
        })
    }

    /// Only [`Self::for_fleet_hub`] leaves the recipient key empty.
    #[cfg(feature = "onion")]
    fn require_fleet_hub(&self) -> Result<()> {
        use harw_protocol::onion_rollover::{FLEET_HUB_SERVICE, RolloverPlane};
        if self.scope.service != FLEET_HUB_SERVICE
            || self.scope.plane != RolloverPlane::Internal
            || !self.recipient_key.is_empty()
        {
            return Err(RolloverError::Scope);
        }
        Ok(())
    }

    pub fn scope(&self) -> &RouteScope {
        &self.scope
    }

    #[cfg(feature = "onion")]
    pub(crate) fn verify_handover(
        &self,
        state: &harw_protocol::onion_rollover::HandoverState,
    ) -> Result<()> {
        self.verify_offer(&state.offer)?;
        if let Some(decision) = &state.decision {
            self.verify_decision(&state.offer, decision)?;
        }
        Ok(())
    }

    pub(crate) fn verify_offer(&self, signed: &SignedOffer) -> Result<()> {
        let offer = &signed.offer;
        if offer.scope != self.scope {
            return Err(RolloverError::Scope);
        }
        self.authority
            .verify(&offer.transcript()?, &signed.signature)
    }

    pub(crate) fn verify_decision(
        &self,
        offer: &SignedOffer,
        signed: &SignedDecision,
    ) -> Result<()> {
        let offer = &offer.offer;
        let decision = &signed.decision;
        if decision.offer_digest != offer.commitment()?
            || decision.rotation_id != offer.rotation_id
            || decision.candidate_generation != offer.candidate.generation
        {
            return Err(RolloverError::Conflict);
        }
        self.authority
            .verify(&decision.transcript()?, &signed.signature)?;
        if decision.decided_at_ms < offer.not_before_ms
            || (matches!(decision.kind, DecisionKind::Commit { .. })
                && !offer.is_live(decision.decided_at_ms))
        {
            return Err(RolloverError::Expired);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct PinRevision(Digest);

/// Verified, immutable view read from the canonical pin journal. There is no
/// constructor from a profile import, response body or candidate address.
#[derive(Clone)]
pub struct PinSnapshot {
    pub(crate) revision: PinRevision,
    pub(crate) active: LocatorVersion,
    pub(crate) active_record: Digest,
    #[cfg(all(feature = "onion", feature = "terminal"))]
    pub(crate) committed_records: Vec<Digest>,
    pub(crate) lineage: Digest,
    pub(crate) high_water: LocatorGeneration,
    pub(crate) pending: Option<SignedOffer>,
    pub(crate) internal_stage: Option<harw_protocol::onion_rollover::CandidateResponse>,
    recovering: bool,
    #[cfg(feature = "onion")]
    pub(crate) committed: Option<harw_protocol::onion_rollover::CommittedAck>,
    /// End of the drain that the last committed decision granted the old address.
    #[cfg(feature = "onion")]
    pub(crate) committed_drain_until_ms: Option<u64>,
    checkpoint: PinCheckpoint,
}

impl PinSnapshot {
    pub fn revision(&self) -> PinRevision {
        self.revision
    }
    pub fn active(&self) -> &LocatorVersion {
        &self.active
    }
    pub fn active_record(&self) -> Digest {
        self.active_record
    }
    pub fn lineage(&self) -> Digest {
        self.lineage
    }
    pub fn high_water(&self) -> LocatorGeneration {
        self.high_water
    }
    pub fn pending(&self) -> Option<&SignedOffer> {
        self.pending.as_ref()
    }

    /// Signed chain staged for recovery without the final live route proof.
    pub fn is_recovering(&self) -> bool {
        self.recovering
    }
    pub fn checkpoint(&self) -> PinCheckpoint {
        self.checkpoint
    }
}

pub(crate) fn locator(version: &RouteVersion) -> Result<LocatorVersion> {
    let locator: OnionLocator = version
        .locator
        .parse()
        .map_err(|_| RolloverError::Invalid)?;
    if locator.to_string() != version.locator {
        return Err(RolloverError::Invalid);
    }
    let generation =
        LocatorGeneration::new(version.generation).map_err(|_| RolloverError::Invalid)?;
    Ok(LocatorVersion::new(generation, locator))
}

pub(crate) fn now_ms() -> Result<u64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| RolloverError::Expired)?;
    u64::try_from(elapsed.as_millis()).map_err(|_| RolloverError::Expired)
}

#[cfg(test)]
mod tests;
