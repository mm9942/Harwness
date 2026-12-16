//! Private, host-local coordination state. State and receipt publication share
//! one pinned writer lock and one file/parent durability boundary.

use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow, same_file_at,
    write_atomic_at_with_outcome,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::{FleetError, HubJournal, PeerBinding, Result, WorkerJournal};

const VERSION: u32 = 2;
const RECORD: &str = "fleet-state.json";
const LOCK: &str = ".fleet-state.lock";
pub(super) const MAX_BYTES: usize = 4 * 1024 * 1024;

pub type HubStore = PrivateJournal<HubJournal>;
pub type WorkerStore = PrivateJournal<WorkerJournal>;

/// The two fleet journals have separate state and separate local pins.
/// Implemented only for the two state machines in this module.
pub trait JournalState: sealed::Sealed + Serialize + DeserializeOwned + Clone + PartialEq {
    fn identity(&self) -> (&str, &PeerBinding);
    fn is_valid(&self) -> bool;
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::HubJournal {}
    impl Sealed for super::WorkerJournal {}
}

impl JournalState for HubJournal {
    fn identity(&self) -> (&str, &PeerBinding) {
        (self.fleet(), self.local())
    }

    fn is_valid(&self) -> bool {
        self.valid()
    }
}

impl JournalState for WorkerJournal {
    fn identity(&self) -> (&str, &PeerBinding) {
        (self.fleet(), self.local())
    }

    fn is_valid(&self) -> bool {
        self.valid()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document<T> {
    version: u32,
    state: T,
}

pub struct PrivateJournal<T: JournalState> {
    root: PathBuf,
    dir: File,
    lock: File,
    fleet: String,
    local: PeerBinding,
    state: std::marker::PhantomData<T>,
}

impl<T: JournalState> PrivateJournal<T> {
    /// A trusted local operator must provision the initial record explicitly.
    /// Failure after directory creation leaves a directory that needs repair.
    pub fn provision(root: &Path, initial: T) -> Result<Self> {
        if !initial.is_valid() || !root.is_absolute() {
            return Err(FleetError::Invalid);
        }
        let parent = root.parent().ok_or(FleetError::Invalid)?;
        let parent = File::from(open_dir_nofollow(parent).map_err(|_| FleetError::Unavailable)?);
        ensure_owned_directory(&parent).map_err(|_| FleetError::Unavailable)?;
        let name = Path::new(root.file_name().ok_or(FleetError::Invalid)?);
        if !mkdir_at(parent.as_fd(), name, 0o700).map_err(|_| FleetError::Unavailable)? {
            return Err(FleetError::Unavailable);
        }
        let dir = open_dir_at(parent.as_fd(), name).map_err(|_| FleetError::Unavailable)?;
        let (fleet, local) = initial.identity();
        let journal = Self::handles(root, dir, fleet, local, true)?;
        {
            let locked = journal.lock()?;
            locked
                .sync_all()
                .map_err(|_| FleetError::DurabilityUncertain)?;
            journal.persist(&initial)?;
            parent
                .sync_all()
                .map_err(|_| FleetError::DurabilityUncertain)?;
        }
        Ok(journal)
    }

    /// The caller obtains the local binding from its own service configuration
    /// and key custody. Imported metadata never selects the local identity.
    pub fn open(root: &Path, fleet: &str, local: &PeerBinding) -> Result<Self> {
        if !root.is_absolute() {
            return Err(FleetError::Invalid);
        }
        let dir = File::from(open_dir_nofollow(root).map_err(|_| FleetError::Unavailable)?);
        let journal = Self::handles(root, dir, fleet, local, false)?;
        journal.read(|_| Ok(()))?;
        Ok(journal)
    }

    pub fn fleet(&self) -> &str {
        &self.fleet
    }

    pub fn local(&self) -> &PeerBinding {
        &self.local
    }

    pub fn read<R>(&self, read: impl FnOnce(&T) -> Result<R>) -> Result<R> {
        let _lock = self.lock()?;
        read(&self.load()?)
    }

    /// Returns only after the new state is durable. A failed operation leaves
    /// the previously durable state intact, apart from a typed uncertain write.
    pub fn update<R>(&self, apply: impl FnOnce(&mut T) -> Result<R>) -> Result<R> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let old = state.clone();
        let result = apply(&mut state)?;
        self.check(&state)?;
        if state != old {
            self.persist(&state)?;
        }
        Ok(result)
    }

    fn handles(
        root: &Path,
        dir: File,
        fleet: &str,
        local: &PeerBinding,
        create: bool,
    ) -> Result<Self> {
        check_directory(&dir)?;
        let access = if create {
            OpenMode {
                read: true,
                ..OpenMode::write_create_new(0o600)
            }
        } else {
            OpenMode::read_write()
        };
        let lock = open_beneath(dir.as_fd(), Path::new(LOCK), access)
            .map_err(|_| FleetError::Unavailable)?;
        check_regular(&lock)?;
        Ok(Self {
            root: root.into(),
            dir,
            lock,
            fleet: fleet.into(),
            local: local.clone(),
            state: std::marker::PhantomData,
        })
    }

    fn current_dir(&self) -> Result<()> {
        let opened =
            File::from(open_dir_nofollow(&self.root).map_err(|_| FleetError::Unavailable)?);
        check_directory(&opened)?;
        if !same_inode(&opened, &self.dir)? {
            return Err(FleetError::Unavailable);
        }
        Ok(())
    }

    fn lock(&self) -> Result<File> {
        self.current_dir()?;
        let lock = open_beneath(self.dir.as_fd(), Path::new(LOCK), OpenMode::read_write())
            .map_err(|_| FleetError::Unavailable)?;
        check_regular(&lock)?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => FleetError::Unavailable,
            TryLockError::Error(_) => FleetError::Unavailable,
        })?;
        if !same_inode(&lock, &self.lock)?
            || !same_file_at(self.dir.as_fd(), Path::new(LOCK), &lock)
                .map_err(|_| FleetError::Unavailable)?
        {
            return Err(FleetError::Unavailable);
        }
        Ok(lock)
    }

    fn load(&self) -> Result<T> {
        let file = open_beneath(self.dir.as_fd(), Path::new(RECORD), OpenMode::read_only())
            .map_err(|_| FleetError::Unavailable)?;
        check_regular(&file)?;
        if file.metadata().map_err(|_| FleetError::Unavailable)?.len() > MAX_BYTES as u64 {
            return Err(FleetError::Capacity);
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| FleetError::Unavailable)?;
        if bytes.len() > MAX_BYTES {
            return Err(FleetError::Capacity);
        }
        let document: Document<T> =
            serde_json::from_slice(&bytes).map_err(|_| FleetError::Invalid)?;
        if document.version != VERSION {
            return Err(FleetError::Invalid);
        }
        self.check(&document.state)?;
        // A visible rename may follow a failed directory sync. Confirm the
        // current entry before granting anything based on it.
        self.dir
            .sync_all()
            .map_err(|_| FleetError::DurabilityUncertain)?;
        Ok(document.state)
    }

    fn check(&self, state: &T) -> Result<()> {
        if state.identity() != (self.fleet.as_str(), &self.local) || !state.is_valid() {
            return Err(FleetError::Invalid);
        }
        Ok(())
    }

    fn persist(&self, state: &T) -> Result<()> {
        let bytes = serde_json::to_vec(&Document {
            version: VERSION,
            state,
        })
        .map_err(|_| FleetError::Invalid)?;
        if bytes.len() > MAX_BYTES {
            return Err(FleetError::Capacity);
        }
        let outcome = write_atomic_at_with_outcome(
            self.dir.as_fd(),
            OsStr::new(RECORD),
            &bytes,
            AtomicWriteOptions::private(),
        )
        .map_err(|_| FleetError::Unavailable)?;
        if let AtomicWriteOutcome::DurabilityUncertain(_) = outcome {
            return Err(FleetError::DurabilityUncertain);
        }
        self.dir
            .sync_all()
            .map_err(|_| FleetError::DurabilityUncertain)
    }
}

fn check_directory(dir: &File) -> Result<()> {
    ensure_owned_directory(dir).map_err(|_| FleetError::Unavailable)?;
    if dir.metadata().map_err(|_| FleetError::Unavailable)?.mode() & 0o077 != 0 {
        return Err(FleetError::Unavailable);
    }
    Ok(())
}

fn check_regular(file: &File) -> Result<()> {
    ensure_private_regular(file).map_err(|_| FleetError::Unavailable)?;
    if file
        .metadata()
        .map_err(|_| FleetError::Unavailable)?
        .nlink()
        != 1
    {
        return Err(FleetError::Unavailable);
    }
    Ok(())
}

fn same_inode(a: &File, b: &File) -> Result<bool> {
    let a = a.metadata().map_err(|_| FleetError::Unavailable)?;
    let b = b.metadata().map_err(|_| FleetError::Unavailable)?;
    Ok(a.dev() == b.dev() && a.ino() == b.ino())
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
