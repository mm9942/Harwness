//! cgroup v2 job boundary (Job-Runtime-Doc §2.2, §3.6, Phase 4).
//!
//! # Why in-house instead of libcgroups
//! The Job-Runtime-Doc names Youki's `libcgroups` as the first candidate.
//! This crate implements the small subset it needs directly over cgroupfs
//! interface files instead: no MSRV risk from a large dependency tree, no
//! optional BPF/C surface, and the whole backend is ~one module of safe
//! Rust. The project-owned [`CgroupBackend`] trait keeps a `libcgroups` (or
//! fake) backend possible later without API changes.
//!
//! # Authority
//! [`CgroupV2Fs`] is rooted at one *delegated* directory, held as a
//! `cap_std` directory handle. Every operation resolves only single-component
//! child names beneath it; there is no way to reach another part of the
//! cgroup tree through the API. Limits are written from typed values only
//! ([`JobResources`]).
//!
//! # Delegation requirements
//! The root must be on a `cgroup2` mount, writable by this process, and
//! should contain no processes of its own (the "no internal processes"
//! rule): otherwise controllers cannot be enabled in `cgroup.subtree_control`
//! and limits for those controllers are reported as not enforced instead of
//! being silently dropped.

use std::collections::BTreeSet;
use std::io::{self, Write as _};
use std::os::fd::AsFd as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cap_std::fs::{Dir, OpenOptions};
use harw_job_core::EnforcementState;

use crate::error::{CgroupError, CgroupUnavailableReason};
use crate::process::LinuxProcess;
use crate::resources::{CgroupController, JobResources};

/// `CGROUP2_SUPER_MAGIC` from `linux/magic.h`.
const CGROUP2_SUPER_MAGIC: i128 = 0x6367_7270;

/// The kernel interface behind [`CgroupBackend::is_frozen`]: the `frozen`
/// key of `cgroup.events` (Linux 5.2+).
const FROZEN_EVENT: &str = "cgroup.events frozen";

/// The kernel interface behind [`CgroupBackend::freeze`],
/// [`CgroupBackend::thaw`] and [`CgroupBackend::freeze_requested`]
/// (Linux 5.2+).
const FREEZE_FILE: &str = "cgroup.freeze";

/// The kernel interface behind [`CgroupBackend::kernel_id`]: on cgroup v2
/// the id of a cgroup is the inode number of its directory.
const CGROUP_ID: &str = "cgroup id (directory inode)";

/// Bound for the kernel to report `frozen 1` in the fallback kill. Short,
/// because [`CgroupBackend::kill`] blocks its caller, async ones included.
const FREEZE_TIMEOUT: Duration = Duration::from_millis(500);

/// What to create for one job attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupSpec {
    /// Child name beneath the delegated root: one path component of
    /// `[A-Za-z0-9_.-]`, not starting with `.`, at most 200 bytes. Include
    /// the attempt id so recovery can find it again.
    pub name: String,
    /// Limits to write after creation.
    pub resources: JobResources,
}

/// A job cgroup created (or reopened) by a [`CgroupBackend`].
///
/// Plain data: the backend re-resolves `name` beneath its own root for
/// every operation, so a handle grants nothing outside that root. Not
/// `Clone`: [`CgroupBackend::remove`] consumes it.
#[derive(Debug, PartialEq, Eq)]
pub struct CgroupHandle {
    name: String,
    proc_path: String,
    limits: Option<EnforcementState>,
}

impl CgroupHandle {
    /// Constructor for backend implementations (including test fakes).
    #[must_use]
    pub fn new(name: String, proc_path: String, limits: Option<EnforcementState>) -> Self {
        Self {
            name,
            proc_path,
            limits,
        }
    }

    /// Child name beneath the delegated root.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Path as it appears in `/proc/<pid>/cgroup` (`0::<path>`); persist it
    /// as [`crate::recovery::LinuxRecoveryIdentity::cgroup_path`].
    #[must_use]
    pub fn proc_path(&self) -> &str {
        &self.proc_path
    }

    /// Whether the requested limits were all written. `None` for a handle
    /// reopened during recovery (limits unknown).
    #[must_use]
    pub fn limits_enforcement(&self) -> Option<EnforcementState> {
        self.limits
    }
}

/// Point-in-time accounting of a job cgroup. `None` when the controller is
/// not enabled for the cgroup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CgroupStats {
    /// `memory.current` in bytes.
    pub memory_current: Option<u64>,
    /// `pids.current`.
    pub pids_current: Option<u64>,
    /// `cpu.stat` `usage_usec`.
    pub cpu_usage_usec: Option<u64>,
    /// `cgroup.events` `populated`.
    pub populated: Option<bool>,
}

/// Project-owned cgroup backend contract (Job-Runtime-Doc §3.6).
pub trait CgroupBackend: Send + Sync {
    /// Creates the job cgroup and writes its limits.
    ///
    /// # Errors
    /// [`CgroupError::InvalidName`], [`CgroupError::InvalidLimit`],
    /// [`CgroupError::AlreadyExists`], permission and I/O errors.
    fn create(&self, spec: &CgroupSpec) -> Result<CgroupHandle, CgroupError>;

    /// Reopens an existing job cgroup by name (recovery).
    ///
    /// # Errors
    /// [`CgroupError::NotFound`], [`CgroupError::InvalidName`].
    fn reopen(&self, name: &str) -> Result<CgroupHandle, CgroupError>;

    /// Moves `process` into the cgroup (`cgroup.procs`).
    ///
    /// # Errors
    /// Permission and I/O errors.
    fn attach(&self, group: &CgroupHandle, process: &LinuxProcess) -> Result<(), CgroupError>;

    /// Moves the *calling* process into the cgroup (writes `0`); used by a
    /// trampoline before `exec`.
    ///
    /// # Errors
    /// Permission and I/O errors.
    fn attach_self(&self, group: &CgroupHandle) -> Result<(), CgroupError>;

    /// Freezes all members (`cgroup.freeze` = 1).
    ///
    /// # Errors
    /// [`CgroupError::Unsupported`] before Linux 5.2.
    fn freeze(&self, group: &CgroupHandle) -> Result<(), CgroupError>;

    /// Thaws all members (`cgroup.freeze` = 0).
    ///
    /// # Errors
    /// [`CgroupError::Unsupported`] before Linux 5.2.
    fn thaw(&self, group: &CgroupHandle) -> Result<(), CgroupError>;

    /// Whether the kernel reports the cgroup as frozen (`cgroup.events`
    /// key `frozen`).
    ///
    /// # Description
    /// Freezing is asynchronous: after [`CgroupBackend::freeze`] this turns
    /// `true` once every member has stopped; after [`CgroupBackend::thaw`]
    /// it turns `false`. The provided implementation reports
    /// [`CgroupError::Unsupported`], so existing backends (and test fakes)
    /// need not implement it; [`CgroupV2Fs`] reads the kernel state.
    ///
    /// # Errors
    /// [`CgroupError::Unsupported`] for backends without this probe and for
    /// kernels before 5.2 (no `frozen` key), [`CgroupError::NotFound`] if
    /// the cgroup is gone.
    fn is_frozen(&self, _group: &CgroupHandle) -> Result<bool, CgroupError> {
        Err(CgroupError::Unsupported {
            feature: FROZEN_EVENT,
        })
    }

    /// Whether a freeze of this cgroup itself is requested (`cgroup.freeze`
    /// reads `1`), whoever wrote it.
    ///
    /// # Description
    /// Unlike [`CgroupBackend::is_frozen`] this is the requested state of
    /// this cgroup alone: it turns `true` with the write, before every
    /// member has stopped, and it does not show a freeze inherited from an
    /// ancestor. Callers that must not take over or lift a freeze someone
    /// else set check both. The provided implementation reports
    /// [`CgroupError::Unsupported`], so existing backends (and test fakes)
    /// need not implement it; [`CgroupV2Fs`] reads the file.
    ///
    /// # Errors
    /// [`CgroupError::Unsupported`] for backends without this probe and for
    /// kernels before 5.2 (no `cgroup.freeze`), [`CgroupError::NotFound`]
    /// if the cgroup is gone, [`CgroupError::Parse`] for content other than
    /// `0` or `1`.
    fn freeze_requested(&self, _group: &CgroupHandle) -> Result<bool, CgroupError> {
        Err(CgroupError::Unsupported {
            feature: FREEZE_FILE,
        })
    }

    /// The kernel id of the cgroup: on cgroup v2 the inode number of its
    /// directory, the id `bpf_get_current_cgroup_id()`, the DoD probes and
    /// the sentinel use. The Warden addresses cgroups by path; for a
    /// containment marker keyed by this id it derives it the same way
    /// (`st_ino` of `<cgroup root>/<cgroup>`).
    ///
    /// # Description
    /// Callers that coordinate with another owner of the same cgroup (e.g.
    /// a containment index keyed by kernel id) name the cgroup by this id,
    /// not by a path. The provided implementation reports
    /// [`CgroupError::Unsupported`], so existing backends (and test fakes)
    /// need not implement it, and callers that need the id fail closed;
    /// [`CgroupV2Fs`] reads it from the opened directory (`fstat`).
    ///
    /// # Errors
    /// [`CgroupError::Unsupported`] for backends without this probe,
    /// [`CgroupError::NotFound`] if the cgroup is gone,
    /// [`CgroupError::InvalidName`] for an unsafe name.
    fn kernel_id(&self, _group: &CgroupHandle) -> Result<u64, CgroupError> {
        Err(CgroupError::Unsupported { feature: CGROUP_ID })
    }

    /// SIGKILLs every member, descendants included (`cgroup.kill`, with a
    /// freeze + kill + thaw fallback before Linux 5.14).
    ///
    /// # Errors
    /// [`CgroupError::Unsupported`] if neither mechanism exists. The fallback
    /// also fails, without a signal, if the cgroup does not freeze in time.
    fn kill(&self, group: &CgroupHandle) -> Result<(), CgroupError>;

    /// Reads accounting counters.
    ///
    /// # Errors
    /// [`CgroupError::NotFound`] if the cgroup is gone.
    fn stats(&self, group: &CgroupHandle) -> Result<CgroupStats, CgroupError>;

    /// Removes the (empty) cgroup.
    ///
    /// # Errors
    /// [`CgroupError::Busy`] while members remain.
    fn remove(&self, group: CgroupHandle) -> Result<(), CgroupError>;
}

/// Validates a job cgroup name (single safe path component).
pub(crate) fn validate_name(name: &str) -> Result<(), CgroupError> {
    let valid = !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(CgroupError::InvalidName {
            name: name.to_owned(),
        })
    }
}

/// Parses a flat-keyed cgroup file (`key value` per line) for `key`.
pub(crate) fn parse_keyed(content: &str, key: &str) -> Option<u64> {
    content.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        (parts.next() == Some(key))
            .then(|| parts.next())
            .flatten()
            .and_then(|value| value.parse().ok())
    })
}

/// Reads the `frozen` key of a `cgroup.events` file.
///
/// # Errors
/// [`CgroupError::Unsupported`] when the key is missing (kernels before 5.2
/// have no cgroup v2 freezer).
pub(crate) fn parse_frozen(events: &str) -> Result<bool, CgroupError> {
    parse_keyed(events, "frozen")
        .map(|value| value != 0)
        .ok_or(CgroupError::Unsupported {
            feature: FROZEN_EVENT,
        })
}

/// Reads the content of a `cgroup.freeze` file (`0` or `1`).
///
/// # Errors
/// [`CgroupError::Parse`] for any other content.
pub(crate) fn parse_freeze_requested(content: &str) -> Result<bool, CgroupError> {
    match content.trim() {
        "0" => Ok(false),
        "1" => Ok(true),
        other => Err(CgroupError::Parse {
            file: FREEZE_FILE,
            content: other.chars().take(120).collect(),
        }),
    }
}

/// Parses a space-separated controller list (`cgroup.controllers`,
/// `cgroup.subtree_control`).
pub(crate) fn parse_controllers(content: &str) -> BTreeSet<CgroupController> {
    content
        .split_whitespace()
        .filter_map(|name| {
            CgroupController::ALL
                .into_iter()
                .find(|controller| controller.name() == name)
        })
        .collect()
}

/// Read-only view of a (candidate) delegated cgroup v2 root, as produced by
/// [`detect`]. Used by host capability probes (runtime admission) that must
/// not change the host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CgroupDetection {
    /// The root lies on a `cgroup2` mount.
    pub mounted_cgroup2: bool,
    /// The root directory, its `cgroup.procs` and its
    /// `cgroup.subtree_control` are writable by this process (the
    /// delegation precondition of [`CgroupV2Fs::open`]).
    pub delegated_writable: bool,
    /// Controllers listed in the root's `cgroup.controllers`, sorted.
    pub available_controllers: Vec<CgroupController>,
    /// Controllers currently enabled for children (`cgroup.subtree_control`),
    /// sorted. [`CgroupV2Fs::open`] would *try* to enable every available
    /// controller; `detect` only reports the current state.
    pub enabled_controllers: Vec<CgroupController>,
}

impl CgroupDetection {
    /// Whether [`CgroupV2Fs::open`] would accept this root (cgroup2 and
    /// writable).
    #[must_use]
    pub const fn is_delegated(&self) -> bool {
        self.mounted_cgroup2 && self.delegated_writable
    }
}

/// Probes `root` without changing anything: no `mkdir`, no write to
/// `cgroup.subtree_control` (unlike [`CgroupV2Fs::open`], which enables
/// controllers). Only `fstatfs`, `faccessat(W_OK)` and reads of
/// `cgroup.controllers` / `cgroup.subtree_control`.
///
/// A directory that is not on a `cgroup2` mount is not an error: it yields
/// a detection with `mounted_cgroup2 == false`.
///
/// # Errors
/// [`CgroupError::CgroupUnavailable`] with
/// [`CgroupUnavailableReason::RootMissing`] if `root` does not exist;
/// I/O errors if it cannot be opened or `fstatfs` fails.
pub fn detect(root: &Path) -> Result<CgroupDetection, CgroupError> {
    let (dir, _canonical) = open_root(root)?;
    if !is_cgroup2(&dir)? {
        return Ok(CgroupDetection::default());
    }
    let controllers = |file: &str| -> Vec<CgroupController> {
        dir.read_to_string(file)
            .map(|content| parse_controllers(&content).into_iter().collect())
            .unwrap_or_default()
    };
    Ok(CgroupDetection {
        mounted_cgroup2: true,
        delegated_writable: is_delegated_writable(&dir),
        available_controllers: controllers("cgroup.controllers"),
        enabled_controllers: controllers("cgroup.subtree_control"),
    })
}

/// [`detect`] for the cgroup this process runs in (the root
/// [`CgroupV2Fs::open_own_cgroup`] would use).
///
/// # Errors
/// [`CgroupError::CgroupUnavailable`] with
/// [`CgroupUnavailableReason::NotCgroup2`] if this process has no cgroup v2
/// membership; otherwise as [`detect`].
pub fn detect_own_cgroup() -> Result<CgroupDetection, CgroupError> {
    detect(&own_cgroup_path()?)
}

/// `/sys/fs/cgroup/<own cgroup v2 path>` of this process.
fn own_cgroup_path() -> Result<PathBuf, CgroupError> {
    let own = crate::proc::snapshot(std::process::id())
        .ok()
        .and_then(|snap| snap.cgroup_v2_path)
        .ok_or_else(|| CgroupError::CgroupUnavailable {
            root: PathBuf::from("/sys/fs/cgroup"),
            reason: CgroupUnavailableReason::NotCgroup2,
        })?;
    Ok(Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/')))
}

/// Canonicalizes `path` and opens it as a directory capability. The one
/// place where ambient filesystem authority is used.
fn open_root(path: &Path) -> Result<(Dir, PathBuf), CgroupError> {
    let canonical = std::fs::canonicalize(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            CgroupError::CgroupUnavailable {
                root: path.to_path_buf(),
                reason: CgroupUnavailableReason::RootMissing,
            }
        } else {
            CgroupError::from_io("canonicalize", &path.display().to_string(), error)
        }
    })?;
    let root = Dir::open_ambient_dir(&canonical, cap_std::ambient_authority())
        .map_err(|error| CgroupError::from_io("open", &canonical.display().to_string(), error))?;
    Ok((root, canonical))
}

/// Whether `dir` lies on a `cgroup2` mount (`fstatfs`).
fn is_cgroup2(dir: &Dir) -> Result<bool, CgroupError> {
    let fs = rustix::fs::fstatfs(dir.as_fd())
        .map_err(|errno| CgroupError::from_io("fstatfs", ".", errno.into()))?;
    Ok(i128::from(fs.f_type) == CGROUP2_SUPER_MAGIC)
}

/// Whether the directory and its delegation files are writable
/// (`faccessat(W_OK)`, no write).
fn is_delegated_writable(dir: &Dir) -> bool {
    [".", "cgroup.procs", "cgroup.subtree_control"]
        .into_iter()
        .all(|entry| {
            rustix::fs::accessat(
                dir.as_fd(),
                entry,
                rustix::fs::Access::WRITE_OK,
                rustix::fs::AtFlags::empty(),
            )
            .is_ok()
        })
}

/// A pinned cgroup v2 directory. Opening it does not require write access
/// to the root or controller configuration. Recovery callers must establish
/// their own authority over the exact child before using its control files.
#[derive(Debug)]
pub struct CgroupV2Root {
    root: Dir,
    canonical: PathBuf,
    requested: PathBuf,
}

impl CgroupV2Root {
    /// Pin the root and verify it is on a cgroup v2 mount.
    pub fn open(path: &Path) -> Result<Self, CgroupError> {
        let (root, canonical) = open_root(path)?;
        if !is_cgroup2(&root)? {
            return Err(CgroupError::CgroupUnavailable {
                root: path.to_path_buf(),
                reason: CgroupUnavailableReason::NotCgroup2,
            });
        }
        Ok(Self {
            root,
            canonical,
            requested: path.into(),
        })
    }

    /// Duplicate the pinned directory for exact-FD recovery operations.
    pub fn duplicate_fd(&self) -> io::Result<std::os::fd::OwnedFd> {
        self.root.as_fd().try_clone_to_owned()
    }

    /// Check new-job delegation on this same directory and enable controllers.
    pub fn into_delegated(self) -> Result<CgroupV2Fs, CgroupError> {
        let unavailable = |reason| CgroupError::CgroupUnavailable {
            root: self.requested.clone(),
            reason,
        };
        if !is_delegated_writable(&self.root) {
            return Err(unavailable(CgroupUnavailableReason::NotDelegated));
        }
        let root_proc_path = proc_path_of(&self.canonical)
            .ok_or_else(|| unavailable(CgroupUnavailableReason::NotCgroup2))?;
        let mut backend = CgroupV2Fs {
            root: self.root,
            root_proc_path,
            enabled: BTreeSet::new(),
            root_display: self.canonical,
        };
        backend.enable_controllers();
        Ok(backend)
    }
}

/// cgroup v2 backend over cgroupfs files, rooted at a delegated directory.
#[derive(Debug)]
pub struct CgroupV2Fs {
    root: Dir,
    /// Root as seen in `/proc/<pid>/cgroup`.
    root_proc_path: String,
    /// Controllers enabled for children of the root.
    enabled: BTreeSet<CgroupController>,
    /// Display path of the root (diagnostics only).
    root_display: PathBuf,
}

impl CgroupV2Fs {
    /// Opens the delegated root `path` and probes cgroup v2 availability.
    ///
    /// This is the one place where ambient filesystem authority is used:
    /// the caller names the delegated directory once; afterwards the backend
    /// only holds a directory handle. Tries to enable all available
    /// controllers for children (best effort, see module docs).
    ///
    /// # Errors
    /// [`CgroupError::CgroupUnavailable`] with a typed
    /// [`CgroupUnavailableReason`].
    pub fn open(path: &Path) -> Result<Self, CgroupError> {
        CgroupV2Root::open(path)?.into_delegated()
    }

    /// Opens the default delegated root: the cgroup this process runs in,
    /// resolved beneath `/sys/fs/cgroup`. Suitable when the supervisor was
    /// started in a delegated scope (e.g. `systemd-run --user -p
    /// Delegate=yes`).
    ///
    /// # Errors
    /// As [`CgroupV2Fs::open`].
    pub fn open_own_cgroup() -> Result<Self, CgroupError> {
        Self::open(&own_cgroup_path()?)
    }

    /// Controllers enabled for job cgroups created beneath the root.
    #[must_use]
    pub fn enabled_controllers(&self) -> &BTreeSet<CgroupController> {
        &self.enabled
    }

    /// Duplicate the already verified delegated directory for exact-FD operations.
    pub fn duplicate_root_fd(&self) -> io::Result<std::os::fd::OwnedFd> {
        self.root.as_fd().try_clone_to_owned()
    }

    /// Root path (diagnostics only; no authority).
    #[must_use]
    pub fn root_path(&self) -> &Path {
        &self.root_display
    }

    /// The root as it appears in `/proc/<pid>/cgroup` (`0::<path>`):
    /// hierarchy-relative, not under the mount point (e.g. `/harw.slice`).
    ///
    /// # Description
    /// Every job cgroup this backend creates is a direct child of this path
    /// ([`CgroupHandle::proc_path`]). Callers that hold a hierarchy-relative
    /// cgroup path of a job (e.g. a persisted recovery identity) compare its
    /// parent with this value before acting on the leaf name; the value
    /// itself grants no authority.
    #[must_use]
    pub fn root_proc_path(&self) -> &str {
        &self.root_proc_path
    }

    fn enable_controllers(&mut self) {
        let available = self
            .root
            .read_to_string("cgroup.controllers")
            .map(|content| parse_controllers(&content))
            .unwrap_or_default();
        let wanted: Vec<String> = available
            .iter()
            .map(|controller| format!("+{}", controller.name()))
            .collect();
        if !wanted.is_empty() {
            // Best effort: EBUSY if the root has processes of its own.
            let _ = write_file(&self.root, "cgroup.subtree_control", &wanted.join(" "));
        }
        self.enabled = self
            .root
            .read_to_string("cgroup.subtree_control")
            .map(|content| parse_controllers(&content))
            .unwrap_or_default();
    }

    fn child(&self, name: &str) -> Result<Dir, CgroupError> {
        validate_name(name)?;
        self.root
            .open_dir(name)
            .map_err(|error| CgroupError::from_io("open", name, error))
    }

    fn child_proc_path(&self, name: &str) -> String {
        format!("{}/{name}", self.root_proc_path.trim_end_matches('/'))
    }

    fn write(
        &self,
        group: &CgroupHandle,
        file: &'static str,
        value: &str,
    ) -> Result<(), CgroupError> {
        let dir = self.child(group.name())?;
        write_file(&dir, file, value).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound && dir_exists(&self.root, group.name()) {
                CgroupError::Unsupported { feature: file }
            } else {
                CgroupError::from_io("write", &format!("{}/{file}", group.name()), error)
            }
        })
    }

    fn read_optional(dir: &Dir, file: &str) -> Option<String> {
        dir.read_to_string(file).ok()
    }

    /// Whether the cgroup still has member processes (`cgroup.events`).
    ///
    /// # Errors
    /// [`CgroupError::NotFound`] if the cgroup is gone.
    pub fn is_populated(&self, group: &CgroupHandle) -> Result<bool, CgroupError> {
        let dir = self.child(group.name())?;
        let events = dir
            .read_to_string("cgroup.events")
            .map_err(|error| CgroupError::from_io("read", group.name(), error))?;
        parse_keyed(&events, "populated")
            .map(|value| value != 0)
            .ok_or_else(|| CgroupError::Parse {
                file: "cgroup.events",
                content: events.trim().chars().take(120).collect(),
            })
    }

    /// Polls until the cgroup is empty or `timeout` elapses; returns whether
    /// it became empty.
    ///
    /// # Errors
    /// As [`CgroupV2Fs::is_populated`].
    pub fn wait_empty(&self, group: &CgroupHandle, timeout: Duration) -> Result<bool, CgroupError> {
        let deadline = Instant::now() + timeout;
        loop {
            if !self.is_populated(group)? {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Polls until the kernel reports the cgroup as frozen or `timeout`
    /// elapses; returns whether it froze.
    ///
    /// # Errors
    /// As [`CgroupBackend::is_frozen`].
    fn wait_frozen(&self, group: &CgroupHandle, timeout: Duration) -> Result<bool, CgroupError> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.is_frozen(group)? {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn member_pids(&self, group: &CgroupHandle) -> Result<Vec<u32>, CgroupError> {
        let dir = self.child(group.name())?;
        let content = dir
            .read_to_string("cgroup.procs")
            .map_err(|error| CgroupError::from_io("read", group.name(), error))?;
        Ok(content
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect())
    }

    /// Fallback kill before Linux 5.14: freeze, SIGKILL every listed member,
    /// thaw, repeat until empty.
    ///
    /// Signals are sent by PID here. That is acceptable only because the
    /// cgroup is frozen: frozen members cannot exit, fork or be reaped on
    /// their own, so a listed PID cannot be recycled before it is signalled.
    /// Freezing is asynchronous, so PIDs are read and signalled only after the
    /// kernel reported `frozen 1`; otherwise nothing is signalled and an error
    /// is returned. The cgroup is thawed in every case.
    fn kill_by_freezing(&self, group: &CgroupHandle) -> Result<(), CgroupError> {
        for _ in 0..16 {
            self.freeze(group)?;
            let killed = self.kill_frozen_members(group);
            let thawed = self.thaw(group);
            if let Err(error) = &thawed {
                tracing::warn!(cgroup = group.name(), %error, "cannot thaw job cgroup after kill");
            }
            let any = killed?;
            thawed?;
            if !any || self.wait_empty(group, Duration::from_millis(200))? {
                return Ok(());
            }
        }
        Err(CgroupError::Busy {
            path: group.name().to_owned(),
        })
    }

    /// One round of [`CgroupV2Fs::kill_by_freezing`] between freeze and thaw:
    /// waits for the freeze, then SIGKILLs every listed member. Returns
    /// whether any member was listed.
    fn kill_frozen_members(&self, group: &CgroupHandle) -> Result<bool, CgroupError> {
        if !self.wait_frozen(group, FREEZE_TIMEOUT)? {
            return Err(CgroupError::from_io(
                "freeze",
                group.name(),
                io::Error::from(io::ErrorKind::TimedOut),
            ));
        }
        let pids = self.member_pids(group)?;
        for pid in &pids {
            if let Ok(rustix_pid) = crate::process::to_pid(*pid) {
                // ESRCH: already gone. Other errors surface in the caller as a
                // cgroup that does not empty.
                let _ = rustix::process::kill_process(rustix_pid, rustix::process::Signal::KILL);
            }
        }
        Ok(!pids.is_empty())
    }
}

impl CgroupBackend for CgroupV2Fs {
    fn create(&self, spec: &CgroupSpec) -> Result<CgroupHandle, CgroupError> {
        validate_name(&spec.name)?;
        let writes = spec.resources.cgroup_writes()?;
        self.root.create_dir(&spec.name).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                CgroupError::AlreadyExists {
                    path: spec.name.clone(),
                }
            } else {
                CgroupError::from_io("mkdir", &spec.name, error)
            }
        })?;
        let dir = self.child(&spec.name)?;
        let (mut applied, mut skipped) = (0usize, 0usize);
        for write in &writes {
            if !self.enabled.contains(&write.controller) {
                skipped += 1;
                tracing::warn!(
                    cgroup = spec.name.as_str(),
                    controller = write.controller.name(),
                    file = write.file,
                    "cgroup controller not delegated; limit not enforced"
                );
                continue;
            }
            if let Err(error) = write_file(&dir, write.file, &write.value) {
                // Never leave a half-configured cgroup behind.
                let _ = self.root.remove_dir(&spec.name);
                return Err(CgroupError::from_io(
                    "write",
                    &format!("{}/{}", spec.name, write.file),
                    error,
                ));
            }
            applied += 1;
        }
        let limits = match (applied, skipped) {
            (_, 0) => EnforcementState::Enforced,
            (0, _) => EnforcementState::NotEnforced,
            _ => EnforcementState::Partial,
        };
        Ok(CgroupHandle::new(
            spec.name.clone(),
            self.child_proc_path(&spec.name),
            Some(limits),
        ))
    }

    fn reopen(&self, name: &str) -> Result<CgroupHandle, CgroupError> {
        self.child(name)?;
        Ok(CgroupHandle::new(
            name.to_owned(),
            self.child_proc_path(name),
            None,
        ))
    }

    fn attach(&self, group: &CgroupHandle, process: &LinuxProcess) -> Result<(), CgroupError> {
        self.write(group, "cgroup.procs", &process.pid().to_string())
    }

    fn attach_self(&self, group: &CgroupHandle) -> Result<(), CgroupError> {
        self.write(group, "cgroup.procs", "0")
    }

    fn freeze(&self, group: &CgroupHandle) -> Result<(), CgroupError> {
        self.write(group, FREEZE_FILE, "1")
    }

    fn thaw(&self, group: &CgroupHandle) -> Result<(), CgroupError> {
        self.write(group, FREEZE_FILE, "0")
    }

    fn freeze_requested(&self, group: &CgroupHandle) -> Result<bool, CgroupError> {
        let dir = self.child(group.name())?;
        let content = dir.read_to_string(FREEZE_FILE).map_err(|error| {
            // Like `write`: a missing file in an existing cgroup is a kernel
            // without the cgroup v2 freezer.
            if error.kind() == io::ErrorKind::NotFound && dir_exists(&self.root, group.name()) {
                CgroupError::Unsupported {
                    feature: FREEZE_FILE,
                }
            } else {
                CgroupError::from_io("read", &format!("{}/{FREEZE_FILE}", group.name()), error)
            }
        })?;
        parse_freeze_requested(&content)
    }

    fn is_frozen(&self, group: &CgroupHandle) -> Result<bool, CgroupError> {
        let dir = self.child(group.name())?;
        let events = dir
            .read_to_string("cgroup.events")
            .map_err(|error| CgroupError::from_io("read", group.name(), error))?;
        parse_frozen(&events)
    }

    fn kernel_id(&self, group: &CgroupHandle) -> Result<u64, CgroupError> {
        // `child` validates the name and opens exactly that directory
        // beneath the delegated root; its inode is the cgroup id.
        let dir = self.child(group.name())?;
        let meta = dir
            .dir_metadata()
            .map_err(|error| CgroupError::from_io("stat", group.name(), error))?;
        Ok(cap_std::fs::MetadataExt::ino(&meta))
    }

    fn kill(&self, group: &CgroupHandle) -> Result<(), CgroupError> {
        match self.write(group, "cgroup.kill", "1") {
            Err(CgroupError::Unsupported { .. }) => self.kill_by_freezing(group),
            other => other,
        }
    }

    fn stats(&self, group: &CgroupHandle) -> Result<CgroupStats, CgroupError> {
        let dir = self.child(group.name())?;
        let number = |file: &str| {
            Self::read_optional(&dir, file).and_then(|content| content.trim().parse().ok())
        };
        Ok(CgroupStats {
            memory_current: number("memory.current"),
            pids_current: number("pids.current"),
            cpu_usage_usec: Self::read_optional(&dir, "cpu.stat")
                .and_then(|content| parse_keyed(&content, "usage_usec")),
            populated: Self::read_optional(&dir, "cgroup.events")
                .and_then(|content| parse_keyed(&content, "populated"))
                .map(|value| value != 0),
        })
    }

    fn remove(&self, group: CgroupHandle) -> Result<(), CgroupError> {
        validate_name(group.name())?;
        self.root
            .remove_dir(group.name())
            .map_err(|error| CgroupError::from_io("rmdir", group.name(), error))
    }
}

fn dir_exists(root: &Dir, name: &str) -> bool {
    root.is_dir(name)
}

/// Writes `value` to an existing cgroup interface file (no create, no
/// truncate — cgroupfs files are written as one `write(2)`).
fn write_file(dir: &Dir, file: &str, value: &str) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true);
    let mut handle = dir.open_with(file, &options)?;
    handle.write_all(value.as_bytes())
}

/// Maps a canonical path on a cgroup2 mount to its `/proc/<pid>/cgroup`
/// form using `/proc/self/mountinfo`.
fn proc_path_of(canonical: &Path) -> Option<String> {
    let mounts = procfs::process::Process::myself().ok()?.mountinfo().ok()?;
    let mount = mounts
        .into_iter()
        .filter(|mount| mount.fs_type == "cgroup2" && canonical.starts_with(&mount.mount_point))
        .max_by_key(|mount| mount.mount_point.as_os_str().len())?;
    let relative = canonical.strip_prefix(&mount.mount_point).ok()?;
    let joined = Path::new(&mount.root).join(relative);
    let text = joined.to_str()?.to_owned();
    Some(if text.is_empty() {
        "/".to_owned()
    } else {
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    #[test]
    fn test_validate_name() {
        assert!(validate_name("job-attempt_1.a").is_ok());
        let long = "x".repeat(201);
        for bad in ["", ".", "..", ".hidden", "a/b", "a b", "ä", long.as_str()] {
            assert!(
                matches!(validate_name(bad), Err(CgroupError::InvalidName { .. })),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn test_parse_keyed_and_controllers() {
        let stat = "usage_usec 1234\nuser_usec 1000\nsystem_usec 234\n";
        assert_eq!(parse_keyed(stat, "usage_usec"), Some(1234));
        assert_eq!(parse_keyed(stat, "missing"), None);
        assert_eq!(parse_keyed("populated 1\nfrozen 0\n", "populated"), Some(1));
        let controllers = parse_controllers("cpuset cpu io memory hugetlb pids rdma misc\n");
        assert_eq!(controllers.len(), 4);
        assert!(controllers.contains(&CgroupController::Memory));
        assert!(parse_controllers("").is_empty());
    }

    #[test]
    fn test_parse_frozen_reads_the_events_key() -> TestResult {
        assert!(!parse_frozen("populated 1\nfrozen 0\n").map_err(ctx("thawed"))?);
        assert!(parse_frozen("populated 1\nfrozen 1\n").map_err(ctx("frozen"))?);
        // Kernels before 5.2 have no freezer key: typed, not a parse guess.
        match parse_frozen("populated 1\n") {
            Err(CgroupError::Unsupported { feature }) => assert_eq!(feature, FROZEN_EVENT),
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        }
        Ok(())
    }

    #[test]
    fn test_parse_freeze_requested_reads_zero_or_one() -> TestResult {
        assert!(!parse_freeze_requested("0\n").map_err(ctx("thawed"))?);
        assert!(parse_freeze_requested("1\n").map_err(ctx("frozen"))?);
        for bad in ["", "2", "frozen 1", "01x"] {
            match parse_freeze_requested(bad) {
                Err(CgroupError::Parse { file, .. }) => assert_eq!(file, FREEZE_FILE),
                other => return Err(TestError::Unexpected(format!("{bad:?}: {other:?}"))),
            }
        }
        Ok(())
    }

    /// A backend that implements only the required methods (like the
    /// runtime's test fakes) inherits an `is_frozen` that reports
    /// `Unsupported` instead of guessing.
    struct RequiredOnly;

    impl CgroupBackend for RequiredOnly {
        fn create(&self, spec: &CgroupSpec) -> Result<CgroupHandle, CgroupError> {
            Err(CgroupError::NotFound {
                path: spec.name.clone(),
            })
        }

        fn reopen(&self, name: &str) -> Result<CgroupHandle, CgroupError> {
            Ok(CgroupHandle::new(
                name.to_owned(),
                format!("/r/{name}"),
                None,
            ))
        }

        fn attach(&self, group: &CgroupHandle, _process: &LinuxProcess) -> Result<(), CgroupError> {
            Err(CgroupError::NotFound {
                path: group.name().to_owned(),
            })
        }

        fn attach_self(&self, group: &CgroupHandle) -> Result<(), CgroupError> {
            Err(CgroupError::NotFound {
                path: group.name().to_owned(),
            })
        }

        fn freeze(&self, _group: &CgroupHandle) -> Result<(), CgroupError> {
            Ok(())
        }

        fn thaw(&self, _group: &CgroupHandle) -> Result<(), CgroupError> {
            Ok(())
        }

        fn kill(&self, _group: &CgroupHandle) -> Result<(), CgroupError> {
            Ok(())
        }

        fn stats(&self, _group: &CgroupHandle) -> Result<CgroupStats, CgroupError> {
            Ok(CgroupStats::default())
        }

        fn remove(&self, _group: CgroupHandle) -> Result<(), CgroupError> {
            Ok(())
        }
    }

    #[test]
    fn test_is_frozen_defaults_to_unsupported() -> TestResult {
        let backend = RequiredOnly;
        let group = backend.reopen("harw-job-a").map_err(ctx("reopen"))?;
        match backend.is_frozen(&group) {
            Err(CgroupError::Unsupported { feature }) => assert_eq!(feature, FROZEN_EVENT),
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        }
        match backend.freeze_requested(&group) {
            Err(CgroupError::Unsupported { feature }) => assert_eq!(feature, FREEZE_FILE),
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        }
        // No kernel id either: callers that need it fail closed instead of
        // guessing one.
        match backend.kernel_id(&group) {
            Err(CgroupError::Unsupported { feature }) => assert_eq!(feature, CGROUP_ID),
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        }
        Ok(())
    }

    /// The backend over a plain directory instead of cgroupfs.
    fn plain_backend(root: &Path) -> TestResult<CgroupV2Fs> {
        Ok(CgroupV2Fs {
            root: Dir::open_ambient_dir(root, cap_std::ambient_authority())
                .map_err(ctx("open root"))?,
            root_proc_path: "/harw.slice".to_owned(),
            enabled: BTreeSet::new(),
            root_display: root.to_path_buf(),
        })
    }

    /// `CgroupV2Fs::kernel_id` is the inode of the child directory beneath
    /// the root, and it validates the name before touching the tree (no
    /// path outside the delegated root is ever stat'ed). The backend is
    /// built over a plain directory: `kernel_id` needs no cgroupfs.
    #[test]
    fn test_kernel_id_is_the_child_directory_inode() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        std::fs::create_dir(temp.path().join("harw-job-a")).map_err(ctx("mkdir"))?;
        let backend = plain_backend(temp.path())?;
        let group = CgroupHandle::new(
            "harw-job-a".to_owned(),
            "/harw.slice/harw-job-a".to_owned(),
            None,
        );
        let inode = std::os::unix::fs::MetadataExt::ino(
            &std::fs::symlink_metadata(temp.path().join("harw-job-a"))
                .map_err(ctx("stat child"))?,
        );
        assert_eq!(backend.kernel_id(&group).map_err(ctx("kernel id"))?, inode);
        let gone = CgroupHandle::new(
            "harw-job-b".to_owned(),
            "/harw.slice/harw-job-b".to_owned(),
            None,
        );
        match backend.kernel_id(&gone) {
            Err(CgroupError::NotFound { .. }) => {}
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        }
        for bad in ["..", "a/b", ".hidden"] {
            let group = CgroupHandle::new(bad.to_owned(), format!("/harw.slice/{bad}"), None);
            match backend.kernel_id(&group) {
                Err(CgroupError::InvalidName { .. }) => {}
                other => return Err(TestError::Unexpected(format!("{bad:?}: {other:?}"))),
            }
        }
        Ok(())
    }

    /// A job cgroup in a plain directory as on a kernel before 5.14: without
    /// `cgroup.kill`, so that `kill` takes the freeze fallback. Its member is
    /// a real child, ended with the fixture.
    struct OldKernelJob {
        temp: tempfile::TempDir,
        backend: CgroupV2Fs,
        group: CgroupHandle,
        member: std::process::Child,
    }

    impl Drop for OldKernelJob {
        fn drop(&mut self) {
            let _ = self.member.kill();
            let _ = self.member.wait();
        }
    }

    impl OldKernelJob {
        fn new(events: &str) -> TestResult<Self> {
            let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
            std::fs::create_dir(temp.path().join("harw-job-a")).map_err(ctx("mkdir"))?;
            let backend = plain_backend(temp.path())?;
            let member = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .map_err(ctx("spawn member"))?;
            let job = Self {
                temp,
                backend,
                group: CgroupHandle::new(
                    "harw-job-a".to_owned(),
                    "/harw.slice/harw-job-a".to_owned(),
                    None,
                ),
                member,
            };
            let procs = format!("{}\n", job.member.id());
            for (file, content) in [
                (FREEZE_FILE, "0"),
                ("cgroup.events", events),
                ("cgroup.procs", procs.as_str()),
            ] {
                std::fs::write(job.file(file), content).map_err(ctx("write cgroup file"))?;
            }
            Ok(job)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.temp.path().join("harw-job-a").join(name)
        }

        fn kill(&self) -> Result<(), CgroupError> {
            self.backend.kill(&self.group)
        }

        fn freeze_file(&self) -> TestResult<String> {
            std::fs::read_to_string(self.file(FREEZE_FILE)).map_err(ctx("read cgroup.freeze"))
        }

        /// Ends the member with SIGTERM and returns the signal that ended it:
        /// 9 if `kill` had signalled it before, else 15.
        fn ended_by(&mut self) -> TestResult<Option<i32>> {
            let pid = crate::process::to_pid(self.member.id()).map_err(ctx("member pid"))?;
            rustix::process::kill_process(pid, rustix::process::Signal::TERM)
                .map_err(ctx("terminate member"))?;
            let status = self.member.wait().map_err(ctx("wait for member"))?;
            Ok(std::os::unix::process::ExitStatusExt::signal(&status))
        }
    }

    #[test]
    fn test_fallback_kill_signals_nobody_before_the_group_is_frozen() -> TestResult {
        let mut job = OldKernelJob::new("populated 1\nfrozen 0\n")?;
        match job.kill() {
            Err(CgroupError::Io {
                operation: "freeze",
                source,
                ..
            }) => assert_eq!(source.kind(), io::ErrorKind::TimedOut),
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        }
        assert_eq!(job.freeze_file()?, "0");
        assert_eq!(job.ended_by()?, Some(15));
        Ok(())
    }

    #[test]
    fn test_fallback_kill_needs_the_frozen_key() -> TestResult {
        let mut job = OldKernelJob::new("populated 1\n")?;
        match job.kill() {
            Err(CgroupError::Unsupported { feature }) => assert_eq!(feature, FROZEN_EVENT),
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        }
        assert_eq!(job.freeze_file()?, "0");
        assert_eq!(job.ended_by()?, Some(15));
        Ok(())
    }

    #[test]
    fn test_fallback_kill_waits_for_the_freeze() -> TestResult {
        let mut job = OldKernelJob::new("populated 1\nfrozen 0\n")?;
        let events = job.file("cgroup.events");
        let kernel = std::thread::spawn(move || -> io::Result<()> {
            std::thread::sleep(Duration::from_millis(50));
            // Renamed into place: a rewrite could be read half empty.
            let next = events.with_extension("next");
            std::fs::write(&next, "populated 0\nfrozen 1\n")?;
            std::fs::rename(&next, &events)
        });
        let killed = job.kill();
        kernel
            .join()
            .map_err(|_| TestError::Missing("freezing thread"))?
            .map_err(ctx("freeze"))?;
        killed.map_err(ctx("kill"))?;
        assert_eq!(job.freeze_file()?, "0");
        assert_eq!(job.ended_by()?, Some(9));
        Ok(())
    }

    #[test]
    fn test_fallback_kill_thaws_when_the_members_are_unreadable() -> TestResult {
        let mut job = OldKernelJob::new("populated 1\nfrozen 1\n")?;
        std::fs::remove_file(job.file("cgroup.procs")).map_err(ctx("remove cgroup.procs"))?;
        match job.kill() {
            Err(CgroupError::NotFound { .. }) => {}
            other => return Err(TestError::Unexpected(format!("{other:?}"))),
        }
        assert_eq!(job.freeze_file()?, "0");
        assert_eq!(job.ended_by()?, Some(15));
        Ok(())
    }

    #[test]
    fn test_open_plain_directory_is_not_cgroup2() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        match CgroupV2Fs::open(temp.path()) {
            Err(CgroupError::CgroupUnavailable {
                reason: CgroupUnavailableReason::NotCgroup2,
                ..
            }) => Ok(()),
            other => Err(TestError::Unexpected(format!("{other:?}"))),
        }
    }

    #[test]
    fn test_detect_plain_directory_is_not_cgroup2() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let detection = detect(temp.path()).map_err(ctx("detect"))?;
        assert_eq!(detection, CgroupDetection::default());
        assert!(!detection.is_delegated());
        // Nothing was created or written beneath the probed directory.
        let entries = std::fs::read_dir(temp.path())
            .map_err(ctx("read_dir"))?
            .count();
        assert_eq!(entries, 0);
        Ok(())
    }

    #[test]
    fn test_detect_missing_root() {
        assert!(matches!(
            detect(Path::new("/nonexistent/harw-cgroup-root")),
            Err(CgroupError::CgroupUnavailable {
                reason: CgroupUnavailableReason::RootMissing,
                ..
            })
        ));
    }

    #[test]
    fn test_detect_own_cgroup_is_consistent() {
        // Host dependent: only the invariants are checked. Enabled
        // controllers are always a subset of the available ones, and a
        // non-cgroup2 detection carries no controllers.
        if let Ok(detection) = detect_own_cgroup() {
            if detection.mounted_cgroup2 {
                assert!(
                    detection
                        .enabled_controllers
                        .iter()
                        .all(|controller| detection.available_controllers.contains(controller))
                );
            } else {
                assert!(detection.available_controllers.is_empty());
                assert!(!detection.delegated_writable);
            }
        }
    }

    #[test]
    fn test_open_missing_root() {
        assert!(matches!(
            CgroupV2Fs::open(Path::new("/nonexistent/harw-cgroup-root")),
            Err(CgroupError::CgroupUnavailable {
                reason: CgroupUnavailableReason::RootMissing,
                ..
            })
        ));
    }

    /// Delegated root for integration tests: `HARW_TEST_CGROUP_ROOT`, else
    /// this process' own cgroup.
    fn delegated() -> TestResult<CgroupV2Fs> {
        match std::env::var_os("HARW_TEST_CGROUP_ROOT") {
            Some(root) => {
                CgroupV2Fs::open(Path::new(&root)).map_err(ctx("open HARW_TEST_CGROUP_ROOT"))
            }
            None => CgroupV2Fs::open_own_cgroup().map_err(ctx("open own cgroup")),
        }
    }

    fn unique(prefix: &str) -> String {
        format!("{prefix}-{}-{}", std::process::id(), nonce())
    }

    fn nonce() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    }

    #[test]
    #[ignore = "needs delegated cgroup v2"]
    fn test_create_attach_stats_kill_remove() -> TestResult {
        use std::process::Command;
        let backend = delegated()?;
        let spec = CgroupSpec {
            name: unique("harw-test-job"),
            resources: JobResources {
                pids_max: Some(32),
                memory_max: Some(256 * 1024 * 1024),
                ..JobResources::default()
            },
        };
        let handle = backend.create(&spec).map_err(ctx("create"))?;
        assert!(handle.limits_enforcement().is_some());
        // A shell with a grandchild: cgroup kill must reach descendants.
        let (mut process, _stdio) =
            LinuxProcess::spawn(Command::new("sh").arg("-c").arg("sleep 30 & wait"))
                .map_err(ctx("spawn"))?;
        backend.attach(&handle, &process).map_err(ctx("attach"))?;
        let identity = crate::proc::snapshot(process.pid()).map_err(ctx("snapshot"))?;
        assert_eq!(identity.cgroup_v2_path.as_deref(), Some(handle.proc_path()));
        let stats = backend.stats(&handle).map_err(ctx("stats"))?;
        assert_eq!(stats.populated, Some(true));
        // The kernel id is the inode of the cgroup directory (the id the
        // BPF probes report; the Warden derives it for its markers).
        let inode = std::os::unix::fs::MetadataExt::ino(
            &std::fs::symlink_metadata(backend.root_path().join(handle.name()))
                .map_err(ctx("stat cgroup dir"))?,
        );
        assert_eq!(backend.kernel_id(&handle).map_err(ctx("kernel id"))?, inode);
        assert!(
            !backend
                .freeze_requested(&handle)
                .map_err(ctx("freeze requested before"))?
        );
        backend.freeze(&handle).map_err(ctx("freeze"))?;
        // The request shows at once; the kernel view follows.
        assert!(
            backend
                .freeze_requested(&handle)
                .map_err(ctx("freeze requested"))?
        );
        // Freezing is asynchronous: poll the kernel view until it settles.
        let frozen_deadline = Instant::now()
            .checked_add(Duration::from_secs(5))
            .ok_or(TestError::Missing("freeze deadline"))?;
        while !backend.is_frozen(&handle).map_err(ctx("is_frozen"))? {
            if Instant::now() >= frozen_deadline {
                return Err(TestError::Unexpected("cgroup did not freeze".to_owned()));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            backend.root_proc_path().trim_end_matches('/'),
            handle
                .proc_path()
                .rsplit_once('/')
                .map_or("", |(parent, _)| parent)
        );
        backend.thaw(&handle).map_err(ctx("thaw"))?;
        assert!(
            !backend
                .freeze_requested(&handle)
                .map_err(ctx("freeze requested after thaw"))?
        );
        let thawed_deadline = Instant::now()
            .checked_add(Duration::from_secs(5))
            .ok_or(TestError::Missing("thaw deadline"))?;
        while backend
            .is_frozen(&handle)
            .map_err(ctx("is_frozen after thaw"))?
        {
            if Instant::now() >= thawed_deadline {
                return Err(TestError::Unexpected("cgroup did not thaw".to_owned()));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        backend.kill(&handle).map_err(ctx("kill"))?;
        let outcome = process.wait().map_err(ctx("wait"))?;
        assert!(matches!(
            outcome,
            harw_job_core::ExitOutcome::Signaled { signal: 9, .. }
        ));
        let empty = backend
            .wait_empty(&handle, Duration::from_secs(5))
            .map_err(ctx("wait empty"))?;
        assert!(empty, "descendants survived cgroup kill");
        backend.remove(handle).map_err(ctx("remove"))?;
        Ok(())
    }

    #[test]
    #[ignore = "needs delegated cgroup v2"]
    fn test_pids_max_is_enforced() -> TestResult {
        use std::process::Command;
        let backend = delegated()?;
        if !backend
            .enabled_controllers()
            .contains(&CgroupController::Pids)
        {
            return Ok(()); // Controller not delegated: nothing to prove here.
        }
        let spec = CgroupSpec {
            name: unique("harw-test-pids"),
            resources: JobResources {
                pids_max: Some(1),
                ..JobResources::default()
            },
        };
        let handle = backend.create(&spec).map_err(ctx("create"))?;
        assert_eq!(
            handle.limits_enforcement(),
            Some(EnforcementState::Enforced)
        );
        let (mut process, _stdio) = LinuxProcess::spawn(
            Command::new("sh")
                .arg("-c")
                .arg("sleep 0.2; /bin/true && exit 0 || exit 7"),
        )
        .map_err(ctx("spawn"))?;
        backend.attach(&handle, &process).map_err(ctx("attach"))?;
        let outcome = process.wait().map_err(ctx("wait"))?;
        // Forking a second task must fail under pids.max = 1.
        assert!(
            !matches!(outcome, harw_job_core::ExitOutcome::Exited(0)),
            "{outcome:?}"
        );
        backend
            .wait_empty(&handle, Duration::from_secs(5))
            .map_err(ctx("wait empty"))?;
        backend.remove(handle).map_err(ctx("remove"))?;
        Ok(())
    }
}
