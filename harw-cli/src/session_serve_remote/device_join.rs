//! Approved roles and new devices, as the gateway itself puts them into effect.
//!
//! While the gateway runs, the peer policy gate adds the new pin, so that no
//! connected device notices anything. At start the same steps complete what the
//! last process left open, before the pins are read.
//!
//! A new device is written in the order role end, pin, registry row. Until its
//! row exists it has no rights, so an interruption never leaves a device with
//! more than its approval, and repeating the same call completes it. No role is
//! ever raised to Owner here, and a revoked device never returns.
//!
//! Nothing here logs an ID, label, key, digest, address or path.

use std::{
    io::{ErrorKind, Read as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_node_listener::{DeviceRecord, DeviceRegistry, identity::TierChangeError};
use harw_protocol::device_access::{End, Enrollment};
use harw_session_host::HostError;
use harw_types::{DeviceId, NodeId, PermissionTier};

use super::{PeerPolicyGate, RemoteServeConfig, dod_wake::policy::PolicyFile};
use crate::{
    admin::enroll::{self, NewDevice, ServerIdentity},
    device_access::{
        DeviceEffect, IDENTITY_TAKEN, RESTART_REQUIRED, apply_waiting, enrolled_key,
        take_applying, take_worker_lock,
    },
    session_listener::{PEERS_FILE, peer_key_fingerprints},
};

/// Pin files of this gateway's own services. A running gateway has reserved
/// their nodes and keys, a starting one looks for them here.
const SERVICE_FILES: [&str; 3] = [
    "owner-placement-hub.toml",
    "r18-agent-tools.toml",
    "agent-tools-v1.json",
];
const MAX_SERVICE_BYTES: u64 = 1024 * 1024;

/// Changes to roles and devices with exactly the approved end.
pub(super) struct GatewayEffects {
    home: PathBuf,
    remote_dir: PathBuf,
    tenant: String,
    /// The listener publishes an Onion address.
    onion: bool,
    /// `None` when no usable server profile can be built. Roles still work.
    server: Option<ServerIdentity>,
    pins: Pins,
}

/// Who adds the pin of a new device.
enum Pins {
    /// The running gateway, without a restart.
    Live(Arc<PeerPolicyGate>),
    /// The file, before the gateway has read it. Without its own key the
    /// gateway cannot tell itself apart, so new devices wait.
    File {
        node: NodeId,
        key: Option<[u8; 32]>,
    },
}

/// A new device before its first write.
struct Addition<'a> {
    node: &'a NodeId,
    key: Vec<u8>,
    fingerprint: [u8; 32],
    record: DeviceRecord,
}

fn storage<E>(_: E) -> HostError {
    HostError::Storage("the device policy could not be read or written".into())
}

fn refused() -> HostError {
    HostError::Denied("this device change is not possible".into())
}

/// A stated refusal is final. Everything else can be tried again.
fn role_error(error: TierChangeError) -> HostError {
    match error {
        TierChangeError::Io(_) => storage(()),
        TierChangeError::UnknownDevice
        | TierChangeError::Ambiguous { .. }
        | TierChangeError::Revoked
        | TierChangeError::OwnerRole => refused(),
    }
}

fn pin_error(error: String) -> HostError {
    match error.as_str() {
        RESTART_REQUIRED => HostError::Busy(RESTART_REQUIRED.into()),
        IDENTITY_TAKEN => HostError::Denied(IDENTITY_TAKEN.into()),
        _ => storage(()),
    }
}

fn until(end: End) -> Option<i64> {
    match end {
        End::At(unix) => Some(unix),
        End::UntilRevoked => None,
    }
}

fn gateway_config(home: &Path) -> Result<harw_config::ResolvedConfig, String> {
    let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))
        .map_err(|_| "the active profile is unavailable")?;
    harw_config::discover_config(&[home.to_path_buf(), profile])
        .map_err(|_| "the gateway configuration is unreadable".to_owned())
}

impl GatewayEffects {
    /// The effects of the running gateway.
    pub(super) fn live(
        config: &RemoteServeConfig,
        gate: Arc<PeerPolicyGate>,
        node: &NodeId,
        public_key: &[u8],
    ) -> Result<Self, String> {
        let resolved = gateway_config(&config.home)?;
        let server = ServerIdentity::of_gateway(&config.home, &resolved, node, public_key).ok();
        if server.is_none() {
            tracing::warn!("new devices are not offered because the server profile is incomplete");
        }
        Ok(Self {
            home: config.home.clone(),
            remote_dir: config.remote_dir(),
            tenant: resolved.harness.admin.tenant.clone(),
            onion: resolved.harness.session_listener.onion,
            server,
            pins: Pins::Live(gate),
        })
    }

    /// The effects before a start, on the policy files alone.
    fn offline(home: &Path, remote_dir: &Path, key: Option<[u8; 32]>) -> Result<Self, String> {
        let resolved = gateway_config(home)?;
        let node = crate::session_listener::plan(&resolved.harness.session_listener)?.node;
        Ok(Self {
            home: home.to_path_buf(),
            remote_dir: remote_dir.to_path_buf(),
            tenant: resolved.harness.admin.tenant.clone(),
            onion: resolved.harness.session_listener.onion,
            server: None,
            pins: Pins::File { node, key },
        })
    }

    fn registry(&self) -> DeviceRegistry {
        DeviceRegistry::new(&self.remote_dir)
    }

    /// Run one change of a policy file. The running gateway records it as its
    /// own if `exact` confirms the result.
    fn own_change<T>(
        &self,
        file: PolicyFile,
        exact: impl FnOnce(&str, &str) -> bool,
        change: impl FnOnce() -> T,
    ) -> Result<T, HostError> {
        match &self.pins {
            Pins::Live(gate) => gate
                .own
                .record(&self.remote_dir, file, exact, change)
                .map_err(|_| HostError::Busy("the device policy is busy".into())),
            Pins::File { .. } => Ok(change()),
        }
    }

    fn addition<'a>(
        &self,
        enrollment: &'a Enrollment,
        role: PermissionTier,
        approvals: bool,
    ) -> Result<Addition<'a>, HostError> {
        let fingerprint = enrolled_key(enrollment)?;
        let key = data_encoding::HEXLOWER
            .decode(enrollment.public_key_hex.as_bytes())
            .map_err(|_| refused())?;
        let device = NewDevice {
            node_id: enrollment.node.as_str(),
            public_key: &key,
            label: &enrollment.label,
        };
        let record = enroll::approved_record(&self.tenant, device, role, approvals)
            .map_err(|_| refused())?;
        // Checked before the first write: the row must read back unchanged.
        if DeviceRecord::parse(&record.render()).as_ref() != Some(&record) {
            return Err(refused());
        }
        Ok(Addition {
            node: &enrollment.node,
            key,
            fingerprint,
            record,
        })
    }

    /// Whether the approved device is already completely in effect. Any other
    /// row with its node or device ID refuses the addition for good, also a
    /// revoked one and one whose role has ended.
    fn already_added(&self, new: &Addition<'_>, end: End) -> Result<bool, HostError> {
        let registry = self.registry();
        let scan = enroll::approval_scan(&registry).map_err(storage)?;
        let mut rows = scan.known().filter(|row| {
            row.node_id == new.record.node_id || row.device == new.record.device
        });
        let Some(row) = rows.next() else {
            return Ok(false);
        };
        if rows.next().is_some() || *row != new.record || row.revoked {
            return Err(refused());
        }
        let stored_end = registry.role_end(&row.device).map_err(storage)?;
        if stored_end != until(end) || self.pinned(new)? != Some(true) {
            return Err(refused());
        }
        Ok(true)
    }

    /// `None` without a pin, `Some(false)` when the node or the key is bound
    /// differently.
    fn pinned(&self, new: &Addition<'_>) -> Result<Option<bool>, HostError> {
        let text = enroll::approval_peers_text(&self.remote_dir.join(PEERS_FILE))
            .map_err(storage)?;
        let pins = peer_key_fingerprints(&text);
        Ok(match pins.get(new.node.as_str()) {
            Some(key) => Some(*key == new.fingerprint),
            None => pins
                .values()
                .any(|key| *key == new.fingerprint)
                .then_some(false),
        })
    }

    /// Everything that can refuse the pin, before the first write.
    fn check_pin(&self, new: &Addition<'_>) -> Result<(), HostError> {
        let (node, key) = match &self.pins {
            Pins::Live(gate) => {
                return gate.check_addition(new.node, &new.key).map_err(pin_error);
            }
            Pins::File { node, key } => (node, key.ok_or_else(|| storage(()))?),
        };
        if new.node == node || new.fingerprint == key || self.names_service(new)? {
            return Err(HostError::Denied(IDENTITY_TAKEN.into()));
        }
        match self.pinned(new)? {
            Some(true) => Ok(()),
            Some(false) => Err(HostError::Denied(IDENTITY_TAKEN.into())),
            // An embedded gateway is bound to the exact content of its pin
            // file. Only its deployment can add a device there.
            None if crate::embedded_uia::gateway_selected() => {
                Err(HostError::Busy(RESTART_REQUIRED.into()))
            }
            None => Ok(()),
        }
    }

    /// Whether a service pin file names this node or key. A file that exists
    /// but cannot be read proves nothing, so the addition waits.
    fn names_service(&self, new: &Addition<'_>) -> Result<bool, HostError> {
        let marks = [
            new.node.as_str().to_ascii_lowercase(),
            data_encoding::HEXLOWER.encode(&new.key),
            data_encoding::HEXLOWER.encode(&new.fingerprint),
        ];
        for name in SERVICE_FILES {
            let path = self.remote_dir.join(name);
            let file = match harw_fsutil::open_nofollow(&path, harw_fsutil::OpenMode::read_only())
            {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(storage(error)),
            };
            if !file.metadata().map_err(storage)?.is_file() {
                return Err(storage(()));
            }
            let mut text = String::new();
            file.take(MAX_SERVICE_BYTES + 1)
                .read_to_string(&mut text)
                .map_err(storage)?;
            if text.len() as u64 > MAX_SERVICE_BYTES {
                return Err(storage(()));
            }
            text.make_ascii_lowercase();
            if marks.iter().any(|mark| text.contains(mark.as_str())) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn write_pin(&self, new: &Addition<'_>) -> Result<(), HostError> {
        match &self.pins {
            Pins::Live(gate) => gate
                .commit_addition(new.node, &new.key)
                .map_err(pin_error),
            Pins::File { .. } if self.pinned(new)? == Some(true) => Ok(()),
            Pins::File { .. } => {
                let device = NewDevice {
                    node_id: new.node.as_str(),
                    public_key: &new.key,
                    label: &new.record.label,
                };
                enroll::add_pin(&self.remote_dir, &new.record, device).map_err(storage)
            }
        }
    }

    /// The last step. It checks once more under the policy lock that no row of
    /// this device exists.
    fn write_row(&self, new: &Addition<'_>) -> Result<(), HostError> {
        let line = new.record.render();
        self.own_change(
            PolicyFile::Registry,
            |old, new| one_line_added(old, new, &line),
            || enroll::add_record(&self.remote_dir, &new.record),
        )?
        .map_err(storage)
    }
}

/// `new` is `old` with exactly this line at its end.
fn one_line_added(old: &str, new: &str, line: &str) -> bool {
    let gap = if old.is_empty() || old.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    new.strip_prefix(old)
        .and_then(|rest| rest.strip_prefix(gap))
        .and_then(|rest| rest.strip_suffix('\n'))
        == Some(line)
}

/// Exactly one line changed, and only by the new role of this device.
fn one_role_changed(old: &str, new: &str, device: &DeviceId, role: PermissionTier) -> bool {
    if old.split_inclusive('\n').count() != new.split_inclusive('\n').count() {
        return false;
    }
    let mut changed = old
        .split_inclusive('\n')
        .zip(new.split_inclusive('\n'))
        .filter(|(before, after)| before != after);
    let (Some((before, after)), None) = (changed.next(), changed.next()) else {
        return false;
    };
    let Some(before) = DeviceRecord::parse(before) else {
        return false;
    };
    before.device == *device
        && DeviceRecord::parse(after)
            == Some(DeviceRecord {
                tier: role,
                ..before
            })
}

/// Exactly one new membership of this device, with the next revision.
fn one_membership_added(old: &str, new: &str, device: &DeviceId) -> bool {
    let parse = |text: &str| serde_json::from_str::<serde_json::Value>(text).ok();
    let (Some(old), Some(mut new)) = (parse(old), parse(new)) else {
        return false;
    };
    let revision = old["revision"].as_u64().and_then(|old| old.checked_add(1));
    let Some(added) = new
        .get_mut("bindings")
        .and_then(serde_json::Value::as_array_mut)
        .and_then(Vec::pop)
    else {
        return false;
    };
    if revision.is_none()
        || new["revision"].as_u64() != revision
        || added["issued_revision"].as_u64() != revision
        || !added["revoked_revision"].is_null()
        || added["device"]["device"].as_str() != Some(device.as_str())
    {
        return false;
    }
    // Everything else is unchanged.
    new["revision"] = old["revision"].clone();
    new == old
}

impl DeviceEffect for GatewayEffects {
    fn role_ends(&self) -> Result<Vec<(DeviceRecord, End)>, HostError> {
        let registry = self.registry();
        let scan = enroll::approval_scan(&registry).map_err(storage)?;
        let mut ends = Vec::new();
        for record in scan.known() {
            if record.revoked || record.tier == PermissionTier::Owner {
                continue;
            }
            if let Some(end) = registry.role_end(&record.device).map_err(storage)? {
                ends.push((record.clone(), End::At(end)));
            }
        }
        Ok(ends)
    }

    fn waiting(&self) -> Result<Vec<Enrollment>, HostError> {
        let server = self.server.as_ref().ok_or_else(|| storage(()))?;
        enroll::waiting_snapshot(&self.home, server, &self.tenant).map_err(storage)
    }

    fn apply_role(
        &self,
        device: &DeviceId,
        role: PermissionTier,
        end: End,
    ) -> Result<(), HostError> {
        if role == PermissionTier::Owner {
            return Err(refused());
        }
        // The registry itself refuses a device that is an Owner now.
        self.own_change(
            PolicyFile::Registry,
            |old, new| one_role_changed(old, new, device, role),
            || self.registry().set_role(device, role, until(end)),
        )?
        .map(drop)
        .map_err(role_error)
    }

    fn apply_join(
        &self,
        enrollment: &Enrollment,
        role: PermissionTier,
        approvals: bool,
        end: End,
    ) -> Result<(), HostError> {
        if role == PermissionTier::Owner {
            return Err(refused());
        }
        let new = self.addition(enrollment, role, approvals)?;
        if self.already_added(&new, end)? {
            return Ok(());
        }
        self.check_pin(&new)?;
        self.registry()
            .set_role_end(&new.record.device, until(end))
            .map_err(role_error)?;
        self.write_pin(&new)?;
        self.write_row(&new)
    }

    fn profile(&self) -> Result<String, HostError> {
        let unavailable = || HostError::Busy("the server profile is not available yet".into());
        let server = self.server.as_ref().ok_or_else(unavailable)?;
        let profile = server
            .profile_json(&self.remote_dir, &self.tenant)
            .map_err(|_| unavailable())?;
        let value: serde_json::Value =
            serde_json::from_str(&profile).map_err(|_| unavailable())?;
        let address = value.get("onion").and_then(serde_json::Value::as_str);
        // Only the address that this process has published, never an older one.
        if self.onion || address.is_some() {
            let published = crate::session_listener::onion_locator();
            if published.is_none() || address != published.as_deref() {
                return Err(unavailable());
            }
        }
        Ok(profile)
    }

    fn membership_change(&self, device: &DeviceId, change: &mut dyn FnMut() -> bool) -> bool {
        self.own_change(
            PolicyFile::Members,
            |old, new| one_membership_added(old, new, device),
            change,
        )
        .unwrap_or(false)
    }
}

/// Complete approved roles and new devices before the gateway reads its pins.
/// It does nothing while another process applies decisions. `own_key` is the
/// key fingerprint of the gateway. Without it new devices keep waiting.
///
/// Blocks and takes file locks. The caller holds no policy guard.
///
/// # Errors
/// The first change that could not be completed or recorded. It stays in the
/// list.
pub(crate) fn apply_waiting_at_start(
    home: &Path,
    remote_dir: &Path,
    own_key: Option<[u8; 32]>,
) -> Result<(), String> {
    let text = |error: HostError| error.to_string();
    if take_applying(remote_dir).map_err(text)?.is_empty() {
        return Ok(());
    }
    // Held until every row is recorded.
    let Some(_worker) = take_worker_lock(remote_dir).map_err(text)? else {
        return Ok(());
    };
    let effects = GatewayEffects::offline(home, remote_dir, own_key)?;
    apply_waiting(home, remote_dir, Arc::new(effects))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use harw_node_transport::{LivePinnedPeers, ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};
    use harw_protocol::device_access::{Approval, Choice, DecidedBy, FailureCode, Reply, Term};

    use super::*;
    use crate::{
        device_access::LocalOwner,
        session_serve::private_dir,
        session_serve_remote::{LivePeers, remote_state_dir, tests::fixture_key},
    };

    type Test<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
    type Key = [u8; ML_DSA_65_PUBLIC_KEY_LEN];

    const GATEWAY: Key = [9; ML_DSA_65_PUBLIC_KEY_LEN];
    const BOSS: Key = [1; ML_DSA_65_PUBLIC_KEY_LEN];
    const PHONE: Key = [7; ML_DSA_65_PUBLIC_KEY_LEN];
    /// Far enough in the future for every run.
    const END: End = End::At(4_000_000_000);
    const OPERATOR: PermissionTier = PermissionTier::Operator;

    struct Fixture {
        _temp: tempfile::TempDir,
        home: PathBuf,
        remote: PathBuf,
    }

    fn enrollment(key: &Key) -> Test<Enrollment> {
        let id = blake3::hash(key).to_hex();
        let id = id.as_str().get(..32).ok_or("node ID")?;
        Ok(Enrollment {
            label: "new phone".into(),
            node: NodeId::try_from_str(format!("phone-{id}"))?,
            public_key_hex: data_encoding::HEXLOWER.encode(key),
        })
    }

    fn device_of(enrollment: &Enrollment) -> Test<DeviceId> {
        Ok(DeviceId::try_from_str(enrollment.node.as_str())?)
    }

    fn denied<T>(result: Result<T, HostError>) -> bool {
        matches!(result, Err(HostError::Denied(_)))
    }

    impl Fixture {
        /// One owner device. Neither file ends with a line break, as after an
        /// edit by hand.
        fn new() -> Test<Self> {
            let temp = tempfile::tempdir()?;
            let home = temp.path().canonicalize()?.join("home");
            let remote = remote_state_dir(&home)?;
            private_dir(&remote)?;
            fixture_key(
                &home.join("config.toml"),
                b"[session_listener]\nnode_id = \"gateway\"\n[admin]\ntenant = \"tenant\"\n",
            )?;
            let pins = format!("boss-node|{}", data_encoding::HEXLOWER.encode(&BOSS));
            fixture_key(&remote.join(PEERS_FILE), pins.as_bytes())?;
            fixture_key(
                DeviceRegistry::new(&remote).path(),
                b"boss-node|boss|tenant|owner|active|Boss|approve",
            )?;
            Ok(Self {
                _temp: temp,
                home,
                remote,
            })
        }

        fn registry(&self) -> DeviceRegistry {
            DeviceRegistry::new(&self.remote)
        }

        /// As after a start with the current files.
        fn live(&self) -> Test<GatewayEffects> {
            let state = self.remote.parent().ok_or("state directory")?;
            let mut config = RemoteServeConfig::new(state, &self.home, &self.home);
            let text = fs::read_to_string(self.remote.join(PEERS_FILE))?;
            config.peer_pins_digest = Some(*blake3::hash(text.as_bytes()).as_bytes());
            let peers = crate::session_listener::parse_peers(&text).0;
            config.live_peers = Some(LivePeers(LivePinnedPeers::new(peers)));
            let gate = PeerPolicyGate::open(&config)?;
            let node = NodeId::try_from_str("gateway")?;
            gate.reserve(&node, node_key_fingerprint(&GATEWAY));
            Ok(GatewayEffects::live(
                &config,
                Arc::new(gate),
                &node,
                &GATEWAY,
            )?)
        }

        fn offline(&self) -> Test<GatewayEffects> {
            Ok(GatewayEffects::offline(
                &self.home,
                &self.remote,
                node_key_fingerprint(&GATEWAY),
            )?)
        }

        fn files(&self) -> Test<(String, String)> {
            Ok((
                fs::read_to_string(self.remote.join(PEERS_FILE))?,
                fs::read_to_string(self.registry().path())?,
            ))
        }

        /// The one complete state, and nothing of the old device changed.
        fn assert_added(&self, new: &Enrollment, end: End) -> Test {
            let scan = self.registry().scan_bounded(1024 * 1024)?;
            assert!(scan.rejected.is_empty());
            let rows: Vec<_> = scan.known().collect();
            assert_eq!(rows.len(), 2);
            let row = rows
                .iter()
                .find(|row| row.node_id == new.node)
                .ok_or("new row")?;
            assert_eq!(row.device.as_str(), new.node.as_str());
            assert_eq!(
                (row.tier, row.revoked, row.approve_optin),
                (OPERATOR, false, false)
            );
            assert_eq!(self.registry().role_end(&row.device)?, until(end));
            let (pins, rows) = self.files()?;
            let pins = peer_key_fingerprints(&pins);
            assert_eq!(pins.len(), 2);
            assert_eq!(
                pins.get(new.node.as_str()).copied(),
                node_key_fingerprint(&PHONE)
            );
            assert!(rows.starts_with("boss-node|boss|tenant|owner|active|Boss|approve\n"));
            assert!(rows.ends_with('\n'));
            Ok(())
        }

        /// A recorded approval of a new device that nobody has applied yet.
        fn approve(&self, new: &Enrollment, term: Term) -> Test<End> {
            // Deciding needs a gateway that would apply the decision.
            let _gateway = take_worker_lock(&self.remote)?.ok_or("worker lock")?;
            let owner = LocalOwner::open(&self.home, DecidedBy::Local)?;
            let Reply::Row { row, .. } = owner.propose(new.clone())? else {
                return Err("proposed request".into());
            };
            let choice = Choice::Approve(Approval {
                term,
                role: Some(OPERATOR),
                approvals: false,
                assistant: None,
            });
            let Reply::Reviewed { review, .. } =
                owner.review(row.id.clone(), row.revision, choice.clone())?
            else {
                return Err("reviewed request".into());
            };
            let Reply::Row { row, .. } = owner.decide(row.id, row.revision, choice, review)?
            else {
                return Err("decided request".into());
            };
            Ok(row
                .decision
                .and_then(|decision| decision.end)
                .ok_or("recorded end")?)
        }

        fn start(&self) -> Result<(), String> {
            apply_waiting_at_start(&self.home, &self.remote, node_key_fingerprint(&GATEWAY))
        }
    }

    #[test]
    fn an_interrupted_addition_is_completed_with_the_same_end() -> Test {
        for running in [true, false] {
            for written in 0..=3 {
                let f = Fixture::new()?;
                let new = enrollment(&PHONE)?;
                let before = if running { f.live()? } else { f.offline()? };
                let addition = before.addition(&new, OPERATOR, false)?;
                if written > 0 {
                    f.registry().set_role_end(&device_of(&new)?, until(END))?;
                }
                if written > 1 {
                    before.write_pin(&addition)?;
                }
                if written > 2 {
                    before.write_row(&addition)?;
                }
                // Both the same process and the next one can go on.
                before.apply_join(&new, OPERATOR, false, END)?;
                f.assert_added(&new, END)?;
                let files = f.files()?;
                for effects in [f.live()?, f.offline()?] {
                    effects.apply_join(&new, OPERATOR, false, END)?;
                    assert!(denied(effects.apply_join(
                        &new,
                        OPERATOR,
                        false,
                        End::UntilRevoked
                    )));
                    assert!(denied(effects.apply_join(&new, OPERATOR, true, END)));
                }
                assert!(files == f.files()?);
            }
        }
        Ok(())
    }

    #[test]
    fn a_revoked_or_ended_device_is_never_added_again() -> Test {
        for revoked in [true, false] {
            let f = Fixture::new()?;
            let new = enrollment(&PHONE)?;
            f.live()?.apply_join(&new, OPERATOR, false, END)?;
            if revoked {
                f.registry().mark_revoked(&device_of(&new)?)?;
            } else {
                f.registry().set_role_end(&device_of(&new)?, Some(1))?;
            }
            let files = f.files()?;
            for effects in [f.live()?, f.offline()?] {
                assert!(denied(effects.apply_join(&new, OPERATOR, false, END)));
            }
            // An ended role continues only by its own request.
            let renewed = f.live()?.apply_role(&device_of(&new)?, OPERATOR, END);
            assert_eq!(denied(renewed), revoked);
            assert!(files == f.files()?);
        }
        Ok(())
    }

    #[test]
    fn owner_rights_and_foreign_node_ids_are_refused_without_a_write() -> Test {
        let f = Fixture::new()?;
        let new = enrollment(&PHONE)?;
        let mut foreign = new.clone();
        foreign.node = enrollment(&[8; ML_DSA_65_PUBLIC_KEY_LEN])?.node;
        let files = f.files()?;
        let boss = DeviceId::try_from_str("boss")?;
        for effects in [f.live()?, f.offline()?] {
            assert!(denied(effects.apply_join(
                &new,
                PermissionTier::Owner,
                false,
                End::UntilRevoked
            )));
            assert!(denied(effects.apply_join(&foreign, OPERATOR, false, END)));
            assert!(denied(effects.apply_role(
                &boss,
                PermissionTier::Owner,
                End::UntilRevoked
            )));
            // An Owner device is not changed here either.
            assert!(denied(effects.apply_role(&boss, OPERATOR, END)));
        }
        assert!(files == f.files()?);
        assert!(f.registry().role_end(&device_of(&new)?)?.is_none());
        Ok(())
    }

    #[test]
    fn a_service_node_or_key_is_refused_at_start() -> Test {
        let new = enrollment(&PHONE)?;
        for name in SERVICE_FILES {
            let f = Fixture::new()?;
            let text = format!("public_key_hex = \"{}\"\n", new.public_key_hex);
            fixture_key(&f.remote.join(name), text.as_bytes())?;
            let result = f.offline()?.apply_join(&new, OPERATOR, false, END);
            assert!(
                matches!(result, Err(HostError::Denied(text)) if text == IDENTITY_TAKEN),
                "{name}"
            );
            // An unreadable file proves nothing: the decision waits.
            fs::remove_file(f.remote.join(name))?;
            fs::create_dir(f.remote.join(name))?;
            let result = f.offline()?.apply_join(&new, OPERATOR, false, END);
            assert!(matches!(result, Err(HostError::Storage(_))), "{name}");
            assert!(f.registry().role_end(&device_of(&new)?)?.is_none());
        }
        let f = Fixture::new()?;
        let own = enrollment(&GATEWAY)?;
        for effects in [f.live()?, f.offline()?] {
            let result = effects.apply_join(&own, OPERATOR, false, END);
            assert!(matches!(result, Err(HostError::Denied(text)) if text == IDENTITY_TAKEN));
        }
        let unknown = GatewayEffects::offline(&f.home, &f.remote, None)?;
        assert!(matches!(
            unknown.apply_join(&new, OPERATOR, false, END),
            Err(HostError::Storage(_))
        ));
        Ok(())
    }

    #[test]
    fn a_role_changes_with_its_end_and_ended_roles_stay_listed() -> Test {
        let f = Fixture::new()?;
        let new = enrollment(&PHONE)?;
        let effects = f.live()?;
        effects.apply_join(&new, OPERATOR, false, End::UntilRevoked)?;
        assert!(effects.role_ends()?.is_empty());
        let device = device_of(&new)?;
        effects.apply_role(&device, PermissionTier::Observer, END)?;
        // The completed change can be repeated.
        effects.apply_role(&device, PermissionTier::Observer, END)?;
        f.registry().set_role_end(&device, Some(1))?;
        let ends = effects.role_ends()?;
        let [(row, end)] = ends.as_slice() else {
            return Err("one role end".into());
        };
        assert_eq!((&row.device, *end), (&device, End::At(1)));
        assert_eq!(row.tier, PermissionTier::Observer);
        let unknown = DeviceId::try_from_str("unknown")?;
        assert!(denied(effects.apply_role(&unknown, OPERATOR, END)));
        Ok(())
    }

    #[test]
    fn a_start_completes_an_approved_device_once() -> Test {
        let f = Fixture::new()?;
        // Without a list the start creates nothing.
        f.start()?;
        assert_eq!(fs::read_dir(&f.remote)?.count(), 2);

        let new = enrollment(&PHONE)?;
        let end = f.approve(&new, Term::Seconds(86_400))?;
        let files = f.files()?;
        {
            let _other = take_worker_lock(&f.remote)?.ok_or("worker lock")?;
            f.start()?;
            assert!(files == f.files()?);
        }
        assert_eq!(take_applying(&f.remote)?.len(), 1);
        f.start()?;
        f.assert_added(&new, end)?;
        assert!(take_applying(&f.remote)?.is_empty());
        let files = f.files()?;
        f.start()?;
        assert!(files == f.files()?);
        Ok(())
    }

    #[test]
    fn a_taken_identity_ends_the_request_and_a_busy_gateway_keeps_it() -> Test {
        let f = Fixture::new()?;
        let new = enrollment(&PHONE)?;
        f.approve(&new, Term::UntilRevoked)?;
        // Without its own key the gateway decides nothing.
        apply_waiting_at_start(&f.home, &f.remote, None)?;
        assert_eq!(take_applying(&f.remote)?.len(), 1);
        fixture_key(
            &f.remote.join("agent-tools-v1.json"),
            new.public_key_hex.as_bytes(),
        )?;
        let files = f.files()?;
        f.start()?;
        assert!(files == f.files()?);
        assert!(take_applying(&f.remote)?.is_empty());
        let owner = LocalOwner::open(&f.home, DecidedBy::Local)?;
        let Reply::Page(page) = owner.page(None, 10)? else {
            return Err("request list".into());
        };
        assert_eq!(
            page.rows
                .iter()
                .filter_map(|row| row.decision.as_ref()?.failure)
                .collect::<Vec<_>>(),
            [FailureCode::Internal]
        );
        Ok(())
    }

    #[test]
    fn only_the_exact_change_counts_as_an_own_one() -> Test {
        assert!(one_line_added("", "new\n", "new"));
        assert!(one_line_added("old", "old\nnew\n", "new"));
        assert!(one_line_added("old\n", "old\nnew\n", "new"));
        for text in ["old\nnew", "old\n\nnew\n", "old\nnew\nmore\n", "new\n", "old\n"] {
            assert!(!one_line_added("old\n", text, "new"), "{text:?}");
        }

        let tablet = DeviceId::try_from_str("tablet")?;
        let row = |tier: &str, label: &str| {
            format!("boss|boss|t|owner|active|Boss\r\nnode|tablet|t|{tier}|active|{label}")
        };
        let old = row("observer", "Tablet");
        let role = |new: &str| one_role_changed(&old, new, &tablet, OPERATOR);
        assert!(role(&row("operator", "Tablet")));
        assert!(!role(&old));
        assert!(!role(&row("maintainer", "Tablet")));
        assert!(!role(&row("operator", "Other")));
        assert!(!role(&row("operator", "Tablet").replace("Boss", "Chef")));
        assert!(!role(&(row("operator", "Tablet") + "\nmore")));

        let members = |revision: u64, devices: &[&str]| {
            let rows: Vec<_> = devices
                .iter()
                .zip(1_u64..)
                .map(|(device, issued)| {
                    serde_json::json!({
                        "user": "user",
                        "device": { "device": device },
                        "issued_revision": issued,
                        "revoked_revision": null,
                    })
                })
                .collect();
            serde_json::json!({ "version": 1, "revision": revision, "bindings": rows }).to_string()
        };
        let old = members(1, &["boss"]);
        let added = |new: &str| one_membership_added(&old, new, &tablet);
        assert!(added(&members(2, &["boss", "tablet"])));
        assert!(!added(&old));
        assert!(!added(&members(3, &["boss", "tablet"])));
        assert!(!added(&members(2, &["boss", "other"])));
        assert!(!added(&members(2, &["other", "tablet"])));
        assert!(!added(&members(2, &["tablet"])));
        assert!(!added("[]") && !added("damaged"));
        Ok(())
    }
}
