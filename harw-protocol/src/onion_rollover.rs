//! Canonical v1 Onion locator rollover records. Deserialization is untrusted
//! data. Role authority, stored generation and pinned publication are checked
//! by the caller before any transition can affect a route.

use serde::{Deserialize, Serialize};

pub mod hub_observer;

pub const VERSION: u16 = 1;
pub const MAX_ROLLOVER_MESSAGE: usize = 32 * 1024;
pub const MAX_ROLLOVER_STATE: usize = 64 * 1024;
/// Bound the complete, verified archive replay, including consumed Aborts.
/// A control exchange still returns at most one signed handover.
pub const MAX_RETAINED_DECISIONS: usize = 80;
pub const ML_DSA_87_SIGNATURE_BYTES: usize = 4627;
pub const MAX_OFFER_LIFETIME_MS: u64 = 72 * 60 * 60 * 1000;
pub const PROBE_PATH: &str = "/v1/onion-rollover/probe";
/// Select durable staging on the existing authenticated Internal probe path.
pub const INTERNAL_STAGE_QUERY: &str = "stage=1";
/// Read only the original durable Internal receipt for an exact prior probe.
pub const INTERNAL_STAGED_QUERY: &str = "staged=1";
pub const STATE_PATH: &str = "/v1/onion-rollover/state";
pub const COMMITTED_PATH: &str = "/v1/onion-rollover/committed";

pub type Digest = [u8; 32];
pub type RotationId = [u8; 16];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShapeError {
    Version,
    Field,
    Generation,
    Lifetime,
}

impl std::fmt::Display for ShapeError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Version => "unsupported rollover version",
            Self::Field => "invalid rollover field",
            Self::Generation => "invalid rollover generation",
            Self::Lifetime => "invalid rollover lifetime",
        })
    }
}
impl std::error::Error for ShapeError {}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloverPlane {
    Client,
    Internal,
}

/// The exact scope recorded at trusted enrollment. The authority name and
/// version select a distinct locator signing key, never the transport key.
#[derive(Clone, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteScope {
    pub deployment: String,
    pub service: String,
    pub plane: RolloverPlane,
    pub node: String,
    pub transport_fingerprint: Digest,
    pub tenant: String,
    pub recipient_node: String,
    pub recipient_fingerprint: Digest,
    pub enrollment_revision: u64,
    pub policy_revision: u64,
    pub authority_id: String,
    pub authority_version: u32,
}

#[derive(Clone, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteVersion {
    pub generation: u64,
    pub locator: String,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteOffer {
    pub version: u16,
    pub scope: RouteScope,
    pub prior: RouteVersion,
    pub prior_record: Digest,
    pub prior_lineage: Digest,
    pub prior_high_water: u64,
    pub candidate: RouteVersion,
    pub rotation_id: RotationId,
    pub probe_nonce: Digest,
    pub not_before_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum DecisionKind {
    Commit { drain_until_ms: u64 },
    Abort,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteDecision {
    pub version: u16,
    pub offer_digest: Digest,
    pub rotation_id: RotationId,
    pub candidate_generation: u64,
    pub decided_at_ms: u64,
    pub decision_epoch: u64,
    pub kind: DecisionKind,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedOffer {
    pub offer: RouteOffer,
    pub signature: Vec<u8>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedDecision {
    pub decision: RouteDecision,
    pub signature: Vec<u8>,
}

/// Authenticated over the candidate's actual pinned NodeTransport channel.
/// The nonce is supplied independently by the offer and each probe call.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateChallenge {
    pub version: u16,
    pub scope: RouteScope,
    pub candidate: RouteVersion,
    pub offer_digest: Digest,
    pub rotation_id: RotationId,
    pub probe_nonce: Digest,
    pub staged_checkpoint: Digest,
    pub challenge: Digest,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateResponse {
    pub challenge: CandidateChallenge,
    pub publication_generation: u64,
}

/// Exact handover state for the currently enrolled recipient. Both records
/// still require the recipient's independently pinned authority verification.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverState {
    pub offer: SignedOffer,
    pub decision: Option<SignedDecision>,
    pub progress: HandoverProgress,
}

/// Informational only. The client must still validate its own pin and the
/// signed offer and decision before taking any route action.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverProgress {
    pub required: u16,
    pub staged: u16,
    pub committed: u16,
}

/// Exact post-commit acknowledgment carried by the enrolled recipient's
/// authenticated candidate connection. It is not a signature or route grant.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommittedAck {
    pub version: u16,
    pub scope: RouteScope,
    pub candidate: RouteVersion,
    pub rotation_id: RotationId,
    pub offer_digest: Digest,
    pub decision_digest: Digest,
    pub checkpoint: Digest,
}

impl CommittedAck {
    pub fn from_transition(
        offer: &RouteOffer,
        decision: &RouteDecision,
        anchor: Digest,
    ) -> Result<Self, ShapeError> {
        let offer_digest = offer.commitment()?;
        if !matches!(decision.kind, DecisionKind::Commit { .. })
            || offer_digest != decision.offer_digest
            || offer.rotation_id != decision.rotation_id
            || offer.candidate.generation != decision.candidate_generation
            || anchor == [0; 32]
        {
            return Err(ShapeError::Field);
        }
        let decision_digest = decision.commitment()?;
        let checkpoint = pin_checkpoint(
            anchor,
            decision_digest,
            decision_digest,
            offer.candidate.generation,
            None,
        );
        Ok(Self {
            version: VERSION,
            scope: offer.scope.clone(),
            candidate: offer.candidate.clone(),
            rotation_id: offer.rotation_id,
            offer_digest,
            decision_digest,
            checkpoint,
        })
    }

    pub fn from_wire(bytes: &[u8]) -> Result<Self, ShapeError> {
        let value: Self = decode(bytes)?;
        value.commitment()?;
        Ok(value)
    }

    pub fn commitment(&self) -> Result<Digest, ShapeError> {
        if self.version != VERSION {
            return Err(ShapeError::Version);
        }
        if self.rotation_id == [0; 16]
            || self.offer_digest == [0; 32]
            || self.decision_digest == [0; 32]
            || self.checkpoint == [0; 32]
        {
            return Err(ShapeError::Field);
        }
        let mut bytes = b"harw:onion-rollover:committed-ack:v1\0".to_vec();
        bytes.extend(VERSION.to_be_bytes());
        self.scope.append(&mut bytes)?;
        self.candidate.append(&mut bytes)?;
        bytes.extend(self.rotation_id);
        bytes.extend(self.offer_digest);
        bytes.extend(self.decision_digest);
        bytes.extend(self.checkpoint);
        Ok(digest(&bytes))
    }

    pub fn read_path(&self) -> Result<String, ShapeError> {
        let commitment = blake3::Hash::from_bytes(self.commitment()?);
        Ok(format!("{COMMITTED_PATH}?id={commitment}"))
    }
}

pub fn committed_receipt_id(query: &str) -> Option<Digest> {
    digest_parameter(query.strip_prefix("id=")?)
}

/// Read the state of one exact offer, including its retained decision.
pub fn handover_state_path(offer: Digest) -> String {
    format!("{STATE_PATH}?offer={}", blake3::Hash::from_bytes(offer))
}

pub fn handover_offer_id(query: &str) -> Option<Digest> {
    digest_parameter(query.strip_prefix("offer=")?)
}

/// Read the next signed transition after the recipient's retained lineage.
pub fn handover_lineage_path(lineage: Digest) -> String {
    format!("{STATE_PATH}?after={}", blake3::Hash::from_bytes(lineage))
}

pub fn handover_lineage(query: &str) -> Option<Digest> {
    digest_parameter(query.strip_prefix("after=")?)
}

fn digest_parameter(hex: &str) -> Option<Digest> {
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    blake3::Hash::from_hex(hex)
        .ok()
        .map(|value| *value.as_bytes())
}

impl HandoverState {
    pub fn from_wire(bytes: &[u8]) -> Result<Self, ShapeError> {
        if bytes.len() > MAX_ROLLOVER_STATE {
            return Err(ShapeError::Field);
        }
        let value: Self = serde_json::from_slice(bytes).map_err(|_| ShapeError::Field)?;
        if value.progress.required == 0
            || value.progress.staged > value.progress.required
            || value.progress.committed > value.progress.staged
            || (value.progress.committed > 0
                && !value.decision.as_ref().is_some_and(|decision| {
                    matches!(decision.decision.kind, DecisionKind::Commit { .. })
                }))
        {
            return Err(ShapeError::Field);
        }
        value.offer.offer.transcript()?;
        check_signature_length(&value.offer.signature)?;
        if let Some(decision) = &value.decision {
            decision.decision.transcript()?;
            check_signature_length(&decision.signature)?;
            if decision.decision.offer_digest != value.offer.offer.commitment()?
                || decision.decision.rotation_id != value.offer.offer.rotation_id
                || decision.decision.candidate_generation != value.offer.offer.candidate.generation
            {
                return Err(ShapeError::Field);
            }
        }
        Ok(value)
    }
}

impl RouteScope {
    fn append(&self, out: &mut Vec<u8>) -> Result<(), ShapeError> {
        for field in [
            &self.deployment,
            &self.service,
            &self.node,
            &self.tenant,
            &self.recipient_node,
            &self.authority_id,
        ] {
            append_text(out, field, 128)?;
        }
        if self.transport_fingerprint == [0; 32]
            || self.recipient_fingerprint == [0; 32]
            || self.node == self.recipient_node
            || self.transport_fingerprint == self.recipient_fingerprint
            || self.enrollment_revision == 0
            || self.policy_revision == 0
            || self.authority_version == 0
        {
            return Err(ShapeError::Field);
        }
        out.push(match self.plane {
            RolloverPlane::Client => 1,
            RolloverPlane::Internal => 2,
        });
        out.extend_from_slice(&self.transport_fingerprint);
        out.extend_from_slice(&self.recipient_fingerprint);
        append_u64(out, self.enrollment_revision);
        append_u64(out, self.policy_revision);
        out.extend_from_slice(&self.authority_version.to_be_bytes());
        Ok(())
    }

    pub fn commitment(&self) -> Result<Digest, ShapeError> {
        let mut bytes = b"harw:onion-rollover:scope:v1\0".to_vec();
        self.append(&mut bytes)?;
        Ok(digest(&bytes))
    }
}

impl RouteVersion {
    fn append(&self, out: &mut Vec<u8>) -> Result<(), ShapeError> {
        if self.generation == 0 {
            return Err(ShapeError::Generation);
        }
        append_u64(out, self.generation);
        append_text(out, &self.locator, 68)
    }

    /// A separately reviewed Client recipient can join after one or more
    /// signed Aborts. Preserve the active route and bind the independently
    /// reviewed reservation floor. Ordinary enrollments retain their v1 root.
    pub fn anchor_at_floor(
        &self,
        scope: &RouteScope,
        authority_key_digest: Digest,
        high_water: u64,
    ) -> Result<Digest, ShapeError> {
        let anchor = self.anchor(scope, authority_key_digest)?;
        if high_water == self.generation {
            return Ok(anchor);
        }
        if high_water < self.generation
            || scope.plane != RolloverPlane::Client
            || scope.service != crate::channel::CLIENT_ONION_SERVICE
        {
            return Err(ShapeError::Generation);
        }
        let mut bytes = b"harw:onion-rollover:client-anchor-floor:v1\0".to_vec();
        bytes.extend(anchor);
        append_u64(&mut bytes, high_water);
        Ok(digest(&bytes))
    }

    /// Commitment for the exact route record provisioned at trusted enrollment.
    pub fn anchor(
        &self,
        scope: &RouteScope,
        authority_key_digest: Digest,
    ) -> Result<Digest, ShapeError> {
        if authority_key_digest == [0; 32] {
            return Err(ShapeError::Field);
        }
        let mut bytes = b"harw:onion-rollover:anchor:v1\0".to_vec();
        scope.append(&mut bytes)?;
        self.append(&mut bytes)?;
        bytes.extend_from_slice(&authority_key_digest);
        Ok(digest(&bytes))
    }
}

impl RouteOffer {
    /// A fixed field order, bounded length prefixes and big-endian integers.
    /// Locator checksum/canonical spelling is verified by the Onion adapter.
    pub fn transcript(&self) -> Result<Vec<u8>, ShapeError> {
        if self.version != VERSION {
            return Err(ShapeError::Version);
        }
        if self.prior_high_water < self.prior.generation
            || !next_reservation(self.prior_high_water, self.candidate.generation)
        {
            return Err(ShapeError::Generation);
        }
        if self.prior_record == [0; 32]
            || self.prior_lineage == [0; 32]
            || self.probe_nonce == [0; 32]
            || self.rotation_id == [0; 16]
        {
            return Err(ShapeError::Field);
        }
        if self.not_before_ms == 0
            || !self
                .expires_at_ms
                .checked_sub(self.not_before_ms)
                .is_some_and(|duration| (1..=MAX_OFFER_LIFETIME_MS).contains(&duration))
        {
            return Err(ShapeError::Lifetime);
        }
        let mut out = b"harw:onion-rollover:offer:v1\0".to_vec();
        out.extend_from_slice(&VERSION.to_be_bytes());
        self.scope.append(&mut out)?;
        self.prior.append(&mut out)?;
        out.extend_from_slice(&self.prior_record);
        out.extend_from_slice(&self.prior_lineage);
        append_u64(&mut out, self.prior_high_water);
        self.candidate.append(&mut out)?;
        out.extend_from_slice(&self.rotation_id);
        out.extend_from_slice(&self.probe_nonce);
        append_u64(&mut out, self.not_before_ms);
        append_u64(&mut out, self.expires_at_ms);
        Ok(out)
    }

    pub fn commitment(&self) -> Result<Digest, ShapeError> {
        Ok(digest(&self.transcript()?))
    }

    pub fn is_live(&self, now: u64) -> bool {
        live_window(self.not_before_ms, self.expires_at_ms, now)
    }

    /// Commitment of the exact recipient's durable staged state.
    pub fn staged_checkpoint(&self, anchor: Digest) -> Result<Digest, ShapeError> {
        Ok(pin_checkpoint(
            anchor,
            self.prior_record,
            self.prior_lineage,
            self.candidate.generation,
            Some(self.commitment()?),
        ))
    }
}

impl RouteDecision {
    pub fn transcript(&self) -> Result<Vec<u8>, ShapeError> {
        if self.version != VERSION {
            return Err(ShapeError::Version);
        }
        if self.offer_digest == [0; 32]
            || self.rotation_id == [0; 16]
            || self.candidate_generation == 0
            || self.decision_epoch == 0
            || self.decided_at_ms == 0
        {
            return Err(ShapeError::Field);
        }
        let mut out = match self.kind {
            DecisionKind::Commit { .. } => b"harw:onion-rollover:commit:v1\0".to_vec(),
            DecisionKind::Abort => b"harw:onion-rollover:abort:v1\0".to_vec(),
        };
        out.extend_from_slice(&VERSION.to_be_bytes());
        out.extend_from_slice(&self.offer_digest);
        out.extend_from_slice(&self.rotation_id);
        append_u64(&mut out, self.candidate_generation);
        append_u64(&mut out, self.decided_at_ms);
        append_u64(&mut out, self.decision_epoch);
        if let DecisionKind::Commit { drain_until_ms } = self.kind {
            if !drain_until_ms
                .checked_sub(self.decided_at_ms)
                .is_some_and(|duration| duration <= MAX_OFFER_LIFETIME_MS)
            {
                return Err(ShapeError::Lifetime);
            }
            append_u64(&mut out, drain_until_ms);
        }
        Ok(out)
    }

    pub fn commitment(&self) -> Result<Digest, ShapeError> {
        Ok(digest(&self.transcript()?))
    }
}

impl SignedOffer {
    pub fn from_wire(bytes: &[u8]) -> Result<Self, ShapeError> {
        let value: Self = decode(bytes)?;
        value.offer.transcript()?;
        check_signature_length(&value.signature)?;
        Ok(value)
    }
}

impl SignedDecision {
    pub fn from_wire(bytes: &[u8]) -> Result<Self, ShapeError> {
        let value: Self = decode(bytes)?;
        value.decision.transcript()?;
        check_signature_length(&value.signature)?;
        Ok(value)
    }
}

impl CandidateChallenge {
    pub fn from_wire(bytes: &[u8]) -> Result<Self, ShapeError> {
        let value: Self = decode(bytes)?;
        value.validate()?;
        Ok(value)
    }

    fn validate(&self) -> Result<(), ShapeError> {
        if self.version != VERSION {
            return Err(ShapeError::Version);
        }
        if self.offer_digest == [0; 32]
            || self.rotation_id == [0; 16]
            || self.probe_nonce == [0; 32]
            || self.staged_checkpoint == [0; 32]
            || self.challenge == [0; 32]
        {
            return Err(ShapeError::Field);
        }
        let mut shape = Vec::new();
        self.scope.append(&mut shape)?;
        self.candidate.append(&mut shape)
    }
}

impl CandidateResponse {
    /// Validate the complete response from the authenticated candidate.
    pub fn verify_wire(bytes: &[u8], expected: &CandidateChallenge) -> Result<(), ShapeError> {
        expected.validate()?;
        let value: Self = decode(bytes)?;
        if value.challenge != *expected || value.publication_generation == 0 {
            return Err(ShapeError::Field);
        }
        Ok(())
    }
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, ShapeError> {
    if bytes.len() > MAX_ROLLOVER_MESSAGE {
        return Err(ShapeError::Field);
    }
    serde_json::from_slice(bytes).map_err(|_| ShapeError::Field)
}

fn check_signature_length(signature: &[u8]) -> Result<(), ShapeError> {
    if signature.len() != ML_DSA_87_SIGNATURE_BYTES {
        return Err(ShapeError::Field);
    }
    Ok(())
}

pub fn digest(bytes: &[u8]) -> Digest {
    *blake3::hash(bytes).as_bytes()
}

pub fn pin_checkpoint(
    anchor: Digest,
    record: Digest,
    lineage: Digest,
    high_water: u64,
    pending: Option<Digest>,
) -> Digest {
    let mut bytes = b"harw:onion-rollover:checkpoint:v1\0".to_vec();
    bytes.extend(anchor);
    bytes.extend(record);
    bytes.extend(lineage);
    bytes.extend(high_water.to_be_bytes());
    bytes.extend(pending.unwrap_or([0; 32]));
    digest(&bytes)
}

fn next_reservation(high_water: u64, candidate: u64) -> bool {
    high_water.checked_add(1) == Some(candidate)
}
fn live_window(not_before: u64, expires: u64, now: u64) -> bool {
    not_before <= now && now < expires
}
fn append_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_be_bytes());
}
fn append_text(out: &mut Vec<u8>, value: &str, max: usize) -> Result<(), ShapeError> {
    if value.is_empty() || value.len() > max || value.bytes().any(|byte| !byte.is_ascii_graphic()) {
        return Err(ShapeError::Field);
    }
    let bound = u16::try_from(value.len()).map_err(|_| ShapeError::Field)?;
    out.extend_from_slice(&bound.to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

#[cfg(test)]
mod tests;
