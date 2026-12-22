//! Mount point for the `PersonaEditor` review. It installs nothing, so the
//! host reports the kind as unavailable. The feature installs its
//! `AssistantPersonaEditorProvider` here with
//! `install_persistent_uia_persona_editor`.

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(_mount: &Mount<'_>) -> Result<(), HostError> {
    Ok(())
}
