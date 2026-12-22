//! Two independently sealed, instance-local journals. A reminder must still
//! work when conversational initiative is off or its policy is unavailable.

use std::{
    ffi::OsStr,
    fs::File,
    io::Read,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_protocol::uia::AssistantInstanceKey;
use harw_session_host::HostError;
use serde::{Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use crate::personal_uia_memory::custody;

const MAX_CIPHERTEXT: u64 = 8 * 1024 * 1024;
pub(super) const MAX_PLAINTEXT: usize = 2 * 1024 * 1024;

pub(super) trait Journal: Default + Serialize + DeserializeOwned {
    const PURPOSE: &'static str;
    const FILE: &'static str;
    const LOCK: &'static str;
    fn valid(&self) -> bool;
    fn valid_for(&self, _instance: &AssistantInstanceKey) -> bool {
        self.valid()
    }
}

pub(super) struct Transaction<'a, T: Journal> {
    instance: &'a File,
    key: &'a AssistantInstanceKey,
    lock: File,
    pub data: T,
}

impl<'a, T: Journal> Transaction<'a, T> {
    pub fn begin(instance: &'a File, key: &'a AssistantInstanceKey) -> Result<Self, HostError> {
        let lock = exclusive(instance, T::LOCK)?;
        let data = read(instance, key)?;
        Ok(Self {
            instance,
            key,
            lock,
            data,
        })
    }

    /// The caller can record a publication intent and then its exact receipt
    /// under the same lock, excluding a competing pause/withdrawal in between.
    pub fn save(&self) -> Result<(), HostError> {
        self.save_between(jiff::Timestamp::MIN, jiff::Timestamp::MAX)
    }

    /// Check the clock again at rename, after key access, encryption and
    /// writing the temporary file. The caller still holds authority locks.
    pub fn save_between(
        &self,
        earliest: jiff::Timestamp,
        deadline: jiff::Timestamp,
    ) -> Result<(), HostError> {
        self.save_guarded(earliest, deadline, || true)
    }

    pub fn save_guarded(
        &self,
        earliest: jiff::Timestamp,
        deadline: jiff::Timestamp,
        authorized: impl FnOnce() -> bool,
    ) -> Result<(), HostError> {
        if !self.data.valid_for(self.key) {
            return Err(invalid());
        }
        let clear = Zeroizing::new(serde_json::to_vec(&self.data).map_err(|_| invalid())?);
        if clear.len() > MAX_PLAINTEXT {
            return Err(invalid());
        }
        let bytes = custody::seal(self.instance, T::PURPOSE, &scope::<T>(self.key)?, &clear)?;
        if bytes.len() as u64 > MAX_CIPHERTEXT
            || self.lock.metadata()?.nlink() != 1
            || !same_file_at(self.instance.as_fd(), Path::new(T::LOCK), &self.lock)?
        {
            return Err(invalid());
        }
        match write_atomic_at_checked(
            self.instance.as_fd(), OsStr::new(T::FILE), &bytes, AtomicWriteOptions::private(),
            || {
                let now = jiff::Timestamp::now();
                if now < earliest || now >= deadline
                    || self.lock.metadata()?.nlink() != 1
                    || !same_file_at(self.instance.as_fd(), Path::new(T::LOCK), &self.lock)?
                    || !authorized()
                    || jiff::Timestamp::now() >= deadline
                {
                    return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
                }
                Ok(())
            },
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "Speicherstatus der Personal-UIA-Zustellung unklar. Dieselbe Ereignis-ID erneut prüfen.".into(),
            )),
        }
    }
}

fn scope<T: Journal>(key: &AssistantInstanceKey) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&("harw.personal-uia.inbox/v1", T::PURPOSE, T::FILE, key))
        .map_err(|_| invalid())
}

pub(super) fn read<T: Journal>(
    instance: &File,
    key: &AssistantInstanceKey,
) -> Result<T, HostError> {
    require_private(instance)?;
    let path = Path::new(T::FILE);
    match entry_type_at(instance.as_fd(), path)? {
        None => return Ok(T::default()),
        Some(EntryType::File) => {}
        Some(_) => return Err(invalid()),
    }
    let file = open_beneath(instance.as_fd(), path, OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() > MAX_CIPHERTEXT {
        return Err(invalid());
    }
    let mut sealed = Vec::new();
    (&file).take(MAX_CIPHERTEXT + 1).read_to_end(&mut sealed)?;
    if sealed.len() as u64 != meta.len() || !same_file_at(instance.as_fd(), path, &file)? {
        return Err(invalid());
    }
    let clear = custody::open(instance, T::PURPOSE, &scope::<T>(key)?, &sealed)?;
    if clear.len() > MAX_PLAINTEXT {
        return Err(invalid());
    }
    let data: T = serde_json::from_slice(&clear).map_err(|_| invalid())?;
    data.valid_for(key).then_some(data).ok_or_else(invalid)
}

fn require_private(instance: &File) -> Result<(), HostError> {
    ensure_owned_directory(instance)?;
    if instance.metadata()?.mode() & 0o077 != 0 {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn exclusive(instance: &File, name: &str) -> Result<File, HostError> {
    require_private(instance)?;
    let path = Path::new(name);
    if entry_type_at(instance.as_fd(), path)?.is_some_and(|kind| kind != EntryType::File) {
        return Err(invalid());
    }
    let lock = open_beneath(
        instance.as_fd(),
        path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&lock)?;
    lock.try_lock()
        .map_err(|_| HostError::Busy("Personal-UIA-Zustellung belegt.".into()))?;
    if lock.metadata()?.nlink() != 1 || !same_file_at(instance.as_fd(), path, &lock)? {
        return Err(invalid());
    }
    Ok(lock)
}

pub(super) fn invalid() -> HostError {
    HostError::Storage("Die Personal-UIA-Zustellung ist nicht verfügbar.".into())
}
