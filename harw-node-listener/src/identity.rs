//! Identity mapping: `AuthenticatedPeer` -> host `ClientIdentity` (S08).
//!
//! Never from the wire payload (W00 D4, ID-02, ID-04, ID-05): the mapper
//! reads only the already-authenticated node id and the device registry. The
//! tenant and the cap ceiling are host-fixed per device; remote identities
//! always carry a tenant (`ClientIdentity::validate` refuses otherwise).
//!
//! A valid node key proves *who* connects, never *what they may do*: the
//! [`PermissionTier`] comes only from the host-written registry record of
//! that device. A key without a record, with a revoked record, with an
//! ambiguous record or with an unreadable record is [`ListenerError::UnknownPeer`]
//! (default deny, nothing is guessed).
//!
//! # Registry format
//!
//! `<state_dir>/node-devices.conf`, one record per line, `#` starts a comment:
//!
//! ```text
//! node_id|device_id|tenant|tier|status|label
//! ```
//!
//! `tier` is `observer|operator|maintainer|owner`, `status` is `active` or
//! `revoked`. Malformed rows never grant authority; identity mapping rejects
//! a registry containing any malformed row. The bounded file is re-read on
//! every mapping, so a revocation written by
//! [`DeviceRegistry::mark_revoked`] takes effect for the next handshake
//! without a restart.
//!
//! # Role ends
//!
//! `<state_dir>/node-device-terms.json` can hold an owner-set end per device.
//! It is a separate file because older gateways refuse an unknown registry
//! field. A device without an entry keeps its role until it is revoked, and an
//! owner role never ends. From its end on a role grants nothing: the record
//! moves to [`RegistryScan::expired`]. A later end makes it valid again, unlike
//! a revocation. A damaged file ends every role except owner; only a missing
//! file means that no role ends.

mod role_terms;

use std::collections::HashSet;
use std::fs;
use std::future::Future;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;

use harw_node_transport::AuthenticatedPeer;
use harw_session_host::{ClientIdentity, ConnectionId, caps_for_tier, gateway_caps_for_tier};
use harw_types::{
    ApprovalActor, AuthStrength, DeviceId, IngressSurface, NodeId, PermissionTier, Principal,
    PrincipalKind, TenantId, TrustZone,
};

use crate::ListenerError;
use role_terms::{RoleTerms, TERMS_FILE, now_unix};

/// How long a policy check waits for a registry write in progress.
#[cfg(target_os = "linux")]
const POLICY_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(100);
/// Pause between two attempts to get the policy lock.
#[cfg(target_os = "linux")]
const POLICY_LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(5);

/// Fixed text without path, device or contents.
const TERMS_UNREADABLE: &str = "the stored role ends are unreadable or damaged";

/// File name of the device registry inside the state directory.
pub const REGISTRY_FILE: &str = "node-devices.conf";

/// Boxed future of one mapping.
pub type MapFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ClientIdentity, ListenerError>> + Send + 'a>>;

/// Maps an authenticated node peer to the identity the host admits against.
pub trait IdentityMapper: Send + Sync {
    /// Resolve `peer` for the new `connection`. Unknown, revoked or
    /// unenrolled peers fail with [`ListenerError::UnknownPeer`] (default
    /// deny); the result's tenant, caps, device and actor are host-derived.
    fn map(&self, peer: &AuthenticatedPeer, connection: ConnectionId) -> MapFuture<'_>;

    /// Check the current enrollment and pinned key for an authenticated human terminal peer.
    /// This does not issue terminal grants.
    fn terminal_identity_current(&self, _identity: &ClientIdentity) -> bool {
        false
    }

    /// Recheck current human enrollment and pin policy for the command route.
    fn operator_command_identity_current(&self, _identity: &ClientIdentity) -> bool {
        false
    }

    /// Recheck a previously authenticated file recipient against the current
    /// enrollment and pin policy before releasing catalog metadata or bytes.
    fn files_current(&self, _identity: &ClientIdentity) -> bool {
        false
    }

    /// Verify a current Owner role as well as the enrolled file recipient.
    fn files_owner_current(&self, _identity: &ClientIdentity) -> bool {
        false
    }

    /// Revalidate current pinned Owner identity, not a DoD or file grant.
    fn dod_owner_current(&self, _identity: &ClientIdentity) -> bool {
        false
    }

    /// Exact enrolled human and transport key for a dedicated client visit.
    /// Domain roles and per-operation grants remain independently required.
    fn client_domain_identity_current(&self, _identity: &ClientIdentity) -> bool {
        false
    }

    /// Confirm the exact human enrollment and peer pin for an Assistant write.
    fn personal_uia_submit_identity_current(&self, _identity: &ClientIdentity) -> bool {
        false
    }

    /// Hold canonical human identity and peer-pin policy stable across the
    /// route's currentness check and immediate effect.
    #[cfg(target_os = "linux")]
    fn with_human_policy(
        &self,
        _write: &mut dyn FnMut() -> Result<(), harw_protocol::PortError>,
    ) -> Result<(), harw_protocol::PortError> {
        Err(harw_protocol::PortError::Revoked)
    }
}

/// One enrolled device of the registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRecord {
    /// Node key identity the device authenticates with.
    pub node_id: NodeId,
    /// Enrolled device id.
    pub device: DeviceId,
    /// Host-fixed tenant.
    pub tenant: TenantId,
    /// Host-fixed permission tier (the cap ceiling derives from it).
    pub tier: PermissionTier,
    /// Revoked records never map.
    pub revoked: bool,
    /// Display label for presence.
    pub label: String,
    /// Per-device opt-in for `approval.respond` from a remote device
    /// (PL-68 §13). Off unless the registry line says `approve`; a tier alone
    /// never grants it.
    pub approve_optin: bool,
}

impl DeviceRecord {
    /// Whether an existing authenticated identity still has this exact policy.
    /// Connection ids are supplied by the listener, never by registry input.
    #[must_use]
    pub fn authorizes_identity(&self, identity: &ClientIdentity) -> bool {
        let expected = identity_of(self, identity.connection);
        !self.revoked
            && identity.principal == expected.principal
            && identity.tenant == expected.tenant
            && identity.caps == expected.caps
            && identity.device == expected.device
            && identity.authenticated_node == expected.authenticated_node
            && identity.actor == expected.actor
            && identity.label == expected.label
            && identity.zone == expected.zone
            && identity.strength == expected.strength
            && identity.agent.is_none()
    }

    /// Parse one registry line; `None` when blank, a comment or malformed.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let fields: Vec<&str> = line.split('|').map(str::trim).collect();
        let (node, device, tenant, tier, status, label, approve_optin) = match fields.as_slice() {
            [node, device, tenant, tier, status, label] => {
                (node, device, tenant, tier, status, label, false)
            }
            // The only accepted seventh field is the literal opt-in marker.
            [node, device, tenant, tier, status, label, "approve"] => {
                (node, device, tenant, tier, status, label, true)
            }
            _ => return None,
        };
        let tier = match *tier {
            "observer" => PermissionTier::Observer,
            "operator" => PermissionTier::Operator,
            "maintainer" => PermissionTier::Maintainer,
            "owner" => PermissionTier::Owner,
            _ => return None,
        };
        let revoked = match *status {
            "active" => false,
            "revoked" => true,
            _ => return None,
        };
        Some(Self {
            node_id: NodeId::try_from_str(*node).ok()?,
            device: DeviceId::try_from_str(*device).ok()?,
            tenant: TenantId::try_from_str(*tenant).ok()?,
            tier,
            revoked,
            label: (*label).to_owned(),
            approve_optin,
        })
    }

    /// The registry line of this record.
    #[must_use]
    pub fn render(&self) -> String {
        let tier = match self.tier {
            PermissionTier::Observer => "observer",
            PermissionTier::Operator => "operator",
            PermissionTier::Maintainer => "maintainer",
            PermissionTier::Owner => "owner",
        };
        format!(
            "{}|{}|{}|{tier}|{}|{}{}",
            self.node_id.as_str(),
            self.device.as_str(),
            self.tenant.as_str(),
            if self.revoked { "revoked" } else { "active" },
            self.label,
            if self.approve_optin { "|approve" } else { "" }
        )
    }
}

/// The device registry file under a state directory.
#[derive(Clone, Debug)]
pub struct DeviceRegistry {
    path: PathBuf,
}

impl DeviceRegistry {
    /// Registry of `state_dir`.
    #[must_use]
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join(REGISTRY_FILE),
        }
    }

    #[cfg(target_os = "linux")]
    fn policy_directory(&self) -> std::io::Result<fs::File> {
        let path = self.path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        harw_fsutil::open_dir_nofollow(path).map(fs::File::from)
    }

    /// Serialize canonical writes of enrollment and peer pins with a DoD
    /// decision. Callers must drop this guard before using registry mutators.
    /// This call waits without a limit: a caller that already holds this guard
    /// or the one of [`RegistryIdentityMapper::try_lock_human_policy`] blocks
    /// itself.
    #[cfg(target_os = "linux")]
    pub fn lock_policy_for_write(&self) -> std::io::Result<fs::File> {
        let directory = self.policy_directory()?;
        directory.lock()?;
        Ok(directory)
    }

    /// The lock for a change of one enrolled device. A missing directory has
    /// no devices.
    #[cfg(target_os = "linux")]
    fn lock_for_tier_change(&self) -> Result<fs::File, TierChangeError> {
        self.lock_policy_for_write().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                TierChangeError::UnknownDevice
            } else {
                tier_io(error)
            }
        })
    }

    fn terms_path(&self) -> PathBuf {
        self.path.with_file_name(TERMS_FILE)
    }

    /// The stored role ends for a read, `None` when the file is damaged.
    ///
    /// Every read calls this before it reads the registry. [`Self::set_role`]
    /// writes a lower role before its end, so the other order could combine
    /// the old higher role with the new longer end. Reads take no policy lock,
    /// because a caller may scan while it holds the exclusive one.
    fn terms_for_read(&self) -> Option<RoleTerms> {
        RoleTerms::load(&self.terms_path()).ok()
    }

    /// Append `record` (host-side enrollment; not reachable from the wire).
    /// The caller must not hold a guard of [`Self::lock_policy_for_write`] or
    /// [`RegistryIdentityMapper::try_lock_human_policy`].
    ///
    /// # Errors
    /// [`ListenerError::Io`] when the file cannot be written.
    pub fn enroll(&self, record: &DeviceRecord) -> Result<(), ListenerError> {
        #[cfg(target_os = "linux")]
        let _policy = self.lock_policy_for_write().map_err(io)?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(io)?;
        writeln!(file, "{}", record.render()).map_err(io)
    }

    /// Parsed records without the ones in [`RegistryScan::expired`] of
    /// [`Self::scan_bounded`]. A missing file is an empty registry.
    ///
    /// # Errors
    /// [`ListenerError::Io`] when the file exists but cannot be read. Damaged
    /// role ends are no error; they end every role except owner.
    pub fn records(&self) -> Result<Vec<DeviceRecord>, ListenerError> {
        let terms = self.terms_for_read();
        let records = match fs::read_to_string(&self.path) {
            Ok(text) => text.lines().filter_map(DeviceRecord::parse).collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io(error)),
        };
        Ok(withhold_ended(records, terms.as_ref(), now_unix()).0)
    }

    /// The single record of `node`. `None` when there is no record, more than
    /// one (ambiguity fails closed), or its role has ended.
    ///
    /// # Errors
    /// [`ListenerError::Io`] when the registry cannot be read.
    pub fn record_for(&self, node: &NodeId) -> Result<Option<DeviceRecord>, ListenerError> {
        let mut matching = self
            .records()?
            .into_iter()
            .filter(|record| &record.node_id == node);
        let first = matching.next();
        Ok(match (first, matching.next()) {
            (Some(record), None) => Some(record),
            _ => None,
        })
    }

    /// Mark every record of `device` revoked, keeping all other lines
    /// byte-for-byte. Returns how many records changed. Permanent: do not use
    /// it for a role that only ended. The caller must not hold a guard of
    /// [`Self::lock_policy_for_write`] or
    /// [`RegistryIdentityMapper::try_lock_human_policy`].
    ///
    /// # Errors
    /// [`ListenerError::Io`] when the registry cannot be read or rewritten.
    pub fn mark_revoked(&self, device: &DeviceId) -> Result<usize, ListenerError> {
        #[cfg(target_os = "linux")]
        let _policy = match self.lock_policy_for_write() {
            Ok(guard) => guard,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(io(error)),
        };
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(io(error)),
        };
        let mut changed = 0;
        let mut out = String::with_capacity(text.len());
        for line in text.lines() {
            match DeviceRecord::parse(line) {
                Some(mut record) if &record.device == device && !record.revoked => {
                    record.revoked = true;
                    changed += 1;
                    out.push_str(&record.render());
                }
                _ => out.push_str(line),
            }
            out.push('\n');
        }
        if changed > 0 {
            write_atomic(&self.path, &out).map_err(io)?;
        }
        Ok(changed)
    }

    /// Path of the registry file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The administrative view: every parsed record in file order, also when
    /// its role has ended, so this is no authority. `expired` names exactly
    /// the ended ones again.
    ///
    /// Also reports every line the parser discards (neither blank, nor a
    /// comment, nor a valid record) with its 1-based line number. Such a line
    /// still grants nothing; this only makes the silent drop visible.
    ///
    /// # Errors
    /// [`ListenerError::Io`] when the file exists but cannot be read. Damaged
    /// role ends are no error; they end every role except owner.
    pub fn scan(&self) -> Result<RegistryScan, ListenerError> {
        let terms = self.terms_for_read();
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(RegistryScan::default());
            }
            Err(error) => return Err(io(error)),
        };
        let mut scan = scan_text(&text);
        let ended = ended_flags(&scan.records, terms.as_ref(), now_unix());
        scan.expired = scan
            .records
            .iter()
            .zip(ended)
            .filter(|(_, ended)| *ended)
            .map(|(record, _)| record.clone())
            .collect();
        Ok(scan)
    }

    /// Read and parse at most `max_bytes` of registry data.
    ///
    /// Oversized input is refused in full, never returned as a partial list.
    /// Uses the same canonical parser and diagnostics as [`Self::scan`], but
    /// this is the view for authority: `records` contains no ended role.
    /// Overlap checks and listings must look at `expired` too.
    ///
    /// # Errors
    /// [`ListenerError::Io`] if the file is unreadable, invalid UTF-8, not a
    /// regular file, or exceeds the byte limit. A missing registry is empty.
    /// Damaged role ends are no error; they end every role except owner.
    pub fn scan_bounded(&self, max_bytes: usize) -> Result<RegistryScan, ListenerError> {
        let terms = self.terms_for_read();
        let file = match harw_fsutil::open_nofollow(&self.path, harw_fsutil::OpenMode::read_only())
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(RegistryScan::default());
            }
            Err(error) => return Err(io(error)),
        };
        let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        let metadata = file.metadata().map_err(io)?;
        if !metadata.is_file() || metadata.len() > limit {
            return Err(io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "device registry exceeds its read limit or is not a regular file",
            )));
        }
        let mut text = String::new();
        file.take(limit.saturating_add(1))
            .read_to_string(&mut text)
            .map_err(io)?;
        if text.len() > max_bytes {
            return Err(io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "device registry exceeds its read limit",
            )));
        }
        let mut scan = scan_text(&text);
        (scan.records, scan.expired) = withhold_ended(scan.records, terms.as_ref(), now_unix());
        Ok(scan)
    }

    /// Set the tier of the one record of `device`, rewriting only that line
    /// (all other lines, comments and line endings stay byte-for-byte) via a
    /// temporary file and `rename` (mode 0600 on Unix). Nothing is written
    /// when the device is unknown, ambiguous (several records), revoked, or
    /// already holds `tier`.
    ///
    /// A stored role end stays. It applies again as soon as `tier` is not
    /// owner, and it may already have passed. The caller must not hold a guard
    /// of [`Self::lock_policy_for_write`] or
    /// [`RegistryIdentityMapper::try_lock_human_policy`].
    ///
    /// # Errors
    /// [`TierChangeError`] as described above or on I/O failure.
    pub fn set_tier(
        &self,
        device: &DeviceId,
        tier: PermissionTier,
    ) -> Result<TierChange, TierChangeError> {
        #[cfg(target_os = "linux")]
        let _policy = self.lock_for_tier_change()?;
        let text = self.read_for_tier_change()?;
        let (index, before) = changeable_record(&text, device)?;
        let mut after = before.clone();
        after.tier = tier;
        let written = before.tier != tier;
        if written {
            self.write_record(&text, index, &after)?;
        }
        Ok(TierChange {
            before,
            after,
            written,
        })
    }

    /// The stored role end of `device` in seconds since the epoch, also when
    /// it has passed. `None` means no entry. An owner record ignores its entry.
    ///
    /// # Errors
    /// [`ListenerError::Io`] when the stored ends are unreadable or damaged.
    pub fn role_end(&self, device: &DeviceId) -> Result<Option<i64>, ListenerError> {
        RoleTerms::load(&self.terms_path())
            .map(|terms| terms.end(device))
            .map_err(|_| ListenerError::Io(TERMS_UNREADABLE.to_owned()))
    }

    /// Set tier and end (`None`: until revoked) of the one record of `device`
    /// together. Not for owner roles, neither as the current nor as the new
    /// one. A refusal writes nothing.
    ///
    /// The two files change one after the other. An error can leave the first
    /// step in place. That state is never more than the old or the new
    /// approval, and repeating the same call completes it.
    ///
    /// The caller must not hold a guard of [`Self::lock_policy_for_write`] or
    /// [`RegistryIdentityMapper::try_lock_human_policy`].
    ///
    /// # Errors
    /// [`TierChangeError`] for an owner role, an unknown, ambiguous or revoked
    /// device, an end that cannot be stored, damaged role ends, or on I/O
    /// failure.
    pub fn set_role(
        &self,
        device: &DeviceId,
        tier: PermissionTier,
        until_unix: Option<i64>,
    ) -> Result<TierChange, TierChangeError> {
        self.set_role_with(device, tier, until_unix, || Ok(()))
    }

    /// [`Self::set_role`] with a step between the two writes, for tests.
    fn set_role_with(
        &self,
        device: &DeviceId,
        tier: PermissionTier,
        until_unix: Option<i64>,
        between: impl FnOnce() -> Result<(), TierChangeError>,
    ) -> Result<TierChange, TierChangeError> {
        if tier == PermissionTier::Owner {
            return Err(TierChangeError::OwnerRole);
        }
        #[cfg(target_os = "linux")]
        let _policy = self.lock_for_tier_change()?;
        let text = self.read_for_tier_change()?;
        let (index, before) = changeable_record(&text, device)?;
        if before.tier == PermissionTier::Owner {
            return Err(TierChangeError::OwnerRole);
        }
        let mut terms = self.terms_for_change()?;
        let end_changed = terms.set(device, until_unix).map_err(tier_io)?;
        let role_changed = before.tier != tier;
        let mut after = before.clone();
        after.tier = tier;

        let write_end = || {
            if end_changed {
                terms.store(&self.terms_path()).map_err(tier_io)?;
            }
            Ok::<(), TierChangeError>(())
        };
        let write_role = || {
            if role_changed {
                self.write_record(&text, index, &after)?;
            }
            Ok::<(), TierChangeError>(())
        };
        // The higher role is only ever stored together with its own end.
        if tier >= before.tier {
            write_end()?;
            between()?;
            write_role()?;
        } else {
            write_role()?;
            between()?;
            write_end()?;
        }
        Ok(TierChange {
            before,
            after,
            written: role_changed || end_changed,
        })
    }

    /// Set or remove (`None`) only the role end of `device`. The device may be
    /// unknown, so that its end exists before its record is written. Writes
    /// nothing when nothing changes.
    ///
    /// The caller must not hold a guard of [`Self::lock_policy_for_write`] or
    /// [`RegistryIdentityMapper::try_lock_human_policy`].
    ///
    /// # Errors
    /// [`TierChangeError`] for an ambiguous or revoked device, an end for a
    /// current owner, an end that cannot be stored, damaged role ends, or on
    /// I/O failure (also a missing state directory).
    pub fn set_role_end(
        &self,
        device: &DeviceId,
        until_unix: Option<i64>,
    ) -> Result<(), TierChangeError> {
        #[cfg(target_os = "linux")]
        let _policy = self.lock_policy_for_write().map_err(tier_io)?;
        let current = self
            .read_for_tier_change()
            .and_then(|text| changeable_record(&text, device));
        match current {
            Ok((_, record)) if record.tier == PermissionTier::Owner && until_unix.is_some() => {
                return Err(TierChangeError::OwnerRole);
            }
            Ok(_) | Err(TierChangeError::UnknownDevice) => {}
            Err(error) => return Err(error),
        }
        let mut terms = self.terms_for_change()?;
        if terms.set(device, until_unix).map_err(tier_io)? {
            terms.store(&self.terms_path()).map_err(tier_io)?;
        }
        Ok(())
    }

    /// The registry text for a change of one device. A missing file has no
    /// devices.
    fn read_for_tier_change(&self) -> Result<String, TierChangeError> {
        match fs::read_to_string(&self.path) {
            Ok(text) => Ok(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(TierChangeError::UnknownDevice)
            }
            Err(error) => Err(tier_io(error)),
        }
    }

    /// The stored role ends for a change. A damaged file is refused and never
    /// replaced: a fresh one would remove the ends of all other devices.
    fn terms_for_change(&self) -> Result<RoleTerms, TierChangeError> {
        RoleTerms::load(&self.terms_path())
            .map_err(|_| TierChangeError::Io(TERMS_UNREADABLE.to_owned()))
    }

    /// Rewrite only line `index` of the registry `text`.
    fn write_record(
        &self,
        text: &str,
        index: usize,
        record: &DeviceRecord,
    ) -> Result<(), TierChangeError> {
        let mut out = String::with_capacity(text.len() + 16);
        for (i, raw) in text.split_inclusive('\n').enumerate() {
            if i == index {
                out.push_str(&record.render());
                // Keep this line's own ending (`\n`, `\r\n` or none).
                out.push_str(&raw[raw.trim_end_matches(['\n', '\r']).len()..]);
            } else {
                out.push_str(raw);
            }
        }
        write_atomic(&self.path, &out).map_err(tier_io)
    }
}

/// The line index and record of the one unrevoked record of `device`.
fn changeable_record(
    text: &str,
    device: &DeviceId,
) -> Result<(usize, DeviceRecord), TierChangeError> {
    let mut hits: Vec<(usize, DeviceRecord)> = Vec::new();
    for (index, line) in text.split_inclusive('\n').enumerate() {
        if let Some(record) = DeviceRecord::parse(line)
            && &record.device == device
        {
            hits.push((index, record));
        }
    }
    let (index, record) = match hits.len() {
        0 => return Err(TierChangeError::UnknownDevice),
        1 => hits.remove(0),
        count => return Err(TierChangeError::Ambiguous { count }),
    };
    if record.revoked {
        return Err(TierChangeError::Revoked);
    }
    Ok((index, record))
}

/// Whether the role of `record` has ended at `now`. `terms` is `None` when the
/// stored ends are damaged; then every role that could have an end has ended.
fn is_ended(record: &DeviceRecord, terms: Option<&RoleTerms>, now: i64) -> bool {
    if record.revoked || record.tier == PermissionTier::Owner {
        return false;
    }
    terms.is_none_or(|terms| terms.end(&record.device).is_some_and(|end| now >= end))
}

/// [`is_ended`] for each record. Reports damaged ends if they had an effect.
fn ended_flags(records: &[DeviceRecord], terms: Option<&RoleTerms>, now: i64) -> Vec<bool> {
    let ended: Vec<bool> = records
        .iter()
        .map(|record| is_ended(record, terms, now))
        .collect();
    if terms.is_none() && ended.contains(&true) {
        tracing::warn!("stored device role ends are unusable; only owner roles stay valid");
    }
    ended
}

/// Split into the records an authority may read and the withheld ones, both in
/// file order (see [`RegistryScan::expired`]).
fn withhold_ended(
    records: Vec<DeviceRecord>,
    terms: Option<&RoleTerms>,
    now: i64,
) -> (Vec<DeviceRecord>, Vec<DeviceRecord>) {
    let mut withheld = ended_flags(&records, terms, now);
    if !withheld.contains(&true) {
        return (records, Vec::new());
    }
    withhold_ambiguous(&records, &mut withheld);
    let (mut kept, mut expired) = (Vec::new(), Vec::new());
    for (record, withheld) in records.into_iter().zip(withheld) {
        if withheld {
            expired.push(record);
        } else {
            kept.push(record);
        }
    }
    (kept, expired)
}

/// Also withhold every unrevoked record that shares its node or device with a
/// withheld one, until nothing more changes. Readers refuse such a pair by
/// counting rows; alone the other row would become a valid grant.
fn withhold_ambiguous(records: &[DeviceRecord], withheld: &mut [bool]) {
    let mut nodes = HashSet::new();
    let mut devices = HashSet::new();
    for (record, withheld) in records.iter().zip(withheld.iter()) {
        if *withheld {
            nodes.insert(&record.node_id);
            devices.insert(&record.device);
        }
    }
    let mut again = true;
    while again {
        again = false;
        for (record, withheld) in records.iter().zip(withheld.iter_mut()) {
            if !*withheld
                && !record.revoked
                && (nodes.contains(&record.node_id) || devices.contains(&record.device))
            {
                *withheld = true;
                nodes.insert(&record.node_id);
                devices.insert(&record.device);
                again = true;
            }
        }
    }
}

/// One line of the registry file the parser discards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedLine {
    /// 1-based line number in the file.
    pub line: usize,
    /// The trimmed line text.
    pub text: String,
}

/// Parsed records plus the lines the parser discarded
/// ([`DeviceRegistry::scan`] and [`DeviceRegistry::scan_bounded`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegistryScan {
    /// Records in file order. [`DeviceRegistry::scan_bounded`] leaves out the
    /// ones in `expired`, exactly as [`DeviceRegistry::records`] does;
    /// [`DeviceRegistry::scan`] keeps them. Revoked records are always here.
    pub records: Vec<DeviceRecord>,
    /// Unrevoked records whose role has ended.
    ///
    /// [`DeviceRegistry::scan`] names exactly these. In
    /// [`DeviceRegistry::scan_bounded`] it also holds every other unrevoked
    /// record that shares a node or device with one of them, directly or
    /// through another such record, and even with an owner role: that pair is
    /// ambiguous, and the end of one row must not turn the other into a grant.
    pub expired: Vec<DeviceRecord>,
    /// Non-blank, non-comment lines that did not parse.
    pub rejected: Vec<RejectedLine>,
}

impl RegistryScan {
    /// Every device a [`DeviceRegistry::scan_bounded`] found, also the ones
    /// whose role has ended. For checks that a node or device is not taken; it
    /// never says that a device may do something.
    pub fn known(&self) -> impl Iterator<Item = &DeviceRecord> {
        self.records.iter().chain(&self.expired)
    }
}

/// Result of [`DeviceRegistry::set_tier`] and [`DeviceRegistry::set_role`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierChange {
    /// The record before the change.
    pub before: DeviceRecord,
    /// The record after the change.
    pub after: DeviceRecord,
    /// `false` when everything already matched and nothing was written. After
    /// [`DeviceRegistry::set_role`] it can be `true` with an unchanged tier,
    /// because of the role end.
    pub written: bool,
}

/// Why [`DeviceRegistry::set_tier`], [`DeviceRegistry::set_role`] or
/// [`DeviceRegistry::set_role_end`] failed. Every refusal changed nothing; only
/// after [`TierChangeError::Io`] a first step can be in place.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TierChangeError {
    /// No record of that device.
    #[error("no record for this device")]
    UnknownDevice,
    /// Several records of that device; nothing is guessed.
    #[error("{count} records match this device")]
    Ambiguous {
        /// Number of matching records.
        count: usize,
    },
    /// The record is revoked.
    #[error("the record is revoked")]
    Revoked,
    /// The device has or would get an owner role, which never ends.
    #[error("an owner role has no end and is not changed here")]
    OwnerRole,
    /// The registry or the role ends could not be read or written.
    #[error("io: {0}")]
    Io(String),
}

/// Write `contents` to `path` through a sibling temporary file and `rename`,
/// so a reader sees the old or the new file, never a mix. The temporary file
/// is created exclusively with mode 0600 on Unix and removed on failure.
fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("conf.tmp");
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let result = (|| {
        let mut file = options.open(&tmp)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn scan_text(text: &str) -> RegistryScan {
    let mut scan = RegistryScan::default();
    for (index, line) in text.lines().enumerate() {
        if let Some(record) = DeviceRecord::parse(line) {
            scan.records.push(record);
        } else {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                scan.rejected.push(RejectedLine {
                    line: index + 1,
                    text: trimmed.to_owned(),
                });
            }
        }
    }
    scan
}

fn io(error: std::io::Error) -> ListenerError {
    ListenerError::Io(error.to_string())
}

fn tier_io(error: std::io::Error) -> TierChangeError {
    TierChangeError::Io(error.to_string())
}

/// Mapper backed by the machine's device registry.
#[derive(Debug)]
pub struct RegistryIdentityMapper {
    registry: DeviceRegistry,
}

impl RegistryIdentityMapper {
    /// Mapper reading the device registry under `state_dir`.
    #[must_use]
    pub fn new(state_dir: &Path) -> Self {
        Self {
            registry: DeviceRegistry::new(state_dir),
        }
    }

    /// Reread bounded enrollment policy for an exact mapped device and tenant.
    pub fn enrolled_for_files(&self, identity: &ClientIdentity) -> bool {
        let Some(node) = identity.authenticated_node.as_ref() else {
            return false;
        };
        self.resolve(node, identity.connection)
            .is_ok_and(|current| {
                current.device == identity.device
                    && current.tenant == identity.tenant
                    && current.principal.id() == identity.principal.id()
            })
    }

    pub fn enrolled_owner_for_files(&self, identity: &ClientIdentity) -> bool {
        let Some(node) = identity.authenticated_node.as_ref() else {
            return false;
        };
        self.resolve(node, identity.connection)
            .is_ok_and(|current| {
                current.device == identity.device
                    && current.tenant == identity.tenant
                    && current.principal.id() == identity.principal.id()
                    && current.principal.tier() == PermissionTier::Owner
            })
    }

    /// Share the policy lock for a check and its immediate effect. Waits only
    /// briefly for a registry write in progress, then refuses. The holder must
    /// drop this guard before using registry mutators.
    #[cfg(target_os = "linux")]
    pub fn try_lock_human_policy(&self) -> Result<fs::File, harw_protocol::PortError> {
        let directory = self
            .registry
            .policy_directory()
            .map_err(|_| harw_protocol::PortError::Revoked)?;
        let deadline = std::time::Instant::now() + POLICY_LOCK_WAIT;
        loop {
            match directory.try_lock_shared() {
                Ok(()) => return Ok(directory),
                Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(POLICY_LOCK_RETRY);
                }
                Err(_) => return Err(harw_protocol::PortError::Revoked),
            }
        }
    }

    /// Revalidate the exact enrolled identity, including any tier change.
    pub fn enrolled_terminal_identity(&self, identity: &ClientIdentity) -> bool {
        self.enrolled_human_identity(identity)
    }

    /// Check the exact current enrolled identity without granting a route capability.
    pub fn enrolled_human_identity(&self, identity: &ClientIdentity) -> bool {
        let Some(node) = identity.authenticated_node.as_ref() else {
            return false;
        };
        self.resolve(node, identity.connection)
            .is_ok_and(|current| {
                current.device == identity.device && current.tenant == identity.tenant
                && current.principal.id() == identity.principal.id()
                && current.principal.tier() == identity.principal.tier()
                // An Owner can lose the per-device approval opt-in without
                // changing tiers. Do not wait for the background revoker.
                && current.caps == identity.caps
            })
    }

    fn resolve(
        &self,
        node: &harw_types::NodeId,
        connection: ConnectionId,
    ) -> Result<ClientIdentity, ListenerError> {
        // Unreadable registry: deny, do not surface the path or the cause.
        let record = match self.registry.scan_bounded(1024 * 1024) {
            Ok(scan) if scan.rejected.is_empty() => {
                let mut matching = scan.records.iter().filter(|r| &r.node_id == node);
                let Some(record) = matching.next() else {
                    return Err(ListenerError::UnknownPeer);
                };
                if matching.next().is_some()
                    || scan
                        .records
                        .iter()
                        .filter(|r| r.device == record.device)
                        .count()
                        != 1
                {
                    return Err(ListenerError::UnknownPeer);
                }
                record.clone()
            }
            Ok(_) => return Err(ListenerError::UnknownPeer),
            Err(error) => {
                tracing::warn!(%error, "device registry unreadable; refusing peer");
                return Err(ListenerError::UnknownPeer);
            }
        };
        if record.revoked {
            return Err(ListenerError::UnknownPeer);
        }
        Ok(identity_of(&record, connection))
    }
}

/// The host-derived identity of an unrevoked record. Every field comes from
/// the record or from constants of the remote profile.
fn identity_of(record: &DeviceRecord, connection: ConnectionId) -> ClientIdentity {
    let id = format!("device:{}", record.device.as_str());
    let mut caps = caps_for_tier(record.tier).with(gateway_caps_for_tier(record.tier));
    // A tier is not a key authorization: remote approval needs the explicit
    // per-device opt-in, whatever the tier says.
    caps.approve = caps.approve && record.approve_optin;
    ClientIdentity {
        principal: Principal::trusted_ingress(
            PrincipalKind::Human,
            id.clone(),
            IngressSurface::Gateway,
            record.tier,
        ),
        tenant: Some(record.tenant.clone()),
        caps,
        device: Some(record.device.clone()),
        authenticated_node: Some(record.node_id.clone()),
        authenticated_key_fingerprint: None,
        actor: ApprovalActor::Operator { id },
        label: record.label.clone(),
        zone: TrustZone::Remote,
        strength: AuthStrength::MutualTls,
        connection,
        agent: None,
    }
}

impl IdentityMapper for RegistryIdentityMapper {
    fn map(&self, peer: &AuthenticatedPeer, connection: ConnectionId) -> MapFuture<'_> {
        let result = self.resolve(&peer.node_id, connection);
        Box::pin(async move { result })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_lines_never_parse_into_a_grant() {
        for line in [
            "",
            "# comment",
            "n|d|t|owner|active",
            "n|d|t|root|active|x",
            "n|d|t|owner|maybe|x",
            "n|d||owner|active|x",
        ] {
            assert!(DeviceRecord::parse(line).is_none(), "{line}");
        }
    }

    #[test]
    fn record_round_trips() {
        let line = "node-a|dev-1|acme|operator|active|phone";
        let parsed = DeviceRecord::parse(line);
        assert_eq!(
            parsed.as_ref().map(DeviceRecord::render).as_deref(),
            Some(line)
        );
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const FILE: &str = "# my devices\n\
        node-a|dev-1|acme|observer|active|phone\n\
        \n\
        garbage line\n\
        node-b|dev-2|acme|operator|active|laptop|approve\n\
        # trailing comment\n";

    fn registry(text: &str) -> TestResult<(tempfile::TempDir, DeviceRegistry)> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join(REGISTRY_FILE), text)?;
        let registry = DeviceRegistry::new(dir.path());
        Ok((dir, registry))
    }

    fn device(raw: &str) -> TestResult<DeviceId> {
        Ok(DeviceId::try_from_str(raw)?)
    }

    #[test]
    fn file_enrollment_is_invalidated_by_owner_demotion() -> TestResult {
        let (dir, registry) = registry("node-a|dev-1|acme|owner|active|phone\n")?;
        let mapper = RegistryIdentityMapper::new(dir.path());
        let node = NodeId::try_from_str("node-a")?;
        let identity = mapper.resolve(&node, ConnectionId::next())?;
        assert!(mapper.enrolled_owner_for_files(&identity));
        registry.set_tier(&device("dev-1")?, PermissionTier::Operator)?;
        assert!(!mapper.enrolled_owner_for_files(&identity));
        assert!(mapper.enrolled_for_files(&identity));
        let reconnected = mapper.resolve(&node, ConnectionId::next())?;
        assert!(mapper.enrolled_for_files(&reconnected));
        assert_eq!(reconnected.principal.tier(), PermissionTier::Operator);
        Ok(())
    }

    #[test]
    fn owner_approval_changes_invalidate_the_old_identity_before_the_watcher_runs() -> TestResult {
        let opted_in = "node-a|dev-1|acme|owner|active|phone|approve\n";
        let (dir, registry) = registry(opted_in)?;
        let mapper = RegistryIdentityMapper::new(dir.path());
        let node = NodeId::try_from_str("node-a")?;
        let owner = mapper.resolve(&node, ConnectionId::next())?;
        assert!(owner.caps.approve && mapper.enrolled_human_identity(&owner));
        std::fs::write(registry.path(), "node-a|dev-1|acme|owner|active|phone\n")?;
        assert!(!mapper.enrolled_human_identity(&owner));
        let limited = mapper.resolve(&node, ConnectionId::next())?;
        assert!(!limited.caps.approve && mapper.enrolled_human_identity(&limited));
        std::fs::write(registry.path(), opted_in)?;
        assert!(!mapper.enrolled_human_identity(&limited));
        let fresh = mapper.resolve(&node, ConnectionId::next())?;
        assert!(fresh.caps.approve && mapper.enrolled_human_identity(&fresh));
        Ok(())
    }

    #[test]
    fn scan_reports_discarded_lines_with_their_numbers() -> TestResult {
        let (_dir, registry) = registry(FILE)?;
        let scan = registry.scan()?;
        assert_eq!(scan.records.len(), 2);
        assert_eq!(
            scan.rejected,
            vec![RejectedLine {
                line: 4,
                text: "garbage line".to_owned()
            }]
        );
        // The loader itself is unchanged: same two records, nothing repaired.
        assert_eq!(registry.records()?, scan.records);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn bounded_scan_refuses_symlinks_and_special_files_without_blocking() -> TestResult {
        let dir = tempfile::tempdir()?;
        let registry = DeviceRegistry::new(dir.path());
        let outside = dir.path().join("outside");
        std::fs::write(&outside, "n|d|t|owner|active|Outside\n")?;
        std::os::unix::fs::symlink(&outside, registry.path())?;
        assert!(registry.scan_bounded(1024).is_err());
        std::fs::remove_file(registry.path())?;
        let status = std::process::Command::new("mkfifo")
            .arg(registry.path())
            .status()?;
        assert!(status.success());
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(registry.scan_bounded(1024).is_err());
        });
        assert!(recv.recv_timeout(std::time::Duration::from_secs(2))?);
        Ok(())
    }

    #[test]
    fn bounded_scan_refuses_oversize_and_preserves_canonical_diagnostics() -> TestResult {
        let text = "n1|d1|tenant|owner|active|Laptop|approve\nbroken\n";
        let (_dir, registry) = registry(text)?;
        let scan = registry.scan_bounded(text.len())?;
        assert_eq!(scan.records.len(), 1);
        assert!(scan.records[0].approve_optin);
        assert_eq!(scan.rejected[0].line, 2);
        assert!(registry.scan_bounded(text.len() - 1).is_err());
        assert!(registry.scan_bounded(0).is_err());
        Ok(())
    }

    #[test]
    fn scan_of_a_missing_file_is_empty() -> TestResult {
        let dir = tempfile::tempdir()?;
        let scan = DeviceRegistry::new(dir.path()).scan()?;
        assert_eq!(scan, RegistryScan::default());
        Ok(())
    }

    #[test]
    fn set_tier_changes_only_the_target_line() -> TestResult {
        let (_dir, registry) = registry(FILE)?;
        let change = registry.set_tier(&device("dev-1")?, PermissionTier::Maintainer)?;
        assert!(change.written);
        assert_eq!(change.before.tier, PermissionTier::Observer);
        assert_eq!(change.after.tier, PermissionTier::Maintainer);
        let expected = FILE.replace(
            "node-a|dev-1|acme|observer|active|phone",
            "node-a|dev-1|acme|maintainer|active|phone",
        );
        assert_eq!(std::fs::read_to_string(registry.path())?, expected);
        Ok(())
    }

    #[test]
    fn set_tier_keeps_the_approve_optin_and_crlf_endings() -> TestResult {
        let (_dir, registry) =
            registry("n|d|t|operator|active|x|approve\r\nn2|d2|t|observer|active|y\r\n")?;
        registry.set_tier(&device("d")?, PermissionTier::Observer)?;
        assert_eq!(
            std::fs::read_to_string(registry.path())?,
            "n|d|t|observer|active|x|approve\r\nn2|d2|t|observer|active|y\r\n"
        );
        Ok(())
    }

    #[test]
    fn set_tier_refuses_unknown_ambiguous_and_revoked_without_writing() -> TestResult {
        let text = "n1|dup|t|observer|active|a\nn2|dup|t|observer|active|b\nn3|gone|t|observer|revoked|c\n";
        let (_dir, registry) = registry(text)?;
        assert_eq!(
            registry.set_tier(&device("nope")?, PermissionTier::Owner),
            Err(TierChangeError::UnknownDevice)
        );
        assert_eq!(
            registry.set_tier(&device("dup")?, PermissionTier::Owner),
            Err(TierChangeError::Ambiguous { count: 2 })
        );
        assert_eq!(
            registry.set_tier(&device("gone")?, PermissionTier::Owner),
            Err(TierChangeError::Revoked)
        );
        assert_eq!(std::fs::read_to_string(registry.path())?, text);
        Ok(())
    }

    #[test]
    fn set_tier_to_the_same_tier_writes_nothing() -> TestResult {
        let (_dir, registry) = registry(FILE)?;
        let change = registry.set_tier(&device("dev-1")?, PermissionTier::Observer)?;
        assert!(!change.written);
        assert_eq!(std::fs::read_to_string(registry.path())?, FILE);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn writes_are_atomic_and_mode_0600() -> TestResult {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let (dir, registry) = registry(FILE)?;
        // A world-readable file must come out owner-only after a rewrite.
        std::fs::set_permissions(registry.path(), std::fs::Permissions::from_mode(0o644))?;
        let inode_before = std::fs::metadata(registry.path())?.ino();
        registry.set_tier(&device("dev-1")?, PermissionTier::Operator)?;
        let meta = std::fs::metadata(registry.path())?;
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_ne!(
            meta.ino(),
            inode_before,
            "replaced by rename, not rewritten in place"
        );
        assert!(!dir.path().join("node-devices.conf.tmp").exists());

        // Same for revoke.
        std::fs::set_permissions(registry.path(), std::fs::Permissions::from_mode(0o644))?;
        assert_eq!(registry.mark_revoked(&device("dev-2")?)?, 1);
        assert_eq!(
            std::fs::metadata(registry.path())?.permissions().mode() & 0o777,
            0o600
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_write_leaves_the_original_untouched() -> TestResult {
        let (dir, registry) = registry(FILE)?;
        // A directory squatting on the temporary name makes the write fail.
        std::fs::create_dir(dir.path().join("node-devices.conf.tmp"))?;
        let result = registry.set_tier(&device("dev-1")?, PermissionTier::Owner);
        assert!(matches!(result, Err(TierChangeError::Io(_))), "{result:?}");
        assert_eq!(std::fs::read_to_string(registry.path())?, FILE);
        Ok(())
    }

    #[test]
    fn revoke_is_idempotent_and_reaches_record_for() -> TestResult {
        let (_dir, registry) = registry(FILE)?;
        let node = NodeId::try_from_str("node-b")?;
        assert_eq!(registry.record_for(&node)?.map(|r| r.revoked), Some(false));
        assert_eq!(registry.mark_revoked(&device("dev-2")?)?, 1);
        assert_eq!(registry.mark_revoked(&device("dev-2")?)?, 0);
        assert_eq!(registry.record_for(&node)?.map(|r| r.revoked), Some(true));
        // Round trip: the file written by the library still parses; the
        // untouched garbage line is still reported, comments survive.
        let scan = registry.scan()?;
        assert_eq!(scan.records.len(), 2);
        assert_eq!(scan.rejected.len(), 1);
        assert!(std::fs::read_to_string(registry.path())?.contains("# my devices"));
        Ok(())
    }

    const PAST: i64 = 1;
    /// The last second of the year 9999.
    const FUTURE: i64 = 253_402_300_799;

    /// A registry with a passed end for `name`. The end is written first, as
    /// the text can hold rows for which a change is refused.
    fn registry_with_end(
        text: &str,
        name: &str,
    ) -> TestResult<(tempfile::TempDir, DeviceRegistry)> {
        let (dir, registry) = registry("")?;
        registry.set_role_end(&device(name)?, Some(PAST))?;
        std::fs::write(registry.path(), text)?;
        Ok((dir, registry))
    }

    fn resolves(dir: &tempfile::TempDir, node: &str) -> TestResult<bool> {
        let node = NodeId::try_from_str(node)?;
        Ok(RegistryIdentityMapper::new(dir.path())
            .resolve(&node, ConnectionId::next())
            .is_ok())
    }

    fn devices(records: &[DeviceRecord]) -> Vec<&str> {
        records
            .iter()
            .map(|record| record.device.as_str())
            .collect()
    }

    /// The bytes of the registry and, if it exists, of the role ends.
    fn files(registry: &DeviceRegistry) -> TestResult<(Vec<u8>, Option<Vec<u8>>)> {
        let terms = match std::fs::read(registry.terms_path()) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        Ok((std::fs::read(registry.path())?, terms))
    }

    fn crash() -> Result<(), TierChangeError> {
        Err(TierChangeError::Io("crash".to_owned()))
    }

    #[test]
    fn a_role_ends_exactly_at_its_end() -> TestResult {
        let record = |line: &str| DeviceRecord::parse(line).ok_or("fixture must parse");
        let operator = record("n|d|t|operator|active|x")?;
        let owner = record("n|d|t|owner|active|x")?;
        let revoked = record("n|d|t|operator|revoked|x")?;
        let mut terms = RoleTerms::default();
        assert!(!is_ended(&operator, Some(&terms), i64::MAX));
        terms.set(&operator.device, Some(100))?;
        assert!(!is_ended(&operator, Some(&terms), 99));
        assert!(is_ended(&operator, Some(&terms), 100));
        for other in [&owner, &revoked] {
            assert!(!is_ended(other, Some(&terms), i64::MAX));
            assert!(!is_ended(other, None, i64::MAX));
        }
        assert!(is_ended(&operator, None, 0));
        // Zero and negative ends are ends, not a missing entry.
        for end in [0, -5] {
            terms.set(&operator.device, Some(end))?;
            assert!(is_ended(&operator, Some(&terms), 0));
        }
        Ok(())
    }

    #[test]
    fn without_stored_ends_every_read_stays_as_it_was() -> TestResult {
        let (dir, registry) = registry(FILE)?;
        let scan = registry.scan()?;
        assert_eq!(devices(&scan.records), ["dev-1", "dev-2"]);
        assert!(scan.expired.is_empty());
        assert_eq!(registry.scan_bounded(1024)?, scan);
        assert_eq!(registry.records()?, scan.records);
        assert_eq!(registry.role_end(&device("dev-1")?)?, None);
        assert!(!dir.path().join(TERMS_FILE).exists());
        Ok(())
    }

    #[test]
    fn an_ended_role_leaves_authority_but_not_administration() -> TestResult {
        let text = "node-a|dev-1|acme|observer|active|phone\n\
            node-b|dev-2|acme|operator|active|laptop\n";
        let (dir, registry) = registry(text)?;
        registry.set_role_end(&device("dev-1")?, Some(PAST))?;
        registry.set_role_end(&device("dev-2")?, Some(FUTURE))?;
        let node = NodeId::try_from_str("node-a")?;
        assert_eq!(devices(&registry.records()?), ["dev-2"]);
        assert_eq!(registry.record_for(&node)?, None);
        assert!(!resolves(&dir, "node-a")?);
        assert!(resolves(&dir, "node-b")?);

        let bounded = registry.scan_bounded(1024)?;
        assert_eq!(devices(&bounded.records), ["dev-2"]);
        assert_eq!(devices(&bounded.expired), ["dev-1"]);
        let scan = registry.scan()?;
        assert_eq!(devices(&scan.records), ["dev-1", "dev-2"]);
        assert_eq!(devices(&scan.expired), ["dev-1"]);
        assert_eq!(registry.role_end(&device("dev-1")?)?, Some(PAST));
        Ok(())
    }

    #[test]
    fn an_ended_role_can_be_renewed_with_the_same_mapper() -> TestResult {
        let (dir, registry) = registry("node-a|dev-1|acme|operator|active|phone\n")?;
        let mapper = RegistryIdentityMapper::new(dir.path());
        let node = NodeId::try_from_str("node-a")?;
        let identity = mapper.resolve(&node, ConnectionId::next())?;
        registry.set_role_end(&device("dev-1")?, Some(PAST))?;
        assert!(mapper.resolve(&node, ConnectionId::next()).is_err());
        assert!(!mapper.enrolled_human_identity(&identity));
        registry.set_role(&device("dev-1")?, PermissionTier::Operator, Some(FUTURE))?;
        assert!(mapper.enrolled_human_identity(&identity));
        registry.set_role(&device("dev-1")?, PermissionTier::Operator, None)?;
        assert_eq!(registry.role_end(&device("dev-1")?)?, None);
        assert!(mapper.enrolled_human_identity(&identity));
        Ok(())
    }

    #[test]
    fn a_revoked_record_stays_visible_after_its_end() -> TestResult {
        let (_dir, registry) = registry_with_end("n|d|t|operator|revoked|x\n", "d")?;
        let scan = registry.scan_bounded(1024)?;
        assert_eq!(scan.records.len(), 1);
        assert!(scan.records[0].revoked);
        assert!(scan.expired.is_empty());
        assert!(registry.scan()?.expired.is_empty());
        Ok(())
    }

    #[test]
    fn an_owner_ignores_a_stored_end_and_a_demotion_applies_it() -> TestResult {
        let (dir, registry) = registry("n|d|t|operator|active|x\n")?;
        let id = device("d")?;
        registry.set_role_end(&id, Some(PAST))?;
        assert!(!resolves(&dir, "n")?);
        registry.set_tier(&id, PermissionTier::Owner)?;
        assert!(resolves(&dir, "n")?);
        assert_eq!(registry.role_end(&id)?, Some(PAST));
        registry.set_tier(&id, PermissionTier::Observer)?;
        assert_eq!(registry.role_end(&id)?, Some(PAST));
        assert!(!resolves(&dir, "n")?);

        registry.set_tier(&id, PermissionTier::Owner)?;
        assert_eq!(
            registry.set_role_end(&id, Some(FUTURE)),
            Err(TierChangeError::OwnerRole)
        );
        registry.set_role_end(&id, None)?;
        assert_eq!(registry.role_end(&id)?, None);
        Ok(())
    }

    #[test]
    fn damaged_ends_stop_every_role_except_owner() -> TestResult {
        let text = "n1|a|t|owner|active|x\nn2|b|t|maintainer|active|y\nn3|c|t|operator|revoked|z\n";
        let (dir, registry) = registry(text)?;
        std::fs::write(registry.terms_path(), "damaged")?;
        assert!(resolves(&dir, "n1")?);
        assert!(!resolves(&dir, "n2")?);
        let scan = registry.scan_bounded(1024)?;
        assert_eq!(devices(&scan.records), ["a", "c"]);
        assert_eq!(devices(&scan.expired), ["b"]);
        assert_eq!(registry.records()?, scan.records);
        assert_eq!(devices(&registry.scan()?.records), ["a", "b", "c"]);
        assert!(registry.role_end(&device("a")?).is_err());
        Ok(())
    }

    #[test]
    fn an_end_never_resolves_an_ambiguous_registry() -> TestResult {
        let rest = "n9|z|t|operator|active|z\n";
        for (rows, ended) in [
            // The same node twice.
            (
                vec!["n1|a|t|operator|active|x", "n1|b|t|operator|active|y"],
                1,
            ),
            (vec!["n1|b|t|owner|active|y", "n1|a|t|operator|active|x"], 1),
            // The same device twice; an owner row has no end of its own.
            (
                vec!["n1|a|t|operator|active|x", "n2|a|t|observer|active|y"],
                2,
            ),
            (vec!["n1|a|t|operator|active|x", "n2|a|t|owner|active|y"], 1),
            // A chain that needs more than one pass.
            (
                vec![
                    "n2|c|t|owner|active|x",
                    "n2|b|t|operator|active|y",
                    "n1|b|t|operator|active|z",
                    "n1|a|t|operator|active|w",
                ],
                1,
            ),
        ] {
            let text = format!("{}\n{rest}", rows.join("\n"));
            let (dir, registry) = registry_with_end(&text, "a")?;
            let scan = registry.scan_bounded(1024)?;
            assert_eq!(devices(&scan.records), ["z"], "{text}");
            assert_eq!(scan.expired.len(), rows.len(), "{text}");
            assert_eq!(registry.records()?, scan.records);
            assert!(!resolves(&dir, "n1")?, "{text}");
            assert!(!resolves(&dir, "n2")?, "{text}");
            assert!(resolves(&dir, "n9")?, "{text}");
            let scan = registry.scan()?;
            assert_eq!(scan.records.len(), rows.len() + 1, "{text}");
            assert_eq!(scan.expired.len(), ended, "{text}");
        }
        Ok(())
    }

    #[test]
    fn a_revoked_partner_still_makes_the_other_row_ambiguous() -> TestResult {
        let text = "n1|a|t|operator|active|x\nn2|a|t|operator|revoked|y\nn2|b|t|owner|active|z\n";
        let (dir, registry) = registry_with_end(text, "a")?;
        let scan = registry.scan_bounded(1024)?;
        assert_eq!(devices(&scan.records), ["a", "b"]);
        assert!(scan.records[0].revoked);
        assert_eq!(scan.expired.len(), 1);
        assert!(!resolves(&dir, "n1")?);
        assert!(!resolves(&dir, "n2")?);
        Ok(())
    }

    #[test]
    fn set_role_changes_only_the_target_line_and_its_end() -> TestResult {
        let (_dir, registry) = registry(FILE)?;
        registry.set_role_end(&device("dev-1")?, Some(FUTURE - 1))?;
        let change =
            registry.set_role(&device("dev-2")?, PermissionTier::Maintainer, Some(FUTURE))?;
        assert!(change.written);
        assert_eq!(change.before.tier, PermissionTier::Operator);
        assert_eq!(change.after.tier, PermissionTier::Maintainer);
        let expected = FILE.replace(
            "node-b|dev-2|acme|operator|active|laptop|approve",
            "node-b|dev-2|acme|maintainer|active|laptop|approve",
        );
        assert_eq!(std::fs::read_to_string(registry.path())?, expected);
        assert_eq!(registry.role_end(&device("dev-2")?)?, Some(FUTURE));
        assert_eq!(registry.role_end(&device("dev-1")?)?, Some(FUTURE - 1));

        // Only the end changes; then nothing does.
        let before = files(&registry)?;
        let change = registry.set_role(&device("dev-2")?, PermissionTier::Maintainer, None)?;
        assert!(change.written);
        assert_eq!(change.before, change.after);
        let after = files(&registry)?;
        assert_eq!(after.0, before.0);
        assert_ne!(after.1, before.1);
        let change = registry.set_role(&device("dev-2")?, PermissionTier::Maintainer, None)?;
        assert!(!change.written);
        assert_eq!(files(&registry)?, after);
        Ok(())
    }

    #[test]
    fn an_interrupted_raise_keeps_the_old_role_with_the_new_end() -> TestResult {
        let (_dir, registry) = registry("n|d|t|observer|active|x\n")?;
        let id = device("d")?;
        let raised = PermissionTier::Maintainer;
        assert!(
            registry
                .set_role_with(&id, raised, Some(FUTURE), crash)
                .is_err()
        );
        assert_eq!(registry.scan()?.records[0].tier, PermissionTier::Observer);
        assert_eq!(registry.role_end(&id)?, Some(FUTURE));
        assert!(registry.set_role(&id, raised, Some(FUTURE))?.written);
        assert_eq!(registry.scan()?.records[0].tier, raised);
        assert_eq!(registry.role_end(&id)?, Some(FUTURE));
        Ok(())
    }

    #[test]
    fn an_interrupted_lowering_keeps_the_old_end_with_the_new_role() -> TestResult {
        let (dir, registry) = registry("n|d|t|maintainer|active|x\n")?;
        let id = device("d")?;
        registry.set_role_end(&id, Some(PAST))?;
        let lowered = PermissionTier::Operator;
        assert!(
            registry
                .set_role_with(&id, lowered, Some(FUTURE), crash)
                .is_err()
        );
        assert_eq!(registry.scan()?.records[0].tier, lowered);
        assert_eq!(registry.role_end(&id)?, Some(PAST));
        assert!(!resolves(&dir, "n")?);
        assert!(registry.set_role(&id, lowered, Some(FUTURE))?.written);
        assert_eq!(registry.role_end(&id)?, Some(FUTURE));
        assert!(resolves(&dir, "n")?);
        Ok(())
    }

    #[test]
    fn refused_role_changes_leave_both_files_untouched() -> TestResult {
        let text = "n1|dup|t|observer|active|a\nn2|dup|t|observer|active|b\n\
            n3|gone|t|observer|revoked|c\nn4|own|t|owner|active|d\nn5|ok|t|operator|active|e\n";
        let (_dir, registry) = registry(text)?;
        registry.set_role_end(&device("ok")?, Some(FUTURE))?;
        let before = files(&registry)?;
        let operator = PermissionTier::Operator;
        for (name, error) in [
            ("nope", TierChangeError::UnknownDevice),
            ("dup", TierChangeError::Ambiguous { count: 2 }),
            ("gone", TierChangeError::Revoked),
            ("own", TierChangeError::OwnerRole),
        ] {
            let change = registry.set_role(&device(name)?, operator, Some(PAST));
            assert_eq!(change, Err(error.clone()), "{name}");
            if name != "nope" {
                let end = registry.set_role_end(&device(name)?, Some(PAST));
                assert_eq!(end, Err(error), "{name}");
            }
        }
        for name in ["ok", "nope"] {
            assert_eq!(
                registry.set_role(&device(name)?, PermissionTier::Owner, None),
                Err(TierChangeError::OwnerRole)
            );
        }
        let unsuitable = registry.set_role_end(&device("a\"b")?, Some(PAST));
        assert!(matches!(unsuitable, Err(TierChangeError::Io(_))));
        assert_eq!(files(&registry)?, before);

        // Damaged ends are never replaced, not even by a removal.
        std::fs::write(registry.terms_path(), "damaged")?;
        let before = files(&registry)?;
        for until_unix in [Some(PAST), None] {
            let change = registry.set_role(&device("ok")?, PermissionTier::Observer, until_unix);
            assert!(matches!(change, Err(TierChangeError::Io(_))), "{change:?}");
            let end = registry.set_role_end(&device("ok")?, until_unix);
            assert!(matches!(end, Err(TierChangeError::Io(_))), "{end:?}");
        }
        assert_eq!(files(&registry)?, before);
        Ok(())
    }

    #[test]
    fn an_end_can_exist_before_the_device() -> TestResult {
        let dir = tempfile::tempdir()?;
        let registry = DeviceRegistry::new(dir.path());
        registry.set_role_end(&device("d")?, None)?;
        assert!(!registry.terms_path().exists());
        registry.set_role_end(&device("d")?, Some(PAST))?;
        assert!(!registry.path().exists());
        let record = DeviceRecord::parse("n|d|t|operator|active|x").ok_or("fixture must parse")?;
        registry.enroll(&record)?;
        assert!(!resolves(&dir, "n")?);

        let missing = DeviceRegistry::new(&dir.path().join("missing"));
        let result = missing.set_role_end(&device("d")?, Some(PAST));
        assert!(matches!(result, Err(TierChangeError::Io(_))), "{result:?}");
        assert_eq!(
            missing.set_role(&device("d")?, PermissionTier::Operator, None),
            Err(TierChangeError::UnknownDevice)
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_policy_check_waits_only_briefly_for_a_writer() -> TestResult {
        let (dir, registry) = registry(FILE)?;
        let mapper = RegistryIdentityMapper::new(dir.path());
        let writer = registry.lock_policy_for_write()?;
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            drop(writer);
        });
        let shared = mapper.try_lock_human_policy();
        holder.join().map_err(|_| "the writer thread panicked")?;
        assert!(shared.is_ok());
        drop(shared);

        let _writer = registry.lock_policy_for_write()?;
        let start = std::time::Instant::now();
        assert!(matches!(
            mapper.try_lock_human_policy(),
            Err(harw_protocol::PortError::Revoked)
        ));
        assert!(start.elapsed() >= POLICY_LOCK_WAIT);

        let missing = RegistryIdentityMapper::new(&dir.path().join("missing"));
        assert!(matches!(
            missing.try_lock_human_policy(),
            Err(harw_protocol::PortError::Revoked)
        ));
        Ok(())
    }
}
