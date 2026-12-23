//! Mounts the learning control of every instance. Owner devices see what the
//! assistant learned and may narrow it, correct it or exclude the conversation.
//! The host refuses every device while this is not installed.

use std::sync::Arc;

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    crate::personal_uia_persona::learning::remote::control::install(
        mount.host,
        mount.home,
        mount.remote_dir,
        mount.remote,
        mount.profile_name,
        mount.catalog,
        mount.instances.iter().map(|mounted| {
            (
                mounted.instance.clone(),
                Arc::clone(&mounted.instance_state),
                mounted.directory.clone(),
            )
        }),
    )
}
