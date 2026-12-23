//! Canonical v1 Onion locator rollover records. Deserialization is untrusted
//! data. Role authority, stored generation and pinned publication are checked
//! by the caller before any transition can affect a route.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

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
/// Read-only signed recovery history of one enrolled recipient.
pub const RECOVERY_PATH: &str = "/v1/onion-rollover/recovery";
pub const MAX_RECOVERY_BYTES: usize = 2 * 1024 * 1024;
/// A full frame has 844 characters and fits QR version 16 at level L (854).
pub const RECOVERY_CHUNK_BYTES: usize = 512;
pub const MAX_RECOVERY_FRAMES: usize = MAX_RECOVERY_BYTES / RECOVERY_CHUNK_BYTES;
const RECOVERY_FRAME_MARK: &str = "HARW:ONION-RECOVERY:";
const RECOVERY_FRAME_VERSION: &str = "1";
/// Digest, index and total before each chunk.
const RECOVERY_FRAME_HEADER: usize = 32 + 2 + 2;
const MAX_RECOVERY_FRAME_TEXT: usize = 844;
/// RFC 9285, which is also the alphanumeric QR alphabet.
const BASE45: &[u8; 45] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:";
/// Announced by a client that can follow a signed rotation. It is an
/// observation only and grants nothing.
pub const ROTATION_FEATURE: &str = "onion_rotation_v1";
/// The Fleet Hub is its own logical service. Its address key never signs for
/// a Client or another Internal service.
pub const FLEET_HUB_SERVICE: &str = "fleet-hub";
/// Signed address changes pushed by the Fleet Hub to its enrolled peers. The
/// body limit is [`MAX_ROLLOVER_STATE`], because a decision carries its offer.
pub const HUB_ADDRESS_PATH: &str = "/v1/fleet/service/address";
const FLEET_HUB_AUTHORITY: &str = "harw-locator-v1-fleet-hub-";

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

/// Local times at which the controller last saw one enrolled recipient. Never
/// serialized, and never an input to an admission or cutover decision.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecipientObservation {
    /// First session since the controller started.
    pub session_since_ms: Option<u64>,
    /// Latest session.
    pub session_at_ms: Option<u64>,
    /// Latest authenticated rotation exchange.
    pub control_at_ms: Option<u64>,
    /// Whether a hello carried [`ROTATION_FEATURE`]. `None` means that no
    /// hello was ever inspected.
    pub announced: Option<bool>,
}

/// Local projection of one required recipient for one generation.
#[derive(Clone, PartialEq, Eq)]
pub struct RecipientProgress {
    pub scope: RouteScope,
    pub staged: bool,
    pub committed: bool,
    pub observed: RecipientObservation,
}

impl RecipientObservation {
    pub fn last_seen_ms(&self) -> Option<u64> {
        self.session_at_ms.max(self.control_at_ms)
    }

    /// Released clients poll the signed state without announcing the feature,
    /// so a rotation exchange counts as well. `None` is unknown and must not
    /// be reported as incompatible.
    pub fn rotation_capable(&self, now: u64, fresh_ms: u64) -> Option<bool> {
        let old = |at: u64| now > at.saturating_add(fresh_ms);
        if self.announced == Some(true) {
            return Some(true);
        }
        if let Some(control) = self.control_at_ms {
            // Later sessions without any exchange mean an older client.
            let downgraded = self
                .session_at_ms
                .is_some_and(|at| at > control.saturating_add(fresh_ms) && old(at));
            return Some(!downgraded);
        }
        if self.announced == Some(false) || self.session_since_ms.is_some_and(old) {
            return Some(false);
        }
        None
    }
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

/// Read the signed recovery history of one exact recipient scope.
pub fn recovery_path(scope: Digest) -> String {
    format!("{RECOVERY_PATH}?scope={}", blake3::Hash::from_bytes(scope))
}

pub fn recovery_scope(query: &str) -> Option<Digest> {
    digest_parameter(query.strip_prefix("scope=")?)
}

/// Split one recovery bundle into numbered texts for a QR sequence. The
/// digest in every frame only proves that a scan is complete. It is no
/// signature, and the bundle keeps its own signed checks.
///
/// # Errors
/// Refuses an empty or oversized bundle.
pub fn recovery_frames(bundle: &[u8]) -> Result<Vec<String>, ShapeError> {
    if bundle.is_empty() || bundle.len() > MAX_RECOVERY_BYTES {
        return Err(ShapeError::Field);
    }
    let series = digest(bundle);
    let total = u16::try_from(bundle.len().div_ceil(RECOVERY_CHUNK_BYTES))
        .map_err(|_| ShapeError::Field)?;
    (0..total)
        .zip(bundle.chunks(RECOVERY_CHUNK_BYTES))
        .map(|(index, chunk)| {
            let mut frame = Vec::with_capacity(RECOVERY_FRAME_HEADER + chunk.len());
            frame.extend(series);
            frame.extend(index.to_be_bytes());
            frame.extend(total.to_be_bytes());
            frame.extend(chunk);
            Ok(format!(
                "{RECOVERY_FRAME_MARK}{RECOVERY_FRAME_VERSION}:{}",
                base45_text(&frame)
            ))
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveryProgress {
    pub received: u16,
    pub total: u16,
}

struct RecoveryFrame {
    series: Digest,
    index: u16,
    total: u16,
    chunk: Vec<u8>,
}

impl RecoveryFrame {
    fn parse(text: &str) -> Result<Self, ShapeError> {
        let rest = text
            .strip_prefix(RECOVERY_FRAME_MARK)
            .ok_or(ShapeError::Field)?;
        let (version, body) = rest.split_once(':').ok_or(ShapeError::Field)?;
        if version != RECOVERY_FRAME_VERSION {
            let numbered = !version.is_empty() && version.bytes().all(|byte| byte.is_ascii_digit());
            return Err(if numbered {
                ShapeError::Version
            } else {
                ShapeError::Field
            });
        }
        if text.len() > MAX_RECOVERY_FRAME_TEXT {
            return Err(ShapeError::Field);
        }
        let bytes = base45_bytes(body).ok_or(ShapeError::Field)?;
        let (series, rest) = bytes.split_first_chunk::<32>().ok_or(ShapeError::Field)?;
        let (index, rest) = rest.split_first_chunk::<2>().ok_or(ShapeError::Field)?;
        let (total, chunk) = rest.split_first_chunk::<2>().ok_or(ShapeError::Field)?;
        let (index, total) = (u16::from_be_bytes(*index), u16::from_be_bytes(*total));
        let last = index.checked_add(1) == Some(total);
        if usize::from(total) > MAX_RECOVERY_FRAMES
            || index >= total
            || chunk.is_empty()
            || chunk.len() > RECOVERY_CHUNK_BYTES
            || (!last && chunk.len() != RECOVERY_CHUNK_BYTES)
        {
            return Err(ShapeError::Field);
        }
        Ok(Self {
            series: *series,
            index,
            total,
            chunk: chunk.to_vec(),
        })
    }
}

/// Collect the frames of one bundle in any order. The first valid frame
/// selects the bundle. Nothing here is trusted: a complete result must still
/// pass the signature, scope and lineage checks of the enrolled recipient.
#[derive(Default)]
pub struct RecoveryFrames {
    series: Option<(Digest, u16)>,
    // Sparse, so a claimed total reserves no memory.
    chunks: BTreeMap<u16, Vec<u8>>,
}

impl RecoveryFrames {
    /// Add one scanned text. An identical repetition changes nothing.
    ///
    /// # Errors
    /// Refuses malformed, foreign and contradictory frames and keeps the
    /// frames collected so far.
    pub fn add(&mut self, text: &str) -> Result<RecoveryProgress, ShapeError> {
        let frame = RecoveryFrame::parse(text)?;
        let series = (frame.series, frame.total);
        if self.series.is_some_and(|known| known != series) {
            return Err(ShapeError::Field);
        }
        match self.chunks.entry(frame.index) {
            Entry::Vacant(slot) => {
                slot.insert(frame.chunk);
            }
            Entry::Occupied(known) if *known.get() != frame.chunk => {
                return Err(ShapeError::Field);
            }
            Entry::Occupied(_) => {}
        }
        self.series = Some(series);
        Ok(RecoveryProgress {
            received: u16::try_from(self.chunks.len()).map_err(|_| ShapeError::Field)?,
            total: frame.total,
        })
    }

    /// The complete, still untrusted bundle, or `None` while frames are missing.
    ///
    /// # Errors
    /// The frames do not add up to the announced bundle.
    pub fn finish(&self) -> Result<Option<Vec<u8>>, ShapeError> {
        let Some((series, total)) = self.series else {
            return Ok(None);
        };
        if self.chunks.len() < usize::from(total) {
            return Ok(None);
        }
        let bundle: Vec<u8> = self.chunks.values().flatten().copied().collect();
        if digest(&bundle) != series {
            return Err(ShapeError::Field);
        }
        Ok(Some(bundle))
    }
}

fn base45_text(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(2) * 3);
    let mut push = |value: usize| out.push(char::from(BASE45[value % 45]));
    let mut pairs = bytes.chunks_exact(2);
    for pair in &mut pairs {
        let value = usize::from(pair[0]) * 256 + usize::from(pair[1]);
        push(value);
        push(value / 45);
        push(value / 2025);
    }
    if let [last] = pairs.remainder() {
        let value = usize::from(*last);
        push(value);
        push(value / 45);
    }
    out
}

/// Accepts only the canonical spelling of [`base45_text`].
fn base45_bytes(text: &str) -> Option<Vec<u8>> {
    let digit = |byte: u8| {
        let value = BASE45.iter().position(|known| *known == byte)?;
        u32::try_from(value).ok()
    };
    let mut out = Vec::with_capacity(text.len().div_ceil(3) * 2);
    let mut triples = text.as_bytes().chunks_exact(3);
    for triple in &mut triples {
        let value = digit(triple[0])? + digit(triple[1])? * 45 + digit(triple[2])? * 2025;
        out.extend(u16::try_from(value).ok()?.to_be_bytes());
    }
    match triples.remainder() {
        [] => {}
        [low, high] => out.push(u8::try_from(digit(*low)? + digit(*high)? * 45).ok()?),
        _ => return None,
    }
    Some(out)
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

    /// A separately reviewed recipient can join after one or more signed
    /// Aborts. Preserve the active route and bind the reservation floor, with
    /// a separate domain for each plane. The floor is reviewed independently
    /// and never taken from the peer or from an offer. Ordinary enrollments
    /// retain their v1 root.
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
        if high_water < self.generation {
            return Err(ShapeError::Generation);
        }
        let client_service = scope.service == crate::channel::CLIENT_ONION_SERVICE;
        let domain: &[u8] = match scope.plane {
            RolloverPlane::Client if client_service => {
                b"harw:onion-rollover:client-anchor-floor:v1\0"
            }
            RolloverPlane::Internal if !client_service => {
                b"harw:onion-rollover:internal-anchor-floor:v1\0"
            }
            _ => return Err(ShapeError::Generation),
        };
        let mut bytes = domain.to_vec();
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

/// Name of the locator authority behind one Fleet Hub address key.
pub fn fleet_hub_authority_id(public_key: &[u8]) -> String {
    format!(
        "{FLEET_HUB_AUTHORITY}{}",
        blake3::Hash::from_bytes(digest(public_key))
    )
}

/// The one signing scope of a Fleet Hub address. All peers of the Fleet share
/// it, so the recipient fields name the Fleet and never a single peer.
///
/// # Errors
/// Refuses fields outside the ordinary route scope limits.
pub fn fleet_hub_scope(
    fleet: &str,
    node: &str,
    fingerprint: Digest,
    authority_id: &str,
    authority_version: u32,
) -> Result<RouteScope, ShapeError> {
    let bound = |domain: &[u8]| digest(&[domain, fleet.as_bytes()].concat());
    let recipients = format!(
        "fleet-{}",
        blake3::Hash::from_bytes(bound(b"harw:onion-rollover:fleet-recipients:v1\0"))
    );
    let scope = RouteScope {
        deployment: recipients.clone(),
        service: FLEET_HUB_SERVICE.into(),
        plane: RolloverPlane::Internal,
        node: node.into(),
        transport_fingerprint: fingerprint,
        tenant: recipients.clone(),
        recipient_node: recipients,
        recipient_fingerprint: bound(b"harw:onion-rollover:fleet-recipients-pin:v1\0"),
        enrollment_revision: 1,
        policy_revision: 1,
        authority_id: authority_id.into(),
        authority_version,
    };
    scope.commitment()?;
    Ok(scope)
}

/// One step of a Fleet Hub address change on the mutually authenticated Fleet
/// channel. The peer still verifies every signature with its own pinned key.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HubAddressRequest {
    /// Read the peer's durable state without changing it.
    State,
    Offer {
        offer: SignedOffer,
    },
    /// `superseded` marks a commit that a later commit of the same chain
    /// replaced. Its address may no longer exist and is never dialled.
    Decision {
        offer: SignedOffer,
        decision: SignedDecision,
        superseded: bool,
    },
}

/// The peer's durable state. `staged_checkpoint` is present only after the
/// peer reached the pending candidate itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubAddressReply {
    pub lineage: Digest,
    pub active_generation: u64,
    pub high_water: u64,
    pub staged_checkpoint: Option<Digest>,
}

impl HubAddressRequest {
    /// Shape and scope only. This proves no signature and grants nothing.
    ///
    /// # Errors
    /// Refuses a foreign service or plane and a decision for another offer.
    pub fn validate(&self) -> Result<(), ShapeError> {
        let (offer, decision) = match self {
            Self::State => return Ok(()),
            Self::Offer { offer } => (offer, None),
            Self::Decision {
                offer,
                decision,
                superseded,
            } => {
                if *superseded && !matches!(decision.decision.kind, DecisionKind::Commit { .. }) {
                    return Err(ShapeError::Field);
                }
                (offer, Some(decision))
            }
        };
        let digest = offer.offer.commitment()?;
        check_signature_length(&offer.signature)?;
        if offer.offer.scope.service != FLEET_HUB_SERVICE
            || offer.offer.scope.plane != RolloverPlane::Internal
        {
            return Err(ShapeError::Field);
        }
        if let Some(decision) = decision {
            decision.decision.transcript()?;
            check_signature_length(&decision.signature)?;
            if decision.decision.offer_digest != digest
                || decision.decision.rotation_id != offer.offer.rotation_id
                || decision.decision.candidate_generation != offer.offer.candidate.generation
            {
                return Err(ShapeError::Field);
            }
        }
        Ok(())
    }
}

impl HubAddressReply {
    /// # Errors
    /// Refuses an impossible generation or an empty commitment.
    pub fn validate(&self) -> Result<(), ShapeError> {
        if self.active_generation == 0 || self.high_water < self.active_generation {
            return Err(ShapeError::Generation);
        }
        if self.lineage == [0; 32] || self.staged_checkpoint == Some([0; 32]) {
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
mod observation_tests {
    use super::RecipientObservation;

    const FRESH: u64 = 100;

    #[test]
    fn an_exchange_or_announcement_proves_the_capability() {
        let mut seen = RecipientObservation {
            session_since_ms: Some(1_000),
            session_at_ms: Some(1_000),
            ..Default::default()
        };
        // Its first poll may still be outstanding.
        assert_eq!(seen.rotation_capable(1_100, FRESH), None);
        assert_eq!(seen.rotation_capable(1_101, FRESH), Some(false));
        seen.control_at_ms = Some(1_050);
        assert_eq!(seen.rotation_capable(9_000, FRESH), Some(true));
        seen.session_at_ms = Some(1_151);
        assert_eq!(seen.rotation_capable(1_251, FRESH), Some(true));
        assert_eq!(seen.rotation_capable(1_252, FRESH), Some(false));
        seen.announced = Some(true);
        assert_eq!(seen.rotation_capable(1_252, FRESH), Some(true));
    }

    #[test]
    fn unknown_is_neither_incompatible_nor_zero() {
        let mut seen = RecipientObservation::default();
        assert_eq!(seen.last_seen_ms(), None);
        assert_eq!(seen.rotation_capable(u64::MAX, FRESH), None);
        seen.announced = Some(false);
        assert_eq!(seen.rotation_capable(1, FRESH), Some(false));
        seen.control_at_ms = Some(5);
        assert_eq!(seen.last_seen_ms(), Some(5));
        assert_eq!(seen.rotation_capable(6, FRESH), Some(true));
        seen.session_at_ms = Some(u64::MAX);
        assert_eq!(seen.last_seen_ms(), Some(u64::MAX));
        assert_eq!(seen.rotation_capable(u64::MAX, FRESH), Some(true));
    }
}

#[cfg(test)]
mod recovery_frame_tests {
    use super::*;

    fn bundle(length: usize) -> Vec<u8> {
        (0_u8..=250).cycle().take(length).collect()
    }

    fn frame(series: Digest, index: u16, total: u16, chunk: &[u8]) -> String {
        let mut bytes = series.to_vec();
        bytes.extend(index.to_be_bytes());
        bytes.extend(total.to_be_bytes());
        bytes.extend(chunk);
        format!("HARW:ONION-RECOVERY:1:{}", base45_text(&bytes))
    }

    #[test]
    fn frames_restore_the_bundle_in_any_order_and_with_repetitions() -> Result<(), ShapeError> {
        for length in [1, 512, 513, 40_000] {
            let bundle = bundle(length);
            let frames = recovery_frames(&bundle)?;
            let total = u16::try_from(length.div_ceil(512)).map_err(|_| ShapeError::Field)?;
            assert_eq!(frames.len(), usize::from(total));
            let mut scan = RecoveryFrames::default();
            assert_eq!(scan.finish()?, None);
            for (received, text) in (1..=total).zip(frames.iter().rev()) {
                assert!(text.len() <= MAX_RECOVERY_FRAME_TEXT);
                assert!(text.bytes().all(|byte| BASE45.contains(&byte)));
                assert_eq!(scan.finish()?, None);
                for _ in 0..2 {
                    assert_eq!(scan.add(text)?, RecoveryProgress { received, total });
                }
            }
            assert_eq!(scan.finish()?, Some(bundle));
        }
        assert_eq!(
            recovery_frames(&bundle(513))?.first().map(String::len),
            Some(MAX_RECOVERY_FRAME_TEXT)
        );
        Ok(())
    }

    #[test]
    fn only_a_nonempty_bundle_within_the_limit_is_split() -> Result<(), ShapeError> {
        assert_eq!(MAX_RECOVERY_FRAMES, 4096);
        assert_eq!(
            RECOVERY_FRAME_HEADER + RECOVERY_CHUNK_BYTES,
            MAX_RECOVERY_FRAME_TEXT.saturating_sub(22) / 3 * 2
        );
        assert_eq!(recovery_frames(&[]), Err(ShapeError::Field));
        let mut limit = vec![7; MAX_RECOVERY_BYTES];
        assert_eq!(recovery_frames(&limit)?.len(), MAX_RECOVERY_FRAMES);
        limit.push(7);
        assert_eq!(recovery_frames(&limit), Err(ShapeError::Field));
        Ok(())
    }

    #[test]
    fn a_foreign_or_contradictory_frame_keeps_the_collected_ones() -> Result<(), ShapeError> {
        let first = bundle(1_000);
        let frames = recovery_frames(&first)?;
        let [one, two] = frames.as_slice() else {
            return Err(ShapeError::Field);
        };
        let mut scan = RecoveryFrames::default();
        scan.add(one)?;
        let series = digest(&first);
        for foreign in [
            recovery_frames(&bundle(1_001))?.swap_remove(1),
            frame(series, 1, 3, &[1; 512]),
            frame(series, 0, 2, &[9; 512]),
        ] {
            assert_eq!(scan.add(&foreign), Err(ShapeError::Field));
            assert_eq!(scan.finish()?, None);
        }
        assert_eq!(
            scan.add(two)?,
            RecoveryProgress {
                received: 2,
                total: 2
            }
        );
        assert_eq!(scan.finish()?, Some(first));

        // The header is self-consistent, only the content is not.
        let mut altered = RecoveryFrames::default();
        altered.add(one)?;
        altered.add(&frame(series, 1, 2, &[9; 488]))?;
        assert_eq!(altered.finish(), Err(ShapeError::Field));
        Ok(())
    }

    #[test]
    fn malformed_frames_are_refused() {
        let series = [1; 32];
        let mut scan = RecoveryFrames::default();
        for text in [
            frame(series, 0, 0, &[1]),
            frame(series, 2, 2, &[1]),
            frame(series, 0, 4097, &[1; 512]),
            frame(series, 0, 2, &[1; 511]),
            frame(series, 0, 1, &[]),
            frame(series, 0, 1, &[1; 513]),
            "HARW:ONION-RECOVERY:1:".into(),
            "HARW:ONION-RECOVERY:".into(),
            "HARW:STATUS-HUB:1:00".into(),
            frame(series, 0, 1, &[1]).to_ascii_lowercase(),
            // One digit too many, then values above one and two bytes.
            format!("{}0", frame(series, 0, 1, &[1, 2])),
            format!("{}::", frame(series, 0, 1, &[1, 2])),
            format!("{}:::", frame(series, 0, 1, &[1, 2])),
        ] {
            assert_eq!(scan.add(&text), Err(ShapeError::Field), "{text}");
        }
        let newer = frame(series, 0, 1, &[1]).replacen(":1:", ":2:", 1);
        assert_eq!(scan.add(&newer), Err(ShapeError::Version));
        assert_eq!(scan.finish(), Ok(None));
    }

    #[test]
    fn a_recovery_request_names_one_canonical_scope() {
        let path = recovery_path([0xab; 32]);
        let Some(query) = path.strip_prefix("/v1/onion-rollover/recovery?") else {
            panic!("unexpected recovery path");
        };
        assert_eq!(recovery_scope(query), Some([0xab; 32]));
        for refused in [
            query.to_uppercase(),
            format!("scope={}", "AB".repeat(32)),
            query[..query.len() - 1].to_owned(),
            format!("{query}&x=1"),
            query.replace("scope=", "id="),
        ] {
            assert_eq!(recovery_scope(&refused), None);
        }
    }
}
#[cfg(test)]
mod tests;
