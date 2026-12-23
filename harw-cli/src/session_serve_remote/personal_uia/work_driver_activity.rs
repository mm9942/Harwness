//! Gateway projection of protected WorkDriver launches for the named UIA.

use std::{collections::HashMap, path::Path, sync::Arc};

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
use crate::{admin::membership::Registry, personal_uia_capabilities::activity::ApprovedWorkDriver};

struct WorkDriverStatus {
    mounts: HashMap<AssistantInstanceRef, MountedInstance>,
    jobs: JobStore,
    membership: Arc<Registry>,
}

pub(super) fn install(
    host: &SessionHost,
    instances: &[MountedInstance],
    profile: &Path,
    membership: Arc<Registry>,
) -> Result<(), HostError> {
    let mut mounts = HashMap::new();
    for mounted in instances {
        if mounts
            .insert(mounted.instance.clone(), mounted.clone())
            .is_some()
        {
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

impl AssistantWorkDriverStatusProvider for WorkDriverStatus {
    fn read_work_driver_status(
        &self,
        request: &AssistantWorkDriverStatusRequest,
        record: &PersonalUiaRecord,
        viewer: &VerifiedUserMembership,
    ) -> Result<(AssistantWorkDriverStatusReply, AssistantWorkDriverOrigin), HostError> {
        let mount = self
            .mounts
            .get(&request.instance)
            .ok_or(HostError::NotFound)?;
        // The host supplies the exact current revision under the delivery
        // gate. Keep the installation pinned, but allow work approved after
        // a pause/resume or profile change without restarting the listener.
        if record.instance != mount.record.instance
            || record.canonical_session != mount.record.canonical_session
            || record.coordinator_node != mount.record.coordinator_node
            || record.coordinator_key != mount.record.coordinator_key
            || viewer.tenant != record.instance.scope.tenant
            || viewer.user_id != record.instance.scope.user_id
            || request.config_revision != record.config_revision
        {
            return Err(HostError::NotFound);
        }
        mount.require_pinned_directory()?;
        // The viewer's verified membership and ObserveActivity grant are
        // independently held by the host. Resolve the persisted work origin
        // against the original device's current membership under that gate.
        let approved = ApprovedWorkDriver::read(
            &mount.instance_state,
            record,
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
