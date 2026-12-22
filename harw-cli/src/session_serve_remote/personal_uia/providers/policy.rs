//! Mounts the `Policy` review for each instance. The checks and answers are
//! in [`crate::personal_uia_policy`].

use std::{os::fd::AsFd as _, path::Path, sync::Arc};

use harw_fsutil::open_dir_at;
use harw_session_host::{HostError, uia_grants::PersonalUiaGrantStore};

use super::Mount;
use crate::{
    personal_uia_policy::Served,
    personal_uia_workbench::setup::{Source, identity},
};

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    let identity = identity(mount.remote)?;
    let mut served = Vec::new();
    for (instance, directory) in mount.sources() {
        let grants = PersonalUiaGrantStore::from_directory(
            open_dir_at(directory.as_fd(), Path::new("grants"))?,
            instance.clone(),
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
                instance,
                directory,
            },
            grants,
        });
    }
    crate::personal_uia_policy::install(mount.host, Arc::clone(mount.catalog), served)
}
