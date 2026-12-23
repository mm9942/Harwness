//! Teams of the owner's assistants, their shared plan and their contributions.
//! The rules and every check of a device live in `personal_uia_team::groups`.
//! This only names the mounted instances it may answer for.

use std::{collections::HashMap, sync::Arc};

use harw_protocol::uia::{AssistantCooperationRequest, AssistantInstanceRef};
use harw_session_host::{
    AssistantAdmission, AssistantCooperationProvider, HostError, uia_catalog::PersonalUiaRecord,
};

use super::Mount;
use crate::{
    personal_uia_team::groups::{Projection, cooperate},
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
        .install_persistent_uia_cooperation(Arc::new(Fleet { sources }))
}

struct Fleet {
    sources: HashMap<AssistantInstanceRef, Source>,
}

impl AssistantCooperationProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantCooperationRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let source = self
            .sources
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        cooperate(source, admission, record, request, attached)
    }
}
