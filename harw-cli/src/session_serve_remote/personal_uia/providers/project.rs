//! Mount point of the `Project` review. It installs nothing, so the feature
//! stays hidden until the conversations of an assistant in a project with its
//! own memory exist. Their rules are in [`crate::personal_uia_project`].

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(_mount: &Mount<'_>) -> Result<(), HostError> {
    Ok(())
}
