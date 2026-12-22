//! Mounts the conversation settings of every instance. The checks and answers
//! are in [`crate::personal_uia_chat_settings`]. The daily limits which they
//! show are changed only in the policy.

use std::{os::fd::AsFd as _, path::Path, sync::Arc};

use harw_fsutil::open_dir_at;
use harw_session_host::{HostError, uia_grants::PersonalUiaGrantStore};

use super::Mount;
use crate::{
    personal_uia_chat_settings::Served,
    personal_uia_workbench::setup::{Source, identity},
};

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    let identity = identity(mount.remote)?;
    let mut served = Vec::new();
    for mounted in mount.instances {
        let grants = PersonalUiaGrantStore::from_directory(
            open_dir_at(mounted.instance_state.as_fd(), Path::new("grants"))?,
            mounted.instance.clone(),
            mount.membership.clone(),
        )?
        .with_floor(crate::personal_uia_provision::open_private(
            &mount
                .remote_dir
                .join(crate::personal_uia_provision::STORE)
                .join("catalog"),
        )?)?;
        served.push(Served {
            source: Source {
                home: mount.home.to_owned(),
                remote: mount.remote_dir.to_owned(),
                profile: mount.profile_name.to_owned(),
                identity,
                instance: mounted.instance.clone(),
                directory: Arc::clone(&mounted.instance_state),
            },
            path: mounted.directory.clone(),
            grants: Arc::new(grants),
        });
    }
    crate::personal_uia_chat_settings::install(mount.host, Arc::clone(mount.catalog), served)
}
