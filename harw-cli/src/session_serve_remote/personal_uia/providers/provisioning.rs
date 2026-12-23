//! Mount point for the `Provisioning` review. It binds each mounted assistant
//! to the pinned profile directory. It starts nothing, so a change which an
//! earlier process left unfinished waits for an explicit request. It only
//! keeps a private copy of the installed definitions, so that a later update
//! can show what changes.

use std::collections::HashMap;

use harw_session_host::HostError;

use super::Mount;
use crate::{
    personal_uia_provision::remote,
    personal_uia_workbench::setup::{Source, identity},
};

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    let identity = identity(mount.remote)?;
    let mut sources = HashMap::new();
    for (instance, directory) in mount.sources() {
        let source = Source {
            home: mount.home.to_owned(),
            remote: mount.remote_dir.to_owned(),
            profile: mount.profile_name.to_owned(),
            identity,
            instance: instance.clone(),
            directory,
        };
        if sources.insert(instance, source).is_some() {
            return Err(HostError::Revoked);
        }
    }
    mount
        .host
        .install_persistent_uia_provisioning(remote::provider(mount.profile.to_owned(), sources))
}
