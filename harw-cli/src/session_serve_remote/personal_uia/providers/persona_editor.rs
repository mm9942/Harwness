//! Mounts the persona editor of every instance. Owner devices can read the
//! persona and its history. A change also needs the local release of the exact
//! device. The host refuses every device while this is not installed.

use std::sync::Arc;

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    crate::personal_uia_persona::remote_editor::install(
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
