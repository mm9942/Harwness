//! Private profile index for independently provisioned Personal UIA instances.

use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_at,
};
use harw_protocol::uia::{AssistantInstanceId, AssistantInstanceKey, AssistantScope};
use harw_session_host::HostError;
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::{load_config, unavailable};

pub(crate) const FLEET_FILE: &str = "personal-uia-fleet.json";
const MAX_INDEX_BYTES: u64 = 128 * 1024;
const MAX_INSTANCES: usize = harw_protocol::uia::MAX_PROFILE_ASSISTANTS;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum StoreSlot {
    Legacy,
    Independent,
}

impl StoreSlot {
    pub(crate) fn relative_root(self, key: &AssistantInstanceKey) -> Result<PathBuf, HostError> {
        match self {
            Self::Legacy => Ok(PathBuf::new()),
            Self::Independent => {
                let bytes = serde_json::to_vec(&("harw.personal-uia.profile-instance/v1", key))
                    .map_err(|_| unavailable())?;
                Ok(Path::new("instances").join(ContentDigest::of(&bytes).to_string()))
            }
        }
    }

    pub(crate) fn open_root(
        self,
        state: &File,
        key: &AssistantInstanceKey,
    ) -> Result<File, HostError> {
        if self == Self::Legacy {
            return Ok(state.try_clone()?);
        }
        let relative = self.relative_root(key)?;
        let name = relative.file_name().ok_or_else(unavailable)?;
        let instances = open_dir_at(state.as_fd(), Path::new("instances"))?;
        let instance = open_dir_at(instances.as_fd(), Path::new(name))?;
        for directory in [&instances, &instance] {
            ensure_owned_directory(directory)?;
            if directory.metadata()?.mode() & 0o077 != 0 {
                return Err(unavailable());
            }
        }
        Ok(instance)
    }
}

#[derive(Clone, Default, Eq, PartialEq)]
pub(crate) struct ProfileCatalog {
    legacy: Option<AssistantInstanceKey>,
    additional: Vec<AssistantInstanceKey>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FleetConfig {
    version: u8,
    legacy: AssistantInstanceKey,
    additional: Vec<AssistantInstanceKey>,
}

impl ProfileCatalog {
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&AssistantInstanceKey, StoreSlot)> {
        self.legacy
            .iter()
            .map(|key| (key, StoreSlot::Legacy))
            .chain(
                self.additional
                    .iter()
                    .map(|key| (key, StoreSlot::Independent)),
            )
    }

    pub(crate) fn slot(&self, key: &AssistantInstanceKey) -> Option<StoreSlot> {
        self.entries()
            .find_map(|(candidate, slot)| (candidate == key).then_some(slot))
    }

    pub(crate) fn select(
        &self,
        owner: &AssistantScope,
        requested: Option<&AssistantInstanceId>,
    ) -> Result<(&AssistantInstanceKey, StoreSlot), HostError> {
        let mut candidates = self.entries().filter(|(key, _)| {
            &key.scope == owner && requested.is_none_or(|id| &key.instance_id == id)
        });
        let selected = candidates.next().ok_or(HostError::NotFound)?;
        if candidates.next().is_some() {
            return Err(HostError::Denied(
                "Wähle die Personal UIA ausdrücklich mit --instance.".into(),
            ));
        }
        Ok(selected)
    }

    pub(crate) fn has_capacity(&self) -> bool {
        self.additional.len() < MAX_INSTANCES - 1
    }

    pub(crate) fn slot_for_provisioning(
        &self,
        key: &AssistantInstanceKey,
    ) -> Result<StoreSlot, HostError> {
        match &self.legacy {
            None => Ok(StoreSlot::Legacy),
            Some(legacy) if &legacy.scope != &key.scope => Err(HostError::Revoked),
            Some(_) => match self.slot(key) {
                Some(slot) => Ok(slot),
                None if self.has_capacity() => Ok(StoreSlot::Independent),
                None => Err(HostError::Busy(
                    "Personal-UIA-Profil ist vollständig belegt.".into(),
                )),
            },
        }
    }

    pub(crate) fn encode_additional(
        &self,
        key: &AssistantInstanceKey,
    ) -> Result<Vec<u8>, HostError> {
        if self.slot_for_provisioning(key)? != StoreSlot::Independent || self.slot(key).is_some() {
            return Err(unavailable());
        }
        let mut additional = self.additional.clone();
        additional.push(key.clone());
        let index = FleetConfig {
            version: 1,
            legacy: self.legacy.clone().ok_or_else(unavailable)?,
            additional,
        };
        let bytes = serde_json::to_vec(&index).map_err(|_| unavailable())?;
        if bytes.len() as u64 > MAX_INDEX_BYTES {
            return Err(unavailable());
        }
        Ok(bytes)
    }
}

pub(crate) fn load_profile(remote: &File) -> Result<ProfileCatalog, HostError> {
    let legacy = match load_config(remote)? {
        Some(config) if config.version == 1 => {
            config.owner.validate().map_err(|_| unavailable())?;
            Some(AssistantInstanceKey {
                scope: config.owner,
                instance_id: config.instance,
            })
        }
        None => None,
        Some(_) => return Err(unavailable()),
    };
    let file = match open_beneath(remote.as_fd(), Path::new(FLEET_FILE), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ProfileCatalog {
                legacy,
                additional: Vec::new(),
            });
        }
        Err(error) => return Err(error.into()),
    };
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(unavailable());
    }
    let mut bytes = Vec::new();
    file.take(MAX_INDEX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_INDEX_BYTES {
        return Err(unavailable());
    }
    let index: FleetConfig = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    let mut ids = HashSet::from([index.legacy.instance_id.clone()]);
    if index.version != 1
        || legacy.as_ref() != Some(&index.legacy)
        || index.additional.is_empty()
        || index.additional.len() >= MAX_INSTANCES
        || !index
            .additional
            .iter()
            .all(|key| key.scope == index.legacy.scope && ids.insert(key.instance_id.clone()))
    {
        return Err(unavailable());
    }
    Ok(ProfileCatalog {
        legacy,
        additional: index.additional,
    })
}
