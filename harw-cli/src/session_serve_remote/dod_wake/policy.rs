//! Standing operator authority for one device. The relay never resolves
//! users, reads the registry or receives any part of this binding.

use std::{
    collections::VecDeque,
    fs::File,
    io::Read as _,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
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
            Some((file, before))
                if *before == at
                    && now
                        .as_ref()
                        .is_ok_and(|now| file.only_change(before, now)) =>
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
            // Read before sampling is no gap: both happen under the lock.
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
        let mut chain = self
            .own
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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
    enrolled: Sample,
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
            enrolled,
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
        let member = &self.member;
        let material = serde_json::to_vec(&(
            "harw.mobile.dod.wake.v1",
            revision,
            node.as_str(),
            pin,
            epoch,
            (mount.dev(), mount.ino()),
            self.enrolled,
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
        self.pins.own.standing(&self.directory, &self.enrolled)
    }

    pub(super) fn with_owner(
        &self,
        host: &SessionHost,
        effect: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        let _guard =
            lock_current_remote(&self.path, &self.directory).map_err(|_| PortError::Revoked)?;
        host.with_current_dod_wake_device(&self.member, &mut || {
            self.check(&self.member)?;
            effect()
        })
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod own_change_tests;
