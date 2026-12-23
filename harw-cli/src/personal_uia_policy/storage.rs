//! Two sealed files next to the other private state of one instance: the
//! daily ledger and the device releases. Reading creates neither a file nor a
//! lock, and a damaged file is an error, never an empty one.

use std::{
    ffi::OsStr,
    fs::{File, Metadata, TryLockError},
    io::{self, Read as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
    time::Duration,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_owned_directory,
    ensure_private_regular, entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_protocol::uia::AssistantInstanceKey;
use harw_session_host::HostError;
use serde::{Serialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use super::unavailable;
use crate::personal_uia_memory::custody;

const MAX_CIPHERTEXT: u64 = 512 * 1024;
const MAX_PLAINTEXT: usize = 128 * 1024;
/// Together about 100 ms. The holder writes one small file.
const LOCK_TRIES: u32 = 5;
const LOCK_POLL: Duration = Duration::from_millis(25);

pub(super) trait Journal: Serialize + DeserializeOwned {
    const PURPOSE: &'static str;
    const FILE: &'static str;
    const LOCK: &'static str;
    fn valid(&self) -> bool;
}

/// The exclusive right to replace one file.
pub(super) struct Writer<'a> {
    instance: &'a File,
    key: &'a AssistantInstanceKey,
    lock: File,
}

impl<'a> Writer<'a> {
    /// Waits only for a few short polls and then reports `Busy`.
    pub(super) fn begin<T: Journal>(
        instance: &'a File,
        key: &'a AssistantInstanceKey,
    ) -> Result<Self, HostError> {
        let lock = open_lock(instance, T::LOCK)?;
        for attempt in 1.. {
            match try_exclusive(&lock)? {
                true => break,
                false if attempt >= LOCK_TRIES => {
                    return Err(HostError::Busy(
                        "Die Richtlinie der persönlichen UIA wird gerade verwendet.".into(),
                    ));
                }
                false => std::thread::sleep(LOCK_POLL),
            }
        }
        same_lock(instance, T::LOCK, &lock)?;
        Ok(Self {
            instance,
            key,
            lock,
        })
    }

    /// `authorized` is checked again directly before the file is replaced.
    /// After an uncertain write the caller must not start anything.
    pub(super) fn save<T: Journal>(
        &self,
        data: &T,
        authorized: impl FnOnce() -> bool,
    ) -> Result<(), HostError> {
        if !data.valid() {
            return Err(unavailable());
        }
        let clear = Zeroizing::new(serde_json::to_vec(data).map_err(|_| unavailable())?);
        if clear.len() > MAX_PLAINTEXT {
            return Err(unavailable());
        }
        let bytes = custody::seal(self.instance, T::PURPOSE, &scope::<T>(self.key)?, &clear)?;
        if bytes.len() as u64 > MAX_CIPHERTEXT {
            return Err(unavailable());
        }
        match write_atomic_at_checked(
            self.instance.as_fd(),
            OsStr::new(T::FILE),
            &bytes,
            AtomicWriteOptions::private(),
            || {
                if self.lock.metadata()?.nlink() != 1
                    || !same_file_at(self.instance.as_fd(), Path::new(T::LOCK), &self.lock)?
                    || !authorized()
                {
                    return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                }
                Ok(())
            },
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "Der Speicherstatus der Richtlinie ist unklar. Prüfe den Stand erneut.".into(),
            )),
        }
    }
}

fn scope<T: Journal>(key: &AssistantInstanceKey) -> Result<Vec<u8>, HostError> {
    serde_json::to_vec(&(
        "harw.personal-uia.assistant-policy/v1",
        T::PURPOSE,
        T::FILE,
        key,
    ))
    .map_err(|_| unavailable())
}

/// `None` means the file was never written.
pub(super) fn read<T: Journal>(
    instance: &File,
    key: &AssistantInstanceKey,
) -> Result<Option<T>, HostError> {
    require_private(instance)?;
    let path = Path::new(T::FILE);
    match entry_type_at(instance.as_fd(), path)? {
        None => return Ok(None),
        Some(EntryType::File) => {}
        Some(_) => return Err(unavailable()),
    }
    let (file, meta) =
        open_current(|| open_beneath(instance.as_fd(), path, OpenMode::read_only()))?;
    if meta.len() > MAX_CIPHERTEXT {
        return Err(unavailable());
    }
    let mut sealed = Vec::new();
    (&file).take(MAX_CIPHERTEXT + 1).read_to_end(&mut sealed)?;
    if sealed.len() as u64 != meta.len() {
        return Err(unavailable());
    }
    let clear = custody::open(instance, T::PURPOSE, &scope::<T>(key)?, &sealed)?;
    if clear.len() > MAX_PLAINTEXT {
        return Err(unavailable());
    }
    let data: T = serde_json::from_slice(&clear).map_err(|_| unavailable())?;
    data.valid().then_some(Some(data)).ok_or_else(unavailable)
}

/// A reader holds no lock, so a writer may replace the file right after it was
/// opened. Such a file has no link left, and one more try finds its successor.
fn open_current(
    mut open: impl FnMut() -> io::Result<File>,
) -> Result<(File, Metadata), HostError> {
    let mut file = open()?;
    let mut meta = file.metadata()?;
    if meta.nlink() == 0 {
        file = open()?;
        meta = file.metadata()?;
    }
    ensure_private_regular(&file)?;
    if meta.nlink() != 1 {
        return Err(unavailable());
    }
    Ok((file, meta))
}

fn require_private(instance: &File) -> Result<(), HostError> {
    ensure_owned_directory(instance)?;
    if instance.metadata()?.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    Ok(())
}

/// Opens or creates a lock file without taking the lock.
pub(super) fn open_lock(instance: &File, name: &str) -> Result<File, HostError> {
    require_private(instance)?;
    let path = Path::new(name);
    if entry_type_at(instance.as_fd(), path)?.is_some_and(|kind| kind != EntryType::File) {
        return Err(unavailable());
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
    Ok(lock)
}

pub(super) fn try_exclusive(lock: &File) -> Result<bool, HostError> {
    match lock.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

pub(super) fn same_lock(instance: &File, name: &str, lock: &File) -> Result<(), HostError> {
    if lock.metadata()?.nlink() != 1 || !same_file_at(instance.as_fd(), Path::new(name), lock)? {
        return Err(unavailable());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, OpenOptions},
        os::unix::fs::OpenOptionsExt as _,
    };

    use super::*;

    #[test]
    fn a_file_replaced_after_the_open_is_opened_once_more()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("file");
        let create = || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
        };
        let replaced = || {
            let file = create()?;
            fs::remove_file(&path)?;
            Ok::<_, io::Error>(file)
        };

        let mut tries = 0;
        let (file, meta) = open_current(|| {
            tries += 1;
            if tries == 1 { replaced() } else { create() }
        })?;
        assert_eq!((tries, meta.nlink()), (2, 1));
        assert!(same_file_at(
            File::open(folder.path())?.as_fd(),
            Path::new("file"),
            &file
        )?);
        fs::remove_file(&path)?;

        let mut tries = 0;
        let twice = open_current(|| {
            tries += 1;
            replaced()
        });
        assert!(twice.is_err());
        assert_eq!(tries, 2);

        // A second link is never a replacement.
        create()?;
        fs::hard_link(&path, folder.path().join("other"))?;
        let mut tries = 0;
        let linked = open_current(|| {
            tries += 1;
            File::open(&path)
        });
        assert!(linked.is_err());
        assert_eq!(tries, 1);
        Ok(())
    }
}
