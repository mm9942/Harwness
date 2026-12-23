//! Mounts the read-only watches of every instance. A device without its own
//! `watches` enrollment is refused there. The host refuses every device while
//! this is not installed.

use std::{os::fd::AsFd as _, path::Path, sync::Arc};

use harw_fsutil::open_dir_at;
use harw_session_host::{AssistantGrantAuthority, HostError, uia_grants::PersonalUiaGrantStore};
use harw_session_store::JobStore;

use super::Mount;
use crate::personal_uia_workbench::setup::Source;

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    let mut instances = Vec::with_capacity(mount.instances.len());
    for mounted in mount.instances {
        let grants: Arc<dyn AssistantGrantAuthority> = Arc::new(
            PersonalUiaGrantStore::from_directory(
                open_dir_at(mounted.instance_state.as_fd(), Path::new("grants"))?,
                mounted.instance.clone(),
                mount.membership.clone(),
            )?
            .with_floor(crate::personal_uia_provision::open_private(
                &mount
                    .remote_dir
                    .join(crate::personal_uia_provision::STORE)
                    .join("catalog"),
            )?)?,
        );
        instances.push((
            mounted.instance.clone(),
            Arc::clone(&mounted.instance_state),
            mounted.directory.clone(),
            grants,
        ));
    }
    Source::install_watches(
        mount.host,
        mount.home,
        mount.remote_dir,
        mount.remote,
        mount.profile_name,
        Arc::clone(mount.catalog),
        JobStore::new(mount.profile),
        instances.into_iter(),
    )
}
