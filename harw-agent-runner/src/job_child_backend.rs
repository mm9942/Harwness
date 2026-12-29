//! `JobChildBackend`: [`harw_core::child_backend::ChildBackend`] over a real
//! OS process speaking `harwness.agent-child/v2` on its stdio (see
//! `docs/adr/0001-agent-compiler.md`).
//!
//! # Two ways to run the child process
//! - **Production** ([`JobChildBackend::new`], `S = `[`CurrentExeSpawner`]):
//!   goes through [`harw_tool_job::JobManager::start_piped`] — the child is a
//!   real job (own process group, `stdout.log`/`stderr.log`,
//!   [`harw_tool_job::JobManager::stop`] on cancel), the same machinery
//!   every other job gets, minus the shell-tool permission gate a
//!   job-backed child does not need (its rights come from the protocol's
//!   `Rights` frame, enforced inside the child by `crate::child::run_child`,
//!   not by the launcher). `start_piped` leaves stdin piped instead of null
//!   and tees stdout into `STDOUT_LOG` while also handing this backend a
//!   line stream of it; stderr goes straight into `STDERR_LOG` as for any
//!   other job.
//!
//!   PL-97 E2b: with [`SandboxExecution::Chain`] (config `[sandbox]
//!   execution`, set through [`JobChildBackend::with_execution`]) and the
//!   a canonical workspace root ([`JobChildBackend::with_workspace_root`]) the
//!   child is no host submission any more but a job-runtime request over
//!   that root with the `workspace_build` profile
//!   ([`harw_tool_job::launcher::child_agent_launch`], which also says why
//!   the child process itself is not yet confined and `executed_on_host`
//!   stays `true`). Without a workspace root, or where the job runtime runs
//!   no such requests, the child keeps the previous host submission, logged
//!   once per backend (`runs without cgroup/landlock`).
//!   [`SandboxExecution::Legacy`] keeps the previous submission always; it
//!   stays the safe default of a backend built without a config. The
//!   runner's composition (`crate::context::RunnerContext`) passes the
//!   configured value (`chain` for a compiled agent, which reads no
//!   `[sandbox]` table) and the runner's canonical working directory.
//! - **Tests** ([`JobChildBackend::with_spawner`], no `JobManager`): spawns
//!   [`ChildProcessSpawner::command_for`]'s command itself — a plain
//!   `/bin/sh -c <script>` standing in for a real compiled child, so the
//!   backend's framing/relay/crash/cancel logic is exercised against a real
//!   process without a real bundle or a `JobManager`.
//!
//! # Concurrency
//! [`JobChildBackend::run`] drives one child process per call; several may
//! run concurrently (one per admitted child), each with its own process,
//! stdio pipes and stderr tail buffer.

#[cfg(test)]
use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::child_protocol::FrameReader;
use harw_core::child_backend::{
    ChildBackend, ChildBackendFuture, ChildIo, ChildRunOutcome, ChildRunSpec, ChildRunStatus,
};
use harw_core::child_controller::ChildUsage;
use harw_tool_job::launcher::{PreparedLaunch, SandboxExecution, child_agent_launch};
use harw_tool_job::{
    Caller, JobId, JobManager, JobOrigin, JobOwner, JobSignal, PipedJob, PipedLineError,
    PreparedJob, StartRequest,
};
use harw_types::cancel::CancelReason;
#[cfg(test)]
use tokio::io::AsyncBufReadExt;
#[cfg(test)]
use tokio::io::BufReader;
use tokio::io::{AsyncWrite, AsyncWriteExt};
#[cfg(test)]
use tokio::process::Child;
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::child_protocol::{
    ChildResultStatus, ChildRights, ChildToParent, ChildUsage as WireUsage, FrameReadError,
    MAX_FRAME_BYTES, ParentToChild, decode_line, encode_line, verify_protocol,
};

/// How long the job-managed path waits for the job's own monitor to record
/// an exit code after the protocol stream ends, before giving up on it.
const JOB_EXIT_WAIT: Duration = Duration::from_secs(5);

/// How many trailing stderr lines a crashed child reports in
/// [`ChildRunStatus::Crashed::stderr_tail`].
const STDERR_TAIL_LINES: usize = 32;

/// Builds the not-yet-spawned command for one child. Production always uses
/// [`CurrentExeSpawner`]; tests substitute a plain command (`/bin/sh -c
/// ...`) that stands in for a real compiled child and speaks the protocol by
/// hand, so the backend's framing/relay/crash/cancel logic is exercised
/// against a real process without a real bundle.
pub trait ChildProcessSpawner: Send + Sync {
    /// Returns a `Command` for `agent_id`, with stdin/stdout/stderr left for
    /// [`JobChildBackend`] to pipe and its own process group already set.
    fn command_for(&self, agent_id: &str) -> Command;
}

/// Spawns `std::env::current_exe()` with `--child <agent_id> --child-protocol
/// stdio` (plus `--offline-echo` when the parent runs with it), in its own
/// process group so [`JobChildBackend`] can kill the whole group on cancel
/// instead of leaking grandchildren.
#[derive(Debug, Clone, Default)]
pub struct CurrentExeSpawner {
    /// Passes `--offline-echo` on to every child, so a release-build parent
    /// started with it never has children that call a real provider
    /// (without the flag a release child ignores `HARW_OFFLINE_ECHO`).
    offline_echo: bool,
}

impl ChildProcessSpawner for CurrentExeSpawner {
    fn command_for(&self, agent_id: &str) -> Command {
        let exe = std::env::current_exe()
            .unwrap_or_else(|_| std::path::PathBuf::from("harw-agent-runner"));
        let mut command = child_command(&exe, agent_id, "stdio", self.offline_echo);
        #[cfg(unix)]
        {
            // Own process group (pgid == pid): `cancel` kills the whole
            // group, the same guarantee `harw_tool_job` gives every job.
            command.process_group(0);
        }
        command
    }
}

fn child_command(executable: &Path, agent_id: &str, protocol: &str, offline_echo: bool) -> Command {
    let mut command = Command::new(executable);
    command
        .args(["--child", agent_id, "--child-protocol", protocol])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    if offline_echo {
        command.arg("--offline-echo");
    }
    command
}

/// Builds the encrypted worker's recipe. The broker still submits it through
/// `isolated_worker_launch` and the existing job owner.
#[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
pub(crate) fn prepare_brokered_worker(
    executable: &Path,
    agent_id: &str,
    required: bool,
    offline_echo: bool,
) -> PreparedJob {
    let mut command = child_command(
        executable,
        agent_id,
        crate::brokered_child::BOOTSTRAP_PROTOCOL,
        offline_echo,
    );
    command
        .env_clear()
        .env("HARW_HOME", "/tmp/harw-worker")
        .env("HARW_EMBEDDED_CHILD_TRANSPORT_PROFILE", "local-broker");
    if required {
        command.env("HARW_EMBEDDED_TRANSPORT_PROFILE", "local-broker");
    }
    PreparedJob {
        command,
        executed_on_host: false,
        env_cleared: true,
    }
}

/// [`ChildBackend`] that runs each child as a separate OS process speaking
/// `harwness.agent-child/v2` — as a real job through `harw_tool_job::JobManager`
/// in production, or spawned directly in tests (see module docs).
pub struct JobChildBackend<S: ChildProcessSpawner = CurrentExeSpawner> {
    spawner: S,
    parent: Option<Arc<harw_runtime::EmbeddedAgent>>,
    /// `Some`: run through `JobManager::start_piped` (production — every
    /// child is a job, visible in `job.status`/`job.logs`, `job.stop` kills
    /// its whole process group). `None`: spawn `spawner`'s command directly
    /// and drive/kill it here (the test seam).
    job_manager: Option<Arc<JobManager>>,
    /// How the job-managed path submits the child (PL-97 E2b, module docs).
    execution: SandboxExecution,
    /// The canonical workspace root, the root of a chain
    /// submission (PL-97 E2b, [`Self::with_workspace_root`]).
    workspace_root: Option<std::path::PathBuf>,
    /// Whether the fallback to the host submission was logged already.
    fallback_logged: AtomicBool,
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    brokered_worker: Option<crate::brokered_child::BrokeredWorker>,
}

impl JobChildBackend<CurrentExeSpawner> {
    /// The production backend: runs each child as a job through
    /// `job_manager`. `offline_echo` mirrors the parent's own
    /// `--offline-echo` flag onto every child it starts.
    #[must_use]
    pub fn new(job_manager: Arc<JobManager>, offline_echo: bool) -> Self {
        Self {
            spawner: CurrentExeSpawner { offline_echo },
            job_manager: Some(job_manager),
            parent: None,
            execution: SandboxExecution::default(),
            workspace_root: None,
            fallback_logged: AtomicBool::new(false),
            #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
            brokered_worker: None,
        }
    }
}

impl<S: ChildProcessSpawner> JobChildBackend<S> {
    /// Builds a backend that spawns `spawner`'s command itself, without a
    /// `JobManager` (tests use this with a plain `/bin/sh` command).
    #[must_use]
    #[cfg(test)]
    pub fn with_spawner(spawner: S) -> Self {
        Self {
            spawner,
            job_manager: None,
            parent: None,
            execution: SandboxExecution::default(),
            workspace_root: None,
            fallback_logged: AtomicBool::new(false),
            #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
            brokered_worker: None,
        }
    }

    /// Builds a backend that runs `spawner`'s command as a job through
    /// `job_manager` (tests exercising the job-managed path against a
    /// substitute spawner instead of the real [`CurrentExeSpawner`]).
    #[must_use]
    pub fn with_spawner_and_job_manager(spawner: S, job_manager: Arc<JobManager>) -> Self {
        Self {
            spawner,
            job_manager: Some(job_manager),
            parent: None,
            execution: SandboxExecution::default(),
            workspace_root: None,
            fallback_logged: AtomicBool::new(false),
            #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
            brokered_worker: None,
        }
    }

    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    #[must_use]
    pub(crate) fn with_brokered_worker(
        mut self,
        worker: crate::brokered_child::BrokeredWorker,
    ) -> Self {
        self.brokered_worker = Some(worker);
        self
    }

    /// Bind the currently selected parent, including its inherited ceiling.
    #[must_use]
    pub fn with_parent(mut self, parent: Arc<harw_runtime::EmbeddedAgent>) -> Self {
        self.parent = Some(parent);
        self
    }

    /// Chooses how the job-managed path submits each child (config
    /// `[sandbox] execution`, PL-97 E2b, module docs). Default
    /// [`SandboxExecution::Legacy`], the previous host submission, the safe
    /// fallback where no config exists; the runner's composition passes the
    /// configured value.
    #[must_use]
    pub fn with_execution(mut self, execution: SandboxExecution) -> Self {
        self.execution = execution;
        self
    }

    /// The canonical workspace root, the root and working directory of
    /// every chain submission (PL-97 E2b). The backend never falls back to
    /// the process working directory on its own: without a root a
    /// chain-mode child keeps the previous host submission (logged once).
    /// The runner passes its canonical working directory
    /// (`crate::context::child_workspace_root`; a known gap in
    /// `docs/design/mediated-process-execution.md`).
    #[must_use]
    pub fn with_workspace_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.workspace_root = Some(root.into());
        self
    }

    /// The child's launch for [`JobManager::start_piped_launch_with_origin`]:
    /// the chain submission, or the previous host submission (legacy mode,
    /// or a job runtime without workspace requests, logged once).
    fn child_launch(&self, job_manager: &JobManager, prepared: PreparedJob) -> PreparedLaunch {
        let host = |job| PreparedLaunch {
            job,
            warnings: Vec::new(),
            sandboxed: None,
        };
        match self.execution {
            SandboxExecution::Legacy => host(prepared),
            SandboxExecution::Chain => {
                let launch = match &self.workspace_root {
                    Some(root) => child_agent_launch(job_manager, prepared, root),
                    None => Err(Box::new((
                        prepared,
                        "no workspace root is configured".to_owned(),
                    ))),
                };
                self.chain_or_host(launch, host)
            }
        }
    }

    /// The chain launch, or the host submission of the refused job (logged
    /// once per backend).
    fn chain_or_host(
        &self,
        launch: Result<PreparedLaunch, Box<(PreparedJob, String)>>,
        host: impl FnOnce(PreparedJob) -> PreparedLaunch,
    ) -> PreparedLaunch {
        match launch {
            Ok(launch) => launch,
            Err(refused) => {
                let (job, reason) = *refused;
                if !self.fallback_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        %reason,
                        "child agents run without cgroup/landlock: the previous host \
                         submission is used"
                    );
                }
                host(job)
            }
        }
    }
}

use harw_core::child_backend::discovery::{Block as JobBlock, Parent as JobParent};

fn not_started(block: JobBlock) -> ChildRunOutcome {
    ChildRunOutcome {
        status: ChildRunStatus::NotStarted(block),
        text: None,
        usage: ChildUsage::default(),
        continuation: None,
    }
}

impl<S: ChildProcessSpawner> ChildBackend for JobChildBackend<S> {
    fn discover_job(&self, expected: JobParent<'_>) -> Result<(), JobBlock> {
        let parent = self.parent.as_ref().ok_or(JobBlock::Unknown)?;
        if expected.image != parent.digest().to_string() || expected.assignment != parent.assignment() {
            return Err(JobBlock::Denied);
        }
        let manager = self.job_manager.as_ref().ok_or(JobBlock::Unavailable)?;
        match manager.check_capacity() {
            Ok(()) => Ok(()),
            Err(harw_tool_job::JobError::Capacity { max }) => Err(JobBlock::Limit { max }),
            Err(_) => Err(JobBlock::Unavailable),
        }
    }

    fn wants_project_export(&self) -> bool {
        #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
        return self
            .brokered_worker
            .as_ref()
            .is_some_and(|worker| worker.project_export.is_some());
        #[cfg(not(all(target_os = "linux", feature = "eop-local-broker")))]
        false
    }

    fn run<'a>(&'a self, spec: ChildRunSpec, io: &'a dyn ChildIo) -> ChildBackendFuture<'a> {
        Box::pin(async move {
            match &self.job_manager {
                Some(job_manager) => run_job_managed(self, job_manager, spec, io).await,
                #[cfg(test)]
                None => run_direct(&self.spawner, spec, io).await,
                #[cfg(not(test))]
                None => not_started(JobBlock::Unavailable),
            }
        })
    }
}

/// Short label mirroring `harwness_sdk::session::cancel_reason` (private to
/// that crate), used for [`ChildRunStatus::Cancelled::reason`].
fn cancel_reason_label(reason: Option<CancelReason>) -> String {
    match reason {
        Some(CancelReason::User) => "user",
        Some(CancelReason::Parent) => "parent",
        Some(CancelReason::Budget) => "budget",
        Some(CancelReason::LeaseLost) => "lease_lost",
        Some(CancelReason::Shutdown) => "shutdown",
        None => "cancelled",
    }
    .to_owned()
}

#[cfg(test)]
/// Terminates the child's whole process group — best-effort. Only the
/// direct (test) path needs this; the job-managed path goes through
/// [`JobManager::stop`]. The signal goes through
/// [`harw_tool_job::procfs::signal_child_group`]: it opens a pidfd for the
/// still-unreaped child and signals the group only while that pidfd proves
/// the leader is our child (or, once it exited, only while its PID has not
/// been reused) — never a raw `kill(-pid)` on a bare number. A process that
/// already exited is not an error.
fn kill_process_group(child: &Child) {
    if let Err(error) = harw_tool_job::procfs::signal_child_group(child, JobSignal::Term) {
        tracing::debug!(%error, "child process group: SIGTERM not delivered");
    }
}

/// Source of the child's stdout lines, unified so [`drive_protocol`] does
/// not care whether it runs against a directly-spawned [`Child`] or a
/// [`PipedJob`] from `JobManager::start_piped`. A read error or a closed
/// stream means "no more lines" (a crash); an oversized or non-UTF-8 frame
/// is a protocol violation ([`Err`]).
enum StdoutSource {
    /// Read here, bounded by [`MAX_FRAME_BYTES`] before buffering past it.
    #[cfg(test)]
    Direct(FrameReader<BufReader<tokio::process::ChildStdout>>),
    /// Lines `harw_tool_job`'s stdout tee already split, bounded by
    /// [`MAX_FRAME_BYTES`] there (`start_piped_with_line_limit`): an
    /// oversized or non-UTF-8 line arrives as one [`PipedLineError`] instead
    /// of being buffered. The length is checked again here as a guard.
    JobManaged(mpsc::UnboundedReceiver<Result<String, PipedLineError>>, Option<Assignment>),
}

impl StdoutSource {
    async fn next_line(&mut self) -> Result<Option<String>, FrameReadError> {
        match self {
            #[cfg(test)]
            Self::Direct(frames) => match frames.next_frame().await {
                Err(FrameReadError::Io(_)) => Ok(None),
                other => other,
            },
            Self::JobManaged(receiver, _) => match receiver.recv().await {
                Some(Ok(line)) if line.len() > MAX_FRAME_BYTES => Err(FrameReadError::TooLarge {
                    limit: MAX_FRAME_BYTES,
                }),
                Some(Ok(line)) => Ok(Some(line)),
                Some(Err(PipedLineError::TooLong { limit })) => {
                    Err(FrameReadError::TooLarge { limit })
                }
                Some(Err(PipedLineError::InvalidUtf8)) => Err(FrameReadError::InvalidUtf8),
                None => Ok(None),
            },
        }
    }
}

pub(crate) struct Assignment {
    digest: String,
    path: Vec<String>,
    onward_write: bool,
    onward_edit: bool,
    onward_process: bool,
}

/// The ordinary workspace launch uses SandboxRequirement::None with default
/// resources, even in chain mode. Neither it nor its host fallback can attest
/// mandatory child isolation. A separately admitted broker has its own owner.
pub(crate) fn requires_isolated_launch(req: &harw_agent_dsl::ir_v2::ExecutionRequirements) -> bool {
    use harw_agent_dsl::ir_v2::RequirementLevel;
    let sandbox = req.sandbox;
    [sandbox.filesystem, sandbox.network, sandbox.no_new_privs, sandbox.capabilities,
        sandbox.resource_limits].contains(&RequirementLevel::Required)
        || req.kernel.landlock || req.kernel.user_namespaces || req.kernel.cgroup_v2
        || req.resources.needs_cgroup() || req.dod_ebpf || req.local_broker
}

fn bind_assignment(
    parent: &harw_runtime::EmbeddedAgent,
    spec: &mut ChildRunSpec,
) -> Result<Assignment, String> {
    let entry = parent.bundle().root().ok_or("no active parent")?;
    let mut matches = entry.children.iter().filter(|link| {
        link.id == spec.agent_id || link.name == spec.agent_id
    });
    let link = matches.next().ok_or("no matching direct assignment")?;
    if matches.next().is_some() {
        return Err("ambiguous child assignment".into());
    }
    let selected = parent.for_agent(&link.id).map_err(|error| error.to_string())?;
    crate::require_standalone_role(selected.root_ir()).map_err(|error| error.to_string())?;
    if requires_isolated_launch(&selected.root_ir().requirements) {
        return Err("child requires verified isolation unavailable on ordinary job route".into());
    }
    // Intersect the controller's live grant with this exact parent path.
    // A freshly started executable cannot infer operator denials from its IR.
    let limit = selected.rights();
    let live = &mut spec.rights;
    live.tools.retain(|tool| limit.tools.contains(tool));
    live.network_hosts.retain(|host| limit.network_hosts.contains(host));
    live.network_open &= limit.network_open;
    live.write &= limit.write && spec.live_mode
        && (live.tools.contains("fs.write") || live.tools.contains("fs.edit"));
    live.shell &= limit.shell && spec.live_mode;
    live.host &= limit.host && spec.live_mode;
    live.full_access &= limit.full_access && spec.live_mode;
    // Keep stricter inherited budgets, including the parent's CLI token cap.
    let mut requested = limit.clone();
    requested.budget = spec.budget.take();
    spec.budget = requested.intersect(limit).budget;
    spec.agent_id.clone_from(&link.id);
    Ok(Assignment {
        digest: selected.digest().to_string(),
        path: selected.assignment().to_vec(),
        onward_write: spec.live_mode && live.onward_write && selected.may_pass_tool("fs.write"),
        onward_edit: spec.live_mode && live.onward_edit && selected.may_pass_tool("fs.edit"),
        onward_process: spec.live_mode && live.onward_process && selected.may_pass_tool("shell.exec"),
    })
}

/// Runs `spec` as a job through `job_manager` (production path): the child
/// is `backend`'s spawner command, started with `JobManager::start_piped` so it gets
/// the same process-group/log/monitor machinery as any other job. The job is
/// tagged with its typed provenance `AgentChild { child_session_id }`
/// (W20-A), so job views can attribute it to the child run instead of
/// counting it as a job of its own.
async fn run_job_managed<S: ChildProcessSpawner>(
    backend: &JobChildBackend<S>,
    job_manager: &Arc<JobManager>,
    mut spec: ChildRunSpec,
    io: &dyn ChildIo,
) -> ChildRunOutcome {
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    if let Some(worker) = &backend.brokered_worker {
        return crate::brokered_child::run(
            worker,
            job_manager,
            backend.workspace_root.as_deref(),
            &spec,
            io,
        )
        .await;
    }
    let assignment = match &backend.parent {
        Some(parent) => match bind_assignment(parent, &mut spec) {
            Ok(assignment) => Some(assignment),
            Err(reason) => return failed_outcome(reason),
        },
        #[cfg(test)]
        None => None,
        #[cfg(not(test))]
        None => return not_started(JobBlock::Unknown),
    };
    if assignment.is_some() && (spec.rights.write || spec.rights.shell || spec.rights.host
        || assignment.as_ref().is_some_and(|edge| {
            edge.onward_write || edge.onward_edit || edge.onward_process
        }))
        && (backend.workspace_root.is_none() || spec.rights.write_workspace != backend.workspace_root)
    {
        return failed_outcome("child write scope cannot be carried to this workspace".into());
    }
    let command = backend.spawner.command_for(&spec.agent_id);
    let command_text = describe_command(&command);
    let prepared = PreparedJob {
        command,
        executed_on_host: true,
        env_cleared: false,
    };
    // PL-97 E2b: through the job runtime's chain path (module docs).
    let launch = backend.child_launch(job_manager, prepared);
    let request = StartRequest {
        name: format!("agent-child-{}", spec.agent_id),
        command: command_text,
        cwd: None,
        env_keys: Vec::new(),
        notify_every: Duration::ZERO,
        owner: JobOwner::new(spec.parent.as_str(), Vec::new()),
    };
    let origin = JobOrigin::agent_child(spec.child.as_str());
    let piped = match job_manager
        .start_piped_launch_with_origin(request, launch, MAX_FRAME_BYTES, origin)
        .await
    {
        Ok(piped) => piped,
        Err(harw_tool_job::JobError::Capacity { max }) => {
            return not_started(JobBlock::Limit { max });
        }
        Err(err) => {
            return ChildRunOutcome {
                status: ChildRunStatus::Crashed {
                    exit_code: None,
                    stderr_tail: format!("failed to start child job: {err}"),
                },
                text: None,
                usage: ChildUsage::default(),
                continuation: None,
            };
        }
    };
    let PipedJob {
        job_id,
        mut stdin,
        stdout_lines,
        ..
    } = piped;
    let caller_session = spec.parent.as_str().to_owned();
    let mut source = StdoutSource::JobManaged(stdout_lines, assignment);

    let outcome = tokio::select! {
        biased;
        () = spec.cancel.cancelled() => {
            let _ = job_manager
                .stop(&job_id, Caller::Agent(&caller_session), JobSignal::Term)
                .await;
            ChildRunOutcome {
                status: ChildRunStatus::Cancelled { reason: cancel_reason_label(spec.cancel.reason()) },
                text: None,
                usage: ChildUsage::default(),
                continuation: None,
            }
        }
        outcome = drive_protocol(&mut stdin, &mut source, &spec, io) => outcome,
    };

    if matches!(outcome.status, ChildRunStatus::Failed { .. }) {
        let _ = job_manager
            .stop(&job_id, Caller::Agent(&caller_session), JobSignal::Term)
            .await;
    }
    if matches!(outcome.status, ChildRunStatus::Crashed { .. }) {
        let exit_code = match job_manager
            .await_exit(&job_id, Caller::Agent(&caller_session), JOB_EXIT_WAIT)
            .await
        {
            Ok(status) => status.meta.exit_code,
            Err(_) => None,
        };
        let stderr_tail = job_managed_stderr_tail(job_manager, &job_id, &caller_session);
        return ChildRunOutcome {
            status: ChildRunStatus::Crashed {
                exit_code,
                stderr_tail,
            },
            ..outcome
        };
    }
    outcome
}

/// The last few lines of a job's `STDERR_LOG`, best-effort (an unreadable
/// log or an unknown job just yields an empty tail — `job.logs` remains the
/// authoritative way to inspect it).
fn job_managed_stderr_tail(
    job_manager: &JobManager,
    job_id: &JobId,
    caller_session: &str,
) -> String {
    let Ok(dir) = job_manager.log_dir(job_id, Caller::Agent(caller_session)) else {
        return String::new();
    };
    let query = harw_tool_job::LogQuery {
        tail: Some(STDERR_TAIL_LINES),
        max_lines: STDERR_TAIL_LINES,
        max_bytes: 64 * 1024,
        ..harw_tool_job::LogQuery::default()
    };
    harw_tool_job::logs::read_log(&dir.join(harw_tool_job::model::STDERR_LOG), &query)
        .unwrap_or_default()
        .lines
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// A short, human-readable rendering of `command`'s program and arguments
/// (`meta.json`'s `command` field; not meant to be re-parsed/re-executed).
fn describe_command(command: &Command) -> String {
    let std_command = command.as_std();
    let mut parts = vec![std_command.get_program().to_string_lossy().into_owned()];
    parts.extend(
        std_command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned()),
    );
    parts.join(" ")
}

/// Runs `spec` by spawning `spawner`'s command directly and driving/killing
/// it here (the test seam — production goes through [`run_job_managed`]).
#[cfg(test)]
async fn run_direct<S: ChildProcessSpawner>(
    spawner: &S,
    spec: ChildRunSpec,
    io: &dyn ChildIo,
) -> ChildRunOutcome {
    let mut command = spawner.command_for(&spec.agent_id);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ChildRunOutcome {
                status: ChildRunStatus::Crashed {
                    exit_code: None,
                    stderr_tail: format!("failed to start child process: {error}"),
                },
                text: None,
                usage: ChildUsage::default(),
                continuation: None,
            };
        }
    };
    let Some(stdin) = child.stdin.take() else {
        return outcome_from_missing_pipe(&mut child, "stdin").await;
    };
    let Some(stdout) = child.stdout.take() else {
        return outcome_from_missing_pipe(&mut child, "stdout").await;
    };
    let stderr = child.stderr.take();

    let stderr_tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
    let stderr_task = stderr.map(|stderr| {
        let tail = Arc::clone(&stderr_tail);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut tail = tail
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if tail.len() >= STDERR_TAIL_LINES {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        })
    });

    let mut stdin = stdin;
    let mut source = StdoutSource::Direct(FrameReader::new(BufReader::new(stdout)));

    let outcome = tokio::select! {
        biased;
        () = spec.cancel.cancelled() => {
            kill_process_group(&child);
            let _ = child.kill().await;
            let _ = child.wait().await;
            ChildRunOutcome {
                status: ChildRunStatus::Cancelled { reason: cancel_reason_label(spec.cancel.reason()) },
                text: None,
                usage: ChildUsage::default(),
                continuation: None,
            }
        }
        outcome = drive_protocol(&mut stdin, &mut source, &spec, io) => outcome,
    };

    if matches!(outcome.status, ChildRunStatus::Failed { .. }) {
        kill_process_group(&child);
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    // `Completed`/`BudgetExhausted`/`Cancelled` leave the child running its
    // own shutdown, so the stderr tail is not worth waiting for — abort the
    // collector right away. A crash (the stream ended without a `Result`) is
    // worth an exit code and a tail: the process has already exited by then
    // (its stdout pipe only closes at exit), so its stderr pipe closes too
    // and the collector task finishes on its own almost immediately.
    if matches!(outcome.status, ChildRunStatus::Crashed { .. }) {
        let exit_code = child.wait().await.ok().and_then(|status| status.code());
        if let Some(stderr_task) = stderr_task {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), stderr_task).await;
        }
        let outcome = ChildRunOutcome {
            status: ChildRunStatus::Crashed {
                exit_code,
                stderr_tail: String::new(),
            },
            ..outcome
        };
        return fill_stderr_tail(outcome, &stderr_tail);
    }
    if let Some(stderr_task) = stderr_task {
        stderr_task.abort();
    }
    outcome
}

#[cfg(test)]
async fn outcome_from_missing_pipe(child: &mut Child, which: &str) -> ChildRunOutcome {
    kill_process_group(child);
    let _ = child.wait().await;
    ChildRunOutcome {
        status: ChildRunStatus::Crashed {
            exit_code: None,
            stderr_tail: format!("child process has no {which} pipe"),
        },
        text: None,
        usage: ChildUsage::default(),
        continuation: None,
    }
}

#[cfg(test)]
fn fill_stderr_tail(
    outcome: ChildRunOutcome,
    stderr_tail: &Arc<Mutex<VecDeque<String>>>,
) -> ChildRunOutcome {
    let ChildRunStatus::Crashed { exit_code, .. } = outcome.status else {
        return outcome;
    };
    let tail = stderr_tail
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    ChildRunOutcome {
        status: ChildRunStatus::Crashed {
            exit_code,
            stderr_tail: tail,
        },
        ..outcome
    }
}

/// The handshake plus the frame-relay loop, run against whichever process
/// [`run_direct`] or [`run_job_managed`] spawned. Returns once the child
/// sends `Result`, the process exits without one (a crash), or a protocol
/// violation makes the stream unusable.
pub(crate) trait ProtocolLines {
    fn assignment(&self) -> Option<&Assignment> {
        None
    }

    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    fn take_model_export(&mut self) -> Option<crate::worker_model::WorkerModelBroker> {
        None
    }

    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    fn project_offer(
        &self,
    ) -> std::io::Result<Option<harw_runtime::deployment::worker_project::WorkerProjectOffer>> {
        Ok(None)
    }

    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    fn project_read(&self) -> std::io::Result<Option<&str>> {
        Ok(None)
    }

    fn next_line(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Option<String>, FrameReadError>> + Send;

    fn on_hello(&mut self, _agent: &str, _digest: &str) -> std::io::Result<()> {
        Ok(())
    }

    fn on_result(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl ProtocolLines for StdoutSource {
    fn assignment(&self) -> Option<&Assignment> {
        match self {
            Self::JobManaged(_, assignment) => assignment.as_ref(),
            #[cfg(test)]
            Self::Direct(_) => None,
        }
    }

    async fn next_line(&mut self) -> Result<Option<String>, FrameReadError> {
        StdoutSource::next_line(self).await
    }
}

pub(crate) async fn drive_protocol(
    stdin: &mut (impl AsyncWrite + Unpin + Send),
    stdout_lines: &mut impl ProtocolLines,
    spec: &ChildRunSpec,
    io: &dyn ChildIo,
) -> ChildRunOutcome {
    macro_rules! crash_if_stream_ended {
        () => {
            return ChildRunOutcome {
                status: ChildRunStatus::Crashed {
                    exit_code: None,
                    stderr_tail: String::new(),
                },
                text: None,
                usage: ChildUsage::default(),
                continuation: None,
            };
        };
    }
    // The next stdout line; a closed stream is a crash, an oversized or
    // non-UTF-8 frame a protocol failure (the caller kills the process
    // group on `Failed`).
    macro_rules! next_line_or_end {
        () => {
            match stdout_lines.next_line().await {
                Ok(Some(line)) => line,
                Ok(None) => {
                    crash_if_stream_ended!();
                }
                Err(error) => {
                    return failed_outcome(error.to_string());
                }
            }
        };
    }

    // Handshake: the child's first line must be `Hello` with a matching
    // protocol version.
    let line = next_line_or_end!();
    match decode_line::<ChildToParent>(&line) {
        Ok(ChildToParent::Hello {
            protocol,
            agent_id,
            digest,
        }) => {
            if let Err(error) = verify_protocol(&protocol) {
                return ChildRunOutcome {
                    status: ChildRunStatus::Failed {
                        reason: error.to_string(),
                    },
                    text: None,
                    usage: ChildUsage::default(),
                    continuation: None,
                };
            }
            if let Some(expected) = stdout_lines.assignment() {
                if expected.digest != digest || agent_id != spec.agent_id {
                    return failed_outcome("child identity or artifact mismatch".into());
                }
                let assignment = ParentToChild::Assignment {
                    digest: digest.clone(),
                    path: expected.path.clone(),
                    onward_write: expected.onward_write,
                    onward_edit: expected.onward_edit,
                    onward_process: expected.onward_process,
                };
                if write_frame(stdin, &assignment).await.is_err() {
                    crash_if_stream_ended!();
                }
            }
            if let Err(error) = stdout_lines.on_hello(&agent_id, &digest) {
                return failed_outcome(error.to_string());
            }
        }
        Ok(_) | Err(_) => {
            return ChildRunOutcome {
                status: ChildRunStatus::Failed {
                    reason: "expected Hello as the child's first frame".to_owned(),
                },
                text: None,
                usage: ChildUsage::default(),
                continuation: None,
            };
        }
    }

    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    let mut model_export = stdout_lines.take_model_export();
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    if model_export.is_some()
        && write_frame(stdin, &ParentToChild::TextModelV1)
            .await
            .is_err()
    {
        crash_if_stream_ended!();
    }

    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    match stdout_lines.project_offer() {
        Ok(Some(offer)) => {
            if write_frame(stdin, &ParentToChild::ProjectSnapshot { offer })
                .await
                .is_err()
            {
                crash_if_stream_ended!();
            }
        }
        Ok(None) => {}
        Err(error) => return failed_outcome(error.to_string()),
    }

    // Rights, then the task itself.
    if write_frame(
        stdin,
        &ParentToChild::Rights {
            rights: to_wire_rights(&spec.rights),
        },
    )
    .await
    .is_err()
    {
        crash_if_stream_ended!();
    }
    if let Some(budget) = &spec.budget
        && write_frame(
            stdin,
            &ParentToChild::Budget {
                max_tokens: budget.max_tokens,
                max_tool_calls: budget.max_tool_calls.map(u64::from),
                max_wall_time_ms: budget.max_wall_secs.map(|secs| secs.saturating_mul(1_000)),
            },
        )
        .await
        .is_err()
    {
        crash_if_stream_ended!();
    }
    if write_frame(
        stdin,
        &ParentToChild::Mode {
            mode: if spec.live_mode {
                crate::child_protocol::ChildMode::Live
            } else {
                crate::child_protocol::ChildMode::Plan
            },
        },
    )
    .await
    .is_err()
    {
        crash_if_stream_ended!();
    }
    let task = ParentToChild::Task {
        task: spec.task.clone(),
        context: spec.context.clone(),
        continue_from: spec.continue_from.clone(),
    };
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    let task = match stdout_lines.project_read() {
        Ok(Some(path)) => ParentToChild::ReadProjectFile {
            path: path.to_owned(),
        },
        Ok(None) => task,
        Err(error) => return failed_outcome(error.to_string()),
    };
    if write_frame(stdin, &task).await.is_err() {
        crash_if_stream_ended!();
    }

    // Cancellation while this loop runs is handled by the caller's own
    // `tokio::select!` around this whole function (`run_direct` kills the
    // process group right after; `run_job_managed` calls `JobManager::stop`):
    // dropping this future ends the loop without a graceful `Cancel` frame.
    // That keeps exactly one place responsible for "is this run cancelled".
    loop {
        let line = next_line_or_end!();
        match decode_line::<ChildToParent>(&line) {
            #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
            Ok(ChildToParent::ModelRequest { number, prompt }) => {
                let Some(model) = model_export.as_mut() else {
                    return failed_outcome("worker model export is unavailable".to_owned());
                };
                let response = Box::pin(drive_model_request(
                    stdout_lines,
                    model,
                    number,
                    prompt,
                    spec,
                    io,
                ))
                .await;
                let reply = match response {
                    Ok(reply) => reply,
                    Err(error) => {
                        let mut outcome = failed_outcome(error.to_string());
                        outcome.usage.tokens = model.observed_fresh_tokens();
                        return outcome;
                    }
                };
                if write_frame(stdin, &ParentToChild::ModelReply { number, reply })
                    .await
                    .is_err()
                {
                    crash_if_stream_ended!();
                }
            }
            #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
            Ok(ChildToParent::ModelCancel { .. }) => {
                return failed_outcome("worker model request ended".to_owned());
            }
            Ok(ChildToParent::Hello { .. }) => {
                // A second Hello is a protocol violation, not a reason to
                // restart the handshake.
                return ChildRunOutcome {
                    status: ChildRunStatus::Failed {
                        reason: "unexpected second Hello".to_owned(),
                    },
                    text: None,
                    usage: ChildUsage::default(),
                    continuation: None,
                };
            }
            Ok(ChildToParent::Event { sdk_event }) => io.on_event(sdk_event),
            Ok(ChildToParent::Usage { .. }) => {}
            Ok(ChildToParent::Question { id, text }) => {
                let answer = io.on_question(id.clone(), text).await;
                if write_frame(
                    stdin,
                    &ParentToChild::Answer {
                        question_id: id,
                        text: answer,
                    },
                )
                .await
                .is_err()
                {
                    crash_if_stream_ended!();
                }
            }
            Ok(ChildToParent::ApprovalRequest {
                id,
                tool,
                args_summary,
            }) => {
                let answer = io.on_approval_request(id.clone(), tool, args_summary).await;
                if write_frame(
                    stdin,
                    &ParentToChild::Answer {
                        question_id: id,
                        text: answer,
                    },
                )
                .await
                .is_err()
                {
                    crash_if_stream_ended!();
                }
            }
            Ok(ChildToParent::Error { message }) => {
                return ChildRunOutcome {
                    status: ChildRunStatus::Failed { reason: message },
                    text: None,
                    usage: ChildUsage::default(),
                    continuation: None,
                };
            }
            Ok(ChildToParent::Result {
                status,
                text,
                usage,
                continuation,
            }) => {
                if let Err(error) = stdout_lines.on_result() {
                    return failed_outcome(error.to_string());
                }
                // Only a budget end is resumable; a token on any other end
                // is ignored rather than trusted.
                let continuation =
                    continuation.filter(|_| status == ChildResultStatus::BudgetExhausted);
                let usage = from_wire_usage(usage);
                #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
                let usage = {
                    let mut usage = usage;
                    if let Some(model) = &model_export {
                        usage.tokens = usage.tokens.max(model.observed_fresh_tokens());
                    }
                    usage
                };
                return ChildRunOutcome {
                    status: from_wire_status(status),
                    text,
                    usage,
                    continuation,
                };
            }
            Err(error) => {
                #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
                if let Some(model) = &model_export {
                    let mut outcome = failed_outcome("malformed mounted worker frame".to_owned());
                    outcome.usage.tokens = model.observed_fresh_tokens();
                    return outcome;
                }
                return ChildRunOutcome {
                    status: ChildRunStatus::Failed {
                        reason: error.to_string(),
                    },
                    text: None,
                    usage: ChildUsage::default(),
                    continuation: None,
                };
            }
        }
    }
}

/// A [`ChildRunStatus::Failed`] outcome with nothing else to report.
#[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
async fn drive_model_request(
    input: &mut impl ProtocolLines,
    model: &mut crate::worker_model::WorkerModelBroker,
    number: u32,
    prompt: harw_runtime::deployment::worker_provider::WorkerPrompt,
    spec: &ChildRunSpec,
    io: &dyn ChildIo,
) -> std::io::Result<harw_runtime::deployment::worker_provider::WorkerTextReply> {
    let mut response = std::pin::pin!(model.respond(number, prompt, &spec.cancel));
    loop {
        tokio::select! {
            biased;
            () = spec.cancel.cancelled() => return Err(std::io::Error::other("worker model request ended")),
            line = input.next_line() => {
                let line = line.map_err(|_| std::io::Error::other("worker control stream failed"))?
                    .ok_or_else(|| std::io::Error::other("worker model caller disconnected"))?;
                match decode_line::<ChildToParent>(&line) {
                    Ok(ChildToParent::Event { sdk_event }) => io.on_event(sdk_event),
                    Ok(ChildToParent::ModelCancel { number: cancelled }) if cancelled == number => {
                        return Err(std::io::Error::other("worker model caller abandoned the request"));
                    }
                    _ => return Err(std::io::Error::other("unexpected control while the worker model was pending")),
                }
            }
            result = &mut response => return result,
        }
    }
}

fn failed_outcome(reason: String) -> ChildRunOutcome {
    ChildRunOutcome {
        status: ChildRunStatus::Failed { reason },
        text: None,
        usage: ChildUsage::default(),
        continuation: None,
    }
}

async fn write_frame(
    stdin: &mut (impl AsyncWrite + Unpin),
    frame: &ParentToChild,
) -> std::io::Result<()> {
    let line = encode_line(frame).map_err(|error| std::io::Error::other(error.to_string()))?;
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await
}

fn to_wire_rights(rights: &harw_core::child_backend::ChildBackendRights) -> ChildRights {
    ChildRights {
        tools: rights.tools.clone(),
        network_hosts: rights.network_hosts.clone(),
        network_open: rights.network_open,
        write: rights.write,
        shell: rights.shell,
        host: rights.host,
        full_access: rights.full_access,
    }
}

fn from_wire_status(status: ChildResultStatus) -> ChildRunStatus {
    match status {
        ChildResultStatus::Completed => ChildRunStatus::Completed,
        ChildResultStatus::BudgetExhausted => ChildRunStatus::BudgetExhausted,
        ChildResultStatus::Cancelled => ChildRunStatus::Cancelled {
            reason: "child".to_owned(),
        },
        ChildResultStatus::Failed => ChildRunStatus::Failed {
            reason: "child reported a failed turn".to_owned(),
        },
    }
}

fn from_wire_usage(usage: WireUsage) -> ChildUsage {
    ChildUsage {
        tokens: usage.fresh_tokens(),
        tool_calls: u32::try_from(usage.tool_calls).unwrap_or(u32::MAX),
        wall_time_ms: usage.wall_time_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_types::SessionId;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// Spawns `/bin/sh -c <script>` — a stand-in child that speaks
    /// `harwness.agent-child/v2` by hand, exercising the real stdio pipes,
    /// process group and (in the crash test) a real non-zero exit.
    struct ShellSpawner {
        script: String,
    }

    impl ChildProcessSpawner for ShellSpawner {
        fn command_for(&self, _agent_id: &str) -> Command {
            let mut command = Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(&self.script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(false);
            #[cfg(unix)]
            command.process_group(0);
            command
        }
    }

    fn spec(cancel: harw_types::cancel::CancelToken) -> ChildRunSpec {
        ChildRunSpec {
            child: SessionId::new(),
            parent: SessionId::new(),
            agent_id: "fixture-child".to_owned(),
            task: "do the thing".to_owned(),
            context: None,
            continue_from: None,
            rights: harw_core::child_backend::ChildBackendRights::default(),
            budget: None,
            live_mode: true,
            cancel,
        }
    }

    #[test]
    fn ordinary_launch_refuses_each_mandatory_dimension() {
        use harw_agent_dsl::ir_v2::{ExecutionRequirements, RequirementLevel};
        let required = RequirementLevel::Required;
        let mut req = ExecutionRequirements::default();
        assert!(!requires_isolated_launch(&req));
        req.sandbox.filesystem = RequirementLevel::BestEffort;
        assert!(!requires_isolated_launch(&req));
        for index in 0..10 {
            let mut req = ExecutionRequirements::default();
            match index {
                0 => req.sandbox.filesystem = required,
                1 => req.sandbox.network = required,
                2 => req.sandbox.capabilities = required,
                3 => req.sandbox.no_new_privs = required,
                4 => req.sandbox.resource_limits = required,
                5 => req.kernel.cgroup_v2 = true,
                6 => req.kernel.landlock = true,
                7 => req.kernel.user_namespaces = true,
                8 => req.local_broker = true,
                _ => req.dod_ebpf = true,
            }
            assert!(requires_isolated_launch(&req), "{index}");
        }
    }

    struct RecordingIo;
    impl ChildIo for RecordingIo {
        fn on_event(&self, _event_json: serde_json::Value) {}
        fn on_question<'a>(
            &'a self,
            _id: String,
            _text: String,
        ) -> harw_core::child_backend::ChildAnswerFuture<'a> {
            Box::pin(async { "approve".to_owned() })
        }
        fn on_approval_request<'a>(
            &'a self,
            _id: String,
            _tool: String,
            _args_summary: String,
        ) -> harw_core::child_backend::ChildAnswerFuture<'a> {
            Box::pin(async { "approve".to_owned() })
        }
    }

    /// A one-line shell script that reads exactly one stdin line (the
    /// `Rights` frame this backend always sends first), discards it, then
    /// prints `Hello` followed by `Result`.
    fn hello_then_result_script() -> String {
        format!(
            r#"printf '{{"type":"hello","agent_id":"fixture-child","protocol":"{version}","digest":"d"}}\n'; read _rights; read _mode; read _task; printf '{{"type":"result","status":"completed","text":"done","usage":{{"input_tokens":1,"output_tokens":2,"cached_input_tokens":0,"tool_calls":0,"wall_time_ms":0}}}}\n'"#,
            version = crate::child_protocol::PROTOCOL_VERSION,
        )
    }

    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    #[tokio::test]
    async fn brokered_child_without_confinement_never_uses_legacy_spawner() -> TestResult {
        let dir = tempfile::tempdir()?;
        let manager = JobManager::new(
            harw_tool_job::JobManagerConfig::new(dir.path()),
            Arc::new(harw_tool_job::NoopNotifier),
        )?;
        let backend = JobChildBackend::with_spawner_and_job_manager(
            ShellSpawner {
                script: hello_then_result_script(),
            },
            Arc::clone(&manager),
        )
        .with_brokered_worker(crate::brokered_child::BrokeredWorker {
            mode: crate::brokered_child::WorkerMode::Native,
            offline_echo: true,
            model_export: false,
            project_export: None,
            bundle_digest: "fixture".to_owned(),
        });
        let spec = spec(harw_types::cancel::CancelToken::new());
        let parent = spec.parent.clone();
        let outcome = backend.run(spec, &RecordingIo).await;
        assert!(matches!(outcome.status, ChildRunStatus::Failed { .. }));
        assert!(manager.list(Caller::Agent(parent.as_str())).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn child_milestones_require_matching_hello_and_typed_result() -> TestResult {
        #[derive(Default)]
        struct FixtureFrames {
            lines: std::collections::VecDeque<String>,
            milestones: Vec<&'static str>,
        }
        impl ProtocolLines for FixtureFrames {
            async fn next_line(&mut self) -> Result<Option<String>, FrameReadError> {
                Ok(self.lines.pop_front())
            }
            fn on_hello(&mut self, agent: &str, digest: &str) -> std::io::Result<()> {
                if (agent, digest) != ("fixture-child", "bundle-a") {
                    return Err(std::io::Error::other("wrong admitted artifact"));
                }
                self.milestones.push("ready");
                Ok(())
            }
            fn on_result(&mut self) -> std::io::Result<()> {
                self.milestones.push("handoff");
                Ok(())
            }
        }
        let hello = |agent: &str, digest: &str, protocol: &str| {
            serde_json::json!({"type":"hello", "agent_id":agent, "digest":digest, "protocol":protocol}).to_string()
        };
        let version = crate::child_protocol::PROTOCOL_VERSION;
        let valid_hello = hello("fixture-child", "bundle-a", version);
        let result = r#"{"type":"result","status":"failed","text":"fixture","usage":{"input_tokens":0,"output_tokens":0,"cached_input_tokens":0,"tool_calls":0,"wall_time_ms":0}}"#;
        for (lines, expected) in [
            (vec![], &[][..]),
            (vec![hello("wrong", "bundle-a", version)], &[][..]),
            (vec![hello("fixture-child", "bundle-b", version)], &[][..]),
            (
                vec![hello("fixture-child", "bundle-a", "wrong-version")],
                &[][..],
            ),
            (vec![valid_hello.clone()], &["ready"][..]),
            (
                vec![valid_hello.clone(), "malformed".to_owned()],
                &["ready"][..],
            ),
            (
                vec![valid_hello, result.to_owned()],
                &["ready", "handoff"][..],
            ),
        ] {
            let mut reader = FixtureFrames {
                lines: lines.into(),
                ..Default::default()
            };
            let spec = spec(harw_types::cancel::CancelToken::new());
            let _outcome =
                drive_protocol(&mut tokio::io::sink(), &mut reader, &spec, &RecordingIo).await;
            assert_eq!(reader.milestones, expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn hello_then_result_completes() {
        let backend = JobChildBackend::with_spawner(ShellSpawner {
            script: hello_then_result_script(),
        });
        let io = RecordingIo;
        let outcome = backend
            .run(spec(harw_types::cancel::CancelToken::new()), &io)
            .await;
        assert_eq!(outcome.status, ChildRunStatus::Completed);
        assert_eq!(outcome.text.as_deref(), Some("done"));
        assert_eq!(outcome.usage.tokens, 3);
    }

    #[tokio::test]
    async fn questions_and_approvals_are_relayed() -> TestResult {
        let script = format!(
            r#"printf '{{"type":"hello","agent_id":"fixture-child","protocol":"{version}","digest":"d"}}\n'; read _rights; read _mode; read _task; printf '{{"type":"question","id":"question-1","text":"Proceed?"}}\n'; read answer; case "$answer" in *question-1*approve*) ;; *) exit 3;; esac; printf '{{"type":"approval_request","id":"approval-1","tool":"fs.write","args_summary":"file"}}\n'; read answer; case "$answer" in *approval-1*approve*) ;; *) exit 4;; esac; printf '{{"type":"result","status":"completed","text":"relayed","usage":{{"input_tokens":0,"output_tokens":0,"cached_input_tokens":0,"tool_calls":0,"wall_time_ms":0}}}}\n'"#,
            version = crate::child_protocol::PROTOCOL_VERSION,
        );
        let backend = JobChildBackend::with_spawner(ShellSpawner { script });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            backend.run(spec(harw_types::cancel::CancelToken::new()), &RecordingIo),
        )
        .await?;
        assert_eq!(outcome.status, ChildRunStatus::Completed);
        assert_eq!(outcome.text.as_deref(), Some("relayed"));
        Ok(())
    }

    #[tokio::test]
    async fn a_crash_before_hello_is_reported_as_crashed() {
        // Exits immediately without printing anything: no Hello ever
        // arrives, so this must not hang and must be reported as a crash.
        let backend = JobChildBackend::with_spawner(ShellSpawner {
            script: "exit 7".to_owned(),
        });
        let io = RecordingIo;
        let outcome = backend
            .run(spec(harw_types::cancel::CancelToken::new()), &io)
            .await;
        assert!(matches!(outcome.status, ChildRunStatus::Crashed { .. }));
    }

    #[tokio::test]
    async fn a_crash_after_hello_reports_a_stderr_tail() {
        let script = format!(
            r#"printf '{{"type":"hello","agent_id":"fixture-child","protocol":"{version}","digest":"d"}}\n'; read _rights; read _mode; read _task; >&2 echo "boom: out of memory"; exit 1"#,
            version = crate::child_protocol::PROTOCOL_VERSION,
        );
        let backend = JobChildBackend::with_spawner(ShellSpawner { script });
        let io = RecordingIo;
        let outcome = backend
            .run(spec(harw_types::cancel::CancelToken::new()), &io)
            .await;
        assert!(
            matches!(
                &outcome.status,
                ChildRunStatus::Crashed { stderr_tail, .. }
                    if stderr_tail.contains("boom: out of memory")
            ),
            "{:?}",
            outcome.status
        );
    }

    /// Same fixture script as [`hello_then_result_completes`], but driven
    /// through [`JobChildBackend::with_spawner_and_job_manager`] instead of
    /// the direct-spawn path: the child runs as a real `harw_tool_job` job
    /// (its own process group, `stdout.log`/`stderr.log`, `job.status`), and
    /// `run_job_managed` still completes the handshake and relay over the
    /// piped stdin/stdout `start_piped` hands back.
    #[tokio::test]
    async fn job_managed_path_completes_through_job_manager() -> TestResult {
        let dir = tempfile::tempdir()?;
        let config = harw_tool_job::JobManagerConfig::new(dir.path());
        // Keep the command store local to this fixture: SDK tests may install
        // a global port whose temporary directory has already been removed.
        let port = harw_command::JobCommandPort::host(&dir.path().join("command-jobs"))?;
        let job_manager = harw_tool_job::JobManager::with_command_port(
            config,
            Arc::new(harw_tool_job::NoopNotifier),
            Arc::new(port),
        )?;
        let backend = JobChildBackend::with_spawner_and_job_manager(
            ShellSpawner {
                script: hello_then_result_script(),
            },
            job_manager,
        );
        let io = RecordingIo;
        let outcome = backend
            .run(spec(harw_types::cancel::CancelToken::new()), &io)
            .await;
        assert_eq!(outcome.status, ChildRunStatus::Completed);
        assert_eq!(outcome.text.as_deref(), Some("done"));
        assert_eq!(outcome.usage.tokens, 3);
        Ok(())
    }

    /// W20-A: the job-managed path tags the child's job with its typed
    /// provenance `AgentChild { child_session_id }` — in `meta.json` and in
    /// the `Started` event — and leaves the R18 tool fields empty.
    #[tokio::test]
    async fn job_managed_path_tags_the_job_as_agent_child() -> TestResult {
        let dir = tempfile::tempdir()?;
        let config = harw_tool_job::JobManagerConfig::new(dir.path());
        let recorder = Arc::new(harw_tool_job::RecordingNotifier::default());
        let port = harw_command::JobCommandPort::host(&dir.path().join("command-jobs"))?;
        let job_manager = harw_tool_job::JobManager::with_command_port(
            config,
            Arc::clone(&recorder) as Arc<dyn harw_tool_job::JobNotifier>,
            Arc::new(port),
        )?;
        let backend = JobChildBackend::with_spawner_and_job_manager(
            ShellSpawner {
                script: hello_then_result_script(),
            },
            Arc::clone(&job_manager),
        );
        let spec = spec(harw_types::cancel::CancelToken::new());
        let expected = harw_tool_job::ManagedJobOrigin::AgentChild {
            child_session_id: spec.child.as_str().to_owned(),
        };
        let outcome = backend.run(spec, &RecordingIo).await;
        assert_eq!(outcome.status, ChildRunStatus::Completed);

        let jobs = job_manager.list(Caller::Operator);
        assert_eq!(jobs.len(), 1, "{jobs:?}");
        let meta = &jobs[0].meta;
        assert_eq!(meta.origin.as_ref(), Some(&expected));
        assert_eq!(meta.resolved_origin(), Some(expected.clone()));
        assert_eq!(meta.origin_tool, None);
        assert_eq!(meta.origin_call_id, None);
        let started = recorder
            .notifications()
            .into_iter()
            .find_map(|notification| match notification.event {
                harw_tool_job::JobEvent::Started { origin, .. } => Some(origin),
                _ => None,
            })
            .ok_or("no Started event")?;
        assert_eq!(started, Some(expected));
        Ok(())
    }

    #[tokio::test]
    async fn cancel_kills_the_child_before_a_result() -> TestResult {
        // Prints Hello, reads its two frames, then sleeps far longer than
        // the test waits — only `cancel` should end this run.
        let script = format!(
            r#"printf '{{"type":"hello","agent_id":"fixture-child","protocol":"{version}","digest":"d"}}\n'; read _rights; read _mode; read _task; sleep 30"#,
            version = crate::child_protocol::PROTOCOL_VERSION,
        );
        let backend = JobChildBackend::with_spawner(ShellSpawner { script });
        let io = RecordingIo;
        let cancel = harw_types::cancel::CancelToken::new();

        // Cancels concurrently with the run below, from a task that touches
        // nothing but the (cheaply cloneable) token — `backend.run`'s future
        // borrows `io`/`backend` and so is not `'static`, but is awaited
        // directly here rather than spawned, which needs no such bound.
        let canceller = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                cancel.cancel(CancelReason::User);
            })
        };

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            backend.run(spec(cancel), &io),
        )
        .await?;
        canceller.await?;
        assert_eq!(
            outcome.status,
            ChildRunStatus::Cancelled {
                reason: "user".to_owned()
            }
        );
        Ok(())
    }

    /// Prints a valid `Hello`, reads the three setup frames, then writes a
    /// stdout line longer than [`MAX_FRAME_BYTES`] without ever ending it and
    /// sleeps. The backend must refuse the frame as a protocol failure
    /// before buffering it whole, and kill the process group rather than
    /// wait out the sleep.
    fn oversized_frame_script() -> String {
        format!(
            r#"printf '{{"type":"hello","agent_id":"fixture-child","protocol":"{version}","digest":"d"}}\n'; read _rights; read _mode; read _task; head -c {size} /dev/zero | tr '\000' a; sleep 30"#,
            version = crate::child_protocol::PROTOCOL_VERSION,
            size = MAX_FRAME_BYTES + 1024,
        )
    }

    #[tokio::test]
    async fn an_oversized_frame_fails_the_run_and_kills_the_child() -> TestResult {
        let backend = JobChildBackend::with_spawner(ShellSpawner {
            script: oversized_frame_script(),
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            backend.run(spec(harw_types::cancel::CancelToken::new()), &RecordingIo),
        )
        .await?;
        assert!(
            matches!(
                &outcome.status,
                ChildRunStatus::Failed { reason } if reason.contains("exceeds")
            ),
            "{:?}",
            outcome.status
        );
        Ok(())
    }

    #[tokio::test]
    async fn job_managed_path_refuses_an_oversized_frame() -> TestResult {
        let dir = tempfile::tempdir()?;
        let config = harw_tool_job::JobManagerConfig::new(dir.path());
        // Keep the command store local to this fixture: SDK tests may install
        // a global port whose temporary directory has already been removed.
        let port = harw_command::JobCommandPort::host(&dir.path().join("command-jobs"))?;
        let job_manager = harw_tool_job::JobManager::with_command_port(
            config,
            Arc::new(harw_tool_job::NoopNotifier),
            Arc::new(port),
        )?;
        // This variant ends its oversized line; the job tee refuses it by
        // length before the `\n` arrives, like the unterminated one below.
        let script = format!(
            r#"printf '{{"type":"hello","agent_id":"fixture-child","protocol":"{version}","digest":"d"}}\n'; read _rights; read _mode; read _task; head -c {size} /dev/zero | tr '\000' a; printf '\n'; sleep 30"#,
            version = crate::child_protocol::PROTOCOL_VERSION,
            size = MAX_FRAME_BYTES + 1024,
        );
        let backend = JobChildBackend::with_spawner_and_job_manager(
            ShellSpawner { script },
            Arc::clone(&job_manager),
        );
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            backend.run(spec(harw_types::cancel::CancelToken::new()), &RecordingIo),
        )
        .await?;
        assert!(
            matches!(
                &outcome.status,
                ChildRunStatus::Failed { reason } if reason.contains("exceeds")
            ),
            "{:?}",
            outcome.status
        );
        job_manager.stop_all().await;
        Ok(())
    }

    /// Same as [`job_managed_path_refuses_an_oversized_frame`], but the
    /// oversized line never ends: the job tee must stop at the limit instead
    /// of buffering it, and the run must still fail rather than hang.
    #[tokio::test]
    async fn job_managed_path_refuses_an_unterminated_oversized_frame() -> TestResult {
        let dir = tempfile::tempdir()?;
        let config = harw_tool_job::JobManagerConfig::new(dir.path());
        // Keep the command store local to this fixture: SDK tests may install
        // a global port whose temporary directory has already been removed.
        let port = harw_command::JobCommandPort::host(&dir.path().join("command-jobs"))?;
        let job_manager = harw_tool_job::JobManager::with_command_port(
            config,
            Arc::new(harw_tool_job::NoopNotifier),
            Arc::new(port),
        )?;
        let backend = JobChildBackend::with_spawner_and_job_manager(
            ShellSpawner {
                script: oversized_frame_script(),
            },
            Arc::clone(&job_manager),
        );
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            backend.run(spec(harw_types::cancel::CancelToken::new()), &RecordingIo),
        )
        .await?;
        assert!(
            matches!(
                &outcome.status,
                ChildRunStatus::Failed { reason } if reason.contains("exceeds")
            ),
            "{:?}",
            outcome.status
        );
        job_manager.stop_all().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_budget_end_carries_the_continuation_token() -> TestResult {
        let script = format!(
            r#"printf '{{"type":"hello","agent_id":"fixture-child","protocol":"{version}","digest":"d"}}\n'; read _rights; read _mode; read _task; printf '{{"type":"result","status":"budget_exhausted","text":"partial","continuation":"sess-1"}}\n'"#,
            version = crate::child_protocol::PROTOCOL_VERSION,
        );
        let backend = JobChildBackend::with_spawner(ShellSpawner { script });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            backend.run(spec(harw_types::cancel::CancelToken::new()), &RecordingIo),
        )
        .await?;
        assert_eq!(outcome.status, ChildRunStatus::BudgetExhausted);
        assert_eq!(outcome.continuation.as_deref(), Some("sess-1"));
        Ok(())
    }

    #[tokio::test]
    async fn a_continuation_on_a_completed_run_is_dropped() -> TestResult {
        let script = format!(
            r#"printf '{{"type":"hello","agent_id":"fixture-child","protocol":"{version}","digest":"d"}}\n'; read _rights; read _mode; read _task; printf '{{"type":"result","status":"completed","text":"done","continuation":"sess-1"}}\n'"#,
            version = crate::child_protocol::PROTOCOL_VERSION,
        );
        let backend = JobChildBackend::with_spawner(ShellSpawner { script });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            backend.run(spec(harw_types::cancel::CancelToken::new()), &RecordingIo),
        )
        .await?;
        assert_eq!(outcome.status, ChildRunStatus::Completed);
        assert_eq!(outcome.continuation, None);
        Ok(())
    }

    /// PL-97 E2b: a command port that records every request, reports
    /// `backend` for workspace requests and starts nothing.
    #[derive(Debug, Default)]
    struct RecordingPort {
        backend: Option<harw_command::BackendKind>,
        requests: Mutex<Vec<harw_command::CommandRequest>>,
    }

    impl RecordingPort {
        fn record(&self, request: harw_command::CommandRequest) {
            if let Ok(mut requests) = self.requests.lock() {
                requests.push(request);
            }
        }

        fn requests(&self) -> Result<Vec<harw_command::CommandRequest>, &'static str> {
            self.requests
                .lock()
                .map(|requests| requests.clone())
                .map_err(|_| "request log poisoned")
        }
    }

    impl harw_command::CommandPort for RecordingPort {
        fn run(
            &self,
            request: harw_command::CommandRequest,
            _cancel: harw_types::cancel::CancelToken,
        ) -> harw_command::RunFuture<'_> {
            self.record(request);
            Box::pin(std::future::pending())
        }

        fn start(&self, request: harw_command::CommandRequest) -> harw_command::StartFuture<'_> {
            self.record(request);
            Box::pin(async { Err("the recording port starts nothing".to_owned()) })
        }

        fn workspace_backend(
            &self,
            _profile: harw_command::SandboxProfileName,
        ) -> Option<harw_command::BackendKind> {
            self.backend
        }
    }

    /// What [`submit_child`] observed: the port's requests and the job
    /// manager (with its state directory, kept alive).
    type Submitted = (
        Vec<harw_command::CommandRequest>,
        Arc<JobManager>,
        tempfile::TempDir,
    );

    /// Runs one child through a job manager over `port` and returns what
    /// the port received, and the job manager.
    async fn submit_child(
        port: &Arc<RecordingPort>,
        execution: SandboxExecution,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<Submitted, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let job_manager = JobManager::with_command_port(
            harw_tool_job::JobManagerConfig::new(dir.path()),
            Arc::new(harw_tool_job::NoopNotifier),
            Arc::clone(port) as Arc<dyn harw_command::CommandPort>,
        )?;
        let backend = JobChildBackend::with_spawner_and_job_manager(
            ShellSpawner {
                script: hello_then_result_script(),
            },
            Arc::clone(&job_manager),
        )
        .with_execution(execution);
        let backend = match workspace_root {
            Some(root) => backend.with_workspace_root(root),
            None => backend,
        };
        let outcome = backend
            .run(spec(harw_types::cancel::CancelToken::new()), &RecordingIo)
            .await;
        assert!(
            matches!(
                &outcome.status,
                ChildRunStatus::Crashed { stderr_tail, .. }
                    if stderr_tail.contains("starts nothing")
            ),
            "{:?}",
            outcome.status
        );
        Ok((port.requests()?, job_manager, dir))
    }

    /// PL-97 E2b: in chain mode the child is one job-runtime request over
    /// its real working directory with the `workspace_build` profile, not
    /// a host submission; its own process is not confined (requirement
    /// `none`, `executed_on_host` stays true, see `child_agent_launch`).
    #[tokio::test]
    async fn job_child_chain_mode_submits_a_workspace_build_request() -> TestResult {
        let port = Arc::new(RecordingPort {
            backend: Some(harw_command::BackendKind::LandlockTrampoline),
            ..RecordingPort::default()
        });
        let workspace = tempfile::tempdir()?;
        let cwd = workspace.path().canonicalize()?;
        let (requests, job_manager, _dir) =
            submit_child(&port, SandboxExecution::Chain, Some(&cwd)).await?;
        let [request] = requests.as_slice() else {
            return Err(format!("expected one request, got {requests:?}").into());
        };
        let harw_command::CommandSandbox::Workspace(workspace) = &request.sandbox else {
            return Err(format!("not a workspace request: {:?}", request.sandbox).into());
        };
        assert_eq!(workspace.root, cwd);
        assert_eq!(
            workspace.profile,
            harw_command::SandboxProfileName::WorkspaceBuild
        );
        assert_eq!(
            workspace.requirement,
            harw_command::SandboxRequirement::None
        );
        assert_eq!(workspace.write_scope, None);
        assert_eq!(request.cwd, cwd);
        assert_eq!(request.stdin, harw_command::CommandStdin::Pipe);
        assert!(request.args.iter().any(|arg| arg == "-c"));
        let job_spec = request.job_spec()?;
        assert_eq!(
            job_spec.sandbox_profile,
            harw_command::SandboxProfileName::WorkspaceBuild
        );
        assert_eq!(job_spec.working_dir.as_str(), ".");

        let jobs = job_manager.list(Caller::Operator);
        assert_eq!(jobs.len(), 1, "{jobs:?}");
        assert!(
            jobs[0].meta.executed_on_host,
            "the child process is not confined"
        );
        Ok(())
    }

    /// PL-97 E2b: legacy mode (the default), a job runtime without
    /// workspace requests and a chain-mode backend without a workspace root
    /// keep the previous host submission.
    #[tokio::test]
    async fn job_child_legacy_mode_and_unrouted_ports_keep_the_host_submission() -> TestResult {
        assert_eq!(SandboxExecution::default(), SandboxExecution::Legacy);
        let workspace = tempfile::tempdir()?;
        let root = workspace.path().canonicalize()?;
        let trampoline = Some(harw_command::BackendKind::BwrapTrampoline);
        let cases = [
            (
                trampoline,
                SandboxExecution::default(),
                Some(root.as_path()),
            ),
            (None, SandboxExecution::Chain, Some(root.as_path())),
            (trampoline, SandboxExecution::Chain, None),
        ];
        for (backend, execution, workspace_root) in cases {
            let port = Arc::new(RecordingPort {
                backend,
                ..RecordingPort::default()
            });
            let (requests, _job_manager, _dir) =
                submit_child(&port, execution, workspace_root).await?;
            let [request] = requests.as_slice() else {
                return Err(format!("expected one request, got {requests:?}").into());
            };
            assert_eq!(
                request.sandbox,
                harw_command::CommandSandbox::Host,
                "{backend:?} {execution:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn capacity_is_a_typed_non_result() {
        let blocked = not_started(JobBlock::Limit { max: 3 });
        assert!(!blocked.status.is_success());
        assert_eq!(blocked.status, ChildRunStatus::NotStarted(JobBlock::Limit { max: 3 }));
        assert!(blocked.text.is_none() && blocked.continuation.is_none());
    }

    #[test]
    fn current_exe_spawner_passes_offline_echo_only_when_set() {
        let args_of = |offline_echo: bool| -> Vec<String> {
            CurrentExeSpawner { offline_echo }
                .command_for("worker")
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            args_of(false),
            ["--child", "worker", "--child-protocol", "stdio"]
        );
        assert_eq!(
            args_of(true),
            [
                "--child",
                "worker",
                "--child-protocol",
                "stdio",
                "--offline-echo"
            ]
        );
    }
}
