//! Journal and clean the exact cgroup and private workspace of each lease.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harw_job_exec::{
    TERMINAL_CGROUP_LIMITS, TerminalCgroup, TerminalDirectoryIdentity as Identity,
};
use harw_job_linux::cgroup::CgroupV2Fs;
use rustix::fs::{AtFlags, Mode, OFlags, mkdirat, open, openat, unlinkat};
use serde::{Deserialize, Serialize};

use crate::local::LauncherIdentity;
use crate::state::{self, State};

pub(super) struct Cgroups {
    root: OwnedFd,
    workspace_root: OwnedFd,
    workspace_path: PathBuf,
    backend: CgroupV2Fs,
    boot: String,
    state: State,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnedRecord {
    boot: String,
    root: Identity,
    leaf: Option<Identity>,
    leaf_empty: bool,
    workspace_root: Identity,
    workspace: Option<Identity>,
    workspace_cleanup: bool,
}

impl Cgroups {
    pub(super) fn open(root: &Path, work: &Path, state_dir: PathBuf) -> io::Result<Self> {
        let canonical = root.canonicalize()?;
        if canonical != root
            || !root.starts_with("/sys/fs/cgroup")
            || root == Path::new("/sys/fs/cgroup")
        {
            return Err(io::Error::other(
                "terminal requires a dedicated delegated cgroup subtree",
            ));
        }
        let state = State::open(state_dir)?;
        let boot = state::boot_id()?;
        let backend = CgroupV2Fs::open(root).map_err(other)?;
        let root = backend.duplicate_root_fd()?;
        let workspace_root = open(work, directory_flags(), Mode::empty())?;
        let this = Self {
            root,
            workspace_root,
            workspace_path: work.into(),
            backend,
            boot,
            state,
        };
        this.recover()?;
        Ok(this)
    }

    pub(super) fn authority(&self) -> io::Result<LauncherIdentity> {
        let root = Identity::from_fd(&self.root)?;
        let work = Identity::from_fd(&self.workspace_root)?;
        let (state_device, state_inode) = self.state.directory_ids()?;
        let mut identity = blake3::Hasher::new_derive_key("harw terminal launcher custody v2");
        for number in [
            root.device,
            root.inode,
            work.device,
            work.inode,
            state_device,
            state_inode,
        ] {
            identity.update(&number.to_be_bytes());
        }
        Ok(*identity.finalize().as_bytes())
    }

    pub(super) fn state_dir(&self) -> &Path {
        self.state.root()
    }
    pub(super) fn root(&self) -> &Path {
        self.backend.root_path()
    }

    fn recover(&self) -> io::Result<()> {
        for (id, mut record) in self.state.recover::<OwnedRecord>()? {
            self.cleanup_record(&id, &mut record)?;
        }
        Ok(())
    }

    fn cleanup_record(&self, id: &str, record: &mut OwnedRecord) -> io::Result<()> {
        let same_boot = record.boot == self.boot;
        if same_boot && record.root != Identity::from_fd(&self.root)? {
            return Err(io::Error::other("terminal recovery delegated root changed"));
        }
        if record.workspace_root != Identity::from_fd(&self.workspace_root)? {
            return Err(io::Error::other("terminal recovery workspace root changed"));
        }
        let name = group_name(id);
        // Validate both objects before mutating either, and preserve the record
        // on a pending-create or replacement mismatch.
        let group = if same_boot {
            open_owned(&self.root, &name, record.leaf)?
        } else {
            None
        };
        let work = open_owned(&self.workspace_root, &name, record.workspace)?;
        if (same_boot && group.is_none() && record.leaf.is_some() && !record.leaf_empty)
            || (work.is_none() && record.workspace.is_some() && !record.workspace_cleanup)
        {
            return Err(io::Error::other(
                "recorded terminal custody disappeared before verified cleanup",
            ));
        }
        if let Some(group) = group {
            kill(&group)?;
            check_named(&self.root, &name, &group)?;
            record.leaf_empty = true;
            self.state.put(id, record)?;
            unlinkat(&self.root, name.as_str(), AtFlags::REMOVEDIR)?;
        }
        if let Some(work) = work {
            check_named(&self.workspace_root, &name, &work)?;
            record.workspace_cleanup = true;
            self.state.put(id, record)?;
            let root =
                cap_std::fs::Dir::from_std_file(File::from(self.workspace_root.try_clone()?));
            root.remove_dir_all(&name)?;
        }
        self.state.remove(id)
    }

    pub(super) fn create(&self, id: &str) -> io::Result<OwnedCgroup<'_>> {
        let name = group_name(id);
        let mut record = OwnedRecord {
            boot: self.boot.clone(),
            root: Identity::from_fd(&self.root)?,
            leaf: None,
            leaf_empty: false,
            workspace_root: Identity::from_fd(&self.workspace_root)?,
            workspace: None,
            workspace_cleanup: false,
        };
        self.state.put(id, &record)?;
        let mode = Mode::RUSR | Mode::WUSR | Mode::XUSR;
        mkdirat(&self.root, name.as_str(), mode)?;
        let group = openat(&self.root, name.as_str(), directory_flags(), Mode::empty())?;
        if populated(&group)? {
            return Err(io::Error::other("new terminal cgroup is populated"));
        }
        let leaf = Identity::from_fd(&group)?;
        record.leaf = Some(leaf);
        self.state.put(id, &record)?;
        mkdirat(&self.workspace_root, name.as_str(), mode)?;
        let work = openat(
            &self.workspace_root,
            name.as_str(),
            directory_flags(),
            Mode::empty(),
        )?;
        record.workspace = Some(Identity::from_fd(&work)?);
        self.state.put(id, &record)?;
        let placement = TerminalCgroup {
            root: record.root,
            leaf,
            proc_path: Path::new(self.backend.root_proc_path()).join(&name),
        };
        let owned = OwnedCgroup {
            parent: self,
            id: id.into(),
            name,
            group,
            work,
            record,
            placement,
            cleaned: false,
        };
        open_control(&owned.group, "cgroup.kill", OFlags::WRONLY)?;
        for (name, value) in TERMINAL_CGROUP_LIMITS {
            File::from(open_control(&owned.group, name, OFlags::WRONLY)?)
                .write_all(value.as_bytes())?;
        }
        Ok(owned)
    }

    pub(super) fn cleaned(&self, id: &str) -> bool {
        let name = group_name(id);
        [&self.root, &self.workspace_root].iter().all(|root| {
            matches!(
                openat(*root, name.as_str(), directory_flags(), Mode::empty()),
                Err(rustix::io::Errno::NOENT)
            )
        }) && self
            .state
            .root()
            .join(format!("{id}.json"))
            .try_exists()
            .is_ok_and(|exists| !exists)
    }
}

pub(super) struct OwnedCgroup<'a> {
    parent: &'a Cgroups,
    id: String,
    pub(super) name: String,
    group: OwnedFd,
    work: OwnedFd,
    record: OwnedRecord,
    pub(super) placement: TerminalCgroup,
    cleaned: bool,
}

impl OwnedCgroup<'_> {
    pub(super) fn workspace(&self) -> io::Result<PathBuf> {
        check_named(&self.parent.workspace_root, &self.name, &self.work)?;
        Ok(self.parent.workspace_path.join(&self.name))
    }

    pub(super) fn workspace_identity(&self) -> io::Result<Identity> {
        Identity::from_fd(&self.work)
    }

    pub(super) fn cleanup(&mut self) -> io::Result<()> {
        if !self.cleaned {
            // Live cleanup kills through the original descriptor even if a
            // trusted host administrator moved the named leaf meanwhile.
            kill(&self.group)?;
            self.record.leaf_empty = true;
            self.parent.state.put(&self.id, &self.record)?;
            self.parent.cleanup_record(&self.id, &mut self.record)?;
            self.cleaned = true;
        }
        Ok(())
    }
}

impl Drop for OwnedCgroup<'_> {
    fn drop(&mut self) {
        if !self.cleaned && self.cleanup().is_err() {
            tracing::error!(
                terminal_id = self.id,
                "terminal cgroup cleanup pending recovery"
            );
        }
    }
}

fn open_owned(
    base: &OwnedFd,
    name: &str,
    expected: Option<Identity>,
) -> io::Result<Option<OwnedFd>> {
    match openat(base, name, directory_flags(), Mode::empty()) {
        Ok(dir) if Some(Identity::from_fd(&dir)?) == expected => Ok(Some(dir)),
        Ok(_) => Err(io::Error::other(
            "refused to act on a different recovered terminal directory",
        )),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn check_named(root: &OwnedFd, name: &str, dir: &OwnedFd) -> io::Result<()> {
    if open_owned(root, name, Some(Identity::from_fd(dir)?))?.is_none() {
        return Err(io::Error::other("owned terminal directory moved"));
    }
    Ok(())
}

fn group_name(id: &str) -> String {
    format!("terminal-{id}")
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn open_control(dir: &OwnedFd, name: &str, flags: OFlags) -> io::Result<OwnedFd> {
    Ok(openat(
        dir,
        name,
        flags | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?)
}

fn kill(dir: &OwnedFd) -> io::Result<()> {
    File::from(open_control(dir, "cgroup.kill", OFlags::WRONLY)?).write_all(b"1")?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while populated(dir)? {
        if Instant::now() >= deadline {
            return Err(io::Error::other("terminal cgroup remains populated"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn populated(dir: &OwnedFd) -> io::Result<bool> {
    let mut contents = String::new();
    File::from(open_control(dir, "cgroup.events", OFlags::RDONLY)?)
        .take(4096)
        .read_to_string(&mut contents)?;
    match contents.lines().find(|line| line.starts_with("populated ")) {
        Some("populated 0") => Ok(false),
        Some("populated 1") => Ok(true),
        _ => Err(io::Error::other("terminal cgroup population unavailable")),
    }
}

fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_creation_and_replacement_are_unproven_custody() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let child = dir.path().join("lease");
        let root = open(dir.path(), directory_flags(), Mode::empty())?;
        assert!(open_owned(&root, "lease", None)?.is_none());
        std::fs::create_dir(&child)?;
        assert!(open_owned(&root, "lease", None).is_err());
        let identity = Identity::from_fd(File::open(&child)?)?;
        assert!(open_owned(&root, "lease", Some(identity))?.is_some());
        std::fs::rename(&child, dir.path().join("old"))?;
        std::fs::create_dir(&child)?;
        assert!(open_owned(&root, "lease", Some(identity)).is_err());
        assert!(child.is_dir());
        Ok(())
    }
}
