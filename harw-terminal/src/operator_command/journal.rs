//! Descriptor-relative operator command receipts. Output stays in memory.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{AtFlags, FlockOperation, Mode, OFlags, flock, open, openat, renameat, unlinkat};
use serde::{Deserialize, Serialize};
use serde::de::DeserializeOwned;

const MAX_RECORD_BYTES: u64 = 8192;
const PENDING: &str = ".journal-pending";
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);

pub(super) struct State {
    root: PathBuf,
    identity: DirectoryIdentity,
    dir: File,
    _lock: File,
    writes: Mutex<()>,
    fenced: AtomicBool,
}

impl State {
    pub(super) fn open(root: PathBuf, identity: DirectoryIdentity) -> io::Result<Self> {
        let canonical = root.canonicalize()?;
        let dir = File::from(open(&root, DIR_FLAGS, Mode::empty())?);
        if canonical != root || DirectoryIdentity::from_fd(&dir)? != identity {
            return Err(io::Error::other(
                "operator command state directory does not match configured custody",
            ));
        }
        private_metadata(&dir)?;
        flock(&dir, FlockOperation::NonBlockingLockExclusive)?;
        // Keep the lock in the same pinned journal directory.
        let lock = File::from(openat(
            &dir,
            "owner.lock",
            OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?);
        if !private_metadata(&lock)?.is_file() {
            return Err(io::Error::other(
                "operator command state lock is not a private regular file",
            ));
        }
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let state = Self {
            root,
            identity,
            dir,
            _lock: lock,
            writes: Mutex::new(()),
            fenced: AtomicBool::new(false),
        };
        state.check_path()?;
        Ok(state)
    }

    pub(super) fn check_path(&self) -> io::Result<()> {
        if self.fenced.load(Ordering::Acquire) {
            return Err(io::Error::other("operator command state directory path is fenced"));
        }
        let matches = (|| {
            let current = File::from(open(&self.root, DIR_FLAGS, Mode::empty())?);
            private_metadata(&current)?;
            Ok::<_, io::Error>(DirectoryIdentity::from_fd(&current)? == self.identity)
        })();
        if !matches.is_ok_and(|matched| matched) {
            self.fenced.store(true, Ordering::Release);
            return Err(io::Error::other("operator command state directory path changed"));
        }
        Ok(())
    }

    fn ids(&self) -> io::Result<impl Iterator<Item = io::Result<String>>> {
        let directory = cap_std::fs::Dir::from_std_file(self.dir.try_clone()?);
        Ok(directory.entries()?.filter_map(|entry| {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => return Some(Err(error)),
            };
            let name = entry.file_name();
            let raw = name.as_bytes().strip_suffix(b".json")?;
            Some(
                std::str::from_utf8(raw)
                    .ok()
                    .filter(|id| crate::state::valid_id(id))
                    .map(str::to_owned)
                    .ok_or_else(|| io::Error::other("invalid operator command journal name")),
            )
        }))
    }

    pub(super) fn records<T: DeserializeOwned>(
        &self,
    ) -> io::Result<impl Iterator<Item = io::Result<(String, T)>> + '_> {
        Ok(self.ids()?.map(|id| {
            let id = id?;
            let record = self
                .get(&id)?
                .ok_or_else(|| io::Error::other("operator command receipt record disappeared"))?;
            Ok((id, record))
        }))
    }

    pub(super) fn get<T: DeserializeOwned>(&self, id: &str) -> io::Result<Option<T>> {
        let file = match openat(&self.dir, record_name(id)?, READ_FLAGS, Mode::empty()) {
            Ok(file) => File::from(file),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !private_metadata(&file)?.is_file() {
            return Err(io::Error::other(
                "operator command receipt record is not a private regular file",
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(io::Error::other("operator command receipt record is oversized"));
        }
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    pub(super) fn put(&self, id: &str, record: &impl Serialize) -> io::Result<()> {
        let name = record_name(id)?;
        let bytes = serde_json::to_vec(record)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(io::Error::other("operator command journal record is oversized"));
        }
        let _guard = self
            .writes
            .lock()
            .map_err(|_| io::Error::other("operator command journal write lock unavailable"))?;
        // A single reserved scratch name bounds leftovers across crashes.
        self.unlink(PENDING)?;
        let mut pending = File::from(openat(
            &self.dir,
            PENDING,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?);
        pending.write_all(&bytes)?;
        pending.sync_all()?;
        renameat(&self.dir, PENDING, &self.dir, name)?;
        self.dir.sync_all()
    }

    fn unlink(&self, name: &str) -> io::Result<()> {
        match unlinkat(&self.dir, name, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DirectoryIdentity {
    device: u64,
    inode: u64,
}

impl DirectoryIdentity {
    fn from_fd(dir: &File) -> io::Result<Self> {
        let metadata = dir.metadata()?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

fn private_metadata(file: &File) -> io::Result<std::fs::Metadata> {
    let metadata = file.metadata()?;
    if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other("operator command journal is not private"));
    }
    Ok(metadata)
}

fn record_name(id: &str) -> io::Result<String> {
    if !crate::state::valid_id(id) {
        return Err(io::Error::other("invalid operator command receipt ID"));
    }
    Ok(format!("{id}.json"))
}
