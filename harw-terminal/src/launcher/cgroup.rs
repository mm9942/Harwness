//! Journal and clean the exact cgroup and private workspace of each lease.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use harw_job_exec::{
    OWNER_HOST_CWD, TERMINAL_CGROUP_LIMITS, TerminalCgroup, TerminalDirectoryIdentity as Identity,
};
use harw_job_linux::{LinuxProcess, SignalKind, cgroup::CgroupV2Root};
use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
use serde::{Deserialize, Serialize};

use super::workspace;
use crate::state::{self, State};
use crate::{ExecutionScope, local::LauncherIdentity};

pub(super) struct Cgroups {
    scope: ExecutionScope,
    root: OwnedFd,
    workspace_root: Option<OwnedFd>,
    owner_cwd: Option<OwnedFd>,
    workspace_path: PathBuf,
    root_path: PathBuf,
    root_proc_path: String,
    boot: String,
    state: State,
    unreaped: Mutex<BTreeMap<String, LinuxProcess>>,
    allocating: Mutex<()>,
    pending: Mutex<BTreeSet<String>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnedRecord {
    #[serde(default, skip_serializing_if = "ExecutionScope::is_isolated")]
    scope: ExecutionScope,
    boot: String,
    root: Identity,
    leaf: Option<Identity>,
    leaf_empty: bool,
    #[serde(default = "unproven_reap")]
    reap_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_root: Option<Identity>,
    workspace: Option<Identity>,
    #[serde(default, rename = "workspace_cleanup", skip_serializing)]
    _legacy_workspace_cleanup: bool,
    #[serde(default)]
    complete: bool,
}

fn unproven_reap() -> bool {
    true
}

impl Cgroups {
    pub(super) fn open(
        root: &Path,
        scope: ExecutionScope,
        work: Option<&Path>,
        state_dir: PathBuf,
        state_identity: Identity,
    ) -> io::Result<Self> {
        let canonical = root.canonicalize()?;
        if canonical != root
            || !root.starts_with("/sys/fs/cgroup")
            || root == Path::new("/sys/fs/cgroup")
        {
            return Err(io::Error::other(
                "terminal requires a dedicated delegated cgroup subtree",
            ));
        }
        let state = State::open(state_dir, state_identity)?;
        let boot = state::boot_id()?;
        let cgroup_root = CgroupV2Root::open(root).map_err(other)?;
        let (workspace_root, owner_cwd, workspace_error) = match (scope, work) {
            (ExecutionScope::Isolated, Some(path)) => match open_workspace(path) {
                Ok(dir) => (Some(dir), None, None),
                Err(error) => (None, None, Some(error)),
            },
            (ExecutionScope::OwnerHost, None) => {
                match state::root_private_dir(Path::new(OWNER_HOST_CWD)) {
                    Ok(dir) => (None, Some(dir), None),
                    Err(error) => (None, None, Some(error)),
                }
            }
            _ => return Err(io::Error::other("workspace does not match execution scope")),
        };
        let this = Self {
            scope,
            root: cgroup_root.duplicate_fd()?,
            workspace_root,
            owner_cwd,
            workspace_path: work.unwrap_or(Path::new(OWNER_HOST_CWD)).into(),
            root_path: root.into(),
            root_proc_path: String::new(),
            boot,
            state,
            unreaped: Mutex::new(BTreeMap::new()),
            allocating: Mutex::new(()),
            pending: Mutex::new(BTreeSet::new()),
        };
        this.finish_startup(workspace_error, || {
            let backend = cgroup_root.into_delegated().map_err(other)?;
            Ok(backend.root_proc_path().into())
        })
    }

    fn finish_startup(
        mut self,
        workspace_error: Option<io::Error>,
        provision: impl FnOnce() -> io::Result<String>,
    ) -> io::Result<Self> {
        // Existing exact leaves can still expose cgroup.kill after an
        // administrator withdraws permission to configure or create groups.
        self.recover()?;
        if let Some(error) = workspace_error {
            return Err(error);
        }
        self.root_proc_path = provision()?;
        self.state.clear_trampoline_files()?;
        Ok(self)
    }

    fn workspace_root(&self) -> io::Result<&OwnedFd> {
        self.workspace_root
            .as_ref()
            .ok_or_else(|| io::Error::other("terminal workspace root unavailable"))
    }

    pub(super) fn authority(&self) -> io::Result<LauncherIdentity> {
        let root = Identity::from_fd(&self.root)?;
        let (work, domain) = if self.scope == ExecutionScope::OwnerHost {
            (
                self.owner_cwd_identity()?,
                "harw owner host launcher custody v1",
            )
        } else {
            (
                Identity::from_fd(self.workspace_root()?)?,
                "harw terminal launcher custody v2",
            )
        };
        let (state_device, state_inode) = self.state.directory_ids();
        let mut identity = blake3::Hasher::new_derive_key(domain);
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

    pub(super) fn owner_cwd_identity(&self) -> io::Result<Identity> {
        let cwd = self
            .owner_cwd
            .as_ref()
            .ok_or_else(|| io::Error::other("owner host cwd unavailable"))?;
        let expected = Identity::from_fd(cwd)?;
        let named = state::root_private_dir(Path::new(OWNER_HOST_CWD))?;
        if expected != Identity::from_fd(&named)? {
            return Err(io::Error::other("owner host cwd identity changed"));
        }
        Ok(expected)
    }

    pub(super) fn state_dir(&self) -> PathBuf {
        self.state.trampoline_dir()
    }

    pub(super) fn check_state_path(&self) -> io::Result<()> {
        self.state.check_path()
    }

    pub(super) fn activity_file(
        &self,
        id: &str,
    ) -> io::Result<(OwnedFd, Option<harw_types::ContentDigest>)> {
        self.check_state_path()?;
        let record = self
            .state
            .get::<OwnedRecord>(id)?
            .filter(|record| {
                record.boot == self.boot
                    && record.scope == self.scope
                    && record.leaf.is_some()
                    && !record.complete
                    && !record.leaf_empty
            })
            .ok_or_else(|| io::Error::other("terminal cgroup unavailable"))?;
        let name = group_name(id);
        let group = verify_cgroup(&self.root, &name, &record, true)?
            .ok_or_else(|| io::Error::other("terminal cgroup unavailable"))?;
        let activity = open_control(&group, "cpu.stat", OFlags::RDONLY)?;
        let observation = self.observe_group(&group, &name);
        Ok((activity, observation))
    }

    /// Sample only the pinned directory already matched to the boot, root,
    /// lease journal and leaf inode. Never open a path taken from a link.
    fn observe_group(&self, group: &OwnedFd, name: &str) -> Option<harw_types::ContentDigest> {
        use rustix::fs::{PROC_SUPER_MAGIC, fstatfs, readlinkat};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::ffi::OsStrExt as _;

        const CGROUP2_SUPER_MAGIC: i128 = 0x6367_7270;
        if i128::from(fstatfs(group).ok()?.f_type) != CGROUP2_SUPER_MAGIC {
            return None;
        }
        let expected = self.root_path.join(name);
        let native = Path::new("/sys/fs/cgroup")
            .join(self.root_proc_path.strip_prefix('/')?)
            .join(name);
        if expected.as_os_str() != native.as_os_str() {
            return None;
        }
        let descriptors = open(
            "/proc/self/fd",
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        if fstatfs(&descriptors).ok()?.f_type != PROC_SUPER_MAGIC {
            return None;
        }
        let alias = group.as_raw_fd().to_string();
        let same_path = || {
            readlinkat(&descriptors, &alias, Vec::new())
                .is_ok_and(|path| path.as_bytes() == expected.as_os_str().as_bytes())
        };
        if !same_path() || !populated(group).ok()? {
            return None;
        }
        let kernel_id = Identity::from_fd(group).ok()?.inode;
        check_named(&self.root, name, group).ok()?;
        if !same_path() {
            return None;
        }
        harw_types::dod_audit::observed_cgroup(&self.boot, expected.to_str()?, kernel_id)
    }

    pub(super) fn check_available(&self) -> io::Result<()> {
        self.check_state_path()?;
        if self.scope == ExecutionScope::OwnerHost {
            self.owner_cwd_identity()?;
        }
        if !self.pending.lock().map_err(other)?.is_empty() {
            return Err(io::Error::other("terminal launcher cleanup pending"));
        }
        check_capacity(self.state.record_count()?)
    }
    pub(super) fn root(&self) -> &Path {
        &self.root_path
    }

    fn recover(&self) -> io::Result<()> {
        let records = self.state.records::<OwnedRecord>()?.collect::<Vec<_>>();
        let count = records.len();
        let mut unresolved = 0;
        for row in records {
            if let Err(error) =
                row.and_then(|(id, mut record)| self.cleanup_record(&id, &mut record))
            {
                unresolved += 1;
                tracing::warn!(%error, "terminal launcher recovery remains unresolved");
            }
        }
        if unresolved != 0 {
            return Err(io::Error::other(format!(
                "{unresolved} terminal launcher recovery records unresolved"
            )));
        }
        if count > state::MAX_RECORDS {
            return Err(io::Error::other("terminal journal capacity exceeded"));
        }
        Ok(())
    }

    /// The caller has retired its in-process reservation. The retry worker
    /// can now clean it even if the gateway never received PREPARED.
    pub(super) fn schedule_cleanup(&self, id: &str) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.into());
    }

    pub(super) fn retry_pending(&self) {
        let ids = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for id in ids {
            let _ = self.retry_cleanup(&id);
        }
    }

    /// Serialized with other cleanup attempts. A retained LinuxProcess still
    /// owns the exact pidfd and its single reap, even if the cgroup is empty.
    pub(super) fn retry_cleanup(&self, id: &str) -> io::Result<bool> {
        let mut children = self.unreaped.lock().map_err(other)?;
        let row = self.state.get::<OwnedRecord>(id);
        let reaped = retained_reap_ready(&mut children, id);
        if let Some(mut record) = row? {
            let group = self.terminate_record(id, &mut record);
            if !reaped? {
                group?;
                return Ok(false);
            }
            persist_retained_reap(&self.state, &mut children, id, &mut record)?;
            self.finish_record(id, &mut record, group?.as_ref(), None)?;
        }
        let complete = !children.contains_key(id) && self.cleaned(id);
        if complete {
            self.pending.lock().map_err(other)?.remove(id);
        }
        Ok(complete)
    }

    fn cleanup_record(&self, id: &str, record: &mut OwnedRecord) -> io::Result<()> {
        let group = self.terminate_record(id, record)?;
        if self.scope == ExecutionScope::OwnerHost {
            // Startup owns the exclusive journal lock. The old supervisor
            // cannot reap its orphaned children, but the verified cgroup is
            // now empty. Gateway receipts still report uncertain outcomes.
            record.reap_pending = false;
        }
        self.finish_record(id, record, group.as_ref(), None)
    }

    fn terminate_record(&self, id: &str, record: &mut OwnedRecord) -> io::Result<Option<OwnedFd>> {
        let same_boot = record.boot == self.boot;
        let name = group_name(id);
        if record.scope != self.scope
            || self.scope == ExecutionScope::OwnerHost
                && (record.workspace_root.is_some() || record.workspace.is_some())
        {
            return Err(io::Error::other(
                "terminal recovery execution scope changed",
            ));
        }
        if self.scope == ExecutionScope::OwnerHost
            && record.complete
            && record.root != Identity::from_fd(&self.root)?
        {
            // A completed, already-empty leaf belongs to the old root.
            // It is safe to retire its metadata if no object uses that name.
            return open_owned(&self.root, &name, None);
        }
        // Terminate independently proven cgroup ownership even if workspace
        // validation or the original process reap will fail later.
        let group = verify_cgroup(&self.root, &name, record, same_boot)?;
        if let Some(group) = &group {
            if record.complete || self.scope == ExecutionScope::OwnerHost && record.leaf_empty {
                if populated(group)? {
                    if self.scope == ExecutionScope::Isolated {
                        kill(group)?;
                    }
                    return Err(io::Error::other("retired terminal cgroup was repopulated"));
                }
            } else {
                kill(group)?;
                record.leaf_empty = true;
            }
        }
        Ok(group)
    }

    fn finish_record(
        &self,
        id: &str,
        record: &mut OwnedRecord,
        group: Option<&OwnedFd>,
        live_workspace: Option<&OwnedFd>,
    ) -> io::Result<()> {
        require_reap_proof(record.boot == self.boot, record.reap_pending)?;
        let name = group_name(id);
        let workspace_present = if self.scope == ExecutionScope::Isolated {
            let root = self.workspace_root()?;
            if record.workspace_root != Some(Identity::from_fd(root)?) {
                return Err(io::Error::other("terminal recovery workspace root changed"));
            }
            let reopened = if live_workspace.is_none() {
                required_owned(root, &name, record.workspace)?
            } else {
                None
            };
            let work = live_workspace.or(reopened.as_ref());
            if let Some(work) = work {
                if !record.complete {
                    workspace::empty(work)?;
                }
                check_named(root, &name, work)?;
                workspace::verify_empty(work)?;
            }
            work.is_some()
        } else {
            false
        };
        if let Some(group) = group {
            check_named(&self.root, &name, group)?;
        }
        if group.is_none() && !workspace_present {
            return self.state.remove(id);
        }
        // Keep verified directories named and journaled. Linux directory unlink
        // requires a name lookup and could otherwise delete an empty replacement.
        if !record.complete {
            record.complete = true;
            self.state.put(id, record)?;
        }
        self.verify_tombstone(id, record)
    }

    pub(super) fn create(&self, id: &str) -> io::Result<OwnedCgroup<'_>> {
        let allocation = self.allocating.lock().map_err(other)?;
        self.check_available()?;
        if self.state.contains(id)? || !self.names_absent(id) {
            return Err(io::Error::other("terminal lease id already owned"));
        }
        let name = group_name(id);
        let mut record = OwnedRecord {
            scope: self.scope,
            boot: self.boot.clone(),
            root: Identity::from_fd(&self.root)?,
            leaf: None,
            leaf_empty: false,
            reap_pending: false,
            workspace_root: self
                .workspace_root
                .as_ref()
                .map(Identity::from_fd)
                .transpose()?,
            workspace: None,
            _legacy_workspace_cleanup: false,
            complete: false,
        };
        self.state.put(id, &record)?;
        drop(allocation);
        let mode = Mode::RUSR | Mode::WUSR | Mode::XUSR;
        mkdirat(&self.root, name.as_str(), mode)?;
        let group = openat(&self.root, name.as_str(), directory_flags(), Mode::empty())?;
        if populated(&group)? {
            return Err(io::Error::other("new terminal cgroup is populated"));
        }
        let leaf = Identity::from_fd(&group)?;
        record.leaf = Some(leaf);
        self.state.put(id, &record)?;
        let work = if self.scope == ExecutionScope::Isolated {
            let work_root = self.workspace_root()?;
            mkdirat(work_root, name.as_str(), mode)?;
            let work = openat(work_root, name.as_str(), directory_flags(), Mode::empty())?;
            record.workspace = Some(Identity::from_fd(&work)?);
            self.state.put(id, &record)?;
            Some(work)
        } else {
            None
        };
        let placement = TerminalCgroup {
            root: record.root,
            leaf,
            proc_path: Path::new(&self.root_proc_path).join(&name),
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
        if self.scope == ExecutionScope::Isolated {
            for (name, value) in TERMINAL_CGROUP_LIMITS {
                File::from(open_control(&owned.group, name, OFlags::WRONLY)?)
                    .write_all(value.as_bytes())?;
            }
        }
        Ok(owned)
    }

    pub(super) fn cleaned(&self, id: &str) -> bool {
        match self.state.get::<OwnedRecord>(id) {
            Ok(Some(record)) if record.complete => self.verify_tombstone(id, &record).is_ok(),
            Ok(None) => self.names_absent(id),
            _ => false,
        }
    }

    fn names_absent(&self, id: &str) -> bool {
        let name = group_name(id);
        named_absent(&self.root, &name)
            && (self.scope == ExecutionScope::OwnerHost
                || self
                    .workspace_root()
                    .is_ok_and(|root| named_absent(root, &name)))
    }

    fn verify_tombstone(&self, id: &str, record: &OwnedRecord) -> io::Result<()> {
        if record.scope != self.scope
            || self.scope == ExecutionScope::OwnerHost
                && (record.workspace_root.is_some() || record.workspace.is_some())
        {
            return Err(io::Error::other(
                "terminal tombstone execution scope changed",
            ));
        }
        let name = group_name(id);
        let same_boot = record.boot == self.boot;
        require_reap_proof(same_boot, record.reap_pending)?;
        if let Some(group) = verify_cgroup(&self.root, &name, record, same_boot)?
            && populated(&group)?
        {
            return Err(io::Error::other(
                "completed terminal cgroup was repopulated",
            ));
        }
        if self.scope == ExecutionScope::Isolated {
            let root = self.workspace_root()?;
            if record.workspace_root != Some(Identity::from_fd(root)?) {
                return Err(io::Error::other("terminal recovery workspace root changed"));
            }
            if let Some(work) = required_owned(root, &name, record.workspace)? {
                workspace::verify_empty(&work)?;
            }
        }
        Ok(())
    }
}

pub(super) struct OwnedCgroup<'a> {
    parent: &'a Cgroups,
    id: String,
    pub(super) name: String,
    group: OwnedFd,
    work: Option<OwnedFd>,
    record: OwnedRecord,
    pub(super) placement: TerminalCgroup,
    cleaned: bool,
}

impl OwnedCgroup<'_> {
    fn work(&self) -> io::Result<&OwnedFd> {
        self.work
            .as_ref()
            .ok_or_else(|| io::Error::other("isolated workspace unavailable"))
    }

    pub(super) fn workspace(&self) -> io::Result<PathBuf> {
        check_named(self.parent.workspace_root()?, &self.name, self.work()?)?;
        Ok(self.parent.workspace_path.join(&self.name))
    }

    pub(super) fn workspace_identity(&self) -> io::Result<Identity> {
        Identity::from_fd(self.work()?)
    }

    pub(super) fn seed_cleanup_probe(&self) -> io::Result<()> {
        // Prove the deployed launcher can drain the most restrictive directory
        // a lease can create, without receiving capabilities or broader access.
        if let Some(work) = &self.work {
            mkdirat(work, ".cleanup-probe", Mode::empty())?;
        }
        Ok(())
    }

    pub(super) fn arm_child(&mut self) -> io::Result<()> {
        self.record.reap_pending = true;
        self.parent.state.put(&self.id, &self.record)
    }

    pub(super) fn confirm_child_reaped(&mut self) -> io::Result<()> {
        self.record.reap_pending = false;
        let persisted = self.parent.state.put(&self.id, &self.record);
        if persisted.is_err() {
            self.record.reap_pending = true;
        }
        persisted
    }

    pub(super) fn retain_unreaped(&self, child: LinuxProcess) {
        if self.record.reap_pending {
            self.parent
                .unreaped
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(self.id.clone(), child);
        }
    }

    pub(super) fn terminate(&mut self) -> io::Result<()> {
        if self.parent.scope == ExecutionScope::OwnerHost && self.record.leaf_empty {
            return if populated(&self.group)? {
                Err(io::Error::other("retired terminal cgroup was repopulated"))
            } else {
                Ok(())
            };
        }
        // Live cleanup kills through the original descriptor even if a trusted
        // host administrator moved the named leaf meanwhile.
        kill(&self.group)?;
        self.record.leaf_empty = true;
        self.parent.state.put(&self.id, &self.record)
    }

    pub(super) fn cleanup(&mut self) -> io::Result<()> {
        if !self.cleaned {
            if !self.record.leaf_empty {
                self.terminate()?;
            }
            require_reap_proof(true, self.record.reap_pending)?;
            self.parent.finish_record(
                &self.id,
                &mut self.record,
                Some(&self.group),
                self.work.as_ref(),
            )?;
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

fn retained_reap_ready(
    children: &mut BTreeMap<String, LinuxProcess>,
    id: &str,
) -> io::Result<bool> {
    let Some(child) = children.get_mut(id) else {
        return Ok(true);
    };
    let outcome = child.try_status().map_err(other);
    if !matches!(outcome, Ok(Some(_))) {
        let _ = child.signal(SignalKind::Kill);
        return outcome.map(|_| false);
    }
    Ok(true)
}

fn persist_retained_reap(
    state: &State,
    children: &mut BTreeMap<String, LinuxProcess>,
    id: &str,
    record: &mut OwnedRecord,
) -> io::Result<()> {
    if children.contains_key(id) {
        record.reap_pending = false;
        state.put(id, record)?;
        children.remove(id);
    }
    Ok(())
}

fn require_reap_proof(same_boot: bool, reap_pending: bool) -> io::Result<()> {
    if same_boot && reap_pending {
        return Err(io::Error::other("terminal child reap remains unproven"));
    }
    Ok(())
}

fn named_absent(root: &OwnedFd, name: &str) -> bool {
    matches!(
        openat(root, name, directory_flags(), Mode::empty()),
        Err(rustix::io::Errno::NOENT)
    )
}

fn check_capacity(count: usize) -> io::Result<()> {
    if count >= state::MAX_RECORDS {
        return Err(io::Error::other(
            "terminal launcher custody capacity exhausted",
        ));
    }
    Ok(())
}

fn required_owned(
    root: &OwnedFd,
    name: &str,
    expected: Option<Identity>,
) -> io::Result<Option<OwnedFd>> {
    let dir = open_owned(root, name, expected)?;
    if dir.is_none() && expected.is_some() {
        return Err(io::Error::other(
            "recorded terminal custody moved or disappeared",
        ));
    }
    Ok(dir)
}

fn verify_cgroup(
    root: &OwnedFd,
    name: &str,
    record: &OwnedRecord,
    same_boot: bool,
) -> io::Result<Option<OwnedFd>> {
    if !same_boot {
        // The original kernel cgroup is gone, but a new object is foreign.
        return open_owned(root, name, None);
    }
    if record.root != Identity::from_fd(root)? {
        return Err(io::Error::other("terminal recovery delegated root changed"));
    }
    required_owned(root, name, record.leaf)
}

fn group_name(id: &str) -> String {
    format!("terminal-{id}")
}

fn open_workspace(path: &Path) -> io::Result<OwnedFd> {
    let dir = open(path, directory_flags(), Mode::empty())?;
    let metadata = File::from(dir.try_clone()?).metadata()?;
    if path.canonicalize()? != path
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::other(
            "terminal workspace root is not private and canonical",
        ));
    }
    Ok(dir)
}

pub(super) fn directory_flags() -> OFlags {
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

#[cfg(test)]
#[test]
fn moved_workspace_is_emptied_by_descriptor_and_never_accepted_as_absent() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = open(dir.path(), directory_flags(), Mode::empty())?;
    let workspace = dir.path().join("lease");
    let moved = dir.path().join("moved");
    std::fs::create_dir(&workspace)?;
    std::fs::create_dir(workspace.join("nested"))?;
    std::fs::write(workspace.join("nested/owned"), b"remove")?;
    let opened = open(&workspace, directory_flags(), Mode::empty())?;
    let identity = Identity::from_fd(&opened)?;
    std::fs::rename(&workspace, &moved)?;
    assert!(required_owned(&root, "lease", Some(identity)).is_err());
    std::fs::create_dir(&workspace)?;
    workspace::empty(&opened)?;
    assert!(check_named(&root, "lease", &opened).is_err());
    assert!(required_owned(&root, "lease", Some(identity)).is_err());
    assert!(workspace.is_dir());
    assert!(moved.is_dir());
    workspace::verify_empty(&opened)?;
    Ok(())
}

#[cfg(test)]
fn recovery_fixture(base: &Path) -> io::Result<Cgroups> {
    let state_dir = base.join("state");
    let group_dir = base.join("group");
    let workspace_path = base.join("work");
    for path in [&state_dir, &group_dir, &workspace_path] {
        rustix::fs::mkdir(path, Mode::RWXU)?;
    }
    Ok(Cgroups {
        scope: ExecutionScope::Isolated,
        root: open(&group_dir, directory_flags(), Mode::empty())?,
        workspace_root: Some(open_workspace(&workspace_path)?),
        owner_cwd: None,
        workspace_path,
        root_path: group_dir,
        root_proc_path: "/fixture".into(),
        boot: state::boot_id()?,
        state: state::fixture(state_dir)?,
        unreaped: Mutex::new(BTreeMap::new()),
        allocating: Mutex::new(()),
        pending: Mutex::new(BTreeSet::new()),
    })
}

#[cfg(test)]
fn recovery_record(groups: &Cgroups, id: &str, reap_pending: bool) -> io::Result<OwnedRecord> {
    let name = group_name(id);
    let group = groups.root_path.join(&name);
    let work = groups.workspace_path.join(&name);
    rustix::fs::mkdir(&group, Mode::RWXU)?;
    rustix::fs::mkdir(&work, Mode::RWXU)?;
    // These controls exercise recovery's identity, write and ordering logic.
    // They stand in for cgroupfs and do not simulate kernel process termination.
    std::fs::write(group.join("cgroup.kill"), b"0")?;
    std::fs::write(group.join("cgroup.events"), b"populated 0\n")?;
    Ok(OwnedRecord {
        scope: ExecutionScope::Isolated,
        boot: groups.boot.clone(),
        root: Identity::from_fd(&groups.root)?,
        leaf: Some(Identity::from_fd(File::open(group)?)?),
        leaf_empty: false,
        reap_pending,
        workspace_root: Some(Identity::from_fd(groups.workspace_root()?)?),
        workspace: Some(Identity::from_fd(File::open(work)?)?),
        _legacy_workspace_cleanup: false,
        complete: false,
    })
}

#[cfg(test)]
#[test]
fn matching_journal_name_and_activity_on_an_ordinary_directory_give_no_observation()
-> io::Result<()> {
    let root = tempfile::tempdir()?;
    let groups = recovery_fixture(root.path())?;
    let id = "0123456789abcdef0123456789abcdef";
    let row = recovery_record(&groups, id, true)?;
    groups.state.put(id, &row)?;
    let group = groups.root_path.join(group_name(id));
    std::fs::write(group.join("cpu.stat"), "usage_usec 1\n")?;
    std::fs::write(group.join("cgroup.events"), "populated 1\n")?;
    assert!(groups.activity_file(id)?.1.is_none());
    std::fs::rename(&group, root.path().join("old"))?;
    std::fs::create_dir(&group)?;
    std::fs::write(group.join("cpu.stat"), "usage_usec 1\n")?;
    assert!(groups.activity_file(id).is_err());
    Ok(())
}

#[cfg(test)]
#[test]
fn owner_host_recovery_refuses_to_kill_a_repopulated_empty_record() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let mut groups = recovery_fixture(directory.path())?;
    let id = "abcdefabcdefabcdefabcdefabcdefab";
    let mut record = recovery_record(&groups, id, false)?;
    let group = groups.root_path.join(group_name(id));
    record.scope = ExecutionScope::OwnerHost;
    record.workspace_root = None;
    record.workspace = None;
    record.leaf_empty = true;
    groups.scope = ExecutionScope::OwnerHost;
    groups.workspace_root = None;
    std::fs::write(group.join("cgroup.events"), b"populated 1\n")?;
    for complete in [false, true] {
        record.complete = complete;
        groups.state.put(id, &record)?;
        assert!(groups.retry_cleanup(id).is_err());
        assert_eq!(std::fs::read(group.join("cgroup.kill"))?, b"0");
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn restart_attempts_all_verified_kills_before_reporting_unresolved_custody() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let groups = recovery_fixture(directory.path())?;
    let first = "11111111111111111111111111111111";
    let second = "22222222222222222222222222222222";
    let first_row = recovery_record(&groups, first, true)?;
    let mut second_row = recovery_record(&groups, second, false)?;
    second_row.workspace_root = Some(first_row.root);
    groups.state.put(first, &first_row)?;
    groups.state.put(second, &second_row)?;
    std::fs::write(directory.path().join("state/malformed.json"), b"{}")?;
    assert_eq!(
        groups.recover().expect_err("unproven custody").to_string(),
        "3 terminal launcher recovery records unresolved"
    );
    for id in [first, second] {
        let marker = groups.root_path.join(group_name(id)).join("cgroup.kill");
        assert_eq!(std::fs::read(marker)?, b"1");
        assert!(groups.state.contains(id)?);
        assert!(!groups.cleaned(id));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn legacy_workspace_cleanup_intent_is_not_removal_evidence() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let groups = recovery_fixture(directory.path())?;
    let id = "11111111111111111111111111111111";
    let mut row = serde_json::to_value(recovery_record(&groups, id, false)?)?;
    row["workspace_cleanup"] = true.into();
    groups.state.put(id, &row)?;
    let work = groups.workspace_path.join(group_name(id));
    std::fs::write(work.join("private"), b"owned")?;
    let moved = directory.path().join("moved");
    std::fs::rename(work, &moved)?;
    assert!(groups.recover().is_err());
    assert_eq!(std::fs::read(moved.join("private"))?, b"owned");
    assert!(groups.state.contains(id)?);
    assert!(!groups.cleaned(id));
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "requires a dedicated unprivileged kernel process"]
fn undisclosed_lease_reaps_from_the_local_retry_queue() -> io::Result<()> {
    use std::process::{Command, Stdio};

    assert_ne!(rustix::process::geteuid().as_raw(), 0);
    let directory = tempfile::tempdir()?;
    let groups = recovery_fixture(directory.path())?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let record = recovery_record(&groups, &id, true)?;
    groups.state.put(&id, &record)?;
    let (child, stdio) = LinuxProcess::spawn(
        Command::new("/usr/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null()),
    )
    .map_err(other)?;
    let readiness = child.readiness_fd().map_err(other)?;
    groups
        .unreaped
        .lock()
        .map_err(other)?
        .insert(id.clone(), child);
    groups.schedule_cleanup(&id);
    assert!(!groups.cleaned(&id));
    groups.retry_pending();
    assert!(groups.unreaped.lock().map_err(other)?.contains_key(&id));
    assert!(
        groups
            .state
            .get::<OwnedRecord>(&id)?
            .is_some_and(|row| row.reap_pending)
    );
    drop(stdio);
    let mut exit = [rustix::event::PollFd::new(
        &readiness,
        rustix::event::PollFlags::IN,
    )];
    let timeout = Duration::from_secs(2).try_into().map_err(other)?;
    assert_eq!(rustix::event::poll(&mut exit, Some(&timeout))?, 1);
    // No RECOVER RPC for this ID was needed to invoke the second attempt.
    groups.retry_pending();
    assert!(!groups.unreaped.lock().map_err(other)?.contains_key(&id));
    assert!(groups.pending.lock().map_err(other)?.is_empty());
    assert!(groups.cleaned(&id));
    assert!(
        groups
            .state
            .get::<OwnedRecord>(&id)?
            .is_some_and(|row| row.complete && !row.reap_pending)
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn unavailable_workspace_root_does_not_skip_verified_cgroup_termination() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let mut groups = recovery_fixture(directory.path())?;
    let id = "11111111111111111111111111111111";
    groups
        .state
        .put(id, &recovery_record(&groups, id, false)?)?;
    groups.workspace_root = None;
    assert!(groups.recover().is_err());
    let control = groups.root_path.join(group_name(id)).join("cgroup.kill");
    assert_eq!(std::fs::read(control)?, b"1");
    assert!(groups.state.contains(id)?);
    Ok(())
}

#[cfg(test)]
#[test]
fn completed_tombstones_are_empty_and_count_against_capacity() -> io::Result<()> {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir()?;
    let groups = recovery_fixture(directory.path())?;
    let id = "11111111111111111111111111111111";
    let record = recovery_record(&groups, id, false)?;
    let outside = directory.path().join("unrelated");
    std::fs::write(&outside, b"preserve")?;
    let work = groups.workspace_path.join(group_name(id));
    std::fs::create_dir(work.join("nested"))?;
    std::fs::write(work.join("nested/private"), b"remove")?;
    symlink(&outside, work.join("link"))?;
    groups.state.put(id, &record)?;
    groups.recover()?;
    assert!(groups.cleaned(id));
    assert!(work.is_dir());
    assert_eq!(std::fs::read(outside)?, b"preserve");
    let completed = groups
        .state
        .get::<OwnedRecord>(id)?
        .ok_or_else(|| io::Error::other("expected tombstone journal"))?;
    assert!(completed.complete);

    for index in 1..state::MAX_RECORDS {
        assert!(groups.check_available().is_ok());
        groups.state.put(&format!("{index:032x}"), &completed)?;
    }
    assert!(groups.check_available().is_err());
    let refused = groups.create("22222222222222222222222222222222");
    let Err(error) = refused else {
        return Err(io::Error::other(
            "exhausted profile allocated another lease",
        ));
    };
    assert_eq!(
        error.to_string(),
        "terminal launcher custody capacity exhausted"
    );
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "requires a dedicated unprivileged kernel process"]
fn mode_zero_workspace_content_does_not_fence_the_profile() -> io::Result<()> {
    use rustix::fs::fchmod;

    assert_ne!(rustix::process::geteuid().as_raw(), 0);
    let directory = tempfile::tempdir()?;
    let groups = recovery_fixture(directory.path())?;
    let id = "11111111111111111111111111111111";
    let record = recovery_record(&groups, id, false)?;
    let work = groups.workspace_path.join(group_name(id));
    let blocked = work.join("blocked");
    std::fs::create_dir(&blocked)?;
    std::fs::write(blocked.join("private"), b"remove")?;
    let blocked_fd = File::open(&blocked)?;
    fchmod(&blocked_fd, Mode::empty())?;
    assert_eq!(
        std::fs::read_dir(&blocked).err().map(|error| error.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );
    groups.state.put(id, &record)?;
    let attempt = groups.recover();
    // Recover fixture access on a failed assertion so the temp tree can be removed.
    if attempt.is_err() {
        fchmod(&blocked_fd, Mode::RWXU)?;
    }
    attempt?;
    assert!(groups.cleaned(id));
    assert!(groups.check_available().is_ok());
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "requires a dedicated unprivileged kernel process"]
fn creation_permission_loss_is_checked_after_killing_verified_groups() -> io::Result<()> {
    use rustix::fs::fchmod;

    assert_ne!(rustix::process::geteuid().as_raw(), 0);
    let directory = tempfile::tempdir()?;
    let groups = recovery_fixture(directory.path())?;
    let id = "11111111111111111111111111111111";
    groups
        .state
        .put(id, &recovery_record(&groups, id, false)?)?;
    let root = groups.root.try_clone()?;
    let creation = groups.root_path.join("new");
    let control = groups.root_path.join(group_name(id)).join("cgroup.kill");
    fchmod(&root, Mode::RUSR | Mode::XUSR)?;
    // The pinned root and child remain traversable. The exact leaf's own
    // control stays writable while parent mkdir now fails with EACCES.
    let startup = groups.finish_startup(None, || {
        assert_eq!(std::fs::read(&control)?, b"1");
        std::fs::create_dir(&creation)?;
        Ok("/test".into())
    });
    fchmod(&root, Mode::RWXU)?;
    let Err(refusal) = startup else {
        return Err(io::Error::other(
            "startup ignored unavailable creation permission",
        ));
    };
    assert_eq!(refusal.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(std::fs::read(control)?, b"1");
    assert!(!creation.exists());
    Ok(())
}
