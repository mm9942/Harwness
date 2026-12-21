//! Fixed production analysis environment. Only signed-off host and profile
//! layers select the delegated cgroup and trampoline. Neither CWD nor PATH
//! participates. A missing backend is terminal for this request.

use harw_fsutil::{
    OpenMode, ensure_private_regular, mkdir_at, open_beneath, open_dir_nofollow, open_nofollow,
    read_dir_names, same_file_at, unlink_at,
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
};

use super::{
    AnalysisRunner, PARSER, Result, SCRATCH_BYTES, Session, denied, digest, failure, payload::Input,
};
use crate::personal_uia_provision::{open_private, private_child};

const INPUT: &str = "evidence.json";
const MAX_TOOL_BYTES: u64 = 256 << 20;
const MAX_INPUT_BYTES: usize = 2048;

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
}

fn unavailable() -> HostError {
    denied(
        "Analyse benötigt ein unprivilegiertes Konto, jq, BwrapTrampoline, Landlock ABI 5 und eine delegierte cgroup v2.",
    )
}

fn tool(path: &Path, allow_installed_user: bool) -> Result<ContentDigest> {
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
    let mut hasher = blake3::Hasher::new();
    let read = std::io::copy(&mut (&file).take(MAX_TOOL_BYTES + 1), &mut hasher)?;
    let checked = file.metadata()?;
    if read != meta.len()
        || checked.len() != read
        || (checked.ctime(), checked.ctime_nsec()) != (meta.ctime(), meta.ctime_nsec())
    {
        return Err(unavailable());
    }
    digest(&(path, meta.dev(), meta.ino(), hasher.finalize().as_bytes()))
}

fn unprivileged() -> bool {
    use rustix::process::{getegid, geteuid, getgid, getuid};
    if getuid().as_raw() == 0 || getuid() != geteuid() || getgid() != getegid() {
        return false;
    }
    let Ok(file) = File::open("/proc/self/status") else {
        return false;
    };
    let mut status = String::new();
    file.take(64 * 1024).read_to_string(&mut status).is_ok()
        && ["CapEff:", "CapPrm:", "CapAmb:"].iter().all(|prefix| {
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
        let pinned = File::from(open_dir_nofollow(&cgroup)?).metadata()?;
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
        let platform = Platform {
            parser: tool(Path::new(PARSER), false).map_err(|_| unavailable())?,
            bwrap: tool(bwrap.executable(), false).map_err(|_| unavailable())?,
            trampoline: tool(trampoline, true).map_err(|_| unavailable())?,
            cgroup: digest(&(&cgroup, pinned.dev(), pinned.ino()))?,
            landlock_abi: host.landlock.usable_abi().ok_or_else(unavailable)?,
        };
        Ok(Self {
            platform,
            cgroup,
            backend: selection.backend,
        })
    }

    pub fn coordinator(
        self,
        session: &Session<'_>,
        directory: &Path,
        plan: ContentDigest,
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
        let executor = LinuxExecutor::new(LinuxExecutorOptions {
            sandbox,
            cgroup_root: Some(self.cgroup),
            ..LinuxExecutorOptions::default()
        })
        .map_err(|_| unavailable())?;
        let runner = RunnerId::new("dod-analysis").map_err(|_| failure())?;
        let mut config = CoordinatorConfig::new(runner, workspace);
        config.scope = scope(session, plan)?;
        config.retry.max_attempts = 1;
        config.output_capture.head_bytes = super::payload::MAX_OUTPUT;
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
    format!("dod-analysis-{plan}")
}

/// Only this directory is bound read-only into the sandbox. The job store,
/// plans, device credentials and the rest of the profile stay outside it.
pub(super) struct Artifact {
    pub directory: PathBuf,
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
        private_child(&dir, "jobs")?;
        private_child(&dir, "plans")?;
        let workspace = private_child(&dir, "input")?;
        let bytes = serde_json::to_vec(input).map_err(|_| failure())?;
        if bytes.len() > MAX_INPUT_BYTES {
            return Err(failure());
        }
        let original = open_beneath(
            workspace.as_fd(),
            Path::new(INPUT),
            OpenMode::write_create_new(0o400),
        )?;
        let artifact = Self {
            directory,
            workspace,
            original,
        };
        (&artifact.original).write_all(&bytes)?;
        artifact.original.sync_all()?;
        artifact.workspace.sync_all()?;
        artifact.verify(input)?;
        Ok(artifact)
    }

    pub fn verify(&self, input: &Input) -> Result<()> {
        let workspace = open_private(&self.directory.join("input"))?;
        let name = Path::new(INPUT);
        if read_dir_names(workspace.as_fd())? != [std::ffi::OsString::from(INPUT)]
            || !same_file_at(workspace.as_fd(), name, &self.original)?
        {
            return Err(HostError::Revoked);
        }
        let file = open_beneath(workspace.as_fd(), name, OpenMode::read_only())?;
        ensure_private_regular(&file)?;
        let metadata = file.metadata()?;
        let mut observed = Vec::new();
        file.take((MAX_INPUT_BYTES + 1) as u64)
            .read_to_end(&mut observed)?;
        if metadata.nlink() != 1
            || metadata.mode() & 0o7777 != 0o400
            || observed != serde_json::to_vec(input).map_err(|_| failure())?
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
