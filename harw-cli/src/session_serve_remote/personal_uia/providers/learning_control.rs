//! Mount point for the `LearningControl` review. It installs nothing, so
//! the host reports the kind as unavailable. The feature installs its
//! `AssistantLearningControlProvider` here with
//! `install_persistent_uia_learning_control`.

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(_mount: &Mount<'_>) -> Result<(), HostError> {
    Ok(())
}
