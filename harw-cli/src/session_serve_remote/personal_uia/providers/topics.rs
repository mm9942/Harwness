//! Mounts the research topics for the `Topics` review. They use the same
//! `notebook share` release as the notes. The host refuses every device while
//! this is not installed.

use harw_session_host::HostError;

use super::Mount;
use crate::personal_uia_workbench::setup::Source;

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    Source::install_topics(
        mount.host,
        mount.home,
        mount.remote_dir,
        mount.remote,
        mount.profile_name,
        mount.sources(),
    )
}
