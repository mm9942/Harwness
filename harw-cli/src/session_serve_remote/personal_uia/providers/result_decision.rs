//! Mount point for the `ResultDecision` review. It installs nothing, so the
//! host reports the kind as unavailable. The feature installs its
//! `AssistantResultDecisionProvider` here with
//! `install_persistent_uia_result_decision`.

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(_mount: &Mount<'_>) -> Result<(), HostError> {
    Ok(())
}
