//! Mount point for the `Threads` review. It installs nothing, so the host
//! reports the kind as unavailable. The feature installs its
//! `AssistantThreadsProvider` here with `install_persistent_uia_threads`.

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(_mount: &Mount<'_>) -> Result<(), HostError> {
    Ok(())
}
