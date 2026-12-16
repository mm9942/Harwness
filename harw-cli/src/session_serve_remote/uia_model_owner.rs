//! An explicit service opt-in for one enrolled Owner to confirm a UIA role
//! change on the shared server profile. It is not a general management grant.

use std::{
    fs::File,
    num::NonZeroU64,
    path::PathBuf,
    sync::{Arc, Weak},
};

use harw_session_host::{
    ClientIdentity, HostError, SessionHost,
    index::ShareMode,
    membership::{UserMembershipResolver as _, VerifiedUserMembership},
    uia_grants::AssistantMembershipGate as _,
};
use harw_types::{DeviceId, PermissionTier};

use super::{PeerPolicyGate, RemoteServeConfig, remote_state_dir_for_profile};
use crate::{
    admin::membership::Registry,
    personal_uia_provision::{lock_current_remote, open_private},
    session_ops::{HostedOps, UiaOwnerPolicy},
};

struct Owner {
    host: Weak<SessionHost>,
    home: PathBuf,
    profile: String,
    remote: PathBuf,
    directory: File,
    pins: Arc<PeerPolicyGate>,
    registry: Registry,
    member: VerifiedUserMembership,
    epoch: NonZeroU64,
}

pub(super) fn configure(
    ops: HostedOps,
    config: &RemoteServeConfig,
    pins: &Arc<PeerPolicyGate>,
    host: &Arc<SessionHost>,
) -> HostedOps {
    let Some(device) = &config.uia_model_owner else {
        return ops;
    };
    match Owner::mount(config, device, pins, host, ops.profile_path()) {
        Some(policy) => ops.with_uia_owner(device.clone(), Arc::new(policy)),
        None => {
            // A stale local enrollment must not prevent ordinary chat startup.
            tracing::warn!(
                "UIA model changes disabled because the configured Owner is unavailable"
            );
            ops
        }
    }
}

impl Owner {
    fn mount(
        config: &RemoteServeConfig,
        device: &DeviceId,
        pins: &Arc<PeerPolicyGate>,
        host: &Arc<SessionHost>,
        profile_dir: &std::path::Path,
    ) -> Option<Self> {
        let home = &config.home;
        let profile = harw_home::active_profile_name(home);
        let remote = config.remote_dir();
        if !matches!(config.share.mode, ShareMode::Continue)
            || config.tier < PermissionTier::Maintainer
            || config.private_remote_writer
            || pins.expected.is_none()
            || !pins.current()
            || harw_home::profile_dir(home, &profile).ok()? != profile_dir
            || remote_state_dir_for_profile(home, &profile).ok()? != remote
        {
            return None;
        }
        let directory = open_private(&remote).ok()?;
        let _policy = lock_current_remote(&remote, &directory).ok()?;
        let registry = Registry::open(remote.clone()).ok()?;
        let member = registry.owner_provisioning_membership(device).ok()?;
        if config.share.tenant.as_ref() != Some(&member.tenant)
            || pins.fingerprints.get(member.node.as_str()) != Some(&member.key_fingerprint)
        {
            return None;
        }
        Some(Self {
            host: Arc::downgrade(host),
            epoch: NonZeroU64::new(host.epoch())?,
            home: home.clone(),
            profile,
            remote,
            directory,
            pins: Arc::clone(pins),
            registry,
            member,
        })
    }

    fn matches(&self, identity: &ClientIdentity) -> bool {
        identity.principal.tier() == PermissionTier::Owner
            && identity.caps.approve
            && identity.caps.control
            && identity.caps.observe
            && self.profile == harw_home::active_profile_name(&self.home)
            && self.pins.current()
            // resolve_current revalidates the full DeviceRecord including
            // approve_optin and the key used in the authenticated handshake.
            && self.registry.resolve_current(identity)
                .is_ok_and(|member| member.as_ref() == Some(&self.member))
    }
}

impl UiaOwnerPolicy for Owner {
    fn current(&self, identity: &ClientIdentity) -> bool {
        self.host
            .upgrade()
            .is_some_and(|host| host.admits_owner_epoch(self.epoch))
            && self.matches(identity)
    }

    fn with_current(
        &self,
        identity: &ClientIdentity,
        commit: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let host = self.host.upgrade().ok_or(HostError::Revoked)?;
        // Same order as an authorized personal send. No lock is held while
        // waiting for the phone or the model. ConfigWriter uses try_lock.
        host.with_current_human(identity, || {
            let _policy = lock_current_remote(&self.remote, &self.directory)
                .map_err(|_| HostError::Revoked)?;
            if !self.matches(identity) {
                return Err(HostError::Revoked);
            }
            self.registry.with_current_member(&self.member, &mut || {
                host.with_live_catalog_epoch(self.epoch, || {
                    if self.profile != harw_home::active_profile_name(&self.home)
                        || !self.pins.current()
                    {
                        return Err(HostError::Revoked);
                    }
                    commit()
                })
                .ok_or(HostError::Revoked)?
            })
        })
        .ok_or(HostError::Revoked)?
    }
}
