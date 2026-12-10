//! Empty a lease workspace after its cgroup has stopped and its child was reaped.

use std::ffi::CString;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd as _, OwnedFd};

use harw_job_exec::TerminalDirectoryIdentity as Identity;
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, PROC_SUPER_MAGIC, RawDir, ResolveFlags, SeekFrom, chmodat,
    fstat, fstatfs, fsync, open, openat, openat2, seek, statat, unlinkat,
};

use super::cgroup::directory_flags;

struct Parent {
    identity: Identity,
    child_name: CString,
    next_entry: u64,
}

/// Traverse postorder using a constant number of descriptors. The stack
/// records how to return to a parent, and every ascent checks its identity
/// before reading or mutating it. Only names inside the workspace are removed.
pub(super) fn empty(root: &OwnedFd) -> io::Result<()> {
    let mut current = open_for_reading(root)?;
    let mut parents = Vec::new();
    let mut resume = 0;
    loop {
        if let Some((child_name, next_entry)) = drain_level(&current, resume)? {
            let child = open_child(&current, &child_name)?;
            let info = fstat(&child)?;
            if info.st_uid != rustix::process::geteuid().as_raw() {
                return Err(io::Error::other(
                    "terminal workspace directory owner changed",
                ));
            }
            if info.st_mode & 0o700 != 0o700 {
                restore_owner_access(&child)?;
            }
            parents.push(Parent {
                identity: Identity::from_fd(&current)?,
                child_name,
                next_entry,
            });
            current = open_for_reading(&child)?;
            resume = 0;
            continue;
        }
        // Some directory formats may change seek cookies after unlink.
        if resume != 0 {
            resume = 0;
            continue;
        }
        let Some(parent) = parents.pop() else {
            fsync(root)?;
            return verify_empty(root);
        };
        let upwards = openat(&current, "..", path_flags(), Mode::empty())?;
        if Identity::from_fd(&upwards)? != parent.identity {
            return Err(io::Error::other("terminal workspace parent moved"));
        }
        let linked_child = open_child(&upwards, &parent.child_name)?;
        if Identity::from_fd(&linked_child)? != Identity::from_fd(&current)? {
            return Err(io::Error::other("terminal workspace child changed"));
        }
        unlinkat(&upwards, &parent.child_name, AtFlags::REMOVEDIR)?;
        current = open_for_reading(&upwards)?;
        resume = parent.next_entry;
    }
}

fn drain_level(dir: &OwnedFd, resume: u64) -> io::Result<Option<(CString, u64)>> {
    seek(dir, SeekFrom::Start(resume))?;
    let mut buffer = [MaybeUninit::uninit(); 4096];
    let mut entries = RawDir::new(dir, &mut buffer);
    while let Some(entry) = entries.next() {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let mut file_type = entry.file_type();
        if file_type == FileType::Unknown {
            let info = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            file_type = FileType::from_raw_mode(info.st_mode);
        }
        if file_type == FileType::Directory {
            return Ok(Some((name.to_owned(), entry.next_entry_cookie())));
        }
        unlinkat(dir, name, AtFlags::empty())?;
    }
    Ok(None)
}

pub(super) fn verify_empty(root: &OwnedFd) -> io::Result<()> {
    let dir = open_for_reading(root)?;
    let mut buffer = [MaybeUninit::uninit(); 4096];
    let mut entries = RawDir::new(&dir, &mut buffer);
    while let Some(entry) = entries.next() {
        if !matches!(entry?.file_name().to_bytes(), b"." | b"..") {
            return Err(io::Error::other("terminal workspace is not empty"));
        }
    }
    Ok(())
}

fn restore_owner_access(child: &OwnedFd) -> io::Result<()> {
    // The pinned rustix chmodat cannot use AT_EMPTY_PATH. Follow only the
    // kernel's procfs alias of the still-owned O_PATH descriptor.
    let proc_fds = open("/proc/self/fd", path_flags(), Mode::empty())?;
    if fstatfs(&proc_fds)?.f_type != PROC_SUPER_MAGIC {
        return Err(io::Error::other(
            "terminal workspace needs the process procfs",
        ));
    }
    let alias = child.as_raw_fd().to_string();
    let target = statat(&proc_fds, &alias, AtFlags::empty())?;
    let original = Identity::from_fd(child)?;
    if (target.st_dev as u64, target.st_ino as u64) != (original.device, original.inode) {
        return Err(io::Error::other(
            "terminal workspace descriptor alias changed",
        ));
    }
    Ok(chmodat(&proc_fds, alias, Mode::RWXU, AtFlags::empty())?)
}

fn open_for_reading(directory: &OwnedFd) -> io::Result<OwnedFd> {
    Ok(openat(directory, ".", directory_flags(), Mode::empty())?)
}

fn open_child(parent: &OwnedFd, name: &CString) -> io::Result<OwnedFd> {
    Ok(openat2(
        parent,
        name,
        path_flags(),
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS,
    )?)
}

fn path_flags() -> OFlags {
    OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{mkdirat, open};
    use rustix::process::{Resource, getrlimit};

    #[test]
    #[ignore = "requires an unprivileged process with RLIMIT_NOFILE at most 32"]
    fn deep_tree_cleanup_uses_constant_descriptors() -> io::Result<()> {
        assert_ne!(rustix::process::geteuid().as_raw(), 0);
        assert!(
            getrlimit(Resource::Nofile)
                .current
                .is_some_and(|max| max <= 32)
        );
        let fixture = tempfile::tempdir()?;
        let root = open(fixture.path(), directory_flags(), Mode::empty())?;
        let mut current = open_for_reading(&root)?;
        for _ in 0..192 {
            mkdirat(&current, "deep", Mode::RWXU)?;
            mkdirat(&current, "sibling", Mode::RWXU)?;
            current = openat(&current, "deep", directory_flags(), Mode::empty())?;
        }
        let _file = openat(
            &current,
            "private",
            OFlags::CREATE | OFlags::WRONLY | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        drop(current);
        empty(&root)?;
        verify_empty(&root)?;
        Ok(())
    }
}
