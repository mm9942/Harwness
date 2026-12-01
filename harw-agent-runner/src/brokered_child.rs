//! The existing job-backed child protocol over per-attempt encrypted IPC.

use std::{
    io::{self, Write as _},
    num::NonZeroU32,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use harw_core::child_backend::{ChildIo, ChildRunOutcome, ChildRunSpec, ChildRunStatus};
use harw_node_transport::{
    ML_DSA_65_PUBLIC_KEY_LEN,
    workload_ipc::{WorkloadIpcClient, WorkloadIpcIdentity, WorkloadIpcPin},
};
use harw_runtime::deployment::worker_ipc::{
    AdmittedWorkerIpc, WorkerIpcOperation, provisioned_identities,
};
use harw_tool_job::{
    Caller, JobId, JobManager, JobOrigin, JobSignal, JobState, PipedJob, PreparedJob, StartRequest,
    launcher::isolated_worker_launch,
};
use harw_types::NodeId;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::Command,
    time::Instant,
};

use crate::{
    child_protocol::{FrameReadError, FrameReader},
    job_child_backend::{ProtocolLines, drive_protocol},
};

pub(crate) const BOOTSTRAP_PROTOCOL: &str = "local-broker-v1";
const SETUP_TIMEOUT: Duration = Duration::from_secs(8);
const BOOTSTRAP_LIMIT: usize = 16 * 1024;
type SetupError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bootstrap {
    protocol: String,
    endpoint: PathBuf,
    broker: NodeId,
    worker: NodeId,
    broker_pin: Vec<u8>,
}

fn error(reason: &'static str) -> SetupError {
    io::Error::other(reason).into()
}

async fn write_setup<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    message: &T,
) -> Result<(), SetupError> {
    let mut bytes = serde_json::to_vec(message)?;
    if bytes.len() > BOOTSTRAP_LIMIT {
        return Err(error("worker setup frame exceeds its bound"));
    }
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub(crate) async fn child_stream() -> Result<WorkloadIpcClient, SetupError> {
    tokio::time::timeout(SETUP_TIMEOUT, async {
        let mut provision =
            FrameReader::with_limit(BufReader::new(tokio::io::stdin()), BOOTSTRAP_LIMIT);
        let line = provision
            .next_frame()
            .await?
            .ok_or_else(|| error("worker setup pipe closed"))?;
        let bootstrap: Bootstrap = serde_json::from_str(&line)?;
        if bootstrap.protocol != BOOTSTRAP_PROTOCOL || !bootstrap.endpoint.is_absolute() {
            return Err(error("worker setup frame is invalid"));
        }
        let broker_pin = WorkloadIpcPin {
            node_id: bootstrap.broker,
            public_key: bootstrap
                .broker_pin
                .try_into()
                .map_err(|_| error("invalid broker key"))?,
        };
        let worker = WorkloadIpcIdentity::generate(bootstrap.worker)?;
        // This is a public pin. Private key material remains in the worker.
        write_setup(
            &mut tokio::io::stdout(),
            &worker.pin().public_key.as_slice(),
        )
        .await?;
        let stream = UnixStream::connect(&bootstrap.endpoint).await?;
        Ok(worker
            .connect_from_isolated_worker(stream, &broker_pin, SETUP_TIMEOUT)
            .await?)
    })
    .await?
}

pub(crate) async fn run(
    manager: &Arc<JobManager>,
    workspace: Option<&Path>,
    offline_echo: bool,
    spec: &ChildRunSpec,
    io: &dyn ChildIo,
) -> ChildRunOutcome {
    let outcome = run_attempt(manager, workspace, offline_echo, spec, io).await;
    match outcome {
        Ok(mut outcome) => {
            // Its isolated attempt home is retired with the worker.
            outcome.continuation = None;
            outcome
        }
        Err(error) => ChildRunOutcome {
            status: if spec.cancel.is_cancelled() {
                ChildRunStatus::Cancelled {
                    reason: "worker attempt cancelled".into(),
                }
            } else {
                ChildRunStatus::Failed {
                    reason: error.to_string(),
                }
            },
            text: None,
            usage: Default::default(),
            continuation: None,
        },
    }
}

async fn run_attempt(
    manager: &Arc<JobManager>,
    workspace: Option<&Path>,
    offline_echo: bool,
    spec: &ChildRunSpec,
    io: &dyn ChildIo,
) -> Result<ChildRunOutcome, SetupError> {
    if spec.cancel.is_cancelled() {
        return Err(error("worker attempt already cancelled"));
    }
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 {
        return Err(error("rootful worker launch is refused"));
    }
    if spec.continue_from.is_some() {
        return Err(error(
            "isolated worker has no persistent continuation store",
        ));
    }
    let root = workspace.ok_or_else(|| error("worker needs a dedicated workspace"))?;
    let staging = tempfile::Builder::new()
        .prefix(".harw-worker-")
        .tempdir_in(root)?;
    let executable = staging.path().join("runner");
    let mut command = Command::new(&executable);
    command
        .args([
            "--child",
            &spec.agent_id,
            "--child-protocol",
            BOOTSTRAP_PROTOCOL,
        ])
        .env_clear()
        .env("HARW_HOME", staging.path().join("home"))
        .env("HARW_EMBEDDED_CHILD_TRANSPORT_PROFILE", "local-broker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if offline_echo {
        command.arg("--offline-echo");
    }
    let launch = isolated_worker_launch(
        manager,
        PreparedJob {
            command,
            executed_on_host: false,
            env_cleared: true,
        },
        root,
    )
    .map_err(io::Error::other)?;
    if spec.cancel.is_cancelled() {
        return Err(error("worker attempt cancelled before boot"));
    }
    // /proc/self/exe pins the artifact inode that is already executing.
    std::fs::copy("/proc/self/exe", &executable)?;
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
    // Keep ownership through startup even if the caller's biased cancellation
    // drops this future while the command port is returning the process.
    let request = StartRequest {
        name: format!("agent-child-{}", spec.agent_id),
        command: "isolated compiled worker".into(),
        cwd: Some(root.to_path_buf()),
        env_keys: Vec::new(),
        notify_every: Duration::ZERO,
        owner: harw_tool_job::JobOwner::new(spec.parent.as_str(), Vec::new()),
    };
    let origin = JobOrigin::agent_child(spec.child.as_str());
    let startup_manager = Arc::clone(manager);
    let parent = spec.parent.as_str().to_owned();
    let cancel = spec.cancel.clone();
    let (mut job, guard) = tokio::spawn(async move {
        if cancel.is_cancelled() {
            return Err(error("worker attempt cancelled before boot"));
        }
        let job = startup_manager
            .start_piped_launch_with_origin(request, launch, BOOTSTRAP_LIMIT, origin)
            .await?;
        let guard = AttemptCleanup {
            manager: startup_manager,
            job: job.job_id.clone(),
            parent,
            staging: Some(staging),
        };
        Ok::<_, SetupError>((job, guard))
    })
    .await??;
    let broker = tokio::select! {
        biased;
        () = spec.cancel.cancelled() => Err(error("worker cancelled during provisioning")),
        result = tokio::time::timeout(
            SETUP_TIMEOUT, provision(manager, &mut job, guard.path()?, uid, spec),
        ) => result.map_err(|_| error("worker provisioning timed out"))?,
    };
    let record = &job.status;
    let result = match broker {
        Ok(broker) => {
            persist_milestone(record, "broker-ready")?;
            let outcome = broker
                .run(&(record, spec, io), |channel, (record, spec, io)| {
                    Box::pin(async {
                        let operation = channel.operation();
                        let (read, mut write) = tokio::io::split(channel);
                        let mut reader = BrokerFrames {
                            frames: FrameReader::new(BufReader::new(read)),
                            operation,
                        };
                        let outcome = drive_protocol(&mut write, &mut reader, spec, *io).await;
                        reader.operation.admit()?;
                        persist_milestone(record, "broker-handoff")?;
                        Ok(outcome)
                    })
                })
                .await?;
            Ok(outcome)
        }
        Err(error) => Err(error),
    };
    guard.stop().await?;
    result
}

// These milestones live under the existing job's source-qualified durable
// record. Only readiness and returned outcome custody are recorded here.
fn persist_milestone(job: &harw_tool_job::JobStatus, name: &str) -> io::Result<()> {
    let mut record = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(job.log_dir.join(name))?;
    writeln!(record, "{} {}", job.meta.harw_instance, job.meta.job_id)?;
    record.sync_all()?;
    std::fs::File::open(&job.log_dir)?.sync_all()
}

async fn provision(
    manager: &JobManager,
    job: &mut PipedJob,
    staging: &Path,
    uid: u32,
    spec: &ChildRunSpec,
) -> Result<AdmittedWorkerIpc, SetupError> {
    let endpoint = staging.join("broker.sock");
    let listener = UnixListener::bind(&endpoint)?;
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600))?;
    let (broker_node, worker_node) = provisioned_identities(manager.instance(), &job.job_id)?;
    let broker = WorkloadIpcIdentity::generate(broker_node.clone())?;
    write_setup(
        &mut job.stdin,
        &Bootstrap {
            protocol: BOOTSTRAP_PROTOCOL.into(),
            endpoint,
            broker: broker_node,
            worker: worker_node.clone(),
            broker_pin: broker.pin().public_key.to_vec(),
        },
    )
    .await?;
    job.stdin.shutdown().await?;
    let public_pin = job
        .stdout_lines
        .recv()
        .await
        .ok_or_else(|| error("worker did not return its public pin"))??;
    let key: Vec<u8> = serde_json::from_str(&public_pin)?;
    let key: [u8; ML_DSA_65_PUBLIC_KEY_LEN] =
        key.try_into().map_err(|_| error("invalid worker key"))?;
    let worker_pin = WorkloadIpcPin {
        node_id: worker_node,
        public_key: key,
    };
    let (transport, _) = listener.accept().await?;
    let peer = transport.peer_cred()?;
    if peer.uid() != uid {
        return Err(error("worker Unix credentials differ"));
    }
    let pid = peer
        .pid()
        .and_then(|pid| u32::try_from(pid).ok())
        .and_then(NonZeroU32::new)
        .ok_or_else(|| error("worker process could not be observed"))?;
    let binding = manager
        .bind_isolated_worker_ipc(&job.job_id, spec.parent.as_str(), spec.child.as_str(), pid)
        .ok_or_else(|| error("worker process is outside its isolated attempt"))?;
    let budget = spec
        .budget
        .as_ref()
        .and_then(|b| b.max_wall_secs)
        .unwrap_or(30 * 60);
    let deadline = Instant::now() + Duration::from_secs(budget.min(30 * 60));
    Ok(AdmittedWorkerIpc::accept(
        binding,
        transport,
        uid,
        broker,
        &worker_pin,
        deadline,
        spec.cancel.clone(),
    )
    .await?)
}

struct BrokerFrames<R> {
    frames: FrameReader<R>,
    operation: WorkerIpcOperation,
}

impl<R: AsyncBufRead + Unpin + Send> ProtocolLines for BrokerFrames<R> {
    async fn next_line(&mut self) -> Result<Option<String>, FrameReadError> {
        let line = self.frames.next_frame().await?;
        if line.is_some() {
            self.operation.admit().map_err(FrameReadError::Io)?;
        }
        Ok(line)
    }
}

struct AttemptCleanup {
    manager: Arc<JobManager>,
    job: JobId,
    parent: String,
    staging: Option<tempfile::TempDir>,
}

impl AttemptCleanup {
    fn path(&self) -> Result<&Path, SetupError> {
        self.staging
            .as_ref()
            .map(tempfile::TempDir::path)
            .ok_or_else(|| error("worker staging lost"))
    }

    async fn stop(mut self) -> Result<(), SetupError> {
        stop_worker(&self.manager, &self.job, &self.parent).await?;
        if let Some(staging) = self.staging.take() {
            staging.close()?;
        }
        Ok(())
    }
}

impl Drop for AttemptCleanup {
    fn drop(&mut self) {
        let Some(staging) = self.staging.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // The durable job record retains custody when the runtime is gone.
            let _retained = staging.keep();
            return;
        };
        let manager = Arc::clone(&self.manager);
        let job = self.job.clone();
        let parent = self.parent.clone();
        let retained = staging.keep();
        runtime.spawn(async move {
            let cleanup = match stop_worker(&manager, &job, &parent).await {
                Ok(()) => tokio::fs::remove_dir_all(retained)
                    .await
                    .map_err(SetupError::from),
                Err(error) => Err(error),
            };
            if let Err(error) = cleanup {
                tracing::warn!(job = %job, %error, "broker worker cleanup unconfirmed");
            }
        });
    }
}

async fn stop_worker(manager: &JobManager, job: &JobId, parent: &str) -> Result<(), SetupError> {
    let status = manager
        .stop(job, Caller::Agent(parent), JobSignal::Term)
        .await?;
    match status.meta.state {
        JobState::Succeeded | JobState::Failed | JobState::Stopped => Ok(()),
        _ => Err(error("worker stop unconfirmed")),
    }
}
