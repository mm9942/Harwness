//! Fixed production analysis environment. Only signed-off host and profile
//! layers select the delegated cgroup and trampoline. Neither CWD nor PATH
//! participates. A missing backend is terminal for this request.

#[cfg(test)]
mod tests;

use harw_fsutil::{
    OpenMode, ensure_private_regular, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow,
    open_nofollow, read_dir_names, same_file_at, unlink_at,
};
use harw_job_runtime::{
    BackendKind, BackendPreferences, BackendRequest, Coordinator, CoordinatorConfig,
    EnforcementState, ExecutableSource, HostReport, JobScope, LinuxExecutor, LinuxExecutorOptions,
    LinuxSandboxBackend, RunnerId, host::cgroup_path_below_mount, predicted_dimensions,
    select_backend,
};
use harw_job_store::FsJobRecordStore;
use harw_session_host::HostError;
use harw_types::{ApprovalActor, ContentDigest, WorkspaceId};
use serde::Serialize;
use std::{
    fs::File,
    io::{Read, Write},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use zeroize::Zeroizing;

use super::{
    AnalysisRunner, PARSER, Result, SCRATCH_BYTES, Session, denied, digest, failure, now,
    payload::{Input, MAX_SNAPSHOT_BYTES},
};
use crate::personal_uia_provision::{open_private, private_child};

const INPUT: &str = "evidence.json";
const MAX_TOOL_BYTES: u64 = 256 << 20;
const DIRECTORY: &str = "dod-analysis-";
/// No job lives this long. An older document was left behind by a crash.
const LEFTOVER_SECS: i64 = 300;

#[derive(Clone, PartialEq, Eq, Serialize)]
pub(super) struct Platform {
    parser: ContentDigest,
    trampoline: ContentDigest,
    bwrap: ContentDigest,
    cgroup: ContentDigest,
    landlock_abi: u8,
}

pub(super) struct Environment {
    pub platform: Platform,
    backend: LinuxSandboxBackend,
    cgroup: PathBuf,
    files: PlatformFiles,
}

struct Tool {
    path: PathBuf,
    file: File,
    changed: (i64, i64),
    allow_installed_user: bool,
}

pub(super) struct PlatformFiles {
    cgroup: PathBuf,
    root: File,
    tools: [Tool; 3],
}

impl PlatformFiles {
    pub(super) fn verify(&self) -> Result<()> {
        if !unprivileged()
            || self.cgroup.canonicalize()? != self.cgroup
            || !same_identity(&self.root, &File::from(open_dir_nofollow(&self.cgroup)?))?
        {
            return Err(unavailable());
        }
        for tool in &self.tools {
            let current = open_tool(&tool.path, tool.allow_installed_user)?;
            let observed = current.metadata()?;
            if !same_identity(&tool.file, &current)?
                || (observed.ctime(), observed.ctime_nsec()) != tool.changed
            {
                return Err(unavailable());
            }
        }
        Ok(())
    }
}

pub(super) fn same_identity(first: &File, second: &File) -> std::io::Result<bool> {
    let a = first.metadata()?;
    let b = second.metadata()?;
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

fn unavailable() -> HostError {
    denied(
        "Analyse benötigt ein unprivilegiertes Konto, jq, BwrapTrampoline, Landlock ABI 5 und eine delegierte cgroup v2.",
    )
}

fn open_tool(path: &Path, allow_installed_user: bool) -> Result<File> {
    let uid = rustix::process::geteuid().as_raw();
    let trusted = |owner: u32| owner == 0 || (allow_installed_user && owner == uid);
    if !path.is_absolute() || path.canonicalize()? != path {
        return Err(unavailable());
    }
    for parent in path.ancestors().skip(1) {
        let metadata = parent.symlink_metadata()?;
        if !metadata.is_dir() || !trusted(metadata.uid()) || metadata.mode() & 0o022 != 0 {
            return Err(unavailable());
        }
    }
    let file = open_nofollow(path, OpenMode::read_only())?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.len() == 0
        || meta.len() > MAX_TOOL_BYTES
        || !trusted(meta.uid())
        || meta.mode() & 0o6022 != 0
        || meta.mode() & 0o111 == 0
    {
        return Err(unavailable());
    }
    Ok(file)
}

fn tool(path: &Path, allow_installed_user: bool) -> Result<(ContentDigest, Tool)> {
    let file = open_tool(path, allow_installed_user)?;
    let meta = file.metadata()?;
    let mut hasher = blake3::Hasher::new();
    let read = std::io::copy(&mut (&file).take(MAX_TOOL_BYTES + 1), &mut hasher)?;
    let checked = file.metadata()?;
    if read != meta.len()
        || checked.len() != read
        || (checked.ctime(), checked.ctime_nsec()) != (meta.ctime(), meta.ctime_nsec())
    {
        return Err(unavailable());
    }
    Ok((
        digest(&(path, meta.dev(), meta.ino(), hasher.finalize().as_bytes()))?,
        Tool {
            path: path.to_owned(),
            file,
            changed: (meta.ctime(), meta.ctime_nsec()),
            allow_installed_user,
        },
    ))
}

/// Identity and handle of a system program which only root can change.
pub(in crate::personal_uia_defense) fn trusted_tool(path: &Path) -> Result<(ContentDigest, File)> {
    tool(path, false).map(|(identity, tool)| (identity, tool.file))
}

/// Removes documents which a crash left in a job directory, because they can
/// hold evidence in the clear. True only if none is left, a younger one can
/// still belong to a running job.
pub(in crate::personal_uia_defense) fn discard_leftovers(remote: &File) -> Result<bool> {
    let mut clear = true;
    for name in read_dir_names(remote.as_fd())? {
        if name
            .to_str()
            .is_some_and(|name| name.starts_with(DIRECTORY))
        {
            clear &= discard(remote, Path::new(&name)).unwrap_or(false);
        }
    }
    Ok(clear)
}

fn discard(remote: &File, directory: &Path) -> std::io::Result<bool> {
    let input = Path::new(INPUT);
    let opened = open_dir_at(remote.as_fd(), directory)
        .and_then(|root| open_dir_at(root.as_fd(), Path::new("input")))
        .and_then(|workspace| {
            let file = open_beneath(workspace.as_fd(), input, OpenMode::read_only())?;
            Ok((workspace, file))
        });
    let (workspace, file) = match opened {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        other => other?,
    };
    if now().saturating_sub(file.metadata()?.mtime()) <= LEFTOVER_SECS
        || !same_file_at(workspace.as_fd(), input, &file)?
    {
        return Ok(false);
    }
    unlink_at(workspace.as_fd(), input)?;
    workspace.sync_all()?;
    Ok(true)
}

fn unprivileged() -> bool {
    use rustix::process::{getegid, geteuid, getgid, getuid};
    if getuid().as_raw() == 0
        || getgid().as_raw() == 0
        || getuid() != geteuid()
        || getgid() != getegid()
    {
        return false;
    }
    let Ok(file) = File::open("/proc/self/status") else {
        return false;
    };
    let mut status = String::new();
    file.take(64 * 1024).read_to_string(&mut status).is_ok()
        && ["CapInh:", "CapEff:", "CapPrm:", "CapAmb:"]
            .iter()
            .all(|prefix| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix(*prefix))
                    .is_some_and(|bits| u64::from_str_radix(bits.trim(), 16) == Ok(0))
            })
}

impl Environment {
    pub fn inspect(session: &Session<'_>) -> Result<Self> {
        if !unprivileged() {
            return Err(unavailable());
        }
        let profile = harw_home::profile_dir(&session.home, session.target.profile_name())
            .map_err(|_| unavailable())?;
        let jobs = harw_ops::dod_model::trusted_config(&session.home, &profile)
            .map_err(|_| unavailable())?
            .harness
            .jobs;
        let cgroup = jobs.cgroup_root.ok_or_else(unavailable)?;
        if cgroup_path_below_mount(&cgroup).is_none() || cgroup.canonicalize()? != cgroup {
            return Err(unavailable());
        }
        let root = File::from(open_dir_nofollow(&cgroup)?);
        let pinned = root.metadata()?;
        let host = HostReport::probe_with_cgroup_root(Some(&cgroup));
        let kind = BackendKind::BwrapTrampoline;
        if !host.cgroup_v2_delegated
            || predicted_dimensions(kind, &host, true)
                .iter()
                .any(|(_, state)| *state != EnforcementState::Enforced)
        {
            return Err(unavailable());
        }
        let selection = select_backend(
            &host,
            &BackendPreferences {
                request: BackendRequest::Only(kind),
                needs_network: false,
                // Pure preview. At launch a new, empty private plans directory
                // outside the input workspace replaces this directory.
                plan_dir: Some(session.target.remote_dir().to_owned()),
                trampoline: jobs
                    .trampoline
                    .map(ExecutableSource::Path)
                    .unwrap_or_default(),
                ..BackendPreferences::default()
            },
        );
        let LinuxSandboxBackend::BwrapTrampoline {
            bwrap, trampoline, ..
        } = &selection.backend
        else {
            return Err(unavailable());
        };
        let (parser, parser_file) = tool(Path::new(PARSER), false).map_err(|_| unavailable())?;
        let (bwrap, bwrap_file) = tool(bwrap.executable(), false).map_err(|_| unavailable())?;
        let (trampoline, exec_file) = tool(trampoline, true).map_err(|_| unavailable())?;
        let platform = Platform {
            parser,
            bwrap,
            trampoline,
            cgroup: digest(&(&cgroup, pinned.dev(), pinned.ino()))?,
            landlock_abi: host.landlock.usable_abi().ok_or_else(unavailable)?,
        };
        Ok(Self {
            platform,
            files: PlatformFiles {
                cgroup: cgroup.clone(),
                root,
                tools: [parser_file, bwrap_file, exec_file],
            },
            cgroup,
            backend: selection.backend,
        })
    }

    pub fn coordinator(
        self,
        session: &Session<'_>,
        directory: &Path,
        plan: ContentDigest,
        max_output: usize,
        gate: Arc<OnceLock<super::launch::Release>>,
    ) -> Result<AnalysisRunner> {
        let LinuxSandboxBackend::BwrapTrampoline {
            bwrap, trampoline, ..
        } = self.backend
        else {
            return Err(unavailable());
        };
        let workspace = directory.join("input");
        let plans = directory.join("plans");
        let jobs = directory.join("jobs");
        for path in [&workspace, &plans, &jobs] {
            open_private(path)?;
            if path.canonicalize()? != *path {
                return Err(unavailable());
            }
        }
        let sandbox = LinuxSandboxBackend::BwrapTrampoline {
            bwrap: bwrap
                .with_tmpfs_size(NonZeroU64::new(SCRATCH_BYTES).ok_or_else(unavailable)?)
                .with_offline_analysis_program(PathBuf::from(PARSER)),
            trampoline,
            plan_dir: plans,
        };
        let linux = LinuxExecutor::new(LinuxExecutorOptions {
            sandbox,
            cgroup_root: Some(self.cgroup),
            ..LinuxExecutorOptions::default()
        })
        .map_err(|_| unavailable())?;
        let executor = super::launch::Executor {
            linux,
            gate,
            platform: self.files,
        };
        let runner = RunnerId::new(super::RUNNER).map_err(|_| failure())?;
        let mut config = CoordinatorConfig::new(runner, workspace);
        config.scope = scope(session, plan)?;
        config.retry.max_attempts = 1;
        config.output_capture.head_bytes = max_output;
        config.output_capture.tail_bytes = 0;
        let store = FsJobRecordStore::create_ambient(&jobs).map_err(|_| failure())?;
        Coordinator::new(store, executor, config).map_err(|_| failure())
    }
}

pub(super) fn scope(session: &Session<'_>, plan: ContentDigest) -> Result<JobScope> {
    Ok(JobScope::new(
        session.target.member().tenant.clone(),
        WorkspaceId::try_from_str(format!("dod-{plan}")).map_err(|_| failure())?,
        ApprovalActor::Operator {
            id: session.target.member().device.as_str().to_owned(),
        },
    ))
}

pub(super) fn name(plan: ContentDigest) -> String {
    format!("{DIRECTORY}{plan}")
}

/// Only this directory is bound read-only into the sandbox. The job store,
/// plans, device credentials and the rest of the profile stay outside it.
pub(super) struct Artifact {
    pub directory: PathBuf,
    root: File,
    plans: File,
    jobs: File,
    workspace: File,
    original: File,
}

impl Artifact {
    pub fn create(
        session: &Session<'_>,
        remote: &File,
        plan: ContentDigest,
        input: &Input,
    ) -> Result<Self> {
        let root = name(plan);
        if !mkdir_at(remote.as_fd(), Path::new(&root), 0o700)? {
            return Err(denied(
                "Für diesen Plan existiert bereits eine Analyse. Originalbeleg prüfen.",
            ));
        }
        remote.sync_all()?;
        let directory = session.target.remote_dir().join(&root);
        if directory.canonicalize()? != directory
            || [
                "/tmp", "/usr", "/lib", "/lib64", "/dev", "/etc", "/proc", "/sys",
            ]
            .iter()
            .any(|path| directory.starts_with(path))
        {
            return Err(unavailable());
        }
        let dir = open_private(&directory)?;
        if !same_file_at(remote.as_fd(), Path::new(&root), &dir)? {
            return Err(HostError::Revoked);
        }
        Self::prepare(directory, dir, &input.encoded()?)
    }

    fn prepare(directory: PathBuf, root: File, bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_SNAPSHOT_BYTES {
            return Err(failure());
        }
        let jobs = private_child(&root, "jobs")?;
        let plans = private_child(&root, "plans")?;
        let workspace = private_child(&root, "input")?;
        let original = open_beneath(
            workspace.as_fd(),
            Path::new(INPUT),
            OpenMode::write_create_new(0o400),
        )?;
        let artifact = Self {
            directory,
            root,
            jobs,
            plans,
            workspace,
            original,
        };
        (&artifact.original).write_all(bytes)?;
        artifact.original.sync_all()?;
        artifact.workspace.sync_all()?;
        artifact.verify_bytes(bytes)?;
        Ok(artifact)
    }

    pub fn verify(&self, input: &Input) -> Result<()> {
        self.verify_bytes(&input.encoded()?)
    }

    fn verify_bytes(&self, expected: &[u8]) -> Result<()> {
        if self.directory.canonicalize()? != self.directory
            || !same_identity(&self.root, &open_private(&self.directory)?)?
        {
            return Err(HostError::Revoked);
        }
        for (name, original) in [
            ("input", &self.workspace),
            ("plans", &self.plans),
            ("jobs", &self.jobs),
        ] {
            if !same_file_at(self.root.as_fd(), Path::new(name), original)?
                || !same_identity(original, &open_private(&self.directory.join(name))?)?
            {
                return Err(HostError::Revoked);
            }
        }
        let workspace = &self.workspace;
        let name = Path::new(INPUT);
        if read_dir_names(workspace.as_fd())? != [std::ffi::OsString::from(INPUT)]
            || !same_file_at(workspace.as_fd(), name, &self.original)?
        {
            return Err(HostError::Revoked);
        }
        let file = open_beneath(workspace.as_fd(), name, OpenMode::read_only())?;
        ensure_private_regular(&file)?;
        let metadata = file.metadata()?;
        let mut observed = Zeroizing::new(Vec::new());
        (&file)
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut observed)?;
        let after = file.metadata()?;
        if metadata.nlink() != 1
            || metadata.mode() & 0o7777 != 0o400
            || (metadata.ctime(), metadata.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
            || !same_identity(&file, &self.original)?
            || !same_file_at(workspace.as_fd(), name, &file)?
            || observed.as_slice() != expected
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

impl Drop for Artifact {
    fn drop(&mut self) {
        let path = Path::new(INPUT);
        if same_file_at(self.workspace.as_fd(), path, &self.original).unwrap_or(false) {
            let _ = unlink_at(self.workspace.as_fd(), path);
            let _ = self.workspace.sync_all();
        }
    }
}
