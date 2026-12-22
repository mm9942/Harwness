//! Bounded private JSON files beside the assignments. The descriptor is
//! checked before and after each read. Every lock is only tried, never awaited.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_private_regular, open_beneath,
    same_file_at, write_atomic_at_checked,
};
use serde::{Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use super::{HostError, MAX_BYTES, Result, storage};

/// None only for a file which does not exist. Anything unreadable is an error.
pub(in crate::personal_uia_defense) fn load<T: DeserializeOwned>(
    directory: &File,
    name: &str,
) -> Result<Option<T>> {
    let path = Path::new(name);
    let file = match open_beneath(directory.as_fd(), path, OpenMode::read_only()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    ensure_private_regular(&file)?;
    let mut bytes = Zeroizing::new(Vec::<u8>::new());
    (&file)
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES
        || file.metadata()?.nlink() != 1
        || !same_file_at(directory.as_fd(), path, &file)?
    {
        return Err(storage());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| storage())
}

pub(in crate::personal_uia_defense) fn save<T: Serialize>(
    directory: &File,
    name: &str,
    value: &T,
) -> Result<()> {
    save_checked(directory, name, value, || true)
}

/// Asks for the current authority once more directly before the rename.
pub(in crate::personal_uia_defense) fn save_checked<T: Serialize>(
    directory: &File,
    name: &str,
    value: &T,
    authorized: impl FnOnce() -> bool,
) -> Result<()> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| storage())?);
    if bytes.len() > MAX_BYTES {
        return Err(storage());
    }
    match write_atomic_at_checked(
        directory.as_fd(),
        OsStr::new(name),
        &bytes,
        AtomicWriteOptions::private(),
        || {
            authorized()
                .then_some(())
                .ok_or_else(|| io::Error::from(io::ErrorKind::PermissionDenied))
        },
    )? {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
            "Speicherstatus der DoD-Zuweisung unklar. Vor weiterer Aktion den Status prüfen."
                .into(),
        )),
    }
}

fn confirmed(directory: &File, path: &Path, lock: File) -> Result<File> {
    if lock.metadata()?.nlink() != 1 || !same_file_at(directory.as_fd(), path, &lock)? {
        return Err(HostError::Revoked);
    }
    Ok(lock)
}

/// The writer lock of `name`. It lasts as long as the returned file.
pub(in crate::personal_uia_defense) fn exclusive(directory: &File, name: &str) -> Result<File> {
    let guard = format!("{name}.lock");
    let path = Path::new(&guard);
    let lock = open_beneath(
        directory.as_fd(),
        path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&lock)?;
    lock.try_lock()
        .map_err(|_| HostError::Busy("DoD-Zuweisung ist belegt.".into()))?;
    confirmed(directory, path, lock)
}

/// Excludes writers of `name`. A reader never creates the lock file.
pub(in crate::personal_uia_defense) fn shared(directory: &File, name: &str) -> Result<File> {
    let guard = format!("{name}.lock");
    let path = Path::new(&guard);
    let lock = open_beneath(directory.as_fd(), path, OpenMode::read_only())?;
    ensure_private_regular(&lock)?;
    lock.try_lock_shared().map_err(|_| HostError::Revoked)?;
    confirmed(directory, path, lock)
}
