//! Mounts the standing contact choice for the `Contact` review. A device sees
//! it only after its own local release.

use harw_session_host::HostError;

use super::Mount;

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    crate::personal_uia_outreach::install_contact(
        mount.host,
        mount.home,
        mount.remote_dir,
        mount.remote,
        mount.profile_name,
        mount.sources(),
    )
}
