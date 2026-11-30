//! Leases pin the exact cgroup directory and use cgroup.kill directly.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harw_job_core::EnforcementState;
use harw_job_linux::cgroup::{CgroupBackend as _, CgroupSpec, CgroupV2Fs};
use harw_job_linux::{CpuQuota, JobResources};
use rustix::fs::{AtFlags, Mode, OFlags, fstat, openat, unlinkat};
use serde::{Deserialize, Serialize};

use crate::local::LauncherIdentity;
use crate::state::{self, State};

pub(super) struct Cgroups {
    root: OwnedFd,
    backend: CgroupV2Fs,
    boot: String,
    state: State,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnedRecord {
    boot: String,
    inode: Option<u64>,
}

impl Cgroups {
    pub(super) fn open(root: &Path, state_dir: PathBuf) -> io::Result<Self> {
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
        let fd = rustix::fs::open(root, directory_flags(), Mode::empty())?;
        let backend = CgroupV2Fs::open(root).map_err(other)?;
        let this = Self {
            root: fd,
            backend,
            boot,
            state,
        };
        this.recover()?;
        Ok(this)
    }

    pub(super) fn authority(&self) -> io::Result<LauncherIdentity> {
        let group = fstat(&self.root)?;
        let (state_device, state_inode) = self.state.directory_ids()?;
        let mut authority = [0; 32];
        for (out, id) in authority.chunks_exact_mut(8).zip([
            group.st_dev as u64,
            group.st_ino as u64,
            state_device,
            state_inode,
        ]) {
            out.copy_from_slice(&id.to_be_bytes());
        }
        Ok(authority)
    }

    pub(super) fn state_dir(&self) -> &Path {
        self.state.root()
    }
    pub(super) fn root(&self) -> &Path {
        self.backend.root_path()
    }

    fn recover(&self) -> io::Result<()> {
        for (id, record) in self.state.recover::<OwnedRecord>()? {
            if record.boot != self.boot {
                self.state.remove(&id)?;
                continue;
            }
            let name = group_name(&id);
            let dir = match openat(&self.root, name.as_str(), directory_flags(), Mode::empty()) {
                Ok(dir) => dir,
                Err(rustix::io::Errno::NOENT) => {
                    self.state.remove(&id)?;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let actual = fstat(&dir)?.st_ino;
            match record.inode {
                Some(expected) if expected == actual => kill(&dir)?,
                // A crash before completing the record cannot have started any child.
                None if !populated(&dir)? => {}
                _ => {
                    return Err(io::Error::other(
                        "refused to act on a different recovered terminal cgroup",
                    ));
                }
            }
            self.remove(&id, &dir)?;
        }
        Ok(())
    }

    pub(super) fn create(&self, id: &str) -> io::Result<OwnedCgroup<'_>> {
        let name = group_name(id);
        self.state.put(
            id,
            &OwnedRecord {
                boot: self.boot.clone(),
                inode: None,
            },
        )?;
        let resources = JobResources {
            memory_max: Some(512 * 1024 * 1024),
            cpu_max: Some(CpuQuota::cpus(1)),
            pids_max: Some(64),
            ..JobResources::default()
        };
        let handle = self
            .backend
            .create(&CgroupSpec {
                name: name.clone(),
                resources,
            })
            .map_err(other)?;
        let dir = openat(&self.root, name.as_str(), directory_flags(), Mode::empty())?;
        let inode = fstat(&dir)?.st_ino;
        if self.backend.kernel_id(&handle).map_err(other)? != inode {
            return Err(io::Error::other(
                "terminal cgroup identity changed during launch",
            ));
        }
        let owned = OwnedCgroup {
            parent: self,
            id: id.into(),
            name,
            dir,
            inode,
            cleaned: false,
        };
        // Probe the exact kernel mechanism before any shell can run.
        kill(&owned.dir)?;
        if handle.limits_enforcement() != Some(EnforcementState::Enforced) {
            return Err(io::Error::other("terminal cgroup limits unavailable"));
        }
        self.state.put(
            id,
            &OwnedRecord {
                boot: self.boot.clone(),
                inode: Some(inode),
            },
        )?;
        Ok(owned)
    }

    fn remove(&self, id: &str, dir: &OwnedFd) -> io::Result<()> {
        let name = group_name(id);
        let current = openat(&self.root, name.as_str(), directory_flags(), Mode::empty())?;
        if fstat(&current)?.st_ino != fstat(dir)?.st_ino {
            return Err(io::Error::other(
                "refused to remove a different terminal cgroup",
            ));
        }
        unlinkat(&self.root, name.as_str(), AtFlags::REMOVEDIR)?;
        self.state.remove(id)
    }

    pub(super) fn cleaned(&self, id: &str) -> bool {
        // The only authority for completion is the absence of both the owned
        // directory and its durable journal record in this exact launcher.
        matches!(
            openat(
                &self.root,
                group_name(id).as_str(),
                directory_flags(),
                Mode::empty()
            ),
            Err(rustix::io::Errno::NOENT)
        ) && self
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
    pub(super) inode: u64,
    dir: OwnedFd,
    cleaned: bool,
}

impl OwnedCgroup<'_> {
    pub(super) fn cleanup(&mut self) -> io::Result<()> {
        if !self.cleaned {
            kill(&self.dir)?;
            self.parent.remove(&self.id, &self.dir)?;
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

fn group_name(id: &str) -> String {
    format!("terminal-{id}")
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn kill(dir: &OwnedFd) -> io::Result<()> {
    let fd = openat(
        dir,
        "cgroup.kill",
        OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    File::from(fd).write_all(b"1")?;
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
    let fd = openat(
        dir,
        "cgroup.events",
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let mut contents = String::new();
    File::from(fd).take(4096).read_to_string(&mut contents)?;
    match contents.lines().find(|line| line.starts_with("populated ")) {
        Some("populated 0") => Ok(false),
        Some("populated 1") => Ok(true),
        _ => Err(io::Error::other("terminal cgroup population unavailable")),
    }
}

fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}
