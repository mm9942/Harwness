//! Mount point for the `ChatSettings` review. It installs nothing, so the
//! host reports the kind as unavailable. The feature installs its
//! `AssistantChatSettingsProvider` here with
//! `install_persistent_uia_chat_settings`.

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(_mount: &Mount<'_>) -> Result<(), HostError> {
    Ok(())
}
