//! Mounts the read-only tool inventory for the `Capabilities` review.

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    crate::personal_uia_capabilities::install(
        mount.host,
        mount.home,
        mount.remote_dir,
        mount.remote,
        mount.profile_name,
        mount.sources(),
    )
}
