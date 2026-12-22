//! Mounts reminders and research watches of every instance. A device without
//! its own local automation right is refused there. The host refuses every
//! device while this is not installed.

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    crate::personal_uia_workbench::setup::install_automation(
        mount.host,
        mount.home,
        mount.remote_dir,
        mount.remote,
        mount.profile_name,
        mount.sources(),
    )
}
