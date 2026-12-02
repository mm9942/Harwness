//! Bounded, private crash recovery metadata. No terminal bytes go to disk.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{FlockOperation, Mode, OFlags, flock, open, openat};
use serde::Serialize;
use serde::de::DeserializeOwned;

const MAX_RECORD_BYTES: u64 = 8192;
const MAX_RECORDS: usize = 64;

pub(crate) struct State {
    root: PathBuf,
    _lock: File,
    dir: File,
}

impl State {
    pub(crate) fn open(root: PathBuf) -> io::Result<Self> {
        let canonical = root.canonicalize()?;
        let dir = File::from(open(
            &root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )?);
        let meta = dir.metadata()?;
        if canonical != root
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o077 != 0
        {
            return Err(io::Error::other(
                "terminal state requires a private canonical directory",
            ));
        }
        let lock = File::from(open(
            root.join("owner.lock"),
            OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?);
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        Ok(Self {
            root,
            _lock: lock,
            dir,
        })
    }

    pub(crate) fn directory_ids(&self) -> io::Result<(u64, u64)> {
        let meta = self.dir.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn recover<T: DeserializeOwned>(&self) -> io::Result<Vec<(String, T)>> {
        let mut rows = Vec::new();
        for entry in self.root.read_dir()? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            if !valid_id(id) || rows.len() == MAX_RECORDS {
                return Err(io::Error::other("terminal recovery journal is invalid"));
            }
            let record = self
                .get(id)?
                .ok_or_else(|| io::Error::other("terminal recovery record disappeared"))?;
            rows.push((id.to_owned(), record));
        }
        Ok(rows)
    }

    pub(crate) fn get<T: DeserializeOwned>(&self, id: &str) -> io::Result<Option<T>> {
        let file = match open(
            self.path(id)?,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(file) => File::from(file),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o077 != 0
        {
            return Err(io::Error::other("terminal recovery record is not private"));
        }
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(io::Error::other("terminal recovery record is oversized"));
        }
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    pub(crate) fn put(&self, id: &str, record: &impl Serialize) -> io::Result<()> {
        let path = self.path(id)?;
        let bytes = serde_json::to_vec(record)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(io::Error::other("terminal journal record is oversized"));
        }
        let mut pending = tempfile::NamedTempFile::new_in(&self.root)?;
        pending.write_all(&bytes)?;
        pending.as_file().sync_all()?;
        pending.persist(path)?;
        self.dir.sync_all()
    }

    pub(crate) fn remove(&self, id: &str) -> io::Result<()> {
        match std::fs::remove_file(self.path(id)?) {
            Ok(()) => self.dir.sync_all(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn path(&self, id: &str) -> io::Result<PathBuf> {
        if !valid_id(id) {
            return Err(io::Error::other("invalid terminal journal id"));
        }
        Ok(self.root.join(format!("{id}.json")))
    }
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) fn valid_profile(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// The launcher account must not be able to edit its launch program/config.
pub(crate) fn root_file(path: &Path) -> io::Result<File> {
    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(io::Error::other(
            "terminal trusted file must have an absolute path",
        ));
    }
    let base = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut dir = open("/", base | OFlags::DIRECTORY, Mode::empty())?;
    let root = rustix::fs::fstat(&dir)?;
    if root.st_uid != 0 || root.st_mode & 0o022 != 0 {
        return Err(io::Error::other(
            "terminal configuration root is not trusted",
        ));
    }
    while let Some(Component::Normal(part)) = parts.next() {
        if parts.peek().is_none() {
            let file = File::from(openat(&dir, part, base, Mode::empty())?);
            let meta = file.metadata()?;
            if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
                return Err(io::Error::other(
                    "terminal trusted file must be root-owned and non-writable",
                ));
            }
            return Ok(file);
        }
        dir = openat(&dir, part, base | OFlags::DIRECTORY, Mode::empty())?;
        let meta = rustix::fs::fstat(&dir)?;
        if meta.st_uid != 0 || meta.st_mode & 0o022 != 0 {
            return Err(io::Error::other(
                "terminal trusted file requires root-owned parent directories",
            ));
        }
    }
    Err(io::Error::other("terminal trusted file path is invalid"))
}

pub(crate) fn boot_id() -> io::Result<String> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let boot = boot.trim();
    if uuid::Uuid::parse_str(boot).is_err() {
        return Err(io::Error::other("kernel boot identity unavailable"));
    }
    Ok(boot.to_owned())
}
