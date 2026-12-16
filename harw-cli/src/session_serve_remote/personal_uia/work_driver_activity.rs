//! Gateway projection of protected WorkDriver launches for the named UIA.

use std::{
    collections::HashMap,
    fs::File,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_protocol::uia::{
    AssistantInstanceRef, AssistantWorkDriverStatusReply, AssistantWorkDriverStatusRequest,
};
use harw_session_host::{
    AssistantWorkDriverOrigin, AssistantWorkDriverStatusProvider, HostError, SessionHost,
    membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
    uia_grants::AssistantMembershipGate,
};
use harw_session_store::JobStore;
use jiff::Timestamp;

use super::MountedInstance;
use crate::{
    admin::membership::Registry, personal_uia_capabilities::activity::ApprovedWorkDriver,
    personal_uia_provision::open_private,
};

struct WorkDriverStatus {
    mounts: HashMap<AssistantInstanceRef, Mount>,
    jobs: JobStore,
    membership: Arc<Registry>,
}

struct Mount {
    record: PersonalUiaRecord,
    directory: PathBuf,
    private_state: Arc<File>,
}

pub(super) fn install(
    host: &SessionHost,
    instances: &[MountedInstance],
    profile: &Path,
    membership: Arc<Registry>,
) -> Result<(), HostError> {
    let mut mounts = HashMap::new();
    for mounted in instances {
        let mount = Mount {
            record: mounted.record.clone(),
            directory: mounted.directory.clone(),
            private_state: Arc::clone(&mounted.instance_state),
        };
        if mounts.insert(mounted.instance.clone(), mount).is_some() {
            return Err(HostError::NotFound);
        }
    }
    if mounts.is_empty() {
        return Ok(());
    }
    host.install_persistent_uia_work_driver_status(Arc::new(WorkDriverStatus {
        mounts,
        jobs: JobStore::new(profile),
        membership,
    }))
}

impl Mount {
    fn require_pinned_directory(&self) -> Result<(), HostError> {
        let current = open_private(&self.directory)?.metadata()?;
        let pinned = self.private_state.metadata()?;
        if (current.dev(), current.ino()) != (pinned.dev(), pinned.ino()) {
            return Err(HostError::NotFound);
        }
        Ok(())
    }
}

impl AssistantWorkDriverStatusProvider for WorkDriverStatus {
    fn read_work_driver_status(
        &self,
        request: &AssistantWorkDriverStatusRequest,
        viewer: &VerifiedUserMembership,
    ) -> Result<(AssistantWorkDriverStatusReply, AssistantWorkDriverOrigin), HostError> {
        let mount = self
            .mounts
            .get(&request.instance)
            .ok_or(HostError::NotFound)?;
        if viewer.tenant != mount.record.instance.scope.tenant
            || viewer.user_id != mount.record.instance.scope.user_id
            || request.config_revision != mount.record.config_revision
        {
            return Err(HostError::NotFound);
        }
        mount.require_pinned_directory()?;
        // The viewer's verified membership and ObserveActivity grant are
        // independently held by the host. Resolve the persisted work origin
        // against the original device's current membership under that gate.
        let approved = ApprovedWorkDriver::read(
            &mount.private_state,
            &mount.record,
            &self.jobs,
            &request.work_id,
            |source| {
                self.membership
                    .owner_provisioning_membership(source)
                    .map_err(|_| HostError::NotFound)
            },
        )?;
        mount.require_pinned_directory()?;
        let membership: Arc<dyn AssistantMembershipGate> = self.membership.clone();
        let origin = AssistantWorkDriverOrigin::new(approved.origin_member().clone(), membership);
        let reply = approved.status(request, Timestamp::now())?;
        Ok((reply, origin))
    }
}
