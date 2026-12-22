//! Standing operator authority for one device. The relay never resolves
//! users, reads the registry or receives any part of this binding.

use std::{
    collections::VecDeque,
    fs::File,
    io::Read as _,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use harw_fsutil::{OpenMode, open_beneath};
use harw_node_listener::identity::REGISTRY_FILE;
use harw_protocol::PortError;
use harw_session_host::{SessionHost, dod_read::DodReadGrant, membership::VerifiedUserMembership};
use harw_types::{ContentDigest, DeviceId, NodeId, PermissionTier};

use super::super::{PeerPolicyGate, RemoteServeConfig, remote_state_dir};
use crate::{
    admin::membership::Registry,
    personal_uia_grant::active_device,
    personal_uia_provision::{lock_current_remote, open_private},
    session_listener::PEERS_FILE,
};

const GRANT: &str = "HARW_DOD_MOBILE_WAKE_GRANT";
const DIRECTORY: &str = "HARW_DOD_MOBILE_WAKE_DIRECTORY";
const REVISION: &str = "HARW_DOD_MOBILE_WAKE_REVISION";
const READ: &str = "HARW_DOD_MOBILE_READ_GRANT";

pub(super) struct Settings {
    pub grant: DodReadGrant,
    pub directory: PathBuf,
    pub revision: ContentDigest,
}

impl Settings {
    pub(super) fn read() -> Result<Option<Self>, PortError> {
        Self::parse(|name| std::env::var_os(name))
    }

    fn parse(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Result<Option<Self>, PortError> {
        let values = [GRANT, DIRECTORY, REVISION].map(&get);
        if values.iter().all(Option::is_none) {
            return Ok(None);
        }
        let [Some(grant), Some(directory), Some(revision)] = values else {
            return Err(PortError::Revoked);
        };
        let grant = grant
            .to_str()
            .and_then(DodReadGrant::parse)
            .ok_or(PortError::Revoked)?;
        let read = get(READ)
            .as_deref()
            .and_then(|v| v.to_str())
            .and_then(DodReadGrant::parse)
            .ok_or(PortError::Revoked)?;
        let value = revision.to_str().ok_or(PortError::Revoked)?;
        let revision: ContentDigest = value.parse().map_err(|_| PortError::Revoked)?;
        let directory = PathBuf::from(directory);
        if !grant.same_scope(&read)
            || value != revision.to_string()
            || value.bytes().all(|b| b == b'0')
            || !directory.is_absolute()
        {
            return Err(PortError::Revoked);
        }
        Ok(Some(Self {
            grant,
            directory,
            revision,
        }))
    }

    pub(super) fn check_location(&self, config: &RemoteServeConfig) -> Result<(), PortError> {
        let path = self
            .directory
            .canonicalize()
            .map_err(|_| PortError::Revoked)?;
        if path != self.directory
            || path.parent().is_none()
            || path.starts_with("/var/lib/harw-dod")
            || path.starts_with("/var/lib/harw-dod-watch")
        {
            return Err(PortError::Revoked);
        }
        // Never put this short-lived custody in a profile, its backup set,
        // the launcher state or the gateway's user-selected work tree.
        for other in [&config.home, &config.state_dir, &config.cwd] {
            let other = other.canonicalize().map_err(|_| PortError::Revoked)?;
            if other.starts_with(&path) || path.starts_with(other) {
                return Err(PortError::Revoked);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
struct Generation {
    dev: u64,
    ino: u64,
    seconds: i64,
    nanos: i64,
}

fn generation(dir: &File, name: &str) -> Result<Generation, PortError> {
    let file = open_beneath(dir.as_fd(), Path::new(name), OpenMode::read_only())
        .map_err(|_| PortError::Revoked)?;
    let m = file.metadata().map_err(|_| PortError::Revoked)?;
    if !m.is_file() || m.nlink() != 1 || m.mode() & 0o022 != 0 {
        return Err(PortError::Revoked);
    }
    Ok(Generation {
        dev: m.dev(),
        ino: m.ino(),
        seconds: m.ctime(),
        nanos: m.ctime_nsec(),
    })
}

/// Generations of the three policy files, in the order of [`PolicyFile`].
type Sample = [Generation; 3];

fn enrollment(dir: &File) -> Result<Sample, PortError> {
    Ok([
        generation(dir, PolicyFile::Registry.name())?,
        generation(dir, PolicyFile::Peers.name())?,
        generation(dir, PolicyFile::Members.name())?,
    ])
}

/// The one policy file that a change of this gateway replaces.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::session_serve_remote) enum PolicyFile {
    Registry,
    Peers,
    Members,
}

impl PolicyFile {
    const fn name(self) -> &'static str {
        match self {
            Self::Registry => REGISTRY_FILE,
            Self::Peers => PEERS_FILE,
            Self::Members => "user-device-membership-v1.json",
        }
    }

    /// Whether the two samples differ in no other file.
    fn only_change(self, before: &Sample, after: &Sample) -> bool {
        [Self::Registry, Self::Peers, Self::Members]
            .into_iter()
            .zip(before.iter().zip(after))
            .all(|(file, (before, after))| file == self || before == after)
    }
}

/// More changes than this end every older consent, as a foreign edit does.
const MAX_OWN_CHANGES: usize = 512;
/// How often a recorded change asks for the shared policy lock afterwards. Each
/// attempt waits by itself.
const LOCK_ATTEMPTS: usize = 20;
/// How often and how long an effect waits for a running change of this gateway.
const CHANGE_ATTEMPTS: usize = 20;
const CHANGE_PAUSE: Duration = Duration::from_millis(50);
const MAX_POLICY_BYTES: u64 = 4 * 1024 * 1024;

/// The policy changes of this gateway, so that adding a device does not end a
/// consent which this device does not concern.
///
/// Each step connects the exact file generations before and after one change.
/// A consent survives only along an unbroken chain of them. A foreign edit
/// before, between or after the steps breaks the chain, also when it restores
/// the same content. The one limit: an edit exactly between the two lock holds
/// of [`Self::record`] is recognized by its content only.
#[derive(Default)]
pub(in crate::session_serve_remote) struct OwnChanges(Mutex<Chain>);

#[derive(Default)]
struct Chain {
    steps: VecDeque<(Sample, Sample)>,
    writing: Option<(PolicyFile, Sample)>,
}

/// One change that has begun. Without [`Self::finish`] it counts as foreign.
pub(in crate::session_serve_remote) struct Step<'a> {
    own: &'a OwnChanges,
    open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
    /// The start state, changed at most by this gateway itself.
    Same,
    /// This gateway is changing one file now. Nothing is decided yet.
    Writing,
    Changed,
}

impl OwnChanges {
    /// Start one change of `file`. The caller holds the policy lock while it
    /// calls this. `None` when the files cannot be sampled, for example before
    /// the first membership, or while another change runs: the change is then
    /// done without a record.
    pub(in crate::session_serve_remote) fn begin(
        &self,
        dir: &File,
        file: PolicyFile,
    ) -> Option<Step<'_>> {
        let mut chain = self.0.lock().ok()?;
        if chain.writing.is_some() {
            return None;
        }
        chain.writing = Some((file, enrollment(dir).ok()?));
        Some(Step {
            own: self,
            open: true,
        })
    }

    /// Follow the chain from `start`. Sampled under the same short lock that
    /// begins and finishes a step, so that none is seen halfway.
    fn standing(&self, dir: &File, start: &Sample) -> Standing {
        let Ok(chain) = self.0.lock() else {
            return Standing::Changed;
        };
        let now = enrollment(dir);
        let mut at = *start;
        for (before, after) in &chain.steps {
            if *before == at {
                at = *after;
            }
        }
        if now.as_ref().is_ok_and(|now| *now == at) {
            return Standing::Same;
        }
        match &chain.writing {
            // A file that is replaced at this moment cannot be sampled.
            Some((file, before))
                if *before == at
                    && now
                        .as_ref()
                        .map_or(true, |now| file.only_change(before, now)) =>
            {
                Standing::Writing
            }
            _ => Standing::Changed,
        }
    }

    /// Run a change that takes the exclusive policy lock itself, and record it
    /// if `exact` confirms the old and the new text of `file`.
    ///
    /// The caller holds no policy guard. `change` runs at most once, and its
    /// result is returned unchanged.
    ///
    /// # Errors
    /// The first lock was busy. Nothing was changed.
    pub(in crate::session_serve_remote) fn record<T>(
        &self,
        remote: &Path,
        file: PolicyFile,
        exact: impl FnOnce(&str, &str) -> bool,
        change: impl FnOnce() -> T,
    ) -> Result<T, String> {
        let dir = open_private(remote).map_err(|_| "the device policy cannot be read")?;
        let (step, old) = {
            let _policy = lock_current_remote(remote, &dir)?;
            (self.begin(&dir, file), policy_text(&dir, file))
        };
        let result = change();
        if let (Some(step), Some(old)) = (step, old) {
            let policy = (0..LOCK_ATTEMPTS).find_map(|_| lock_current_remote(remote, &dir).ok());
            if policy.is_some() && policy_text(&dir, file).is_some_and(|new| exact(&old, &new)) {
                step.finish(&dir, true);
            }
        }
        Ok(result)
    }
}

impl Step<'_> {
    /// Record the change, if exactly the announced file was replaced and
    /// `exact` says that its content differs by this change only.
    pub(in crate::session_serve_remote) fn finish(mut self, dir: &File, exact: bool) {
        self.open = false;
        let mut chain = self.own.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some((file, before)) = chain.writing.take() else {
            return;
        };
        let Ok(after) = enrollment(dir) else {
            return;
        };
        if exact && before != after && file.only_change(&before, &after) {
            if chain.steps.len() == MAX_OWN_CHANGES {
                chain.steps.pop_front();
            }
            chain.steps.push_back((before, after));
        }
    }
}

impl Drop for Step<'_> {
    fn drop(&mut self) {
        if self.open {
            self.own
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .writing = None;
        }
    }
}

/// One policy file as text. Read only to compare it with its next version.
fn policy_text(dir: &File, file: PolicyFile) -> Option<String> {
    let file = open_beneath(dir.as_fd(), Path::new(file.name()), OpenMode::read_only()).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_POLICY_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= MAX_POLICY_BYTES).then_some(text)
}

/// Whether the registry still holds an Owner role with a fitting membership.
/// `None` when any policy file is missing, unreadable or being written. That
/// is unknown and proves no loss.
fn owner_row(remote: &Path, fits: impl Fn(&VerifiedUserMembership) -> bool) -> Option<bool> {
    enrollment(&open_private(remote).ok()?).ok()?;
    let rows = Registry::open(remote.to_owned())
        .ok()?
        .access_members()
        .ok()?;
    Some(rows.iter().any(|row| {
        !row.ended
            && row.record.tier == PermissionTier::Owner
            && row.member.as_ref().is_some_and(&fits)
    }))
}

/// Shared identity generation only. No wake or DoD authority crosses domains.
/// Strict on purpose: here every change counts, also one of this gateway.
pub(in crate::session_serve_remote) fn enrollment_revision(
    dir: &File,
) -> Result<ContentDigest, PortError> {
    let bytes = serde_json::to_vec(&enrollment(dir)?).map_err(|_| PortError::Revoked)?;
    Ok(ContentDigest::of(&bytes))
}

pub(super) struct Policy {
    home: PathBuf,
    path: PathBuf,
    directory: File,
    /// Where the chain of own changes starts. Only [`Self::adopt`] moves it.
    enrolled: Mutex<Sample>,
    pins: Arc<PeerPolicyGate>,
    member: VerifiedUserMembership,
}

impl Policy {
    pub(super) fn open(
        config: &RemoteServeConfig,
        settings: &Settings,
        pins: Arc<PeerPolicyGate>,
    ) -> Result<Self, PortError> {
        let path = config.remote_dir();
        let directory = open_private(&path).map_err(|_| PortError::Revoked)?;
        let _locked = lock_current_remote(&path, &directory).map_err(|_| PortError::Revoked)?;
        let enrolled = enrollment(&directory)?;
        let device = DeviceId::parse(settings.grant.scope().1).map_err(|_| PortError::Revoked)?;
        let member = Registry::open(path.clone())
            .and_then(|registry| registry.owner_provisioning_membership(&device))
            .map_err(|_| PortError::Revoked)?;
        if !settings.grant.matches_member(&member)
            || !pins.bound()
            || pins.fingerprint(member.node.as_str()) != Some(member.key_fingerprint)
            || member.issued_revision == 0
        {
            return Err(PortError::Revoked);
        }
        let policy = Self {
            home: config.home.clone(),
            path,
            directory,
            enrolled: Mutex::new(enrolled),
            pins,
            member,
        };
        policy.check(&policy.member)?;
        Ok(policy)
    }

    pub(super) fn binding(
        &self,
        revision: ContentDigest,
        node: &NodeId,
        public_key: &[u8],
        epoch: u64,
    ) -> Result<ContentDigest, PortError> {
        let pin =
            harw_node_transport::node_key_fingerprint(public_key).ok_or(PortError::Revoked)?;
        let mount = self.directory.metadata().map_err(|_| PortError::Revoked)?;
        let enrolled = *self.enrolled.lock().map_err(|_| PortError::Revoked)?;
        let member = &self.member;
        let material = serde_json::to_vec(&(
            "harw.mobile.dod.wake.v1",
            revision,
            node.as_str(),
            pin,
            epoch,
            (mount.dev(), mount.ino()),
            enrolled,
            member.tenant.as_str(),
            member.device.as_str(),
            member.node.as_str(),
            member.key_fingerprint,
            &member.user_id,
            member.issued_revision,
        ))
        .map_err(|_| PortError::Revoked)?;
        Ok(ContentDigest::of(&material))
    }

    /// The enrollment that a standing consent belongs to. Unlike
    /// [`Self::binding`] it outlives a restart and rewritten policy files, but
    /// no other key, device, membership issuance or operator revision.
    pub(super) fn consent(
        &self,
        revision: ContentDigest,
        node: &NodeId,
        public_key: &[u8],
    ) -> Result<ContentDigest, PortError> {
        let pin =
            harw_node_transport::node_key_fingerprint(public_key).ok_or(PortError::Revoked)?;
        let member = &self.member;
        let material = serde_json::to_vec(&(
            "harw.mobile.dod.wake.standing.v1",
            revision,
            node.as_str(),
            pin,
            member.tenant.as_str(),
            member.device.as_str(),
            member.node.as_str(),
            member.key_fingerprint,
            &member.user_id,
            member.issued_revision,
        ))
        .map_err(|_| PortError::Revoked)?;
        Ok(ContentDigest::of(&material))
    }

    /// The device has definitely lost the Owner role, its membership or its
    /// key. A busy or unreadable policy is no answer.
    pub(super) fn owner_lost(&self) -> bool {
        let Ok(_guard) = lock_current_remote(&self.path, &self.directory) else {
            return false;
        };
        self.standing() != Standing::Writing
            && owner_row(&self.path, |member| member == &self.member) == Some(false)
    }

    /// The same answer for a gateway whose start could not open the policy.
    pub(super) fn owner_ended(config: &RemoteServeConfig, settings: &Settings) -> bool {
        let path = config.remote_dir();
        let Ok(directory) = open_private(&path) else {
            return false;
        };
        let Ok(_guard) = lock_current_remote(&path, &directory) else {
            return false;
        };
        owner_row(&path, |member| settings.grant.matches_member(member)) == Some(false)
    }

    /// Follow a foreign edit that left the Owner role, the membership and the
    /// key of this device untouched. Only a standing consent may ask for this.
    /// Anything else, also a replaced directory, changes nothing.
    pub(super) fn adopt(&self) -> bool {
        let Ok(_guard) = lock_current_remote(&self.path, &self.directory) else {
            return false;
        };
        if !self.pins.current()
            || self.pins.fingerprint(self.member.node.as_str()) != Some(self.member.key_fingerprint)
            || remote_state_dir(&self.home).ok().as_ref() != Some(&self.path)
        {
            return false;
        }
        let Ok(before) = enrollment(&self.directory) else {
            return false;
        };
        if owner_row(&self.path, |member| member == &self.member) != Some(true)
            || !enrollment(&self.directory).is_ok_and(|after| after == before)
        {
            return false;
        }
        let Ok(mut enrolled) = self.enrolled.lock() else {
            return false;
        };
        *enrolled = before;
        true
    }

    /// The caller already holds both human policy and membership guards.
    pub(super) fn check(&self, member: &VerifiedUserMembership) -> Result<(), PortError> {
        if member != &self.member
            || !self.pins.current()
            || remote_state_dir(&self.home).ok().as_ref() != Some(&self.path)
        {
            return Err(PortError::Revoked);
        }
        match self.standing() {
            Standing::Same => {}
            Standing::Writing => {
                return Err(PortError::Busy("the device policy is changing".into()));
            }
            Standing::Changed => return Err(PortError::Revoked),
        }
        if !active_device(&self.path, member)
            .is_ok_and(|device| device.tier == PermissionTier::Owner)
        {
            return Err(PortError::Revoked);
        }
        Ok(())
    }

    /// A rewritten policy or replacement directory invalidates old consent,
    /// even if the operator immediately restores the old display values. Only
    /// the recorded changes of this gateway do not, nor one that is running.
    /// See [`Self::adopt`] for a standing consent.
    pub(super) fn same_enrollment(&self) -> bool {
        self.standing() != Standing::Changed
    }

    fn standing(&self) -> Standing {
        let Ok(current) = open_private(&self.path).and_then(|file| file.metadata()) else {
            return Standing::Changed;
        };
        let Ok(mounted) = self.directory.metadata() else {
            return Standing::Changed;
        };
        if (mounted.dev(), mounted.ino()) != (current.dev(), current.ino()) {
            return Standing::Changed;
        }
        // Copied, so that this lock is never held together with the chain.
        let Some(enrolled) = self.enrolled.lock().ok().map(|sample| *sample) else {
            return Standing::Changed;
        };
        self.pins.own.standing(&self.directory, &enrolled)
    }

    /// Run `effect` at most once under the live authority of the device.
    ///
    /// A change of this gateway itself is awaited shortly. Otherwise a wake
    /// that is already claimed would be lost, although the consent holds. An
    /// effect that has begun is never repeated. Blocks.
    pub(super) fn with_owner(
        &self,
        host: &SessionHost,
        effect: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        let mut begun = false;
        for _ in 1..CHANGE_ATTEMPTS {
            let result = self.try_owner(host, &mut || {
                begun = true;
                effect()
            });
            // The host reports a membership that is being written as revoked.
            let changing = matches!(result, Err(PortError::Busy(_)))
                || (result.is_err() && self.standing() == Standing::Writing);
            if begun || !changing {
                return result;
            }
            std::thread::sleep(CHANGE_PAUSE);
        }
        self.try_owner(host, effect)
    }

    fn try_owner(
        &self,
        host: &SessionHost,
        effect: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        let Ok(_guard) = lock_current_remote(&self.path, &self.directory) else {
            // A writer holds the lock. That alone revokes nothing.
            return Err(if self.same_enrollment() {
                PortError::Busy("the device policy is locked".into())
            } else {
                PortError::Revoked
            });
        };
        host.with_current_dod_wake_device(&self.member, &mut || {
            self.check(&self.member)?;
            effect()
        })
    }
}

#[cfg(test)]
mod tests;

/// The consent of one device next to the own changes of the gateway.
#[cfg(test)]
mod own_change_tests {
    use std::fs;

    use harw_node_listener::DeviceRegistry;
    use harw_node_transport::{LivePinnedPeers, ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};
    use harw_session_host::{HostConfig, approvals::MemoryApprovals, replay::MemoryTranscripts};

    use super::*;
    use crate::{
        session_serve::private_dir,
        session_serve_remote::{
            LivePeers,
            tests::{NoopDriver, fixture_key},
        },
    };

    type Test<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
    type Key = [u8; ML_DSA_65_PUBLIC_KEY_LEN];

    const USER: &str = "u_10000000000000000000000000000000";
    const PHONE: Key = [7; ML_DSA_65_PUBLIC_KEY_LEN];
    const TABLET: Key = [5; ML_DSA_65_PUBLIC_KEY_LEN];
    const ADDED: Key = [3; ML_DSA_65_PUBLIC_KEY_LEN];

    struct Fixture {
        _temp: tempfile::TempDir,
        remote: PathBuf,
        host: SessionHost,
        gate: Arc<PeerPolicyGate>,
        policy: Policy,
    }

    fn pin(node: &str, key: &Key) -> String {
        format!("{node}|{}\n", data_encoding::HEXLOWER.encode(key))
    }

    impl Fixture {
        /// The phone holds the consent. The tablet is the other device.
        fn new() -> Test<Self> {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let home = root.join("home");
            let remote = remote_state_dir(&home)?;
            private_dir(&remote)?;
            let mut config = RemoteServeConfig::new(remote.parent().ok_or("state")?, &home, &root);
            let pins = format!("{}{}", pin("endpoint", &PHONE), pin("tablet-node", &TABLET));
            fixture_key(&remote.join(PEERS_FILE), pins.as_bytes())?;
            config.peer_pins_digest = Some(*blake3::hash(pins.as_bytes()).as_bytes());
            let peers = crate::session_listener::parse_peers(&pins).0;
            config.live_peers = Some(LivePeers(LivePinnedPeers::new(peers)));
            fixture_key(
                &remote.join(REGISTRY_FILE),
                b"endpoint|phone|tenant|owner|active|Phone\n\
                  tablet-node|tablet|tenant|observer|active|Tablet\n",
            )?;
            fixture_key(&remote.join("user-device-membership-v1.lock"), b"")?;
            let members = serde_json::json!({
                "version": 1, "revision": 1, "bindings": [{
                    "user": USER,
                    "device": {"node": "endpoint", "device": "phone", "tenant": "tenant",
                               "fingerprint": node_key_fingerprint(&PHONE)},
                    "issued_revision": 1, "revoked_revision": null
                }]
            });
            fixture_key(
                &remote.join(PolicyFile::Members.name()),
                &serde_json::to_vec(&members)?,
            )?;
            let host = SessionHost::open(
                HostConfig::new(root.join("host")),
                Arc::new(NoopDriver),
                Arc::new(MemoryTranscripts::new()),
                Arc::new(MemoryApprovals::new()),
            )?;
            host.install_user_memberships(Arc::new(Registry::open(remote.clone())?))?;
            let grant = || {
                DodReadGrant::parse(&format!(
                    "tenant phone endpoint {}",
                    ContentDigest::of(&PHONE)
                ))
                .ok_or("grant")
            };
            host.install_dod_read(grant()?, Arc::new(|_, _| Err(PortError::Revoked)))?;
            host.install_dod_wake(grant()?, Arc::new(|_, _, _| Err(PortError::Revoked)))?;
            let settings = Settings {
                grant: grant()?,
                directory: root.join("custody"),
                revision: ContentDigest::of(b"operator revision"),
            };
            let gate = Arc::new(PeerPolicyGate::open(&config)?);
            let policy = Policy::open(&config, &settings, Arc::clone(&gate))?;
            Ok(Self {
                _temp: temp,
                remote,
                host,
                gate,
                policy,
            })
        }

        /// The consent holds, and an effect is really admitted.
        fn holds(&self) -> bool {
            let mut calls = 0;
            let sent = self.policy.with_owner(&self.host, &mut || {
                calls += 1;
                Ok(())
            });
            let holds = self.policy.same_enrollment();
            assert_eq!((sent.is_ok(), calls), (holds, usize::from(holds)));
            holds
        }

        /// Put another file with the same content in place.
        fn replace(&self, file: PolicyFile) -> Test {
            let path = self.remote.join(file.name());
            let next = self.remote.join("replacement");
            fixture_key(&next, &fs::read(&path)?)?;
            fs::rename(next, path)?;
            Ok(())
        }

        fn add_device(&self) -> Test {
            self.gate
                .commit_addition(&NodeId::try_from_str("added")?, &ADDED)?;
            Ok(())
        }

        fn change_role(&self, role: PermissionTier) -> Test {
            let tablet = DeviceId::try_from_str("tablet")?;
            self.gate.own.record(
                &self.remote,
                PolicyFile::Registry,
                |old, new| old != new,
                || DeviceRegistry::new(&self.remote).set_role(&tablet, role, None),
            )??;
            Ok(())
        }

        fn issue_membership(&self) -> Test<bool> {
            let tablet = DeviceId::try_from_str("tablet")?;
            let key = node_key_fingerprint(&TABLET).ok_or("fingerprint")?;
            let members = Registry::open(self.remote.clone())?;
            Ok(self.gate.own.record(
                &self.remote,
                PolicyFile::Members,
                |old, new| old != new,
                || members.issue_same_owner(&tablet, key, USER).is_ok(),
            )?)
        }
    }

    #[test]
    fn a_consent_survives_every_own_change_of_another_device() -> Test {
        let f = Fixture::new()?;
        assert!(f.holds());
        let before = enrollment_revision(&f.policy.directory)?;
        f.add_device()?;
        assert!(f.holds());
        f.change_role(PermissionTier::Operator)?;
        assert!(f.holds());
        assert!(f.issue_membership()?);
        assert!(f.holds());
        // A repeated change writes nothing and breaks nothing.
        f.change_role(PermissionTier::Operator)?;
        assert!(f.issue_membership()?);
        assert!(f.holds());
        // Other uses of the same files still see every change.
        assert_ne!(before, enrollment_revision(&f.policy.directory)?);
        Ok(())
    }

    #[test]
    fn a_foreign_edit_before_between_or_after_own_changes_ends_the_consent() -> Test {
        for file in [PolicyFile::Registry, PolicyFile::Members] {
            let f = Fixture::new()?;
            f.replace(file)?;
            f.add_device()?;
            f.change_role(PermissionTier::Operator)?;
            assert!(!f.holds());

            let f = Fixture::new()?;
            f.add_device()?;
            f.replace(file)?;
            f.change_role(PermissionTier::Operator)?;
            assert!(!f.holds());

            let f = Fixture::new()?;
            f.add_device()?;
            f.change_role(PermissionTier::Operator)?;
            f.replace(file)?;
            assert!(!f.holds());
        }
        Ok(())
    }

    #[test]
    fn a_change_that_is_not_exactly_the_announced_one_counts_as_foreign() -> Test {
        // Another file changed during the own change.
        let f = Fixture::new()?;
        f.gate.own.record(
            &f.remote,
            PolicyFile::Registry,
            |_, _| true,
            || {
                f.replace(PolicyFile::Registry)?;
                f.replace(PolicyFile::Members)
            },
        )??;
        assert!(!f.holds());

        // The content differs by more than the own change.
        let f = Fixture::new()?;
        f.gate.own.record(
            &f.remote,
            PolicyFile::Registry,
            |old, new| old != new,
            || f.replace(PolicyFile::Registry),
        )??;
        assert!(!f.holds());
        Ok(())
    }

    #[test]
    fn a_send_during_an_own_change_is_only_delayed() -> Test {
        let f = Fixture::new()?;
        let own = &f.gate.own;
        let step = own
            .begin(&f.policy.directory, PolicyFile::Registry)
            .ok_or("first change")?;
        assert!(own.begin(&f.policy.directory, PolicyFile::Peers).is_none());
        f.replace(PolicyFile::Registry)?;
        assert!(f.policy.same_enrollment());
        assert!(matches!(
            f.policy.check(&f.policy.member),
            Err(PortError::Busy(_))
        ));
        // A wake waits for the end of the change and is then sent once.
        let sent = std::thread::scope(|scope| {
            let wake = scope.spawn(|| f.holds());
            std::thread::sleep(CHANGE_PAUSE * 2);
            step.finish(&f.policy.directory, true);
            wake.join()
        });
        assert!(matches!(sent, Ok(true)));

        // Without its end the same change is a foreign one.
        let step = own.begin(&f.policy.directory, PolicyFile::Registry);
        assert!(step.is_some());
        f.replace(PolicyFile::Registry)?;
        drop(step);
        assert!(!f.holds());
        Ok(())
    }

    #[test]
    fn a_standing_consent_follows_only_a_harmless_foreign_edit() -> Test {
        let f = Fixture::new()?;
        for file in [PolicyFile::Registry, PolicyFile::Members, PolicyFile::Peers] {
            f.replace(file)?;
            assert!(!f.holds() && !f.policy.owner_lost());
            assert!(f.policy.adopt());
            assert!(f.holds());
        }
        // The chain of own changes continues from the adopted state.
        f.add_device()?;
        f.change_role(PermissionTier::Operator)?;
        assert!(f.holds() && !f.policy.owner_lost());

        // An unreadable file proves neither a loss nor the role.
        let members = f.remote.join(PolicyFile::Members.name());
        let valid = fs::read(&members)?;
        fixture_key(&f.remote.join("replacement"), b"{")?;
        fs::rename(f.remote.join("replacement"), &members)?;
        assert!(!f.policy.owner_lost() && !f.policy.adopt());
        fs::remove_file(&members)?;
        assert!(!f.policy.owner_lost() && !f.policy.adopt());
        fixture_key(&members, &valid)?;
        assert!(f.policy.adopt() && f.holds());

        // A foreign loss of the role is definite and cannot be adopted.
        let phone = &f.policy.member.device;
        DeviceRegistry::new(&f.remote).set_tier(phone, PermissionTier::Operator)?;
        assert!(f.policy.owner_lost() && !f.policy.adopt());
        assert!(!f.holds());
        Ok(())
    }

    #[test]
    fn a_wake_waits_only_shortly_and_never_repeats_an_effect() -> Test {
        let f = Fixture::new()?;
        let mut calls = 0;
        let mut send = || -> Result<(), PortError> {
            calls += 1;
            Err(PortError::Busy("relay".into()))
        };
        let result = f.policy.with_owner(&f.host, &mut send);
        assert!(matches!(result, Err(PortError::Busy(_))));

        // A change that does not end keeps the effect back.
        let step = f
            .gate
            .own
            .begin(&f.policy.directory, PolicyFile::Registry)
            .ok_or("change")?;
        f.replace(PolicyFile::Registry)?;
        let result = f.policy.with_owner(&f.host, &mut send);
        assert!(matches!(result, Err(PortError::Busy(_))));
        drop(step);
        // Without its end it is a foreign one.
        let result = f.policy.with_owner(&f.host, &mut send);
        assert!(matches!(result, Err(PortError::Revoked)));
        assert_eq!(calls, 1);
        Ok(())
    }
}
