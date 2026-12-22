//! Select only the installed independent service and its signed publication.
use super::*;
use crate::onion_identity::sealed::{self, Authority};
use crate::onion_rollover::{
    backup::{INVALID, Inventory, Storage},
    recipients::Participant,
};
use harw_node_transport::{AuthHubNodeSigner, node_key_fingerprint};

#[cfg(test)]
#[path = "internal/tests.rs"]
mod tests;

/// Both files are written by `recipients`. A different name here can only make
/// the backup refuse, never leave a required peer out.
const ROSTER: &str = "required-internal-recipients-v1.json";
const DECISION: &str = "required-decision-v1.pending";
const MAX_ROSTER: usize = 128 * 1024;
const MAX_REQUIRED: usize = 3;

/// One enrolled peer exactly as the retained roster records it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Retained {
    pub(super) scope: RouteScope,
    recipient_public_key_hex: String,
    authority_public_key_hex: String,
    authority_directory: PathBuf,
    pub(super) journal_directory: PathBuf,
    recovery_directory: PathBuf,
    genesis: RouteVersion,
    joined_record: Digest,
    pub(super) genesis_high_water: u64,
    joined_lineage: Digest,
    retained_checkpoint: Digest,
    #[serde(default)]
    provision: bool,
    #[serde(default)]
    reconcile: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Roster {
    version: u16,
    anchor: Digest,
    required: Vec<Retained>,
}

/// The configured roles. The strict controller parse has already run.
#[derive(Deserialize)]
struct Roles {
    #[serde(default)]
    recipients: Vec<Configured>,
}

#[derive(Deserialize)]
struct Configured {
    scope: RouteScope,
    recipient_public_key_hex: String,
    authority_public_key_hex: String,
    authority_directory: PathBuf,
    journal_directory: PathBuf,
    exchange_directory: PathBuf,
    #[serde(default)]
    retained_checkpoint: Option<Digest>,
    #[serde(default)]
    provision: bool,
    #[serde(default)]
    reconcile: bool,
}

/// The part of the independent probe settings that names the required peers.
#[derive(Deserialize)]
struct Probe {
    peers: Vec<Pinned>,
    rollover_probe_policy: ProbePolicy,
}

#[derive(Deserialize)]
struct Pinned {
    node: NodeId,
    public_key_hex: String,
}

impl Retained {
    fn of(participant: &Participant) -> Result<Self> {
        serde_json::to_value(participant)
            .and_then(serde_json::from_value)
            .map_err(|_| INVALID)
    }

    fn participant(&self) -> Result<Participant> {
        serde_json::to_value(self)
            .and_then(serde_json::from_value)
            .map_err(|_| INVALID)
    }

    /// Only the floor and the choices of one start may differ from the roster.
    fn is_enrolled_as(&self, entry: &Self) -> bool {
        let mut own = self.clone();
        own.retained_checkpoint = entry.retained_checkpoint;
        own.provision = entry.provision;
        own.reconcile = entry.reconcile;
        own == *entry
    }
}

/// The retained roster of this primary, or `None` for a single recipient.
pub(super) fn roster(
    directory: &PrivateDirectory,
    anchor: Digest,
) -> Result<Option<Vec<Retained>>> {
    directory.still_owned()?;
    let bytes = sealed::read(&directory.dir, ROSTER, MAX_ROSTER).map_err(|_| INVALID)?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let roster: Roster = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if roster.version != VERSION
        || roster.anchor != anchor
        || !(1..=MAX_REQUIRED).contains(&roster.required.len())
    {
        return Err(INVALID);
    }
    Ok(Some(roster.required))
}

/// Every additional required peer, only if the controller settings, the
/// independent peer policy and the retained roster name the same ones in the
/// same order. This opens no journal and no signer.
pub(in crate::onion_rollover) fn required(
    settings: &[u8],
    probe: &[u8],
    journal: &Path,
    primary: &RouteScope,
    anchor: Digest,
) -> Result<Vec<Participant>> {
    let roles: Roles = serde_json::from_slice(settings).map_err(|_| INVALID)?;
    let probe: Probe = std::str::from_utf8(probe)
        .ok()
        .and_then(|text| toml::from_str(text).ok())
        .ok_or(INVALID)?;
    let policy = &probe.rollover_probe_policy;
    let known = roster(&PrivateDirectory::open(journal)?, anchor)?;
    if !policy.has_additional() && roles.recipients.is_empty() {
        return if known.is_none() {
            Ok(Vec::new())
        } else {
            Err(INVALID)
        };
    }
    let known = known.ok_or(INVALID)?;
    let expected = policy.additional();
    if roles.recipients.len() != expected.len() || known.len() != expected.len() {
        return Err(INVALID);
    }
    let fingerprint = |key: &str| {
        crate::session_listener::decode_hex(key).and_then(|key| node_key_fingerprint(&key))
    };
    let mut required = Vec::new();
    for ((peer, role), mut entry) in expected.iter().zip(roles.recipients).zip(known) {
        let scope = &role.scope;
        let mut pins = probe.peers.iter().filter(|pin| pin.node == peer.recipient);
        let (Some(pin), None) = (pins.next(), pins.next()) else {
            return Err(INVALID);
        };
        if role.provision
            || role.reconcile
            || scope.recipient_node != peer.recipient.as_str()
            || scope.enrollment_revision != peer.enrollment_revision.get()
            || scope.policy_revision != peer.policy_revision.get()
            || scope.plane != RolloverPlane::Internal
            || scope.deployment != primary.deployment
            || scope.service != primary.service
            || scope.node != primary.node
            || scope.tenant != primary.tenant
            || scope.transport_fingerprint != primary.transport_fingerprint
            || fingerprint(&pin.public_key_hex) != Some(scope.recipient_fingerprint)
            || fingerprint(&role.recipient_public_key_hex) != Some(scope.recipient_fingerprint)
            || entry.scope != *scope
            || entry.recipient_public_key_hex != role.recipient_public_key_hex
            || entry.authority_public_key_hex != role.authority_public_key_hex
            || entry.authority_directory != role.authority_directory
            || entry.journal_directory != role.journal_directory
            || entry.recovery_directory != role.exchange_directory
        {
            return Err(INVALID);
        }
        entry.retained_checkpoint = role.retained_checkpoint.ok_or(INVALID)?;
        entry.provision = false;
        entry.reconcile = false;
        required.push(entry.participant()?);
    }
    Ok(required)
}

/// Whether the roster still names exactly these peers and no decision of the
/// whole group is open. Only a controller start may settle such a decision.
pub(in crate::onion_rollover) fn verify_enrollment(
    directory: &PrivateDirectory,
    anchor: Digest,
    recipients: &[Participant],
) -> Result<()> {
    if directory.file(DECISION)?.is_some() {
        return Err(INVALID);
    }
    let known = roster(directory, anchor)?.unwrap_or_default();
    if known.len() != recipients.len() {
        return Err(INVALID);
    }
    for (participant, entry) in recipients.iter().zip(&known) {
        if !Retained::of(participant)?.is_enrolled_as(entry) {
            return Err(INVALID);
        }
    }
    Ok(())
}

pub(in crate::onion_rollover) fn inventory(
    bytes: &[u8],
    config: &harw_config::ResolvedConfig,
    probe: &[u8],
) -> Result<Inventory> {
    let settings: Config = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    let scope = settings.scope;
    let (marker, genesis, nickname) =
        crate::session_listener::managed_backup_probe(probe, &scope).ok_or(INVALID)?;
    let node = NodeId::try_from_str(&scope.node).map_err(|_| INVALID)?;
    if settings.version != VERSION
        || settings.provision
        || settings.reconcile
        || scope.service == CLIENT_ONION_SERVICE
        || scope.plane != RolloverPlane::Internal
        || !(1..=MAX_OFFER_LIFETIME_MS).contains(&settings.offer_lifetime_ms)
        || (settings.operator.is_some()
            && (settings.candidate.is_some() || settings.commit.is_some()))
        || settings.commit.is_some_and(|commit| {
            settings.candidate.is_none()
                || commit.candidate_generation == NonZeroU64::MIN
                || commit.drain_ms > MAX_OFFER_LIFETIME_MS
        })
        || !Authority::resolve(config, AuthHubNodeSigner::service_key_namespace(), &node)
            .map_err(|_| INVALID)?
            .matches_route(&scope.node, scope.transport_fingerprint)
    {
        return Err(INVALID);
    }
    let mut publications = vec![Storage {
        locator: genesis.locator.clone(),
        state: marker.join("state"),
        cache: marker.join("cache"),
        nickname: nickname.into(),
    }];
    publications.extend(
        settings
            .active
            .into_iter()
            .chain(settings.candidate)
            .map(|p| Storage {
                locator: p.locator,
                state: p.state,
                cache: p.cache,
                nickname: p.nickname,
            }),
    );
    let public =
        crate::session_listener::decode_hex(&settings.authority_public_key_hex).ok_or(INVALID)?;
    let service = scope.service.clone();
    let anchor = genesis
        .anchor(&scope, digest(&public))
        .map_err(|_| INVALID)?;
    let recipients = required(bytes, probe, &settings.journal_directory, &scope, anchor)?;
    Ok(Inventory {
        signer: LocatorSigner::open_scoped(
            &settings.authority_directory,
            scope,
            public,
            RolloverPlane::Internal,
            &service,
        )?,
        genesis,
        checkpoint: settings.retained_checkpoint.ok_or(INVALID)?,
        journal: settings.journal_directory,
        marker,
        exchange: Some(settings.exchange_directory),
        recipients,
        plan: settings.operator,
        publications,
    })
}
