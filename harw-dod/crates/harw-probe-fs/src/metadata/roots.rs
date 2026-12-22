//! One direct level per explicitly selected directory. No traversal of
//! entries, recursive watches, home discovery or implicit watch roots.
//! Only directory O_PATH handles survive registration. A path change
//! invalidates coverage, never redirecting a watch to the replacement.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{
    self, AtFlags, CWD, FileType, Mode, OFlags, PROC_SUPER_MAGIC,
    inotify::{self, WatchFlags},
};

const MAX_ROOTS: usize = 32;
const DIRECTORY: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid filesystem watch roots",
    )
}

fn stale() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "filesystem watch identity lost")
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Identity {
    device: u64,
    inode: u64,
}

fn directory(stat: fs::Stat) -> io::Result<Identity> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory || stat.st_nlink == 0 {
        return Err(stale());
    }
    Ok(Identity {
        device: stat.st_dev,
        inode: stat.st_ino,
    })
}

// Use the same restricted openat flags both before and after confinement.
// Check the original spelling before Path::components normalizes aliases.
fn resolve(path: &Path) -> io::Result<(OwnedFd, Vec<Identity>)> {
    if !path
        .to_str()
        .is_some_and(harw_dod_config::is_valid_probe_fs_root)
    {
        return Err(invalid());
    }
    let mut fd = fs::openat(CWD, "/", DIRECTORY, Mode::empty())?;
    let mut lineage = vec![directory(fs::fstat(&fd)?)?];
    for component in path.components().skip(1) {
        let Component::Normal(name) = component else {
            return Err(invalid());
        };
        fd = fs::openat(&fd, name, DIRECTORY, Mode::empty())?;
        lineage.push(directory(fs::fstat(&fd)?)?);
    }
    Ok((fd, lineage))
}

struct Root {
    path: PathBuf,
    pin: OwnedFd,
    lineage: Vec<Identity>,
}

impl Root {
    fn check(&self) -> io::Result<()> {
        // A directory ctime changes on legitimate child operations. Check
        // physical identity at every component and retain the terminal
        // descriptor to prevent reuse of its inode throughout the watch.
        let (_, current) = resolve(&self.path)?;
        let pinned = directory(fs::fstat(&self.pin)?)?;
        if current != self.lineage || current.last() != Some(&pinned) {
            return Err(stale());
        }
        Ok(())
    }

    // inotify accepts a pathname only. Follow exclusively the kernel's own
    // descriptor link after verifying procfs and the pinned directory behind
    // it. The operator path is never supplied to inotify_add_watch.
    fn descriptor_path(&self) -> io::Result<String> {
        let proc = fs::openat(CWD, "/proc", DIRECTORY, Mode::empty())?;
        if fs::fstatfs(&proc)?.f_type != PROC_SUPER_MAGIC {
            return Err(stale());
        }
        let table = fs::openat(&proc, "self/fd", DIRECTORY, Mode::empty())?;
        if fs::fstatfs(&table)?.f_type != PROC_SUPER_MAGIC {
            return Err(stale());
        }
        let number = self.pin.as_raw_fd().to_string();
        let link = fs::statat(&table, number.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(link.st_mode) != FileType::Symlink
            || link.st_dev != fs::fstat(&table)?.st_dev
            || directory(fs::statat(&table, number.as_str(), AtFlags::empty())?)?
                != directory(fs::fstat(&self.pin)?)?
        {
            return Err(stale());
        }
        Ok(format!("/proc/self/fd/{number}"))
    }
}

pub(super) struct Roots {
    watches: BTreeMap<i32, Root>,
}

impl Roots {
    /// Called once before confinement. The caller owns the inotify instance
    /// and drops it on failure, including when a partial setup queued events.
    pub(super) fn attach(fd: &OwnedFd, paths: &[PathBuf]) -> io::Result<Self> {
        if !(1..=MAX_ROOTS).contains(&paths.len()) {
            return Err(invalid());
        }
        let mut selected = Vec::with_capacity(paths.len());
        let mut identities = BTreeSet::new();
        for path in paths {
            let (pin, lineage) = resolve(path)?;
            if !identities.insert(*lineage.last().ok_or_else(invalid)?) {
                return Err(invalid());
            }
            selected.push(Root {
                path: path.clone(),
                pin,
                lineage,
            });
        }
        let mut roots = Self {
            watches: BTreeMap::new(),
        };
        let result = selected.into_iter().try_for_each(|root| {
            root.check()?;
            let link = root.descriptor_path()?;
            let watch = inotify::add_watch(
                fd,
                link.as_str(),
                WatchFlags::ONLYDIR
                    | WatchFlags::MASK_CREATE
                    | WatchFlags::CLOSE_WRITE
                    | WatchFlags::DELETE_SELF
                    | WatchFlags::MOVE_SELF,
            )?;
            let Entry::Vacant(slot) = roots.watches.entry(watch) else {
                return Err(stale());
            };
            let attached = slot.insert(root);
            attached.descriptor_path()?;
            attached.check()
        });
        if result.is_err() || !roots.current() {
            for &watch in roots.watches.keys() {
                let _ = inotify::remove_watch(fd, watch);
            }
            result?;
            return Err(stale());
        }
        Ok(roots)
    }

    pub(super) fn lookup(&self, watch: i32) -> io::Result<&Path> {
        let root = self.watches.get(&watch).ok_or_else(stale)?;
        root.check()?;
        Ok(&root.path)
    }

    pub(super) fn current(&self) -> bool {
        !self.watches.is_empty() && self.watches.values().all(|root| root.check().is_ok())
    }
}

#[cfg(test)]
mod tests;
