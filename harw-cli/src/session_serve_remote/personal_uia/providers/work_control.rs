//! Mount point for the `WorkControl` review. It installs nothing, so the
//! host reports the kind as unavailable. The feature installs its
//! `AssistantWorkControlProvider` here with
//! `install_persistent_uia_work_control`.

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(_mount: &Mount<'_>) -> Result<(), HostError> {
    Ok(())
}
