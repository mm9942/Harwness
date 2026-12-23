//! Mounts the notice inbox of every instance. A device without its own local
//! release is refused there. The host refuses every device while this is not
//! installed.

use std::sync::Arc;

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    crate::personal_uia_outreach::notices::install(
        mount.host,
        mount.home,
        mount.remote_dir,
        mount.remote,
        mount.profile_name,
        mount.instances.iter().map(|mounted| {
            (
                mounted.instance.clone(),
                Arc::clone(&mounted.instance_state),
                mounted.directory.clone(),
            )
        }),
    )
}
