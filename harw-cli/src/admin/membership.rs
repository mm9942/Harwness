//! Explicit local Administrative membership issuance, independent of Gateway
//! access policy. A membership is never accepted from a peer, label, or login.

use std::collections::HashSet;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, open_beneath, open_dir_nofollow, write_atomic_with_outcome,
};
use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_session_host::{
    ClientIdentity, HostError,
    membership::{UserMembershipResolver, VerifiedUserMembership},
    uia_grants::AssistantMembershipGate,
};
use harw_types::{
    AuthStrength, DeviceId, NodeId, PermissionTier, PrincipalKind, TenantId, TrustZone,
};
use serde::{Deserialize, Serialize};

use crate::cli::AdminMembershipAction;

const FORMAT: u8 = 1;
const FILE: &str = "user-device-membership-v1.json";
const LOCK: &str = "user-device-membership-v1.lock";
const MAX_POLICY_BYTES: usize = 1024 * 1024;
const MAX_STORE_BYTES: u64 = 256 * 1024;
const MAX_BINDINGS: usize = 256;

type Result<T> = std::result::Result<T, String>;

/// The gateway-owned typed identifiers and full peer pin, not account claims
/// supplied by an enrolled device. Store pathname comes only from the profile.
#[derive(Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DeviceBinding {
    device: DeviceId,
    node: NodeId,
    tenant: TenantId,
    fingerprint: [u8; 32],
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    user: String,
    device: DeviceBinding,
    issued_revision: u64,
    revoked_revision: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u8,
    revision: u64,
    bindings: Vec<Binding>,
}

pub(crate) struct Registry {
    path: PathBuf,
    dir: File,
}

/// One enrolled device and the membership row of its exact current binding,
/// as the guided setup reviews them. Serialized for comparison only.
#[derive(PartialEq, Eq, Serialize)]
pub(crate) struct MembershipView {
    pub(crate) device: String,
    pub(crate) node: String,
    pub(crate) tenant: String,
    /// The full pin of the public key in hexadecimal.
    pub(crate) fingerprint: String,
    pub(crate) tier: PermissionTier,
    pub(crate) approve_optin: bool,
    pub(crate) revision: u64,
    pub(crate) row: MembershipRow,
    /// Users with an active membership in this tenant, sorted.
    pub(crate) users: Vec<String>,
}

#[derive(PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MembershipRow {
    Missing,
    Active {
        user: String,
        issued: u64,
    },
    Revoked,
    /// The device still has an active row for another node, tenant or key.
    OtherBinding,
}

/// One enrolled device with a pinned key and its issued membership, also when
/// its role has ended. An administrative view, never authority.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) struct AccessMember {
    pub(crate) record: DeviceRecord,
    pub(crate) key_fingerprint: [u8; 32],
    /// The role of the device has ended.
    pub(crate) ended: bool,
    pub(crate) member: Option<VerifiedUserMembership>,
    /// Without a membership: a revoked row of this exact binding or an active
    /// row of another binding, so that none can be issued now.
    pub(crate) barred: bool,
}

fn registry_error() -> String {
    "Die Mitgliedschaftsdatei konnte nicht sicher gelesen oder geschrieben werden.".into()
}

fn policy_error() -> String {
    "Genau ein aktives Gerät mit einem gültigen Gateway-Pin im aktuellen Profil wird benötigt."
        .into()
}

fn safe_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

fn valid_user(s: &str) -> bool {
    s.strip_prefix("u_").is_some_and(|id| {
        id.len() == 32
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && id.bytes().any(|b| b != b'0')
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn fingerprint(s: &str) -> Result<[u8; 32]> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Der vollständige 64-stellige Schlüsselfingerabdruck ist erforderlich.".into());
    }
    let mut out = [0; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| policy_error())?;
    }
    if out == [0; 32] {
        return Err(policy_error());
    }
    Ok(out)
}

impl DeviceBinding {
    fn parse(device: String, node: String, tenant: String, fingerprint_hex: &str) -> Result<Self> {
        if ![device.as_str(), node.as_str(), tenant.as_str()]
            .into_iter()
            .all(safe_id)
        {
            return Err("Ungültige Geräte-, Node- oder Mandanten-ID.".into());
        }
        Ok(Self {
            device: DeviceId::try_from_str(device).map_err(|_| policy_error())?,
            node: NodeId::try_from_str(node).map_err(|_| policy_error())?,
            tenant: TenantId::try_from_str(tenant).map_err(|_| policy_error())?,
            fingerprint: fingerprint(fingerprint_hex)?,
        })
    }
}

impl State {
    fn validate(&self) -> Result<()> {
        if self.version != FORMAT || self.bindings.len() > MAX_BINDINGS {
            return Err(registry_error());
        }
        let mut tuples = HashSet::new();
        let mut active_devices = HashSet::new();
        let mut user_tenants = std::collections::HashMap::new();
        let mut revisions = HashSet::new();
        for row in &self.bindings {
            let key = &row.device;
            if !valid_user(&row.user)
                || ![key.device.as_str(), key.node.as_str(), key.tenant.as_str()]
                    .into_iter()
                    .all(safe_id)
                || key.fingerprint == [0; 32]
                || !tuples.insert(key)
                || row.issued_revision == 0
                || !revisions.insert(row.issued_revision)
                || row.issued_revision > self.revision
            {
                return Err(registry_error());
            }
            let tenant = user_tenants.entry(row.user.as_str()).or_insert(&key.tenant);
            if *tenant != &key.tenant {
                return Err(registry_error());
            }
            if let Some(revoked) = row.revoked_revision {
                if revoked <= row.issued_revision
                    || revoked > self.revision
                    || !revisions.insert(revoked)
                {
                    return Err(registry_error());
                }
            } else if !active_devices.insert(&key.device) {
                return Err(registry_error());
            }
        }
        if u64::try_from(revisions.len()).ok() != Some(self.revision) {
            return Err(registry_error());
        }
        Ok(())
    }

    fn next_revision(&self) -> Result<u64> {
        self.revision.checked_add(1).ok_or_else(registry_error)
    }

    fn mint_user(&self) -> Result<String> {
        for _ in 0..8 {
            let mut nonce = [0; 16];
            getrandom::fill(&mut nonce).map_err(|_| registry_error())?;
            if nonce == [0; 16] {
                continue;
            }
            let minted = format!("u_{}", hex(&nonce));
            if self.bindings.iter().all(|row| row.user != minted) {
                return Ok(minted);
            }
        }
        Err(registry_error())
    }
}

impl Registry {
    pub(crate) fn open(path: PathBuf) -> Result<Self> {
        let dir = File::from(open_dir_nofollow(&path).map_err(|_| registry_error())?);
        ensure_owned_directory(&dir).map_err(|_| registry_error())?;
        if dir.metadata().map_err(|_| registry_error())?.mode() & 0o077 != 0 {
            return Err(registry_error());
        }
        Ok(Self { path, dir })
    }

    fn require_pinned_path(&self) -> Result<()> {
        let current = Self::open(self.path.clone())?;
        let a = self.dir.metadata().map_err(|_| registry_error())?;
        let b = current.dir.metadata().map_err(|_| registry_error())?;
        if a.dev() != b.dev() || a.ino() != b.ino() {
            return Err(registry_error());
        }
        Ok(())
    }

    fn private_file(file: &File) -> Result<()> {
        ensure_private_regular(file).map_err(|_| registry_error())?;
        if file.metadata().map_err(|_| registry_error())?.nlink() != 1 {
            return Err(registry_error());
        }
        Ok(())
    }

    fn lock(&self) -> Result<File> {
        let file = open_beneath(
            self.dir.as_fd(),
            Path::new(LOCK),
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )
        .map_err(|_| registry_error())?;
        Self::private_file(&file)?;
        file.try_lock()
            .map_err(|_| "Die lokale Mitgliedschaftsverwaltung ist belegt.".to_owned())?;
        Ok(file)
    }

    /// Read without creating files or mutating the directory. A missing
    /// stable writer lock with an existing store is not trustworthy.
    fn read_lock(&self) -> std::result::Result<Option<File>, HostError> {
        let file = match open_beneath(self.dir.as_fd(), Path::new(LOCK), OpenMode::read_only()) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return match open_beneath(self.dir.as_fd(), Path::new(FILE), OpenMode::read_only())
                {
                    Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
                    _ => Err(member_storage()),
                };
            }
            Err(_) => return Err(member_storage()),
        };
        Self::private_file(&file).map_err(|_| member_storage())?;
        file.try_lock_shared()
            .map_err(|_| HostError::Busy("User membership store is busy".into()))?;
        Ok(Some(file))
    }

    fn load(&self) -> Result<State> {
        let file = match open_beneath(self.dir.as_fd(), Path::new(FILE), OpenMode::read_only()) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(State {
                    version: FORMAT,
                    revision: 0,
                    bindings: Vec::new(),
                });
            }
            Err(_) => return Err(registry_error()),
        };
        Self::private_file(&file)?;
        let len = file.metadata().map_err(|_| registry_error())?.len();
        if !(2..=MAX_STORE_BYTES).contains(&len) {
            return Err(registry_error());
        }
        let mut bytes = Vec::new();
        file.take(MAX_STORE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| registry_error())?;
        if u64::try_from(bytes.len()).ok() != Some(len) {
            return Err(registry_error());
        }
        let state: State = serde_json::from_slice(&bytes).map_err(|_| registry_error())?;
        state.validate()?;
        Ok(state)
    }

    fn save(&self, state: &State) -> Result<()> {
        state.validate()?;
        let wire = serde_json::to_vec(state).map_err(|_| registry_error())?;
        if u64::try_from(wire.len()).map_err(|_| registry_error())? > MAX_STORE_BYTES {
            return Err(registry_error());
        }
        self.require_pinned_path()?;
        let uncertain = || {
            "Der Schreibstatus ist unklar. Prüfe die Mitgliedschaft erneut; nichts automatisch wiederholen.".to_owned()
        };
        match write_atomic_with_outcome(&self.path.join(FILE), &wire, AtomicWriteOptions::private())
            .map_err(|_| registry_error())?
        {
            AtomicWriteOutcome::Committed => self.dir.sync_all().map_err(|_| uncertain()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(uncertain()),
        }
    }

    /// Mirrors current Gateway input sources; it grants neither a successful
    /// handshake nor privilege. A future live consumer must additionally
    /// match the actual authenticated transport's node and key fingerprint.
    fn current_device(&self, device: &DeviceId) -> Result<DeviceBinding> {
        self.current_policy(device).map(|(binding, _)| binding)
    }

    /// Resolve the locally issued membership of one operator-selected device.
    /// An effect still needs the applicable policy guards and separate authorization.
    #[cfg(any(
        feature = "owner-placement-hub",
        all(target_os = "linux", feature = "onion")
    ))]
    pub(crate) fn owner_provisioning_membership(
        &self,
        device: &DeviceId,
    ) -> Result<VerifiedUserMembership> {
        let _reader = self
            .read_lock()
            .map_err(|error| error.to_string())?
            .ok_or_else(policy_error)?;
        let enrolled = self.current_device(device)?;
        let state = self.load()?;
        let row = state
            .bindings
            .iter()
            .find(|row| row.revoked_revision.is_none() && row.device == enrolled)
            .ok_or_else(policy_error)?;
        if self.current_device(device)? != enrolled {
            return Err(policy_error());
        }
        Ok(VerifiedUserMembership {
            user_id: row.user.clone(),
            tenant: enrolled.tenant,
            device: enrolled.device,
            node: enrolled.node,
            key_fingerprint: enrolled.fingerprint,
            issued_revision: row.issued_revision,
        })
    }

    /// Every unrevoked, unambiguous and pinned device, also with an ended role.
    /// An administrative view for reviews. Unlike the lookups of live access it
    /// is never evidence of a right.
    ///
    /// # Errors
    /// `Busy` while the membership store is written, `Storage` when one of the
    /// policy files cannot be read in full.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) fn access_members(&self) -> std::result::Result<Vec<AccessMember>, HostError> {
        self.require_pinned_path().map_err(|_| member_storage())?;
        let reader = self.read_lock()?;
        let scan = DeviceRegistry::new(&self.path)
            .scan_bounded(MAX_POLICY_BYTES)
            .map_err(|_| member_storage())?;
        if !scan.rejected.is_empty() {
            return Err(member_storage());
        }
        let bindings = match &reader {
            Some(_) => self.load().map_err(|_| member_storage())?.bindings,
            None => Vec::new(),
        };
        let peers = crate::session_serve_remote::read_peer_pins(
            &self.path.join(crate::session_listener::PEERS_FILE),
        )
        .map_err(|_| member_storage())?;
        let pins = crate::session_listener::peer_key_fingerprints(&peers);
        let mut members = Vec::new();
        for record in scan.known() {
            let rivals = scan
                .known()
                .filter(|other| other.node_id == record.node_id || other.device == record.device)
                .count();
            let safe = [
                record.device.as_str(),
                record.node_id.as_str(),
                record.tenant.as_str(),
            ]
            .into_iter()
            .all(safe_id);
            let Some(key) = pins
                .get(record.node_id.as_str())
                .copied()
                .filter(|key| *key != [0; 32] && rivals == 1 && safe && !record.revoked)
            else {
                continue;
            };
            let binding = DeviceBinding {
                device: record.device.clone(),
                node: record.node_id.clone(),
                tenant: record.tenant.clone(),
                fingerprint: key,
            };
            let member = bindings
                .iter()
                .find(|row| row.revoked_revision.is_none() && row.device == binding)
                .map(|row| VerifiedUserMembership {
                    user_id: row.user.clone(),
                    tenant: binding.tenant.clone(),
                    device: binding.device.clone(),
                    node: binding.node.clone(),
                    key_fingerprint: key,
                    issued_revision: row.issued_revision,
                });
            let barred = member.is_none()
                && bindings.iter().any(|row| {
                    row.device == binding
                        || (row.revoked_revision.is_none() && row.device.device == binding.device)
                });
            members.push(AccessMember {
                record: record.clone(),
                key_fingerprint: key,
                ended: scan.expired.contains(record),
                member,
                barred,
            });
        }
        Ok(members)
    }

    /// Count a reviewed device without a membership as belonging to `user_id`,
    /// who already has one in the same tenant. Repeating it returns the same
    /// membership. A revoked membership of this exact device stays refused.
    ///
    /// # Errors
    /// Refuses another key than the reviewed one, an unknown user and any
    /// other membership of this device.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) fn issue_same_owner(
        &self,
        device: &DeviceId,
        expected_key_fingerprint: [u8; 32],
        user_id: &str,
    ) -> Result<VerifiedUserMembership> {
        let expected = self.current_device(device)?;
        if expected.fingerprint != expected_key_fingerprint {
            return Err(policy_error());
        }
        // For an existing row `issue` answers with the revision of the whole
        // store, so read the issued membership back.
        self.issue(expected, Some(user_id.to_owned()))?;
        self.owner_provisioning_membership(device)
    }

    /// Hold the writer lock for just these named recipients. The caller also
    /// keeps the Gateway policy lock across any publication effect. A change
    /// elsewhere in the registry requires a new roster review.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) fn rollover_memberships(
        &self,
        nodes: &[&str],
    ) -> Result<(File, u64, Vec<(VerifiedUserMembership, DeviceRecord)>)> {
        let reader = self
            .read_lock()
            .map_err(|_| policy_error())?
            .ok_or_else(policy_error)?;
        let state = self.load()?;
        let mut rows = Vec::with_capacity(nodes.len());
        for node in nodes {
            let mut matching = state
                .bindings
                .iter()
                .filter(|row| row.revoked_revision.is_none() && row.device.node.as_str() == *node);
            let row = matching.next().ok_or_else(policy_error)?;
            let (current, device) = self.current_policy(&row.device.device)?;
            if matching.next().is_some() || current != row.device {
                return Err(policy_error());
            }
            rows.push((
                VerifiedUserMembership {
                    user_id: row.user.clone(),
                    tenant: current.tenant,
                    device: current.device,
                    node: current.node,
                    key_fingerprint: current.fingerprint,
                    issued_revision: row.issued_revision,
                },
                device,
            ));
        }
        Ok((reader, state.revision, rows))
    }

    /// Keep enrollment, peer pins and the exact issued membership stable
    /// through the local placement write. Never wait for a competing writer.
    #[cfg(all(target_os = "linux", feature = "owner-placement-hub"))]
    pub(crate) fn with_owner_provisioning<T>(
        &self,
        member: &VerifiedUserMembership,
        effect: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let _policy = harw_node_listener::RegistryIdentityMapper::new(&self.path)
            .try_lock_human_policy()
            .map_err(|_| policy_error())?;
        let _reader = self
            .current_binding_guard(member)
            .map_err(|error| error.to_string())?
            .ok_or("Owner Hub: selected membership changed")?;
        effect()
    }

    fn current_policy(&self, device: &DeviceId) -> Result<(DeviceBinding, DeviceRecord)> {
        self.require_pinned_path()?;
        let registry = DeviceRegistry::new(&self.path);
        let scan = registry
            .scan_bounded(MAX_POLICY_BYTES)
            .map_err(|_| policy_error())?;
        if !scan.rejected.is_empty() {
            return Err(policy_error());
        }
        let mut matches = scan.records.iter().filter(|row| &row.device == device);
        let row = matches.next().ok_or_else(policy_error)?;
        if row.revoked
            || matches.next().is_some()
            || scan
                .records
                .iter()
                .filter(|other| other.node_id == row.node_id)
                .count()
                != 1
        {
            return Err(policy_error());
        }
        let DeviceRecord {
            device,
            node_id,
            tenant,
            ..
        } = row;
        if ![device.as_str(), node_id.as_str(), tenant.as_str()]
            .into_iter()
            .all(safe_id)
        {
            return Err(policy_error());
        }
        let peers = crate::session_serve_remote::read_peer_pins(
            &self.path.join(crate::session_listener::PEERS_FILE),
        )
        .map_err(|_| policy_error())?;
        let mut keys = crate::session_listener::peer_key_fingerprints(&peers);
        let fingerprint = keys
            .remove(node_id.as_str())
            .filter(|key| *key != [0; 32])
            .ok_or_else(policy_error)?;
        self.require_pinned_path()?;
        Ok((
            DeviceBinding {
                device: device.clone(),
                node: node_id.clone(),
                tenant: tenant.clone(),
                fingerprint,
            },
            row.clone(),
        ))
    }

    /// Read-only, also without a store or its lock file.
    pub(crate) fn setup_view(&self, device: &DeviceId) -> Result<MembershipView> {
        let _reader = self.read_lock().map_err(|error| error.to_string())?;
        let (binding, record) = self.current_policy(device)?;
        let state = self.load()?;
        let row = match state.bindings.iter().find(|row| row.device == binding) {
            Some(row) if row.revoked_revision.is_none() => MembershipRow::Active {
                user: row.user.clone(),
                issued: row.issued_revision,
            },
            Some(_) => MembershipRow::Revoked,
            None if state
                .bindings
                .iter()
                .any(|row| row.revoked_revision.is_none() && &row.device.device == device) =>
            {
                MembershipRow::OtherBinding
            }
            None => MembershipRow::Missing,
        };
        let mut users: Vec<String> = state
            .bindings
            .iter()
            .filter(|row| row.revoked_revision.is_none() && row.device.tenant == binding.tenant)
            .map(|row| row.user.clone())
            .collect();
        users.sort();
        users.dedup();
        Ok(MembershipView {
            device: binding.device.as_str().to_owned(),
            node: binding.node.as_str().to_owned(),
            tenant: binding.tenant.as_str().to_owned(),
            fingerprint: hex(&binding.fingerprint),
            tier: record.tier,
            approve_optin: record.approve_optin,
            revision: state.revision,
            row,
            users,
        })
    }

    /// Issues the reviewed membership only while nothing has changed since
    /// the review. Without a user a new one is minted.
    pub(crate) fn issue_for_setup(
        &self,
        home: &Path,
        device: &DeviceId,
        reviewed: &MembershipView,
        user: Option<String>,
    ) -> Result<(String, u64)> {
        let expected = self.current_device(device)?;
        if self.setup_view(device)? != *reviewed
            || expected.node.as_str() != reviewed.node
            || expected.tenant.as_str() != reviewed.tenant
            || hex(&expected.fingerprint) != reviewed.fingerprint
            || user
                .as_ref()
                .is_some_and(|user| !reviewed.users.contains(user))
        {
            return Err(policy_error());
        }
        let (user, revision) = self.issue_at(expected, user, Some(reviewed.revision))?;
        super::audit::record(
            home,
            "device_membership_issue",
            "cli",
            serde_json::json!({"revision": revision}),
        );
        Ok((user, revision))
    }

    fn issue(&self, expected: DeviceBinding, user: Option<String>) -> Result<(String, u64)> {
        self.issue_at(expected, user, None)
    }

    fn issue_at(
        &self,
        expected: DeviceBinding,
        user: Option<String>,
        reviewed: Option<u64>,
    ) -> Result<(String, u64)> {
        let _writer = self.lock()?;
        if self.current_device(&expected.device)? != expected {
            return Err(policy_error());
        }
        let mut state = self.load()?;
        if reviewed.is_some_and(|revision| revision != state.revision) {
            return Err("Mitgliedschaften seit der Prüfung geändert. Erneut prüfen.".into());
        }
        if let Some(row) = state.bindings.iter().find(|row| row.device == expected) {
            if row.revoked_revision.is_none() && user.as_ref() == Some(&row.user) {
                return Ok((row.user.clone(), state.revision));
            }
            return Err(
                "Für diese exakte Gerätebindung besteht bereits ein Eintrag oder Widerruf.".into(),
            );
        }
        if state.bindings.len() >= MAX_BINDINGS
            || state
                .bindings
                .iter()
                .any(|row| row.revoked_revision.is_none() && row.device.device == expected.device)
        {
            return Err(
                "Mitgliedschaftsgrenze erreicht oder das Gerät ist schon anders gebunden.".into(),
            );
        }
        let user = match user {
            Some(id)
                if valid_user(&id)
                    && state
                        .bindings
                        .iter()
                        .any(|row| row.user == id && row.device.tenant == expected.tenant) =>
            {
                id
            }
            Some(_) => {
                return Err("Keine lokal ausgestellte Benutzer-ID für diesen Mandanten.".into());
            }
            None => state.mint_user()?,
        };
        let revision = state.next_revision()?;
        state.revision = revision;
        state.bindings.push(Binding {
            user: user.clone(),
            device: expected.clone(),
            issued_revision: revision,
            revoked_revision: None,
        });
        // A concurrent external enrollment change is never silently adopted.
        if self.current_device(&expected.device)? != expected {
            return Err(policy_error());
        }
        self.save(&state)?;
        Ok((user, revision))
    }

    fn revoke(&self, expected: &DeviceBinding, user: &str) -> Result<u64> {
        let _writer = self.lock()?;
        let mut state = self.load()?;
        let index = state
            .bindings
            .iter()
            .position(|row| row.user == user && &row.device == expected)
            .ok_or_else(|| "Keine exakt passende ausgestellte Mitgliedschaft.".to_owned())?;
        // Still allowed after the original device or pin was retired.
        if state.bindings[index].revoked_revision.is_some() {
            return Ok(state.revision);
        }
        let revision = state.next_revision()?;
        state.revision = revision;
        state.bindings[index].revoked_revision = Some(revision);
        self.save(&state)?;
        Ok(revision)
    }
}

fn member_storage() -> HostError {
    HostError::Storage("User membership authority unavailable".into())
}

impl Registry {
    fn resolve_member(
        &self,
        identity: &ClientIdentity,
        revision: Option<u64>,
    ) -> std::result::Result<Option<VerifiedUserMembership>, HostError> {
        if identity.zone != TrustZone::Remote
            || identity.strength != AuthStrength::MutualTls
            || identity.agent.is_some()
            || identity.principal.kind() != PrincipalKind::Human
        {
            return Err(HostError::Denied(
                "User membership requires enrolled remote transport".into(),
            ));
        }
        let device = identity.device.as_ref().ok_or(HostError::Revoked)?;
        self.require_pinned_path().map_err(|_| member_storage())?;
        let lock = self.read_lock()?;
        // Rebuild the policy from the same trusted inputs as Gateway auth,
        // but use the actual handshake fingerprint, never a new pin as proof.
        let authorize = || -> std::result::Result<DeviceBinding, HostError> {
            let (binding, record) = self
                .current_policy(device)
                .map_err(|_| HostError::Revoked)?;
            if !record.authorizes_identity(identity)
                || identity.authenticated_key_fingerprint != Some(binding.fingerprint)
            {
                return Err(HostError::Revoked);
            }
            Ok(binding)
        };
        let admitted = authorize()?;
        let Some(_reader) = lock else {
            return Ok(None);
        };
        let state = self.load().map_err(|_| member_storage())?;
        if revision.is_some_and(|expected| state.revision != expected) {
            return Ok(None);
        }
        let Some(row) = state
            .bindings
            .iter()
            .find(|row| row.device == admitted && row.revoked_revision.is_none())
        else {
            return Ok(None);
        };
        if authorize()? != admitted {
            return Err(HostError::Revoked);
        }
        Ok(Some(VerifiedUserMembership {
            user_id: row.user.clone(),
            tenant: admitted.tenant,
            device: admitted.device,
            node: admitted.node,
            key_fingerprint: admitted.fingerprint,
            issued_revision: row.issued_revision,
        }))
    }

    /// Retain the membership policy lock across any use of this exact row.
    fn current_binding_guard(
        &self,
        binding: &VerifiedUserMembership,
    ) -> std::result::Result<Option<File>, HostError> {
        self.require_pinned_path().map_err(|_| member_storage())?;
        let Some(reader) = self.read_lock()? else {
            return Ok(None);
        };
        let Ok(enrolled) = self.current_device(&binding.device) else {
            return Ok(None);
        };
        if enrolled.device != binding.device
            || enrolled.node != binding.node
            || enrolled.tenant != binding.tenant
            || enrolled.fingerprint != binding.key_fingerprint
        {
            return Ok(None);
        }
        let state = self.load().map_err(|_| member_storage())?;
        let exists = state.bindings.iter().any(|row| {
            row.revoked_revision.is_none()
                && row.issued_revision == binding.issued_revision
                && row.user == binding.user_id
                && row.device == enrolled
        });
        if !exists
            || !self
                .current_device(&binding.device)
                .is_ok_and(|now| now == enrolled)
        {
            return Ok(None);
        }
        Ok(Some(reader))
    }
}

impl UserMembershipResolver for Registry {
    fn resolve_current(
        &self,
        identity: &ClientIdentity,
    ) -> std::result::Result<Option<VerifiedUserMembership>, HostError> {
        self.resolve_member(identity, None)
    }

    fn resolve_rollover(
        &self,
        identity: &ClientIdentity,
        policy_revision: u64,
    ) -> std::result::Result<Option<VerifiedUserMembership>, HostError> {
        self.resolve_member(identity, Some(policy_revision))
    }

    fn with_endpoint_members(
        &self,
        members: &[VerifiedUserMembership],
        write: &mut dyn FnMut() -> std::result::Result<(), harw_protocol::PortError>,
    ) -> std::result::Result<(), harw_protocol::PortError> {
        use harw_protocol::PortError;
        let (first, rest) = members.split_first().ok_or(PortError::Revoked)?;
        let _policy = self
            .current_binding_guard(first)
            .map_err(|_| PortError::Revoked)?
            .ok_or(PortError::Revoked)?;
        // The first shared lock excludes membership edits for the entire
        // directory. Each further binding must still exactly match its row.
        for member in rest {
            if member.tenant != first.tenant
                || member.user_id != first.user_id
                || self.current_binding_guard(member).ok().flatten().is_none()
            {
                return Err(PortError::Revoked);
            }
        }
        write()
    }

    fn binding_is_current(
        &self,
        binding: &VerifiedUserMembership,
    ) -> std::result::Result<bool, HostError> {
        Ok(self.current_binding_guard(binding)?.is_some())
    }

    /// Missing here ends a standing grant for good, so a device is left out
    /// only on proof. Any doubt about a listed device refuses the whole list.
    fn user_members(
        &self,
        member: &VerifiedUserMembership,
    ) -> std::result::Result<Vec<(VerifiedUserMembership, bool)>, HostError> {
        self.require_pinned_path().map_err(|_| member_storage())?;
        let _reader = self.read_lock()?.ok_or_else(member_storage)?;
        let read = || -> std::result::Result<_, HostError> {
            let scan = DeviceRegistry::new(&self.path)
                .scan_bounded(MAX_POLICY_BYTES)
                .map_err(|_| member_storage())?;
            if !scan.rejected.is_empty() {
                return Err(member_storage());
            }
            let peers = crate::session_serve_remote::read_peer_pins(
                &self.path.join(crate::session_listener::PEERS_FILE),
            )
            .map_err(|_| member_storage())?;
            Ok((
                scan,
                crate::session_listener::peer_key_fingerprints(&peers),
            ))
        };
        let policy = read()?;
        let (scan, pins) = &policy;
        let state = self.load().map_err(|_| member_storage())?;
        let mut rows = Vec::new();
        for row in state.bindings.iter().filter(|row| {
            row.revoked_revision.is_none()
                && row.user == member.user_id
                && row.device.tenant == member.tenant
        }) {
            let bound = &row.device;
            // Also devices whose role has ended: their row is not gone.
            let related: Vec<_> = scan
                .known()
                .filter(|record| record.device == bound.device || record.node_id == bound.node)
                .collect();
            let Some(record) = related.iter().copied().find(|record| {
                !record.revoked
                    && record.device == bound.device
                    && record.node_id == bound.node
                    && record.tenant == bound.tenant
            }) else {
                continue;
            };
            if related.len() != 1 {
                return Err(member_storage());
            }
            if pins.get(bound.node.as_str()) != Some(&bound.fingerprint) {
                continue;
            }
            let owner = record.tier == PermissionTier::Owner && !scan.expired.contains(record);
            rows.push((
                VerifiedUserMembership {
                    user_id: row.user.clone(),
                    tenant: bound.tenant.clone(),
                    device: bound.device.clone(),
                    node: bound.node.clone(),
                    key_fingerprint: bound.fingerprint,
                    issued_revision: row.issued_revision,
                },
                owner,
            ));
        }
        // An enrollment or pin change during the read proves nothing.
        if read()? != policy {
            return Err(member_storage());
        }
        self.require_pinned_path().map_err(|_| member_storage())?;
        if !rows.iter().any(|(row, _)| row == member) {
            return Err(HostError::Revoked);
        }
        Ok(rows)
    }
}

impl AssistantMembershipGate for Registry {
    fn with_current_member(
        &self,
        member: &VerifiedUserMembership,
        operation: &mut dyn FnMut() -> std::result::Result<(), HostError>,
    ) -> std::result::Result<(), HostError> {
        // The authenticated carrier holds its independent device and peer-pin
        // policy guard. Keep the membership writer excluded through the effect.
        let _reader = self
            .current_binding_guard(member)?
            .ok_or(HostError::Revoked)?;
        operation()
    }
}

#[cfg(feature = "direct-owner-placement")]
impl Registry {
    fn verified_service_member(
        &self,
        node: &NodeId,
        verified_key_fingerprint: [u8; 32],
    ) -> Option<(VerifiedUserMembership, DeviceRecord)> {
        if verified_key_fingerprint == [0; 32] || !safe_id(node.as_str()) {
            return None;
        }
        self.require_pinned_path().ok()?;
        let _reader = self.read_lock().ok()??;
        let scan = DeviceRegistry::new(&self.path)
            .scan_bounded(MAX_POLICY_BYTES)
            .ok()?;
        if !scan.rejected.is_empty() {
            return None;
        }
        let mut rows = scan.records.iter().filter(|row| &row.node_id == node);
        let enrolled = rows.next()?;
        if enrolled.revoked || rows.next().is_some() {
            return None;
        }
        let admitted = self.current_device(&enrolled.device).ok()?;
        if &admitted.node != node
            || admitted.tenant != enrolled.tenant
            || admitted.fingerprint != verified_key_fingerprint
        {
            return None;
        }
        let state = self.load().ok()?;
        let mut active = state
            .bindings
            .iter()
            .filter(|row| row.device == admitted && row.revoked_revision.is_none());
        let binding = active.next()?;
        let (current, record) = self.current_policy(&admitted.device).ok()?;
        if active.next().is_some() || current != admitted {
            return None;
        }
        Some((
            VerifiedUserMembership {
                user_id: binding.user.clone(),
                tenant: admitted.tenant,
                device: admitted.device,
                node: admitted.node,
                key_fingerprint: admitted.fingerprint,
                issued_revision: binding.issued_revision,
            },
            record,
        ))
    }

    #[cfg(feature = "onion-fleet")]
    pub(crate) fn fleet_owner(
        &self,
        node: &NodeId,
        fingerprint: [u8; 32],
    ) -> Option<harw_cloud_gateway::fleet::Member> {
        let (member, record) = self.verified_service_member(node, fingerprint)?;
        if record.tier != harw_types::PermissionTier::Owner {
            return None;
        }
        Some(harw_cloud_gateway::fleet::Member {
            tenant: member.tenant.as_str().into(),
            user: member.user_id,
            device: member.device.as_str().into(),
            node: member.node.as_str().into(),
            fingerprint: member.key_fingerprint,
            issued_revision: member.issued_revision,
        })
    }

    #[cfg(feature = "onion-fleet")]
    pub(crate) fn fleet_owner_for_device(
        &self,
        device: &DeviceId,
    ) -> Option<harw_cloud_gateway::fleet::Member> {
        let binding = self.current_device(device).ok()?;
        self.fleet_owner(&binding.node, binding.fingerprint)
            .filter(|member| member.device == device.as_str())
    }
}

/// Hub observe admission uses the existing profile's live, exact membership
/// authority. Session permission is deliberately left to the separate pinned
/// policy; this callback proves neither a session right nor a handshake.
#[cfg(feature = "direct-owner-placement")]
impl harw_cloud_gateway::owner_session_grants::DirectObserveMembershipSource for Registry {
    fn resolve_current(
        &self,
        caller: &harw_node_transport::AuthenticatedPeer,
        verified_key_fingerprint: [u8; 32],
    ) -> Option<harw_cloud_gateway::owner_session_grants::DirectObserveMembership> {
        use harw_cloud_gateway::owner_session_grants::DirectObserveMembership;
        use std::num::NonZeroU64;

        let (binding, _) =
            self.verified_service_member(&caller.node_id, verified_key_fingerprint)?;
        Some(DirectObserveMembership {
            tenant: binding.tenant.as_str().to_owned(),
            device: binding.device.as_str().to_owned(),
            authenticated_node: binding.node.as_str().to_owned(),
            key_fingerprint: verified_key_fingerprint,
            issued_revision: NonZeroU64::new(binding.issued_revision)?,
        })
    }
}

pub(super) fn run(home: &Path, action: AdminMembershipAction) -> Result<()> {
    let store = Registry::open(crate::session_serve_remote::remote_state_dir(home)?)?;
    match action {
        AdminMembershipAction::Inspect { device } => {
            if !safe_id(&device) {
                return Err(policy_error());
            }
            let id = DeviceId::try_from_str(device).map_err(|_| policy_error())?;
            let state = store.load()?;
            let enrolled = match store.current_device(&id) {
                Ok(exact) => {
                    println!(
                        "Gerät: {} · Node: {} · Mandant: {}",
                        exact.device.as_str(),
                        exact.node.as_str(),
                        exact.tenant.as_str()
                    );
                    println!("Vollständiger BLAKE3-Pin: {}", hex(&exact.fingerprint));
                    Some(exact)
                }
                Err(_) if state.bindings.iter().any(|row| row.device.device == id) => {
                    println!(
                        "Aktuelle Gateway-Gerätebindung nicht bestätigt. Nur gespeicherte Mitgliedschaften:"
                    );
                    // Do not present any saved row as a current grant in this branch.
                    None
                }
                Err(error) => return Err(error),
            };
            let mut present = false;
            for row in state.bindings.iter().filter(|row| row.device.device == id) {
                present = true;
                let membership = if row.revoked_revision.is_some() {
                    "widerrufen"
                } else if enrolled.as_ref() == Some(&row.device) {
                    "ausgestellt; aktuelle Gerätebindung stimmt überein"
                } else {
                    "ausgestellt; aktuelle Gerätebindung nicht bestätigt"
                };
                println!(
                    "{} · Node {} · Mandant {} · Pin {} · {membership}",
                    row.user,
                    row.device.node.as_str(),
                    row.device.tenant.as_str(),
                    hex(&row.device.fingerprint)
                );
            }
            if !present {
                println!("Keine ausgestellte Mitgliedschaft für dieses Gerät.");
            }
        }
        AdminMembershipAction::Issue {
            device,
            node,
            tenant,
            key_fingerprint,
            user,
        } => {
            let exact = DeviceBinding::parse(device, node, tenant, &key_fingerprint)?;
            let (subject, revision) = store.issue(exact, user)?;
            super::audit::record(
                home,
                "device_membership_issue",
                "cli",
                serde_json::json!({"revision": revision}),
            );
            println!(
                "Ausgestellte Benutzer-ID: {subject} · Revision {revision}. Keine Gateway-Berechtigung geändert."
            );
        }
        AdminMembershipAction::Revoke {
            device,
            node,
            tenant,
            key_fingerprint,
            user,
        } => {
            if !valid_user(&user) {
                return Err("Ungültige ausgestellte Benutzer-ID.".into());
            }
            let exact = DeviceBinding::parse(device, node, tenant, &key_fingerprint)?;
            let revision = store.revoke(&exact, &user)?;
            super::audit::record(
                home,
                "device_membership_revoke",
                "cli",
                serde_json::json!({"revision": revision}),
            );
            println!(
                "Mitgliedschaft widerrufen · Revision {revision}. Die Geräteanmeldung ist davon getrennt."
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    use crate::test_support::{TestResult, ctx};

    fn issued_membership() -> TestResult<(
        tempfile::TempDir,
        Registry,
        Registry,
        DeviceBinding,
        VerifiedUserMembership,
    )> {
        let directory = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .map_err(ctx("temporary membership authority"))?;
        let registry =
            Registry::open(directory.path().to_path_buf()).map_err(ctx("open registry"))?;
        let rival = Registry::open(directory.path().to_path_buf()).map_err(ctx("open writer"))?;
        let node = NodeId::try_from_str("phone").map_err(ctx("device node"))?;
        let device = DeviceId::try_from_str("handset").map_err(ctx("device identity"))?;
        let tenant = TenantId::try_from_str("profile-tenant").map_err(ctx("tenant"))?;
        DeviceRegistry::new(directory.path())
            .enroll(&DeviceRecord {
                node_id: node.clone(),
                device: device.clone(),
                tenant: tenant.clone(),
                tier: PermissionTier::Operator,
                revoked: false,
                label: "test device".into(),
                approve_optin: false,
            })
            .map_err(ctx("enroll test device"))?;
        let key = [7; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
        std::fs::write(
            directory.path().join(crate::session_listener::PEERS_FILE),
            format!("{} | {}\n", node.as_str(), hex(&key)),
        )
        .map_err(ctx("pin test device"))?;
        let enrolled = DeviceBinding {
            device,
            node,
            tenant,
            fingerprint: *blake3::hash(&key).as_bytes(),
        };
        let (user_id, issued_revision) = registry
            .issue(enrolled.clone(), None)
            .map_err(ctx("issue test membership"))?;
        let member = VerifiedUserMembership {
            user_id,
            tenant: enrolled.tenant.clone(),
            device: enrolled.device.clone(),
            node: enrolled.node.clone(),
            key_fingerprint: enrolled.fingerprint,
            issued_revision,
        };
        Ok((directory, registry, rival, enrolled, member))
    }

    #[cfg(all(target_os = "linux", feature = "owner-placement-hub"))]
    #[test]
    fn owner_provisioning_serializes_enrollment_and_membership_with_assignment() -> TestResult {
        let (_directory, registry, rival, enrolled, member) = issued_membership()?;
        let mut writes = 0;
        registry
            .with_owner_provisioning(&member, || {
                assert!(matches!(
                    rival.dir.try_lock(),
                    Err(std::fs::TryLockError::WouldBlock)
                ));
                assert!(rival.revoke(&enrolled, &member.user_id).is_err());
                writes += 1;
                Ok(())
            })
            .map_err(ctx("prepare while both policies are current"))?;

        let stale = VerifiedUserMembership {
            issued_revision: member.issued_revision + 1,
            ..member.clone()
        };
        assert!(
            registry
                .with_owner_provisioning(&stale, || {
                    writes += 1;
                    Ok(())
                })
                .is_err()
        );
        rival
            .dir
            .try_lock()
            .map_err(ctx("enrollment writer after assignment"))?;
        assert!(
            registry
                .with_owner_provisioning(&member, || {
                    writes += 1;
                    Ok(())
                })
                .is_err()
        );
        rival
            .dir
            .unlock()
            .map_err(ctx("release enrollment writer"))?;
        rival
            .revoke(&enrolled, &member.user_id)
            .map_err(ctx("revoke after assignment"))?;
        assert!(
            registry
                .with_owner_provisioning(&member, || {
                    writes += 1;
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(writes, 1);
        Ok(())
    }

    #[test]
    fn setup_reads_without_creating_files_and_issues_only_the_reviewed_state() -> TestResult {
        let (directory, registry, rival, enrolled, member) = issued_membership()?;
        let entries = || -> TestResult<usize> {
            Ok(std::fs::read_dir(directory.path())
                .map_err(ctx("list profile state"))?
                .count())
        };
        let device = &enrolled.device;
        let active = registry.setup_view(device).map_err(ctx("active view"))?;
        assert!(
            active.row
                == MembershipRow::Active {
                    user: member.user_id.clone(),
                    issued: member.issued_revision,
                }
        );
        assert_eq!(active.users, [member.user_id.clone()]);
        assert_eq!(active.fingerprint, hex(&enrolled.fingerprint));
        rival
            .revoke(&enrolled, &member.user_id)
            .map_err(ctx("revoke"))?;
        let revoked = registry.setup_view(device).map_err(ctx("revoked view"))?;
        assert!(revoked.row == MembershipRow::Revoked);
        assert!(revoked.users.is_empty());

        for file in [FILE, LOCK] {
            std::fs::remove_file(directory.path().join(file)).map_err(ctx("start afresh"))?;
        }
        let before = entries()?;
        let missing = registry.setup_view(device).map_err(ctx("missing view"))?;
        assert!(missing.row == MembershipRow::Missing);
        assert_eq!(missing.revision, 0);
        assert_eq!(entries()?, before);

        assert!(registry.issue_at(enrolled.clone(), None, Some(7)).is_err());
        assert!(!directory.path().join(FILE).exists());
        assert!(
            registry
                .issue_for_setup(directory.path(), device, &active, None)
                .is_err()
        );
        assert!(!directory.path().join(FILE).exists());
        let (_, revision) = registry
            .issue_at(enrolled, None, Some(missing.revision))
            .map_err(ctx("issue the reviewed state"))?;
        assert_eq!(revision, missing.revision + 1);
        Ok(())
    }

    #[test]
    fn assistant_membership_holds_writer_out_through_the_effect() -> TestResult {
        let (_directory, registry, rival, enrolled, member) = issued_membership()?;
        let issued_revision = member.issued_revision;
        let mut effects = 0;
        registry
            .with_current_member(&member, &mut || {
                assert!(rival.revoke(&enrolled, &member.user_id).is_err());
                effects += 1;
                Ok(())
            })
            .map_err(ctx("admit tested membership"))?;

        let stale = VerifiedUserMembership {
            issued_revision: issued_revision + 1,
            ..member.clone()
        };
        assert!(matches!(
            registry.with_current_member(&stale, &mut || {
                effects += 1;
                Ok(())
            }),
            Err(HostError::Revoked)
        ));
        rival
            .revoke(&enrolled, &member.user_id)
            .map_err(ctx("revoke after the effect"))?;
        assert!(matches!(
            registry.with_current_member(&member, &mut || {
                effects += 1;
                Ok(())
            }),
            Err(HostError::Revoked)
        ));
        assert_eq!(effects, 1);
        Ok(())
    }

    /// A second pinned device of the same user, with the Operator role.
    fn second_device(
        directory: &Path,
        registry: &Registry,
        member: &VerifiedUserMembership,
    ) -> TestResult<(DeviceBinding, VerifiedUserMembership)> {
        let key = [8; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
        let binding = DeviceBinding {
            device: DeviceId::try_from_str("slate").map_err(ctx("second device"))?,
            node: NodeId::try_from_str("tablet").map_err(ctx("second node"))?,
            tenant: member.tenant.clone(),
            fingerprint: *blake3::hash(&key).as_bytes(),
        };
        DeviceRegistry::new(directory)
            .enroll(&DeviceRecord {
                node_id: binding.node.clone(),
                device: binding.device.clone(),
                tenant: binding.tenant.clone(),
                tier: PermissionTier::Operator,
                revoked: false,
                label: "second device".into(),
                approve_optin: false,
            })
            .map_err(ctx("enroll second device"))?;
        let pins = directory.join(crate::session_listener::PEERS_FILE);
        let mut text = std::fs::read_to_string(&pins).map_err(ctx("read pins"))?;
        text.push_str(&format!("tablet | {}\n", hex(&key)));
        std::fs::write(&pins, text).map_err(ctx("pin second device"))?;
        let (user_id, issued_revision) = registry
            .issue(binding.clone(), Some(member.user_id.clone()))
            .map_err(ctx("issue second membership"))?;
        let second = VerifiedUserMembership {
            user_id,
            tenant: binding.tenant.clone(),
            device: binding.device.clone(),
            node: binding.node.clone(),
            key_fingerprint: binding.fingerprint,
            issued_revision,
        };
        Ok((binding, second))
    }

    #[test]
    fn user_members_state_the_current_owner_role_of_every_device() -> TestResult {
        let (directory, registry, rival, _, member) = issued_membership()?;
        let list = || {
            registry
                .user_members(&member)
                .map_err(ctx("devices of the user"))
        };
        assert!(list()? == [(member.clone(), false)]);
        let devices = DeviceRegistry::new(directory.path());
        devices
            .set_tier(&member.device, PermissionTier::Owner)
            .map_err(ctx("owner role"))?;
        assert!(list()? == [(member.clone(), true)]);

        let (binding, second) = second_device(directory.path(), &registry, &member)?;
        assert!(list()? == [(member.clone(), true), (second.clone(), false)]);
        // An ended role is no revocation: the device stays listed.
        devices
            .set_role_end(&second.device, Some(1))
            .map_err(ctx("end the role"))?;
        assert!(list()? == [(member.clone(), true), (second.clone(), false)]);

        rival
            .revoke(&binding, &second.user_id)
            .map_err(ctx("revoke second membership"))?;
        assert!(list()? == [(member.clone(), true)]);
        assert!(matches!(
            registry.user_members(&second),
            Err(HostError::Revoked)
        ));
        let stale = VerifiedUserMembership {
            issued_revision: member.issued_revision + 7,
            ..member.clone()
        };
        assert!(matches!(
            registry.user_members(&stale),
            Err(HostError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn an_unreadable_or_ambiguous_policy_is_never_a_shorter_device_list() -> TestResult {
        let (directory, registry, rival, _, member) = issued_membership()?;
        let (_, second) = second_device(directory.path(), &registry, &member)?;
        let both = [(member.clone(), false), (second.clone(), false)];
        let unknown = || {
            matches!(
                registry.user_members(&member),
                Err(HostError::Storage(_) | HostError::Busy(_))
            )
        };
        let devices = DeviceRegistry::new(directory.path());
        let original = std::fs::read_to_string(devices.path()).map_err(ctx("read devices"))?;

        std::fs::write(devices.path(), format!("{original}damaged line\n"))
            .map_err(ctx("damage devices"))?;
        assert!(unknown());

        // The second device twice, once under another node.
        let duplicate = DeviceRecord {
            node_id: NodeId::try_from_str("clone").map_err(ctx("other node"))?,
            device: second.device.clone(),
            tenant: second.tenant.clone(),
            tier: PermissionTier::Operator,
            revoked: false,
            label: "duplicate".into(),
            approve_optin: false,
        };
        std::fs::write(
            devices.path(),
            format!("{original}{}\n", duplicate.render()),
        )
        .map_err(ctx("duplicate device"))?;
        assert!(unknown());
        std::fs::write(devices.path(), &original).map_err(ctx("restore devices"))?;

        let pins = directory.path().join(crate::session_listener::PEERS_FILE);
        let keys = std::fs::read_to_string(&pins).map_err(ctx("read pins"))?;
        std::fs::remove_file(&pins).map_err(ctx("remove pins"))?;
        assert!(unknown());
        std::fs::write(&pins, keys).map_err(ctx("restore pins"))?;

        let writer = rival.lock().map_err(ctx("hold the writer lock"))?;
        assert!(unknown());
        drop(writer);
        assert!(
            registry
                .user_members(&member)
                .map_err(ctx("devices of the user"))?
                == both
        );
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn an_ended_role_keeps_its_membership_in_the_administrative_view() -> TestResult {
        let (directory, registry, rival, enrolled, member) = issued_membership()?;
        let view = || -> TestResult<AccessMember> {
            let mut rows = registry.access_members().map_err(ctx("access view"))?;
            assert_eq!(rows.len(), 1);
            crate::test_support::some_or(rows.pop(), "access member")
        };
        let before = view()?;
        assert!(!before.ended && !before.barred && before.member.as_ref() == Some(&member));
        assert_eq!(before.key_fingerprint, enrolled.fingerprint);

        let devices = DeviceRegistry::new(directory.path());
        devices
            .set_role_end(&enrolled.device, Some(1))
            .map_err(ctx("end the role"))?;
        assert!(
            registry
                .owner_provisioning_membership(&enrolled.device)
                .is_err()
        );
        let ended = view()?;
        assert!(ended.ended && ended.member.as_ref() == Some(&member));

        rival
            .revoke(&enrolled, &member.user_id)
            .map_err(ctx("revoke membership"))?;
        let revoked = view()?;
        assert!(revoked.member.is_none() && revoked.barred);

        devices
            .mark_revoked(&enrolled.device)
            .map_err(ctx("revoke device"))?;
        assert!(
            registry
                .access_members()
                .map_err(ctx("without the device"))?
                .is_empty()
        );
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn a_membership_of_the_same_owner_is_issued_once_for_the_reviewed_key() -> TestResult {
        let (directory, registry, rival, enrolled, member) = issued_membership()?;
        let second = DeviceRecord {
            node_id: NodeId::try_from_str("tablet").map_err(ctx("second node"))?,
            device: DeviceId::try_from_str("slate").map_err(ctx("second device"))?,
            tenant: enrolled.tenant.clone(),
            tier: PermissionTier::Observer,
            revoked: false,
            label: "second device".into(),
            approve_optin: false,
        };
        DeviceRegistry::new(directory.path())
            .enroll(&second)
            .map_err(ctx("enroll second device"))?;
        let key = [8; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
        let pins = directory.path().join(crate::session_listener::PEERS_FILE);
        let mut text = std::fs::read_to_string(&pins).map_err(ctx("read pins"))?;
        text.push_str(&format!("tablet | {}\n", hex(&key)));
        std::fs::write(&pins, text).map_err(ctx("pin second device"))?;
        let pin = *blake3::hash(&key).as_bytes();
        let issue = |pin, user: &str| registry.issue_same_owner(&second.device, pin, user);

        assert!(issue([9; 32], &member.user_id).is_err());
        assert!(issue(pin, "u_20000000000000000000000000000000").is_err());
        let first = issue(pin, &member.user_id).map_err(ctx("issue"))?;
        assert_eq!(first.user_id, member.user_id);
        assert!(first.issued_revision > member.issued_revision);
        assert!(issue(pin, &member.user_id).map_err(ctx("issue again"))? == first);

        let binding = DeviceBinding {
            device: second.device.clone(),
            node: second.node_id.clone(),
            tenant: second.tenant.clone(),
            fingerprint: pin,
        };
        rival
            .revoke(&binding, &member.user_id)
            .map_err(ctx("revoke"))?;
        assert!(issue(pin, &member.user_id).is_err());
        Ok(())
    }
}
