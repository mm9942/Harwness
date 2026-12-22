//! Mounts the complete notebook for the `Notebook2` review. It uses the same
//! `notebook share` release as the first notebook version. The host refuses
//! every device while this is not installed.

use harw_session_host::HostError;

use super::Mount;
use crate::personal_uia_workbench::setup::Source;

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    Source::install_notebook2(
        mount.host,
        mount.home,
        mount.remote_dir,
        mount.remote,
        mount.profile_name,
        mount.sources(),
    )
}
