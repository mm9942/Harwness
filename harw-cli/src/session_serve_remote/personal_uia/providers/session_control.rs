//! Mount point for the `SessionControl` review. It installs nothing, so the
//! host reports the kind as unavailable. The feature installs its
//! `AssistantSessionControlProvider` here with
//! `install_persistent_uia_session_control`.

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(_mount: &Mount<'_>) -> Result<(), HostError> {
    Ok(())
}
