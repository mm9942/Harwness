//! Bounded private JSON files of the provisioning right and its operations.
//! The descriptor is checked before and after each read. Every lock is only
//! tried, never awaited, because a review visit can hold other host guards.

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
use harw_session_host::HostError;
use harw_types::ContentDigest;
use serde::{Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

const MAX_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn unreadable() -> HostError {
    HostError::Storage("Die Bereitstellung persönlicher UIAs ist nicht sicher lesbar.".into())
}

pub(super) fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| HostError::Revoked)
}

/// What a private file holds. Damaged is a safely opened file whose content
/// is too large or is not a `T`.
pub(super) enum Stored<T> {
    Missing,
    Damaged,
    Read(T),
}

/// None only for a file which does not exist. Anything unreadable is an error.
pub(super) fn load<T: DeserializeOwned>(
    directory: &File,
    name: &str,
) -> Result<Option<T>, HostError> {
    match inspect(directory, name)? {
        Stored::Missing => Ok(None),
        Stored::Damaged => Err(unreadable()),
        Stored::Read(value) => Ok(Some(value)),
    }
}

/// Like `load`, but damaged content is told apart from a file that could not
/// be read safely.
pub(super) fn inspect<T: DeserializeOwned>(
    directory: &File,
    name: &str,
) -> Result<Stored<T>, HostError> {
    let path = Path::new(name);
    let file = match open_beneath(directory.as_fd(), path, OpenMode::read_only()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Stored::Missing),
        other => other?,
    };
    ensure_private_regular(&file)?;
    let mut bytes = Zeroizing::new(Vec::<u8>::new());
    (&file).take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if file.metadata()?.nlink() != 1 || !same_file_at(directory.as_fd(), path, &file)? {
        return Err(unreadable());
    }
    if bytes.len() > MAX_BYTES {
        return Ok(Stored::Damaged);
    }
    Ok(serde_json::from_slice(&bytes).map_or(Stored::Damaged, Stored::Read))
}

/// Asks for the current authority once more directly before the rename. An
/// error can leave the new content in place, so it never means "not written".
pub(super) fn save<T: Serialize>(
    directory: &File,
    name: &str,
    value: &T,
    authorized: impl FnOnce() -> bool,
) -> Result<(), HostError> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| unreadable())?);
    if bytes.len() > MAX_BYTES {
        return Err(unreadable());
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
            "Der Speicherstatus der Bereitstellung ist unklar. Prüfe zuerst den Status.".into(),
        )),
    }
}

fn confirmed(directory: &File, path: &Path, lock: File) -> Result<File, HostError> {
    if lock.metadata()?.nlink() != 1 || !same_file_at(directory.as_fd(), path, &lock)? {
        return Err(HostError::Revoked);
    }
    Ok(lock)
}

fn busy() -> HostError {
    HostError::Busy("Die Bereitstellung persönlicher UIAs ist gerade belegt.".into())
}

/// The writer lock of `name`. It lasts as long as the returned file.
pub(super) fn exclusive(directory: &File, name: &str) -> Result<File, HostError> {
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
    lock.try_lock().map_err(|_| busy())?;
    confirmed(directory, path, lock)
}

/// Excludes writers of `name`. A reader never creates the lock file, so None
/// means that nothing was ever written.
pub(super) fn shared(directory: &File, name: &str) -> Result<Option<File>, HostError> {
    let guard = format!("{name}.lock");
    let path = Path::new(&guard);
    let lock = match open_beneath(directory.as_fd(), path, OpenMode::read_only()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    ensure_private_regular(&lock)?;
    lock.try_lock_shared().map_err(|_| busy())?;
    confirmed(directory, path, lock).map(Some)
}
