//! Enrollment-Handshake: Nonces, ausstehende Anfragen, Besitznachweis,
//! Eintrag in Registry und Pin-Datei sowie das öffentliche Server-Profil.
//!
//! # Beschreibung
//! Das Handy holt ein einmaliges Nonce (`GET /api/enroll/nonce`) und sendet
//! seine öffentlichen Felder zusammen mit einer ML-DSA-65-Signatur über
//! [`harw_node_transport::enrollment_proof_message`] (Besitznachweis, derselbe
//! Verifizierer wie der Transport: [`PinnedPeers`]). Erst ein angemeldeter
//! Admin kann die Anfrage freigeben. Nonces sind einmalig und kurzlebig,
//! Anfragen laufen nach 10 Minuten ab. Nur der bestandene Besitznachweis
//! wird als beschränkter privater Pending-Zustand über Neustarts bewahrt;
//! Nonces sowie Browser-Anmeldungen bleiben flüchtig.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harw_node_listener::{DeviceRecord, DeviceRegistry, RegistryScan};
use harw_node_transport::{
    ML_DSA_65_PUBLIC_KEY_LEN, ML_DSA_65_SIGNATURE_LEN, NodeVerifier as _, PinnedPeers,
    enrollment_proof_message,
};
#[cfg(all(target_os = "linux", feature = "onion"))]
use harw_protocol::device_access::Enrollment;
use harw_types::{ContentDigest, DeviceId, NodeId, PermissionTier, TenantId};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::account::{admin_dir, ensure_admin_dir, write_private_atomic};
pub(crate) use super::web::{WebReadiness, readiness};
use crate::session_listener::PEERS_FILE;

/// Lebensdauer einer Anfrage.
const REQUEST_TTL_SECS: u64 = 600;
const REQUEST_TTL: Duration = Duration::from_secs(REQUEST_TTL_SECS);
const REQUEST_TTL_MS: u64 = REQUEST_TTL_SECS * 1_000;
/// Lebensdauer eines Nonces.
const NONCE_TTL: Duration = Duration::from_secs(120);
const MAX_NONCES: usize = 512;
const MAX_PENDING: usize = 20;
const MAX_PENDING_PER_IP: usize = 3;
const MAX_LABEL_CHARS: usize = 64;
const PENDING_FILE: &str = "enrollment-pending-v1.json";
const PENDING_LOCK: &str = "enrollment-pending.lock";
const PENDING_VERSION: u32 = 1;
const MAX_PENDING_BYTES: usize = 128 * 1024;

/// Changes with every write of the waiting requests. None without a file.
#[cfg(unix)]
pub(crate) fn pending_mark(home: &std::path::Path) -> Option<(u64, i64, i64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let file = super::account::admin_dir(home).join(PENDING_FILE);
    let metadata = std::fs::symlink_metadata(file).ok()?;
    Some((
        metadata.ino(),
        metadata.ctime(),
        metadata.ctime_nsec(),
        metadata.len(),
    ))
}

fn unix_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .filter(|now| *now != 0)
}

/// Eine ausstehende, bereits bewiesene Anfrage.
#[derive(Clone)]
pub(crate) struct Pending {
    pub id: String,
    pub node_id: String,
    pub public_key: Vec<u8>,
    pub label: String,
    pub ip: String,
    created_ms: u64,
    deadline: Instant,
    pub(crate) approval: Option<RecordedApproval>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ApprovalPhase {
    Applying,
    Completed,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedApproval {
    pub(crate) tier: PermissionTier,
    pub(crate) approve_optin: bool,
    phase: ApprovalPhase,
}

#[cfg(any(test, not(all(target_os = "linux", feature = "onion"))))]
pub(crate) enum ApprovalStart {
    Missing,
    DifferentDecision,
    Applying(Pending),
    Recorded(Pending),
}

impl Pending {
    /// Kurzer BLAKE3-Fingerabdruck des Schlüssels (wie `harw device list`).
    pub(crate) fn fingerprint(&self) -> String {
        fingerprint(&self.public_key)
    }

    fn remaining(&self) -> Duration {
        let Some(now) = unix_ms().filter(|now| *now >= self.created_ms) else {
            return Duration::ZERO;
        };
        let wall_ms = REQUEST_TTL_MS.saturating_sub(now - self.created_ms);
        self.deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(wall_ms))
    }

    pub(crate) fn remaining_secs(&self) -> u64 {
        let remaining = self.remaining();
        remaining.as_secs() + u64::from(u8::from(remaining.subsec_nanos() != 0))
    }
}

/// Public fields captured atomically from an accepted, still-pending request.
pub(crate) struct Submission {
    pub id: String,
    pub fingerprint: String,
    pub expires_in: u64,
    pub reused: bool,
}

impl Submission {
    fn from_pending(pending: &Pending, reused: bool) -> Self {
        Self {
            id: pending.id.clone(),
            fingerprint: pending.fingerprint(),
            expires_in: pending.remaining_secs(),
            reused,
        }
    }
}

pub(crate) fn fingerprint(public_key: &[u8]) -> String {
    let hash = blake3::hash(public_key);
    let hex: String = hash.as_bytes()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("blake3:{hex}")
}

/// Ein nicht näher begründeter Abbruch (die Antwort bleibt generisch).
#[derive(Debug)]
pub(crate) struct Rejected;

#[derive(Debug)]
pub(crate) enum SubmitError {
    Refused,
    Storage(String),
}

impl From<Rejected> for SubmitError {
    fn from(_: Rejected) -> Self {
        Self::Refused
    }
}

pub(crate) struct EnrollState {
    nonces: HashMap<[u8; 32], Instant>,
    pending: Vec<Pending>,
    store: PendingStore,
}

struct PendingStore {
    path: PathBuf,
    binding: String,
    // One writer per admin home, also across processes/bind addresses.
    _lock: File,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingSnapshot {
    version: u32,
    binding: String,
    pending: Vec<PendingRecord>,
}

/// Only the public result of verified enrollment is written; no proof,
/// challenge nonce, login token or browser session is persisted.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingRecord {
    id: String,
    node_id: String,
    public_key_hex: String,
    label: String,
    ip: String,
    created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approval: Option<RecordedApproval>,
}

impl From<&Pending> for PendingRecord {
    fn from(pending: &Pending) -> Self {
        Self {
            id: pending.id.clone(),
            node_id: pending.node_id.clone(),
            public_key_hex: hex_of(&pending.public_key),
            label: pending.label.clone(),
            ip: pending.ip.clone(),
            created_ms: pending.created_ms,
            approval: pending.approval,
        }
    }
}

impl PendingStore {
    fn open(home: &Path, server: &ServerIdentity, tenant: &str) -> Result<Self, String> {
        let dir = ensure_admin_dir(home)?;
        TenantId::try_from_str(tenant)
            .map_err(|_| "[admin] tenant ist keine gültige Mandanten-ID".to_owned())?;

        let lock_path = dir.join(PENDING_LOCK);
        private_file_if_present(&lock_path)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let lock = options
            .open(&lock_path)
            .map_err(|error| format!("Enrollment-Sperre nicht zugänglich: {error}"))?;
        lock.try_lock()
            .map_err(|error| format!("Enrollment-Speicher nicht exklusiv sperrbar: {error:?}"))?;
        Ok(Self {
            path: dir.join(PENDING_FILE),
            binding: pending_binding(server, tenant),
            _lock: lock,
        })
    }

    fn load(&self) -> Result<Vec<Pending>, String> {
        if !private_file_if_present(&self.path)? {
            return Ok(Vec::new());
        }
        let mut data = Vec::new();
        File::open(&self.path)
            .and_then(|file| {
                file.take(MAX_PENDING_BYTES as u64 + 1)
                    .read_to_end(&mut data)
            })
            .map_err(|error| format!("Enrollment-Speicher nicht lesbar: {error}"))?;
        decode_pending(&data, Some(&self.binding)).map(|(_, pending)| pending)
    }

    fn save(&self, pending: &[Pending]) -> Result<(), String> {
        let snapshot = PendingSnapshot {
            version: PENDING_VERSION,
            binding: self.binding.clone(),
            pending: pending.iter().map(PendingRecord::from).collect(),
        };
        let data = serde_json::to_vec(&snapshot).map_err(|error| error.to_string())?;
        if data.len() > MAX_PENDING_BYTES {
            return Err("Enrollment-Speicher überschreitet das Größenlimit.".to_owned());
        }
        write_private_atomic(&self.path, &data)?;
        #[cfg(unix)]
        if let Some(dir) = self.path.parent() {
            File::open(dir)
                .and_then(|file| file.sync_all())
                .map_err(|error| {
                    format!("Enrollment-Verzeichnis nicht synchronisierbar: {error}")
                })?;
        }
        Ok(())
    }
}

/// Names the tenant and server key for which the requests were verified.
fn pending_binding(server: &ServerIdentity, tenant: &str) -> String {
    let mut binding = blake3::Hasher::new();
    binding.update(b"harw-admin-pending-v1\0");
    binding.update(tenant.as_bytes());
    binding.update(b"\0");
    binding.update(server.node_id.as_bytes());
    binding.update(b"\0");
    binding.update(server.public_key_hex.as_bytes());
    binding.finalize().to_hex().to_string()
}

/// The stored binding and its unexpired requests. Without an expected
/// binding the caller must compare the returned one itself.
fn decode_pending(data: &[u8], binding: Option<&str>) -> Result<(String, Vec<Pending>), String> {
    let invalid = || "Gespeicherte Enrollment-Anfragen sind ungültig.".to_owned();
    if data.len() > MAX_PENDING_BYTES {
        return Err(invalid());
    }
    let snapshot: PendingSnapshot = serde_json::from_slice(data).map_err(|_| invalid())?;
    if snapshot.version != PENDING_VERSION
        || binding.is_some_and(|binding| snapshot.binding != binding)
        || snapshot.pending.len() > MAX_PENDING
    {
        return Err(invalid());
    }
    let now = unix_ms().ok_or_else(|| "Systemzeit für Enrollment nicht verfügbar.".to_owned())?;
    let monotonic = Instant::now();
    let mut ids = HashSet::new();
    let mut nodes = HashSet::new();
    let mut ips = HashMap::<IpAddr, usize>::new();
    let mut pending = Vec::new();
    for record in snapshot.pending {
        if record.id.len() != 32
            || !record
                .id
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || !ids.insert(record.id.clone())
            || !nodes.insert(record.node_id.clone())
            || NodeId::try_from_str(&record.node_id).is_err()
            || clean_label(&record.label).as_deref() != Some(record.label.as_str())
            || record.created_ms == 0
            || record
                .approval
                .is_some_and(|approval| approval.tier == PermissionTier::Owner)
        {
            return Err(invalid());
        }
        if record.public_key_hex.len() != ML_DSA_65_PUBLIC_KEY_LEN * 2 {
            return Err(invalid());
        }
        let public_key = unhex(&record.public_key_hex).ok_or_else(&invalid)?;
        if derived_node_id(&public_key) != record.node_id {
            return Err(invalid());
        }
        let ip: IpAddr = record.ip.parse().map_err(|_| invalid())?;
        let count = ips.entry(ip).or_default();
        *count += 1;
        if *count > MAX_PENDING_PER_IP {
            return Err(invalid());
        }
        // Never recreate the original 10-minute budget after a restart.
        // A future creation time (clock rollback) is not eligible either.
        let Some(elapsed_ms) = now.checked_sub(record.created_ms) else {
            continue;
        };
        if elapsed_ms >= REQUEST_TTL_MS {
            continue;
        }
        let deadline = monotonic
            .checked_add(Duration::from_millis(REQUEST_TTL_MS - elapsed_ms))
            .ok_or_else(&invalid)?;
        pending.push(Pending {
            id: record.id,
            node_id: record.node_id,
            public_key,
            label: record.label,
            ip: record.ip,
            created_ms: record.created_ms,
            deadline,
            approval: record.approval,
        });
    }
    Ok((snapshot.binding, pending))
}

fn private_file_if_present(path: &Path) -> Result<bool, String> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("Enrollment-Speicher nicht prüfbar: {error}")),
    };
    if !meta.is_file() {
        return Err("Enrollment-Speicher ist keine reguläre private Datei.".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
            return Err("Enrollment-Dateirechte sind nicht privat.".to_owned());
        }
    }
    Ok(true)
}

fn random<const N: usize>() -> Option<[u8; N]> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes).ok()?;
    Some(bytes)
}

/// `phone-` + Hex der ersten 16 Bytes des BLAKE3-Hashs: die Node-ID ist an den
/// Schlüssel gebunden (kein Squatting fremder IDs).
fn derived_node_id(public_key: &[u8]) -> String {
    let hash = blake3::hash(public_key);
    format!("phone-{}", hex_of(&hash.as_bytes()[..16]))
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// Bereinigt ein Label: Steuerzeichen raus, Länge begrenzt, nicht leer.
pub(crate) fn clean_label(label: &str) -> Option<String> {
    let cleaned: String = label.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim().to_owned();
    (!cleaned.is_empty() && cleaned.chars().count() <= MAX_LABEL_CHARS).then_some(cleaned)
}

impl EnrollState {
    pub(crate) fn open(home: &Path, server: &ServerIdentity, tenant: &str) -> Result<Self, String> {
        let store = PendingStore::open(home, server, tenant)?;
        let pending = store.load()?;
        Ok(Self {
            nonces: HashMap::new(),
            pending,
            store,
        })
    }

    fn prune(&mut self) {
        self.nonces.retain(|_, issued| issued.elapsed() < NONCE_TTL);
        self.pending
            .retain(|pending| !pending.remaining().is_zero());
    }

    /// Stellt ein einmaliges Nonce aus (Hex).
    pub(crate) fn issue_nonce(&mut self) -> Result<String, Rejected> {
        self.prune();
        if self.nonces.len() >= MAX_NONCES {
            return Err(Rejected);
        }
        let nonce = random::<32>().ok_or(Rejected)?;
        self.nonces.insert(nonce, Instant::now());
        Ok(hex_of(&nonce))
    }

    /// Nimmt eine Anfrage an, wenn Nonce und Signatur stimmen. Das Nonce ist
    /// danach in jedem Fall verbraucht. Ein neu signierter Versuch mit
    /// identischer Geräteidentität und Bezeichnung behält die ausstehende
    /// Anfrage-ID und deren ursprüngliche Frist. Mit `resume` gilt der Versuch
    /// nur dieser offenen Anfrage und legt nie eine neue an.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn submit(
        &mut self,
        nonce_hex: &str,
        node_id: &str,
        public_key_hex: &str,
        label: &str,
        signature_hex: &str,
        ip: &str,
        resume: Option<&str>,
    ) -> Result<Submission, SubmitError> {
        self.prune();
        let nonce: [u8; 32] = unhex(nonce_hex)
            .and_then(|b| b.try_into().ok())
            .ok_or(Rejected)?;
        if self.nonces.remove(&nonce).is_none() {
            return Err(Rejected.into());
        }
        let public_key = unhex(public_key_hex).ok_or(Rejected)?;
        let signature = unhex(signature_hex).ok_or(Rejected)?;
        if public_key.len() != ML_DSA_65_PUBLIC_KEY_LEN
            || signature.len() != ML_DSA_65_SIGNATURE_LEN
            || node_id != derived_node_id(&public_key)
        {
            return Err(Rejected.into());
        }
        let label = clean_label(label).ok_or(Rejected)?;
        let node = NodeId::try_from_str(node_id).map_err(|_| Rejected)?;
        let mut pins = PinnedPeers::new();
        pins.pin(node.clone(), public_key.clone())
            .map_err(|_| Rejected)?;
        let message = enrollment_proof_message(&nonce, node_id, &public_key, &label);
        pins.verify(&node, &message, &signature)
            .map_err(|_| Rejected)?;

        // A second browser tab (or a lost API response) must not invalidate
        // the first authenticated review link. Leave its signed fields,
        // original source, and deadline unchanged; never remove it on refusal.
        // The proof can take time; expire entries again before deciding.
        self.pending
            .retain(|pending| !pending.remaining().is_zero());
        if let Some(pending) = self.pending.iter().find(|p| p.node_id == node_id) {
            if pending.public_key != public_key
                || pending.label != label
                || resume.is_some_and(|id| id != pending.id)
            {
                return Err(Rejected.into());
            }
            return Ok(Submission::from_pending(pending, true));
        }
        if resume.is_some() {
            return Err(Rejected.into());
        }
        if self.pending.len() >= MAX_PENDING
            || self.pending.iter().filter(|p| p.ip == ip).count() >= MAX_PENDING_PER_IP
        {
            return Err(Rejected.into());
        }
        let created_ms = unix_ms().ok_or_else(|| {
            SubmitError::Storage("Systemzeit für Enrollment nicht verfügbar.".to_owned())
        })?;
        let deadline = Instant::now().checked_add(REQUEST_TTL).ok_or_else(|| {
            SubmitError::Storage("Enrollment-Frist außerhalb des Wertebereichs.".to_owned())
        })?;
        let pending = Pending {
            id: hex_of(&random::<16>().ok_or(Rejected)?),
            node_id: node_id.to_owned(),
            public_key,
            label,
            ip: ip.to_owned(),
            created_ms,
            deadline,
            approval: None,
        };
        let mut next = self.pending.clone();
        next.push(pending);
        self.store.save(&next).map_err(SubmitError::Storage)?;
        self.pending = next;
        self.pending
            .last()
            .filter(|pending| !pending.remaining().is_zero())
            .map(|pending| Submission::from_pending(pending, false))
            .ok_or(SubmitError::Refused)
    }

    pub(crate) fn list(&mut self) -> Vec<Pending> {
        self.prune();
        self.pending
            .iter()
            .filter(|request| request.approval.is_none())
            .cloned()
            .collect()
    }

    pub(crate) fn get(&mut self, id: &str) -> Option<Pending> {
        self.prune();
        self.pending.iter().find(|p| p.id == id).cloned()
    }

    /// Persist an authenticated decision before touching the pin or registry.
    /// A recorded decision is readback-only: this method never authorizes it to be applied again.
    #[cfg(any(test, not(all(target_os = "linux", feature = "onion"))))]
    pub(crate) fn begin_approval(
        &mut self,
        id: &str,
        tier: PermissionTier,
        approve_optin: bool,
    ) -> Result<ApprovalStart, String> {
        self.prune();
        let Some(index) = self.pending.iter().position(|p| p.id == id) else {
            return Ok(ApprovalStart::Missing);
        };
        if let Some(approval) = self.pending[index].approval {
            return Ok(
                if approval.tier == tier && approval.approve_optin == approve_optin {
                    ApprovalStart::Recorded(self.pending[index].clone())
                } else {
                    ApprovalStart::DifferentDecision
                },
            );
        }
        if tier == PermissionTier::Owner {
            return Ok(ApprovalStart::DifferentDecision);
        }
        let mut next = self.pending.clone();
        next[index].approval = Some(RecordedApproval {
            tier,
            approve_optin,
            phase: ApprovalPhase::Applying,
        });
        self.store.save(&next)?;
        self.pending = next;
        let pending = self.pending[index].clone();
        Ok(if pending.remaining().is_zero() {
            ApprovalStart::Missing
        } else {
            ApprovalStart::Applying(pending)
        })
    }

    /// Only callers that just verified both authoritative stores may call this.
    pub(crate) fn record_completion(&mut self, id: &str) -> Result<(), String> {
        // Even if the request expired during the write, never reset its deadline.
        let Some(index) = self
            .pending
            .iter()
            .position(|p| p.id == id && p.approval.is_some())
        else {
            return Ok(());
        };
        let Some(mut approval) = self.pending[index].approval else {
            return Ok(());
        };
        if approval.phase == ApprovalPhase::Completed {
            return Ok(());
        }
        approval.phase = ApprovalPhase::Completed;
        let mut next = self.pending.clone();
        next[index].approval = Some(approval);
        self.store.save(&next)?;
        self.pending = next;
        Ok(())
    }

    /// Rejection consumes a pending request, not an already recorded decision.
    pub(crate) fn take(&mut self, id: &str) -> Result<Option<Pending>, String> {
        self.prune();
        let Some(index) = self
            .pending
            .iter()
            .position(|p| p.id == id && p.approval.is_none())
        else {
            return Ok(None);
        };
        let mut next = self.pending.clone();
        let removed = next.remove(index);
        self.store.save(&next)?;
        self.pending = next;
        Ok((!removed.remaining().is_zero()).then_some(removed))
    }
}

const MAX_APPROVAL_STORE_BYTES: usize = 8 * 1024 * 1024;
/// The gateway refuses a larger peer file, so an addition never creates one.
const MAX_GATEWAY_PEERS_BYTES: usize = 1024 * 1024;

/// The public part of a new device: what its pin and its registry row need.
#[derive(Clone, Copy)]
pub(crate) struct NewDevice<'a> {
    pub(crate) node_id: &'a str,
    pub(crate) public_key: &'a [u8],
    pub(crate) label: &'a str,
}

impl<'a> From<&'a Pending> for NewDevice<'a> {
    fn from(pending: &'a Pending) -> Self {
        Self {
            node_id: &pending.node_id,
            public_key: &pending.public_key,
            label: &pending.label,
        }
    }
}

pub(crate) fn approved_record<'a>(
    tenant: &str,
    device: impl Into<NewDevice<'a>>,
    tier: PermissionTier,
    approve_optin: bool,
) -> Result<DeviceRecord, String> {
    let new = device.into();
    let node_id = NodeId::try_from_str(new.node_id).map_err(|_| "Node-ID ungültig".to_owned())?;
    let device =
        DeviceId::try_from_str(new.node_id).map_err(|_| "Geräte-ID ungültig".to_owned())?;
    let tenant = TenantId::try_from_str(tenant)
        .map_err(|_| "[admin] tenant ist keine gültige Mandanten-ID".to_owned())?;
    Ok(DeviceRecord {
        node_id,
        device,
        tenant,
        tier,
        revoked: false,
        label: new.label.replace('|', "/"),
        approve_optin,
    })
}

/// Whether `text` already holds exactly this pin. A file in which the node or
/// the key is bound differently is refused.
pub(crate) fn require_exact_pin<'a>(
    text: &str,
    device: impl Into<NewDevice<'a>>,
) -> Result<bool, String> {
    let new = device.into();
    let expected = hex_of(new.public_key);
    let invalid =
        || "Die Peer-Datei hat eine ungültige oder mehrdeutige Schlüsselbindung.".to_owned();
    if text.len() > MAX_APPROVAL_STORE_BYTES || crate::session_listener::parse_peers(text).1 != 0 {
        return Err(invalid());
    }
    let mut nodes = HashSet::new();
    let mut keys = HashSet::new();
    let mut found = false;
    for line in text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let (node, key) = line.split_once('|').ok_or_else(invalid)?;
        let (node, key) = (node.trim(), key.trim().to_ascii_lowercase());
        if (node == new.node_id) != (key == expected) || !nodes.insert(node) || !keys.insert(key) {
            return Err(invalid());
        }
        found |= node == new.node_id;
    }
    Ok(found)
}

/// The complete registry. One unreadable line refuses all of it.
pub(crate) fn approval_scan(registry: &DeviceRegistry) -> Result<RegistryScan, String> {
    let scan = registry
        .scan_bounded(MAX_APPROVAL_STORE_BYTES)
        .map_err(|error| format!("Geräte-Registry nicht lesbar: {error}"))?;
    if !scan.rejected.is_empty() {
        return Err("Geräte-Registry enthält ungültige Einträge.".to_owned());
    }
    Ok(scan)
}

fn approval_registry_records(registry: &DeviceRegistry) -> Result<Vec<DeviceRecord>, String> {
    approval_scan(registry).map(|scan| scan.records)
}

pub(crate) fn approval_peers_text(path: &Path) -> Result<String, String> {
    policy_text(path, PEERS_FILE)
}

/// One policy file as text. A missing file is empty.
fn policy_text(path: &Path, name: &str) -> Result<String, String> {
    let file = match harw_fsutil::open_nofollow(path, harw_fsutil::OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(format!("{name} nicht lesbar: {error}")),
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("{name} nicht prüfbar: {error}"))?;
    if !metadata.is_file() || metadata.len() > MAX_APPROVAL_STORE_BYTES as u64 {
        return Err(format!("{name} ist keine reguläre Datei oder zu groß."));
    }
    let mut text = String::new();
    file.take(MAX_APPROVAL_STORE_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("{name} nicht lesbar: {error}"))?;
    if text.len() > MAX_APPROVAL_STORE_BYTES {
        return Err(format!("{name} ist zu groß."));
    }
    Ok(text)
}

/// Readback only: both current files must match before offering the phone's link.
/// A revoked, modified, duplicate or partial entry never authorizes a repair.
pub(crate) fn verify_approval(
    remote_dir: &Path,
    tenant: &str,
    pending: &Pending,
) -> Result<bool, String> {
    let approval = pending
        .approval
        .ok_or_else(|| "Keine gespeicherte Freigabe.".to_owned())?;
    let expected = approved_record(tenant, pending, approval.tier, approval.approve_optin)?;
    let registry = DeviceRegistry::new(remote_dir);
    let records = approval_registry_records(&registry)?;
    let mut matches = records
        .iter()
        .filter(|record| record.node_id == expected.node_id || record.device == expected.device);
    if matches.next() != Some(&expected) || matches.next().is_some() {
        return Ok(false);
    }
    let peers = approval_peers_text(&remote_dir.join(PEERS_FILE))?;
    require_exact_pin(&peers, pending)
}

/// Also a device whose role has ended is present: it is renewed, not added
/// again.
fn require_absent_record(registry: &DeviceRegistry, record: &DeviceRecord) -> Result<(), String> {
    if approval_scan(registry)?
        .known()
        .any(|r| r.node_id == record.node_id || r.device == record.device)
    {
        return Err("Dieses Gerät ist bereits in der Registry eingetragen.".to_owned());
    }
    Ok(())
}

/// Do not journal an approval for a pre-existing enrollment, exact or otherwise.
pub(crate) fn preflight_approval<'a>(
    remote_dir: &Path,
    tenant: &str,
    device: impl Into<NewDevice<'a>>,
    tier: PermissionTier,
    approve_optin: bool,
) -> Result<(), String> {
    let new = device.into();
    let record = approved_record(tenant, new, tier, approve_optin)?;
    require_absent_record(&DeviceRegistry::new(remote_dir), &record)?;
    let text = approval_peers_text(&remote_dir.join(PEERS_FILE))?;
    require_exact_pin(&text, new).map(|_| ())
}

/// Replace one policy file as a whole and make the change durable. The caller
/// holds the exclusive policy lock.
fn write_policy(path: &Path, text: &str) -> Result<(), String> {
    write_private_atomic(path, text.as_bytes())?;
    #[cfg(unix)]
    if let Some(directory) = path.parent() {
        sync_directory(directory)?;
    }
    Ok(())
}

#[cfg(unix)]
fn sync_directory(directory: &Path) -> Result<(), String> {
    File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(|error| format!("Geräte-Verzeichnis nicht synchronisierbar: {error}"))
}

fn push_line(text: &mut String, line: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
    text.push('\n');
}

/// Pin the key of a device that has no registry row yet. An already exact pin
/// is an interrupted addition. Takes the exclusive policy lock itself, so the
/// caller must hold no policy guard.
///
/// A running gateway accepts this file only after a restart. It adds a pin by
/// itself instead.
pub(crate) fn add_pin(
    remote_dir: &Path,
    record: &DeviceRecord,
    device: NewDevice<'_>,
) -> Result<(), String> {
    let registry = DeviceRegistry::new(remote_dir);
    #[cfg(target_os = "linux")]
    let _policy = registry
        .lock_policy_for_write()
        .map_err(|error| format!("Geräte-Policy nicht sperrbar: {error}"))?;
    require_absent_record(&registry, record)?;
    let path = remote_dir.join(PEERS_FILE);
    let mut text = approval_peers_text(&path)?;
    if require_exact_pin(&text, device)? {
        // Perhaps written just before a crash and not durable yet.
        #[cfg(unix)]
        sync_directory(remote_dir)?;
        return Ok(());
    }
    push_line(
        &mut text,
        &format!("{}|{}", device.node_id, hex_of(device.public_key)),
    );
    if text.len() > MAX_GATEWAY_PEERS_BYTES || !require_exact_pin(&text, device)? {
        return Err("Der neue Peer-Pin wurde nicht eindeutig gebunden.".to_owned());
    }
    write_policy(&path, &text)
}

/// Add the registry row of a new device, as the last step of its addition.
/// Takes the exclusive policy lock itself, so the caller must hold no policy
/// guard. All other lines stay as they are.
pub(crate) fn add_record(remote_dir: &Path, record: &DeviceRecord) -> Result<(), String> {
    let line = record.render();
    if line.contains(['\n', '\r']) || DeviceRecord::parse(&line).as_ref() != Some(record) {
        return Err("Der neue Geräte-Eintrag ist nicht eindeutig darstellbar.".to_owned());
    }
    let registry = DeviceRegistry::new(remote_dir);
    #[cfg(target_os = "linux")]
    let _policy = registry
        .lock_policy_for_write()
        .map_err(|error| format!("Geräte-Policy nicht sperrbar: {error}"))?;
    require_absent_record(&registry, record)?;
    let mut text = policy_text(registry.path(), "Geräte-Registry")?;
    push_line(&mut text, &line);
    write_policy(registry.path(), &text)
}

/// Apply only the freshly journaled in-process decision. Never call this from
/// restart/readback code or from a recorded POST.
#[cfg(any(test, not(all(target_os = "linux", feature = "onion"))))]
pub(crate) fn apply_approval(
    remote_dir: &Path,
    tenant: &str,
    pending: &Pending,
) -> Result<(), String> {
    let approval = pending
        .approval
        .ok_or_else(|| "Keine gespeicherte Freigabe.".to_owned())?;
    let record = approved_record(tenant, pending, approval.tier, approval.approve_optin)?;
    std::fs::create_dir_all(remote_dir)
        .map_err(|error| format!("{} nicht anlegbar: {error}", remote_dir.display()))?;
    add_pin(remote_dir, &record, pending.into())?;
    add_record(remote_dir, &record)
}

/// The least privileged tier. The guided setup never offers another one.
#[cfg(any(test, not(all(target_os = "linux", feature = "onion"))))]
const SETUP_TIER: PermissionTier = PermissionTier::Observer;
const SETUP_REQUEST: &str = "Keine wartende, noch gültige Geräteanfrage mit dieser Kennung. Auf der Verwaltungsseite prüfen.";

/// The one request of `node` that still waits for a decision, with a digest
/// of the binding it was stored under. Takes no lock and creates nothing.
pub(crate) fn pending_for_setup(
    home: &Path,
    tenant: &str,
    node: &str,
) -> Result<(ContentDigest, Pending), String> {
    TenantId::try_from_str(tenant).map_err(|_| SETUP_REQUEST)?;
    let path = admin_dir(home).join(PENDING_FILE);
    if !private_file_if_present(&path).map_err(|_| SETUP_REQUEST)? {
        return Err(SETUP_REQUEST.into());
    }
    let mut data = Vec::new();
    harw_fsutil::open_nofollow(&path, harw_fsutil::OpenMode::read_only())
        .and_then(|file| {
            file.take(MAX_PENDING_BYTES as u64 + 1)
                .read_to_end(&mut data)
        })
        .map_err(|_| SETUP_REQUEST)?;
    let (binding, pending) = decode_pending(&data, None)?;
    let request = pending
        .into_iter()
        .find(|request| {
            request.node_id == node && request.approval.is_none() && !request.remaining().is_zero()
        })
        .ok_or(SETUP_REQUEST)?;
    Ok((ContentDigest::of(binding.as_bytes()), request))
}

/// The new devices that wait for a decision and were verified by exactly this
/// server for this tenant. Takes no lock, creates nothing and changes nothing.
///
/// # Errors
/// A list that is not private, too large, damaged or bound to another server.
/// It is never reported as empty.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn waiting_snapshot(
    home: &Path,
    server: &ServerIdentity,
    tenant: &str,
) -> Result<Vec<Enrollment>, String> {
    const UNREADABLE: &str = "Die wartenden Geräteanfragen sind nicht lesbar.";
    let path = admin_dir(home).join(PENDING_FILE);
    if !private_file_if_present(&path)? {
        return Ok(Vec::new());
    }
    let mut data = Vec::new();
    harw_fsutil::open_nofollow(&path, harw_fsutil::OpenMode::read_only())
        .and_then(|file| {
            // The same file as checked, or at least an equally private one.
            harw_fsutil::ensure_private_regular(&file)?;
            file.take(MAX_PENDING_BYTES as u64 + 1)
                .read_to_end(&mut data)
        })
        .map_err(|_| UNREADABLE)?;
    let (_, pending) = decode_pending(&data, Some(&pending_binding(server, tenant)))?;
    Ok(pending
        .into_iter()
        .filter(|request| request.approval.is_none() && !request.remaining().is_zero())
        .filter_map(|request| {
            let enrollment = Enrollment {
                label: request.label,
                node: NodeId::try_from_str(&request.node_id).ok()?,
                public_key_hex: hex_of(&request.public_key),
            };
            enrollment.validate().is_ok().then_some(enrollment)
        })
        .collect())
}

/// What [`pending_for_setup`] returns for requests this server verified.
pub(crate) fn setup_binding(server: &ServerIdentity, tenant: &str) -> ContentDigest {
    ContentDigest::of(pending_binding(server, tenant).as_bytes())
}

/// The identity `harw admin serve` would present now. Asks the AuthHub for
/// the public key only.
pub(crate) async fn setup_server(
    home: &Path,
    config: &harw_config::ResolvedConfig,
) -> Result<ServerIdentity, String> {
    super::web::server_identity(config, readiness(home, config)?).await
}

/// The directory of this profile's fixed Client Onion identity.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn client_locator_dir(
    home: &Path,
    config: &harw_config::ResolvedConfig,
) -> Result<PathBuf, String> {
    super::client_onion_dir(home, config)
}

/// Approves one reviewed request with [`SETUP_TIER`] and without the right
/// to answer approvals. Same order as the admin page: check, journal the
/// decision, apply it once, read both stores back.
#[cfg(any(test, not(all(target_os = "linux", feature = "onion"))))]
pub(crate) fn approve_for_setup(
    home: &Path,
    remote_dir: &Path,
    server: &ServerIdentity,
    tenant: &str,
    id: &str,
    expected_key: &[u8],
) -> Result<(), String> {
    let mut state = EnrollState::open(home, server, tenant)?;
    let request = state
        .get(id)
        .filter(|request| request.public_key == expected_key)
        .ok_or(SETUP_REQUEST)?;
    let failed = |error: String| {
        super::audit::record(
            home,
            "enroll_failed",
            "cli",
            json!({ "device": request.node_id, "reason": "setup_step_failed" }),
        );
        error
    };
    if request.approval.is_none() {
        preflight_approval(remote_dir, tenant, &request, SETUP_TIER, false).map_err(failed)?;
    }
    let (decided, fresh) = match state.begin_approval(id, SETUP_TIER, false)? {
        ApprovalStart::Applying(pending) => (pending, true),
        ApprovalStart::Recorded(pending) => (pending, false),
        ApprovalStart::Missing | ApprovalStart::DifferentDecision => {
            return Err(SETUP_REQUEST.into());
        }
    };
    if fresh {
        apply_approval(remote_dir, tenant, &decided).map_err(failed)?;
    }
    if !verify_approval(remote_dir, tenant, &decided)? {
        return Err("Freigabe nicht bestätigt. Geräteliste lokal prüfen.".into());
    }
    state.record_completion(&decided.id)?;
    if fresh {
        super::audit::record(
            home,
            "enroll_approved",
            "cli",
            json!({
                "device": decided.node_id,
                "tier": crate::device_cmd::tier_name(SETUP_TIER),
                "approve": false,
                "fingerprint": decided.fingerprint(),
            }),
        );
    }
    Ok(())
}

mod client_route;
#[cfg(test)]
mod multiple_devices;

/// Öffentliche Serverseite des Profils (nur öffentliche Werte).
#[derive(Clone)]
pub(crate) struct ServerIdentity {
    pub node_id: String,
    pub public_key_hex: String,
    pub endpoint: String,
    /// Only static listeners publish this file. Managed listeners retain a
    /// signed Client record separately in this profile's publication fence.
    pub onion_locator_file: Option<PathBuf>,
    pub rollover_config: Option<PathBuf>,
    /// Öffentliche Admin-URL (aus `[admin] public_url`), falls gesetzt.
    pub admin_url: Option<String>,
}

impl ServerIdentity {
    /// The identity of the running gateway, with the same rules as the admin
    /// page but without needing its account.
    ///
    /// # Errors
    /// No endpoint that a phone could use.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) fn of_gateway(
        home: &Path,
        config: &harw_config::ResolvedConfig,
        node_id: &NodeId,
        public_key: &[u8],
    ) -> Result<Self, String> {
        let listener = &config.harness.session_listener;
        let endpoint = config
            .harness
            .admin
            .public_endpoint
            .clone()
            .unwrap_or_else(|| listener.listen.clone());
        let usable = endpoint
            .parse::<std::net::SocketAddr>()
            .is_ok_and(|addr| !addr.ip().is_unspecified() && addr.port() != 0);
        if !usable {
            return Err("Profil-Endpunkt ist unbrauchbar: [admin] public_endpoint setzen".into());
        }
        let onion_locator_file = listener
            .onion
            .then(|| super::client_onion_dir(home, config))
            .transpose()?
            .map(|dir| dir.join(crate::session_listener::ONION_LOCATOR_FILE));
        Ok(Self {
            node_id: node_id.as_str().to_owned(),
            public_key_hex: hex_of(public_key),
            endpoint,
            onion_locator_file,
            rollover_config: std::env::var_os("HARW_ONION_ROLLOVER_CONFIG").map(PathBuf::from),
            admin_url: readiness(home, config).ok().and_then(|ready| ready.base),
        })
    }

    /// Profil-JSON, wie `parseServerProfile` der App es erwartet.
    pub(crate) fn profile_json(&self, remote: &Path, tenant: &str) -> Result<String, &'static str> {
        let mut profile = json!({
            "version": 1,
            "label": format!("Harw {}", self.node_id),
            "endpoint": self.endpoint,
            "server_node_id": self.node_id,
            "server_public_key_hex": self.public_key_hex,
        });
        if let Some(onion) = self.client_onion(remote, tenant)? {
            profile["onion"] = json!(onion);
        }
        if let Some(url) = &self.admin_url {
            profile["admin_url"] = json!(url);
        }
        Ok(profile.to_string())
    }

    /// `harw://profile?req=<id>&data=<base64url Profil>`.
    pub(crate) fn deep_link(
        &self,
        request_id: &str,
        remote: &Path,
        tenant: &str,
    ) -> Result<String, &'static str> {
        let profile = self.profile_json(remote, tenant)?;
        Ok(format!(
            "harw://profile?req={request_id}&data={}",
            data_encoding::BASE64URL_NOPAD.encode(profile.as_bytes())
        ))
    }
}

#[cfg(test)]
mod setup_tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn server() -> ServerIdentity {
        ServerIdentity {
            node_id: "gateway".into(),
            public_key_hex: "07".repeat(ML_DSA_65_PUBLIC_KEY_LEN),
            endpoint: "127.0.0.1:1".into(),
            onion_locator_file: None,
            rollover_config: None,
            admin_url: None,
        }
    }

    fn request(created_ms: u64) -> Pending {
        let public_key = vec![3; ML_DSA_65_PUBLIC_KEY_LEN];
        Pending {
            id: "ab".repeat(16),
            node_id: derived_node_id(&public_key),
            public_key,
            label: "phone".into(),
            ip: "127.0.0.1".into(),
            created_ms,
            deadline: Instant::now() + REQUEST_TTL,
            approval: None,
        }
    }

    fn store(home: &Path, pending: &Pending) -> Result<(), String> {
        PendingStore::open(home, &server(), "mobile")?.save(std::slice::from_ref(pending))
    }

    #[test]
    fn setup_reads_only_an_open_request_and_creates_nothing() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let now = unix_ms().ok_or("clock")?;
        let fresh = request(now);
        assert!(pending_for_setup(home, "mobile", &fresh.node_id).is_err());
        assert_eq!(std::fs::read_dir(home)?.count(), 0);

        store(home, &fresh)?;
        std::fs::remove_file(admin_dir(home).join(PENDING_LOCK))?;
        let (binding, found) = pending_for_setup(home, "mobile", &fresh.node_id)?;
        assert_eq!(binding, setup_binding(&server(), "mobile"));
        assert_ne!(binding, setup_binding(&server(), "other"));
        assert_eq!(found.public_key, fresh.public_key);
        assert!(!admin_dir(home).join(PENDING_LOCK).exists());
        assert!(pending_for_setup(home, "mobile", "phone-other").is_err());

        store(home, &request(now - REQUEST_TTL_MS))?;
        assert!(pending_for_setup(home, "mobile", &fresh.node_id).is_err());
        let mut decided = fresh;
        decided.approval = Some(RecordedApproval {
            tier: SETUP_TIER,
            approve_optin: false,
            phase: ApprovalPhase::Applying,
        });
        store(home, &decided)?;
        assert!(pending_for_setup(home, "mobile", &decided.node_id).is_err());
        Ok(())
    }

    #[test]
    fn setup_approves_the_reviewed_key_once_with_the_least_tier() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        std::fs::create_dir(&home)?;
        let remote = temp.path().join("remote");
        std::fs::create_dir(&remote)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&remote, std::fs::Permissions::from_mode(0o700))?;
        }
        let pending = request(unix_ms().ok_or("clock")?);
        store(&home, &pending)?;
        let approve =
            |key: &[u8]| approve_for_setup(&home, &remote, &server(), "mobile", &pending.id, key);
        assert!(approve(&[4; ML_DSA_65_PUBLIC_KEY_LEN]).is_err());
        assert!(!remote.join(PEERS_FILE).exists());
        {
            // A running admin page owns the store. Nothing is decided then.
            let _page = EnrollState::open(&home, &server(), "mobile")?;
            assert!(approve(&pending.public_key).is_err());
        }
        assert!(pending_for_setup(&home, "mobile", &pending.node_id).is_ok());
        approve(&pending.public_key)?;
        let records = approval_registry_records(&DeviceRegistry::new(&remote))?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tier, PermissionTier::Observer);
        assert!(!records[0].approve_optin);
        let pins = std::fs::read_to_string(remote.join(PEERS_FILE))?;
        // A recorded decision is read back, never applied again.
        approve(&pending.public_key)?;
        assert_eq!(std::fs::read_to_string(remote.join(PEERS_FILE))?, pins);
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn the_snapshot_shows_only_open_requests_of_this_server() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let now = unix_ms().ok_or("clock")?;
        // Without a list there is nothing to wait for, and nothing is created.
        assert!(waiting_snapshot(home, &server(), "mobile")?.is_empty());
        assert_eq!(std::fs::read_dir(home)?.count(), 0);

        let fresh = request(now);
        store(home, &fresh)?;
        std::fs::remove_file(admin_dir(home).join(PENDING_LOCK))?;
        let waiting = waiting_snapshot(home, &server(), "mobile")?;
        let [found] = waiting.as_slice() else {
            return Err("one waiting device".into());
        };
        assert_eq!(found.node.as_str(), fresh.node_id);
        assert_eq!(found.public_key_hex, hex_of(&fresh.public_key));
        assert_eq!(found.label, fresh.label);
        assert!(!admin_dir(home).join(PENDING_LOCK).exists());

        // A list of another server or tenant is an error, never an empty list.
        let mut other = server();
        other.node_id = "other-gateway".into();
        assert!(waiting_snapshot(home, &other, "mobile").is_err());
        assert!(waiting_snapshot(home, &server(), "other").is_err());

        let path = admin_dir(home).join(PENDING_FILE);
        let data = std::fs::read(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        assert!(waiting_snapshot(home, &server(), "mobile").is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        std::fs::write(&path, vec![b' '; MAX_PENDING_BYTES + 1])?;
        assert!(waiting_snapshot(home, &server(), "mobile").is_err());
        std::fs::write(&path, &data)?;
        assert_eq!(waiting_snapshot(home, &server(), "mobile")?.len(), 1);

        store(home, &request(now - REQUEST_TTL_MS))?;
        assert!(waiting_snapshot(home, &server(), "mobile")?.is_empty());
        let mut decided = fresh;
        decided.approval = Some(RecordedApproval {
            tier: SETUP_TIER,
            approve_optin: false,
            phase: ApprovalPhase::Applying,
        });
        store(home, &decided)?;
        assert!(waiting_snapshot(home, &server(), "mobile")?.is_empty());
        Ok(())
    }

    #[test]
    fn a_new_row_keeps_every_other_line_and_never_repeats_a_device() -> TestResult {
        let temp = tempfile::tempdir()?;
        let remote = temp.path();
        let registry = DeviceRegistry::new(remote);
        // An edit by hand left no final line break.
        let old = "# devices\nboss-node|boss|mobile|owner|active|Boss";
        std::fs::write(registry.path(), old)?;
        let pending = request(0);
        let record = approved_record("mobile", &pending, PermissionTier::Observer, false)?;
        add_pin(remote, &record, (&pending).into())?;
        add_record(remote, &record)?;
        let text = format!("{old}\n{}\n", record.render());
        assert_eq!(std::fs::read_to_string(registry.path())?, text);
        registry.mark_revoked(&record.device)?;
        let revoked = std::fs::read_to_string(registry.path())?;
        assert!(add_pin(remote, &record, (&pending).into()).is_err());
        assert!(add_record(remote, &record).is_err());
        assert_eq!(std::fs::read_to_string(registry.path())?, revoked);
        Ok(())
    }
}
