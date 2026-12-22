//! Optional, unprivileged integration case for a sealed disposable guest.
//! The observer checks the image identity, enables the one-shot test and
//! delegates a fresh, empty systemd unit. No missing capability is a skip.
//! The canary and control files are test artifacts, never production tools.

#![cfg(all(target_os = "linux", feature = "bwrap"))]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::num::NonZeroU64;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use harw_job_executor_bwrap::BwrapExecutor;
use harw_job_runtime::{
    Coordinator, CoordinatorConfig, EnforcementState, HostReport, JobResult, JobSpec,
    JobSpecEnvelope, LifecycleState, LinuxExecutor, LinuxExecutorOptions, LinuxSandboxBackend,
    Persistence, ResourceRequest, RunnerId, SandboxProfileName, SandboxReport, SandboxRequirement,
    SubmitOptions, spec::CpuBandwidth,
};
use harw_job_store::FsJobRecordStore;

const SCRATCH: &str = "/opt/harw-analysis-guest";
const GROUP: &str = "/sys/fs/cgroup/system.slice/harw-analysis-guest.service";
const LAUNCHER: &str = "/usr/local/bin/harw-job-exec";
const JQ: &str = "/usr/bin/jq";
const BWRAP: &str = "/usr/bin/bwrap";
const CANARY: &str = "/usr/bin/harw-analysis-canary";
const CONTROL: &str = "/usr/share/harw-analysis-control";
const SUCCESS: &[u8] =
    b"analysis-canary-v1:read-only,unrelated-denied,loopback-denied,locked-privileges\n";

fn context(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

fn protected_file(path: &Path) -> io::Result<()> {
    for parent in path.ancestors().skip(1) {
        let metadata = parent.symlink_metadata()?;
        assert!(metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0);
    }
    let file = path.symlink_metadata()?;
    assert!(file.is_file() && file.uid() == 0 && file.mode() & 0o6022 == 0);
    assert_eq!(file.nlink(), 1);
    Ok(())
}

fn guard() -> io::Result<()> {
    use rustix::process::{getegid, geteuid, getgid, getuid};
    assert_eq!(
        std::env::var("HARW_JOB_RUNTIME_GUEST_ANALYSIS").as_deref(),
        Ok("1")
    );
    assert_ne!(geteuid().as_raw(), 0);
    assert_ne!(getegid().as_raw(), 0);
    assert_eq!(geteuid(), getuid());
    assert_eq!(getegid(), getgid());
    assert_eq!(
        fs::read_to_string("/proc/self/cgroup")?.trim(),
        "0::/system.slice/harw-analysis-guest.service/runner"
    );
    let root = Path::new(SCRATCH);
    let meta = root.symlink_metadata()?;
    assert_eq!(root.canonicalize()?, root);
    assert!(meta.is_dir() && meta.uid() == geteuid().as_raw() && meta.mode() & 0o7777 == 0o700);
    assert!(fs::read_dir(root)?.next().is_none());
    protected_file(&std::env::current_exe()?)?;
    for name in [LAUNCHER, BWRAP, CANARY, JQ, CONTROL] {
        protected_file(Path::new(name))?;
    }
    assert_eq!(fs::read(CONTROL)?, b"synthetic-control-v1\n");
    let group = Path::new(GROUP);
    assert_eq!(group.canonicalize()?, group);
    assert_eq!(group.metadata()?.uid(), geteuid().as_raw());
    assert!(fs::read_to_string(group.join("cgroup.procs"))?.is_empty());
    let host = HostReport::probe_with_cgroup_root(Some(group));
    assert!(host.cgroup_v2_delegated);
    assert!(host.landlock.usable_abi().is_some_and(|abi| abi >= 5));
    assert_ne!(host.user_namespaces, Some(false));
    Ok(())
}

async fn attempt(
    base: &Path,
    workspace: &Path,
    program: &str,
    args: &[&str],
    delegate: bool,
) -> io::Result<JobResult> {
    let dir = tempfile::tempdir_in(base)?;
    let plans = tempfile::tempdir_in(dir.path())?;
    let bwrap = BwrapExecutor::from_executable(PathBuf::from(BWRAP))
        .with_tmpfs_size(NonZeroU64::new(4 << 20).ok_or_else(|| context("empty scratch"))?)
        .with_offline_analysis_program(PathBuf::from(program));
    let executor = LinuxExecutor::new(LinuxExecutorOptions {
        sandbox: LinuxSandboxBackend::BwrapTrampoline {
            bwrap,
            trampoline: PathBuf::from(LAUNCHER),
            plan_dir: plans.path().to_path_buf(),
        },
        cgroup_root: delegate.then(|| PathBuf::from(GROUP)),
        ..LinuxExecutorOptions::default()
    })
    .map_err(context)?;
    let store = FsJobRecordStore::create_ambient(&dir.path().join("store")).map_err(context)?;
    let runner = RunnerId::new("analysis-guest").map_err(context)?;
    let mut config = CoordinatorConfig::new(runner, workspace.to_path_buf());
    config.retry.max_attempts = 1;
    config.output_capture.head_bytes = 1024;
    config.output_capture.tail_bytes = 0;
    let coordinator = Coordinator::new(store, executor, config).map_err(context)?;
    let spec = JobSpec::command(program)
        .args(args.iter().copied())
        .sandbox(SandboxProfileName::ReadOnlyAnalysis)
        .sandbox_requirement(SandboxRequirement::Required)
        .resources(ResourceRequest {
            memory_max: Some(128 << 20),
            pids_max: Some(16),
            cpu_max: Some(CpuBandwidth::cpus(1)),
            wall_timeout: Some(jiff::SignedDuration::from_secs(10)),
            cpu_time_max: Some(4),
            file_size_max: Some(1 << 20),
            open_files_max: Some(64),
            require_rlimits: true,
            ..ResourceRequest::default()
        })
        .build()
        .map_err(context)?;
    let input = JobSpecEnvelope::new(spec).map_err(context)?;
    let options = SubmitOptions {
        persistence: Persistence::MetadataOnly,
        ..SubmitOptions::default()
    };
    let (handle, _) = coordinator
        .submit_with(input, options)
        .await
        .map_err(context)?;
    let job = handle.id().clone();
    let attempt = handle.attempt_id().clone();
    let result = tokio::time::timeout(Duration::from_secs(35), handle.wait())
        .await
        .map_err(context)?
        .map_err(context)?;
    let durable = coordinator
        .finalized_attempt(&job, &attempt)
        .map_err(context)?
        .ok_or_else(|| context("no matching finalized record"))?;
    assert_eq!(result.job_id, job);
    assert_eq!(result.attempt_id, attempt);
    assert_eq!(durable.job_id, job);
    assert_eq!(durable.attempt_id, attempt);
    assert_eq!(durable.state, result.state);
    assert_eq!(durable.exit, result.exit);
    assert_eq!(durable.sandbox, result.sandbox);
    assert_eq!(durable.cancellation, result.cancellation);
    assert!(!result.recovered && result.cancellation.is_none());
    assert!(!result.output_truncated && result.stderr.is_empty());
    assert_eq!((result.stdout_omitted, result.stderr_omitted), (0, 0));
    assert!(fs::read_dir(plans.path())?.next().is_none());
    Ok(result)
}

fn enforced(result: &JobResult, stdout: &[u8]) {
    assert!(result.is_success());
    assert_eq!(result.stdout, stdout);
    assert_eq!(
        result.sandbox,
        Some(SandboxReport::uniform(EnforcementState::Enforced))
    );
}

#[tokio::test]
#[ignore = "requires an explicitly armed, sealed analysis guest and a delegated service"]
async fn required_analysis_enforces_the_guest_boundary() -> io::Result<()> {
    guard()?;
    let dir = tempfile::tempdir_in(SCRATCH)?;
    let evidence = tempfile::tempdir_in(dir.path())?;
    let input = evidence.path().join("evidence.json");
    let write = evidence.path().join("write-check");
    File::create_new(&write)?.sync_all()?;
    fs::remove_file(&write)?;

    // The control remains live for the entire job. A failed connect is only
    // meaningful after proving the unconfined user can reach this listener.
    let server = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
    let addr = server.local_addr()?;
    assert!(addr.port() >= 1024);
    let peer = TcpStream::connect_timeout(&addr, Duration::from_secs(1))?;
    let (accepted, source) = server.accept()?;
    assert_eq!(source, peer.local_addr()?);
    drop((accepted, peer));
    server.set_nonblocking(true)?;

    let bytes = format!("{{\"port\":{}}}\n", addr.port());
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o400)
        .open(&input)?;
    file.write_all(bytes.as_bytes())?;
    file.sync_all()?;
    drop(file);
    let blocked = attempt(dir.path(), evidence.path(), CANARY, &[], false).await?;
    assert_eq!(blocked.state, LifecycleState::Failed);
    assert!(blocked.exit.is_none() && blocked.sandbox.is_none() && blocked.stdout.is_empty());
    assert!(blocked.reason.as_deref().is_some_and(|reason|
        reason.contains("offline analysis requires a private workspace, delegated cgroup and enforced limits")));
    let probe = attempt(dir.path(), evidence.path(), CANARY, &[], true).await?;
    enforced(&probe, SUCCESS);
    assert!(
        server
            .accept()
            .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
    );
    assert!(!write.try_exists()?);
    assert_eq!(fs::read(&input)?, bytes.as_bytes());
    assert_eq!(fs::read(CONTROL)?, b"synthetic-control-v1\n");

    // Exercise the real dynamic parser and library layout separately. This
    // does not issue an assistant grant or count as an operator-approved job.
    let jq = attempt(
        dir.path(),
        evidence.path(),
        JQ,
        &[
            "--compact-output",
            "--exit-status",
            ".port >= 1024 and .port <= 65535",
            "evidence.json",
        ],
        true,
    )
    .await?;
    enforced(&jq, b"true\n");
    assert_eq!(fs::read(&input)?, bytes.as_bytes());
    assert_eq!(fs::read_dir(evidence.path())?.count(), 1);
    Ok(())
}
