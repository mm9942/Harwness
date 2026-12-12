//! Explicit provisioning of the fixed Android role's local Onion identity.

use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    os::fd::AsFd,
    path::{Path, PathBuf},
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, mkdir_at, open_beneath, open_dir_at,
    open_dir_nofollow,
};
use harw_onion::{OnionLocator, OnionServer, OnionServerConfig};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    MobileFleetHubCustody, MobileFleetHubCustodyError, MobileFleetHubKeyPin,
    MobileFleetHubKeyPreparation, MobileFleetHubKeyRetirement, MobileFleetHubKeyState,
};

const MAX_RECORD: u64 = 8192;
const RESERVATION: &str = "onion-reservation-v1.json";
const LOCATOR: &str = "onion-locator-v1.json";
const LOCK: &str = ".local-provision.lock";

#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct MobileFleetHubCandidate {
    pub keys: MobileFleetHubKeyPreparation,
    pub onion: String,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error, uniffi::Error)]
pub enum MobileFleetLocalIdentityError {
    #[error("{detail}")]
    Custody { detail: String },
    #[error("Private Fleet role storage is unavailable")]
    Storage,
    #[error("The retained Fleet role identity cannot be verified")]
    Invalid,
    #[error("No local Fleet role identity has been prepared")]
    Unprepared,
    #[error("The original Fleet Onion identity is missing or its creation is uncertain")]
    Unavailable,
}

impl From<MobileFleetHubCustodyError> for MobileFleetLocalIdentityError {
    fn from(cause: MobileFleetHubCustodyError) -> Self {
        Self::Custody {
            detail: cause.to_string(),
        }
    }
}

type Result<T> = std::result::Result<T, MobileFleetLocalIdentityError>;
use MobileFleetLocalIdentityError as Error;

#[derive(Debug, PartialEq, Eq)]
enum IdentityStep {
    Provision,
    Finish,
    Current,
    Unavailable,
}

fn identity_step(reserved: bool, ready: bool, has_key: bool) -> IdentityStep {
    match (reserved, ready, has_key) {
        (false, false, false) => IdentityStep::Provision,
        (true, false, true) => IdentityStep::Finish,
        (true, true, true) => IdentityStep::Current,
        _ => IdentityStep::Unavailable,
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedLocator {
    pin: MobileFleetHubKeyPin,
    locator: String,
}

#[uniffi::export]
impl MobileFleetHubCustody {
    /// A local user action. No grants, remote requests or publication occur.
    /// Android supplies Context.noBackupFilesDir, never an externally chosen path.
    pub fn prepare_local_fleet_hub(&self, no_backup: String) -> Result<MobileFleetHubCandidate> {
        let keys = current_keys(self.prepare_keys()?)?;
        let onion = resolve(Path::new(&no_backup), &keys.pin, true)?;
        Ok(MobileFleetHubCandidate { keys, onion })
    }

    pub fn current_local_fleet_hub(&self, no_backup: String) -> Result<MobileFleetHubCandidate> {
        let keys = current_keys(self.key_state()?)?;
        let onion = resolve(Path::new(&no_backup), &keys.pin, false)?;
        Ok(MobileFleetHubCandidate { keys, onion })
    }
}

fn current_keys(state: MobileFleetHubKeyState) -> Result<MobileFleetHubKeyPreparation> {
    match state {
        MobileFleetHubKeyState::KeysStored { preparation } => Ok(preparation),
        MobileFleetHubKeyState::Empty => Err(Error::Unprepared),
        MobileFleetHubKeyState::Retired { cause, .. } => Err(match cause {
            MobileFleetHubKeyRetirement::KeyLost => MobileFleetHubCustodyError::KeyLost,
            MobileFleetHubKeyRetirement::Withdrawn => MobileFleetHubCustodyError::Retired,
        }
        .into()),
    }
}

pub(super) fn service_config(onion: &Path) -> OnionServerConfig {
    let mut config = OnionServerConfig::new(onion.join("state"), onion.join("cache"));
    config.nickname = "harw-fleet-hub".into();
    config
}

fn resolve(no_backup: &Path, pin: &MobileFleetHubKeyPin, prepare: bool) -> Result<String> {
    let root = File::from(open_dir_nofollow(no_backup).map_err(|_| Error::Storage)?);
    ensure_owned_directory(&root).map_err(|_| Error::Storage)?;
    let role = role_child(&root, "fleet-hub-role-v1", prepare)?;
    let onion = role_child(&role, "onion", prepare)?;
    let _state = role_child(&onion, "state", prepare)?;
    let _cache = role_child(&onion, "cache", prepare)?;
    let _lock = locked_role(&onion, prepare)?;
    let reserved: Option<MobileFleetHubKeyPin> = read(&onion, RESERVATION)?;
    let saved: Option<SavedLocator> = read(&onion, LOCATOR)?;
    if reserved.as_ref().is_some_and(|reserved| reserved != pin)
        || saved.as_ref().is_some_and(|saved| &saved.pin != pin)
    {
        return Err(Error::Invalid);
    }
    let path: PathBuf = no_backup.join("fleet-hub-role-v1/onion");
    let config = service_config(&path);
    let stored = OnionServer::stored_identity(&config).map_err(|_| Error::Unavailable)?;
    let locator = match identity_step(reserved.is_some(), saved.is_some(), stored.is_some()) {
        IdentityStep::Current => {
            let saved = saved.ok_or(Error::Invalid)?;
            if stored.as_ref().map(ToString::to_string).as_deref() != Some(saved.locator.as_str()) {
                return Err(Error::Invalid);
            }
            return Ok(saved.locator);
        }
        IdentityStep::Provision if prepare => {
            write_new(&onion, RESERVATION, pin)?;
            OnionServer::provision_identity(&config).map_err(|_| Error::Unavailable)?
        }
        IdentityStep::Finish if prepare => stored.ok_or(Error::Unavailable)?,
        IdentityStep::Provision => return Err(Error::Unprepared),
        IdentityStep::Finish | IdentityStep::Unavailable => return Err(Error::Unavailable),
    };
    finish(&onion, pin, locator)
}

fn finish(directory: &File, pin: &MobileFleetHubKeyPin, locator: OnionLocator) -> Result<String> {
    let record = SavedLocator {
        pin: pin.clone(),
        locator: locator.to_string(),
    };
    write_new(directory, LOCATOR, &record)?;
    Ok(record.locator)
}

fn role_child(parent: &File, name: &str, prepare: bool) -> Result<File> {
    let name = Path::new(name);
    if prepare && mkdir_at(parent.as_fd(), name, 0o700).map_err(|_| Error::Storage)? {
        parent.sync_all().map_err(|_| Error::Storage)?;
    }
    let child = open_dir_at(parent.as_fd(), name).map_err(|error| match error.kind() {
        ErrorKind::NotFound if !prepare => Error::Unprepared,
        _ => Error::Storage,
    })?;
    ensure_owned_directory(&child).map_err(|_| Error::Storage)?;
    Ok(child)
}

fn locked_role(directory: &File, prepare: bool) -> Result<File> {
    let name = Path::new(LOCK);
    let mode = OpenMode {
        create: prepare,
        ..OpenMode::read_write()
    };
    let lock = open_beneath(directory.as_fd(), name, mode).map_err(|error| match error.kind() {
        ErrorKind::NotFound if !prepare => Error::Unprepared,
        _ => Error::Storage,
    })?;
    ensure_private_regular(&lock).map_err(|_| Error::Storage)?;
    lock.try_lock().map_err(|_| Error::Storage)?;
    Ok(lock)
}

pub(super) fn read<T: DeserializeOwned>(directory: &File, name: &str) -> Result<Option<T>> {
    let file = match open_beneath(directory.as_fd(), Path::new(name), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Error::Storage),
    };
    ensure_private_regular(&file).map_err(|_| Error::Storage)?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Storage)?;
    if bytes.len() as u64 > MAX_RECORD {
        return Err(Error::Invalid);
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| Error::Invalid)
}

pub(super) fn write_new<T: Serialize>(directory: &File, name: &str, record: &T) -> Result<()> {
    let bytes = serde_json::to_vec(record).map_err(|_| Error::Invalid)?;
    if bytes.len() as u64 > MAX_RECORD {
        return Err(Error::Invalid);
    }
    let mut file = open_beneath(
        directory.as_fd(),
        Path::new(name),
        OpenMode::write_create_new(0o600),
    )
    .map_err(|_| Error::Storage)?;
    file.write_all(&bytes).map_err(|_| Error::Storage)?;
    file.sync_all().map_err(|_| Error::Storage)?;
    directory.sync_all().map_err(|_| Error::Storage)
}

#[cfg(test)]
mod tests;
