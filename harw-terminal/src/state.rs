//! Bounded, private crash recovery metadata. No terminal bytes go to disk.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use harw_job_exec::TerminalDirectoryIdentity;
use rustix::fs::inotify;
use rustix::fs::{AtFlags, FlockOperation, Mode, OFlags, flock, open, openat, renameat, unlinkat};
use serde::Serialize;
use serde::de::DeserializeOwned;

const MAX_RECORD_BYTES: u64 = 8192;
pub(crate) const MAX_RECORDS: usize = 64;
const PENDING: &str = ".journal-pending";
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);

pub(crate) struct State {
    root: PathBuf,
    identity: TerminalDirectoryIdentity,
    dir: File,
    _legacy_lock: File,
    writes: Mutex<()>,
    fenced: AtomicBool,
}

impl State {
    pub(crate) fn open(root: PathBuf, identity: TerminalDirectoryIdentity) -> io::Result<Self> {
        let canonical = root.canonicalize()?;
        let dir = File::from(open(&root, DIR_FLAGS, Mode::empty())?);
        if canonical != root || TerminalDirectoryIdentity::from_fd(&dir)? != identity {
            return Err(io::Error::other(
                "terminal state directory does not match configured custody",
            ));
        }
        private_metadata(&dir)?;
        flock(&dir, FlockOperation::NonBlockingLockExclusive)?;
        // Also fence an earlier launcher that only locked owner.lock.
        let legacy_lock = File::from(openat(
            &dir,
            "owner.lock",
            OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?);
        if !private_metadata(&legacy_lock)?.is_file() {
            return Err(io::Error::other(
                "terminal state lock is not a private regular file",
            ));
        }
        flock(&legacy_lock, FlockOperation::NonBlockingLockExclusive)?;
        let state = Self {
            root,
            identity,
            dir,
            _legacy_lock: legacy_lock,
            writes: Mutex::new(()),
            fenced: AtomicBool::new(false),
        };
        state.check_path()?;
        Ok(state)
    }

    pub(crate) fn check_path(&self) -> io::Result<()> {
        if self.fenced.load(Ordering::Acquire) {
            return Err(io::Error::other("terminal state directory path is fenced"));
        }
        let matches = (|| {
            let current = File::from(open(&self.root, DIR_FLAGS, Mode::empty())?);
            private_metadata(&current)?;
            Ok::<_, io::Error>(TerminalDirectoryIdentity::from_fd(&current)? == self.identity)
        })();
        if !matches.is_ok_and(|matched| matched) {
            self.fenced.store(true, Ordering::Release);
            return Err(io::Error::other("terminal state directory path changed"));
        }
        Ok(())
    }

    pub(crate) fn directory_ids(&self) -> (u64, u64) {
        (self.identity.device, self.identity.inode)
    }

    /// The trampoline reads its one-shot files before containment. The
    /// launcher's live FD keeps those paths bound across a configured rename.
    pub(crate) fn trampoline_dir(&self) -> PathBuf {
        PathBuf::from(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            self.dir.as_raw_fd()
        ))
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
            if trampoline_file(raw) {
                return None;
            }
            Some(
                std::str::from_utf8(raw)
                    .ok()
                    .filter(|id| valid_id(id))
                    .map(str::to_owned)
                    .ok_or_else(|| io::Error::other("invalid terminal journal name")),
            )
        }))
    }

    pub(crate) fn clear_trampoline_files(&self) -> io::Result<()> {
        // Called before spawning any children, after recovery proved custody.
        let directory = cap_std::fs::Dir::from_std_file(self.dir.try_clone()?);
        for entry in directory.entries()? {
            let name = entry?.file_name();
            if name
                .as_bytes()
                .strip_suffix(b".json")
                .is_some_and(trampoline_file)
            {
                unlinkat(&self.dir, &name, AtFlags::empty())?;
            }
        }
        self.dir.sync_all()
    }

    pub(crate) fn record_count(&self) -> io::Result<usize> {
        self.ids()?.try_fold(0, |count, id| id.map(|_| count + 1))
    }

    pub(crate) fn records<T: DeserializeOwned>(
        &self,
    ) -> io::Result<impl Iterator<Item = io::Result<(String, T)>> + '_> {
        Ok(self.ids()?.map(|id| {
            let id = id?;
            let record = self
                .get(&id)?
                .ok_or_else(|| io::Error::other("terminal recovery record disappeared"))?;
            Ok((id, record))
        }))
    }

    pub(crate) fn recover<T: DeserializeOwned>(&self) -> io::Result<Vec<(String, T)>> {
        let mut rows = Vec::new();
        for row in self.records()? {
            if rows.len() == MAX_RECORDS {
                return Err(io::Error::other("terminal journal capacity exceeded"));
            }
            rows.push(row?);
        }
        Ok(rows)
    }

    pub(crate) fn contains(&self, id: &str) -> io::Result<bool> {
        match openat(&self.dir, record_name(id)?, READ_FLAGS, Mode::empty()) {
            Ok(_) => Ok(true),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn get<T: DeserializeOwned>(&self, id: &str) -> io::Result<Option<T>> {
        let file = match openat(&self.dir, record_name(id)?, READ_FLAGS, Mode::empty()) {
            Ok(file) => File::from(file),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !private_metadata(&file)?.is_file() {
            return Err(io::Error::other(
                "terminal recovery record is not a private regular file",
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(io::Error::other("terminal recovery record is oversized"));
        }
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    pub(crate) fn put(&self, id: &str, record: &impl Serialize) -> io::Result<()> {
        let name = record_name(id)?;
        let bytes = serde_json::to_vec(record)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(io::Error::other("terminal journal record is oversized"));
        }
        let _guard = self
            .writes
            .lock()
            .map_err(|_| io::Error::other("terminal journal write lock unavailable"))?;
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

    pub(crate) fn remove(&self, id: &str) -> io::Result<()> {
        let _guard = self
            .writes
            .lock()
            .map_err(|_| io::Error::other("terminal journal write lock unavailable"))?;
        self.unlink(&record_name(id)?)?;
        self.dir.sync_all()
    }

    fn unlink(&self, name: &str) -> io::Result<()> {
        match unlinkat(&self.dir, name, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn trampoline_file(stem: &[u8]) -> bool {
    let Some(stem) = stem.strip_prefix(b"harw-job-exec-") else {
        return false;
    };
    let Some(numbers) = stem
        .strip_suffix(b".plan")
        .or_else(|| stem.strip_suffix(b".report"))
    else {
        return false;
    };
    let mut parts = numbers.split(|byte| *byte == b'-');
    (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.iter().all(u8::is_ascii_digit))
    }) && parts.next().is_none()
}

fn private_metadata(file: &File) -> io::Result<std::fs::Metadata> {
    let meta = file.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "terminal state file or directory is not private",
        ));
    }
    Ok(meta)
}

fn record_name(id: &str) -> io::Result<String> {
    if !valid_id(id) {
        return Err(io::Error::other("invalid terminal journal id"));
    }
    Ok(format!("{id}.json"))
}

#[cfg(test)]
pub(crate) fn fixture(root: PathBuf) -> io::Result<State> {
    let identity = TerminalDirectoryIdentity::from_fd(File::open(&root)?)?;
    State::open(root, identity)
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
    let (file, ancestors) = root_file_with_chain(path)?;
    ancestors.verify()?;
    Ok(file)
}

/// Pin a root-private directory through an entirely trusted parent chain.
pub(crate) fn root_private_dir(path: &Path) -> io::Result<OwnedFd> {
    let dir = root_owned_dir(path)?;
    let meta = rustix::fs::fstat(&dir)?;
    if meta.st_uid != 0 || meta.st_mode & 0o077 != 0 {
        return Err(io::Error::other("owner host directory must be private"));
    }
    Ok(dir)
}

/// Pin a canonical root-owned directory whose chain only root may modify.
pub(crate) fn root_owned_dir(path: &Path) -> io::Result<OwnedFd> {
    if path == Path::new("/") || path.canonicalize()? != path {
        return Err(io::Error::other("owner host directory must be canonical"));
    }
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(io::Error::other("owner host directory must be absolute"));
    }
    let mut dir = open("/", DIR_FLAGS, Mode::empty())?;
    for component in parts {
        let Component::Normal(name) = component else {
            return Err(io::Error::other("invalid owner host directory path"));
        };
        DirectoryStamp::read(&dir)?;
        dir = openat(&dir, name, DIR_FLAGS, Mode::empty())?;
    }
    let meta = rustix::fs::fstat(&dir)?;
    if meta.st_uid != 0 || meta.st_mode & 0o022 != 0 {
        return Err(io::Error::other(
            "owner host directory must be root-owned and non-writable by others",
        ));
    }
    Ok(dir)
}

#[cfg(test)]
#[test]
fn root_owned_cwd_can_be_readable_without_making_private_directories_public() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    if !rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let fixture = tempfile::tempdir_in("/root")?;
    let path = fixture.path();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    assert!(root_owned_dir(path).is_ok());
    assert!(root_private_dir(path).is_err());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o775))?;
    assert!(root_owned_dir(path).is_err());
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct DirectoryStamp {
    pub(crate) identity: (u64, u64),
    changed: (i64, i64),
}

impl DirectoryStamp {
    fn read(fd: &OwnedFd) -> io::Result<Self> {
        let stat = rustix::fs::fstat(fd)?;
        if stat.st_uid != 0 || stat.st_mode & 0o022 != 0 {
            return Err(io::Error::other(
                "terminal trusted file requires root-owned parent directories",
            ));
        }
        Ok(Self {
            identity: (stat.st_dev as u64, stat.st_ino as u64),
            changed: (stat.st_ctime as i64, stat.st_ctime_nsec as i64),
        })
    }
}

pub(crate) struct TrustedAncestors(Vec<(OwnedFd, DirectoryStamp)>);

impl TrustedAncestors {
    pub(crate) fn watch_publication(&self, leaf: &File) -> io::Result<PublicationWatch> {
        let watch = inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)?;
        let movement = inotify::WatchFlags::MOVE_SELF | inotify::WatchFlags::DELETE_SELF;
        for (dir, _) in &self.0 {
            inotify::add_watch(
                &watch,
                format!("/proc/self/fd/{}", dir.as_raw_fd()),
                movement | inotify::WatchFlags::ONLYDIR,
            )?;
        }
        inotify::add_watch(
            &watch,
            format!("/proc/self/fd/{}", leaf.as_raw_fd()),
            movement | inotify::WatchFlags::MODIFY | inotify::WatchFlags::ATTRIB,
        )?;
        Ok(PublicationWatch(watch))
    }

    pub(crate) fn verify(self) -> io::Result<Vec<DirectoryStamp>> {
        self.0
            .into_iter()
            .map(|(fd, stamp)| {
                if DirectoryStamp::read(&fd)? == stamp {
                    Ok(stamp)
                } else {
                    Err(io::Error::other(
                        "terminal trusted path changed while reading",
                    ))
                }
            })
            .collect()
    }
}

pub(crate) struct PublicationWatch(OwnedFd);

impl PublicationWatch {
    /// A rename away and back can leave identical ctime on fast filesystems.
    /// The kernel event also fences timestamp collisions and queue overflow.
    pub(crate) fn unchanged(&self) -> bool {
        let mut buffer = [MaybeUninit::uninit(); 512];
        matches!(
            inotify::Reader::new(&self.0, &mut buffer).next(),
            Err(rustix::io::Errno::AGAIN)
        )
    }
}

pub(crate) fn root_file_with_chain(path: &Path) -> io::Result<(File, TrustedAncestors)> {
    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(io::Error::other(
            "terminal trusted file must have an absolute path",
        ));
    }
    let base = READ_FLAGS;
    let mut dir = open("/", DIR_FLAGS, Mode::empty())?;
    let mut ancestors = Vec::new();
    while let Some(Component::Normal(part)) = parts.next() {
        let stamp = DirectoryStamp::read(&dir)?;
        if parts.peek().is_none() {
            let file = File::from(openat(&dir, part, base, Mode::empty())?);
            let meta = file.metadata()?;
            if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
                return Err(io::Error::other(
                    "terminal trusted file must be root-owned and non-writable",
                ));
            }
            ancestors.push((dir, stamp));
            return Ok((file, TrustedAncestors(ancestors)));
        }
        let next = openat(&dir, part, DIR_FLAGS, Mode::empty())?;
        ancestors.push((dir, stamp));
        dir = next;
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

#[cfg(test)]
#[test]
fn journal_custody_stays_on_the_locked_directory_across_path_replacement() -> io::Result<()> {
    let fixtures = tempfile::tempdir()?;
    let state_path = fixtures.path().join("state");
    let retired = fixtures.path().join("retired");
    rustix::fs::mkdir(&state_path, Mode::RWXU)?;
    let identity = TerminalDirectoryIdentity::from_fd(File::open(&state_path)?)?;
    let state = State::open(state_path.clone(), identity)?;
    let id = "0123456789abcdef0123456789abcdef";
    state.put(id, &1u32)?;
    assert!(State::open(state_path.clone(), identity).is_err());
    std::fs::rename(&state_path, &retired)?;
    rustix::fs::mkdir(&state_path, Mode::RWXU)?;
    assert!(state.check_path().is_err());
    assert!(State::open(state_path.clone(), identity).is_err());
    assert_eq!(state.get::<u32>(id)?, Some(1));
    state.put(id, &2u32)?;
    assert_eq!(state.recover::<u32>()?, [(id.into(), 2)]);
    assert_eq!(std::fs::read(retired.join(record_name(id)?))?, b"2");
    assert!(std::fs::read_dir(&state_path)?.next().is_none());
    std::fs::remove_dir(&state_path)?;
    std::fs::rename(&retired, &state_path)?;
    assert!(state.check_path().is_err());
    drop(state);
    let restored = State::open(state_path, identity)?;
    assert_eq!(restored.get::<u32>(id)?, Some(2));
    restored.remove(id)?;
    assert!(!restored.contains(id)?);
    Ok(())
}
