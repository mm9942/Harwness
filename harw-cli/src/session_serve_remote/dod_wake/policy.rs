//! Standing operator authority for one device. The relay never resolves
//! users, reads the registry or receives any part of this binding.

use std::{
    fs::File,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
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

fn enrollment(dir: &File) -> Result<[Generation; 3], PortError> {
    Ok([
        generation(dir, REGISTRY_FILE)?,
        generation(dir, PEERS_FILE)?,
        generation(dir, "user-device-membership-v1.json")?,
    ])
}

/// Shared identity generation only. No wake or DoD authority crosses domains.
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
    enrolled: [Generation; 3],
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
            || pins.expected.is_none()
            || pins.fingerprints.get(member.node.as_str()) != Some(&member.key_fingerprint)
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
            || !self.same_enrollment()
            || !active_device(&self.path, member)
                .is_ok_and(|device| device.tier == PermissionTier::Owner)
        {
            return Err(PortError::Revoked);
        }
        Ok(())
    }

    /// A rewritten policy or replacement directory invalidates old consent,
    /// even if the operator immediately restores the old display values.
    pub(super) fn same_enrollment(&self) -> bool {
        let Ok(current) = open_private(&self.path).and_then(|file| file.metadata()) else {
            return false;
        };
        let Ok(mounted) = self.directory.metadata() else {
            return false;
        };
        (mounted.dev(), mounted.ino()) == (current.dev(), current.ino())
            && enrollment(&self.directory).is_ok_and(|now| now == self.enrolled)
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
