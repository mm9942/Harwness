//! Mount point for the `Provisioning` review. It installs nothing, so the
//! host reports the kind as unavailable. The feature installs its
//! `AssistantProvisioningProvider` here with
//! `install_persistent_uia_provisioning`.

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(_mount: &Mount<'_>) -> Result<(), HostError> {
    Ok(())
}
