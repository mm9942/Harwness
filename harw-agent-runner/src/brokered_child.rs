//! The existing job-backed child protocol over per-attempt encrypted IPC.

use std::{
    io::{self, Write as _},
    num::NonZeroU32,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use aws_lc_rs::signature::{ML_DSA_65, UnparsedPublicKey};
use harw_core::child_backend::{ChildIo, ChildRunOutcome, ChildRunSpec, ChildRunStatus};
use harw_node_transport::{
    ML_DSA_65_PUBLIC_KEY_LEN, ML_DSA_65_SIGNATURE_LEN,
    workload_ipc::{WorkloadIpcClient, WorkloadIpcIdentity, WorkloadIpcPin},
};
use harw_runtime::deployment::worker_ipc::{
    AdmittedWorkerIpc, WorkerIpcOperation, container_identities, provisioned_identities,
};
use harw_tool_container::{
    ContainerPlan, HostPath, ImageRef, Profile, RunConfig, RunRequest, WORKER_BROKER_DST,
    WorkerBrokerSocket,
};
use harw_tool_container_run::{PodmanEngine, engine::BootedWorker};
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

#[derive(Clone)]
pub(crate) enum WorkerMode {
    Native,
    RootlessContainer(VerifiedWorkerImage),
}

pub(crate) struct BrokeredWorker {
    pub(crate) mode: WorkerMode,
    pub(crate) offline_echo: bool,
    pub(crate) bundle_digest: String,
}

/// The exact image reference has been signed by the publisher pinned in
/// trusted deployment input. The image is selected outside the model path.
#[derive(Clone)]
pub(crate) struct VerifiedWorkerImage(ImageRef);

impl WorkerMode {
    pub(crate) fn from_deployment(bundle_digest: &str) -> Result<Self, SetupError> {
        if rustix::process::geteuid().as_raw() == 0 {
            return Err(error("rootful worker launch is refused"));
        }
        let image = std::env::var("HARW_EMBEDDED_CHILD_WORKER_IMAGE");
        let publisher = std::env::var("HARW_EMBEDDED_CHILD_WORKER_PUBLISHER");
        let signature = std::env::var("HARW_EMBEDDED_CHILD_WORKER_SIGNATURE");
        match (image, publisher, signature) {
            (
                Err(std::env::VarError::NotPresent),
                Err(std::env::VarError::NotPresent),
                Err(std::env::VarError::NotPresent),
            ) => Ok(Self::Native),
            (Ok(image), Ok(publisher), Ok(signature)) => Ok(Self::RootlessContainer(
                VerifiedWorkerImage::verify(&image, bundle_digest, &publisher, &signature)?,
            )),
            _ => Err(error("incomplete signed container worker deployment")),
        }
    }
}

impl VerifiedWorkerImage {
    fn verify(
        reference: &str,
        bundle_digest: &str,
        publisher: &str,
        signature: &str,
    ) -> Result<Self, SetupError> {
        let reference = ImageRef::parse(reference)?;
        let mut key = [0; ML_DSA_65_PUBLIC_KEY_LEN];
        let mut proof = [0; ML_DSA_65_SIGNATURE_LEN];
        hex::decode_to_slice(publisher, &mut key)
            .map_err(|_| error("invalid worker publisher key"))?;
        hex::decode_to_slice(signature, &mut proof)
            .map_err(|_| error("invalid worker image signature"))?;
        UnparsedPublicKey::new(&ML_DSA_65, key.as_slice())
            .verify(
                image_statement(&reference, bundle_digest).as_bytes(),
                &proof,
            )
            .map_err(|_| error("worker image publisher verification failed"))?;
        Ok(Self(reference))
    }
}

fn image_statement(image: &ImageRef, bundle_digest: &str) -> String {
    format!(
        "harw.container-worker-image.v1\0{}\0{bundle_digest}",
        image.to_arg()
    )
}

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
    worker: &BrokeredWorker,
    manager: &Arc<JobManager>,
    workspace: Option<&Path>,
    spec: &ChildRunSpec,
    io: &dyn ChildIo,
) -> ChildRunOutcome {
    let outcome = match &worker.mode {
        WorkerMode::Native => run_attempt(worker, manager, workspace, spec, io).await,
        WorkerMode::RootlessContainer(image) => {
            run_container_attempt(image, worker, manager, workspace, spec, io).await
        }
    };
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

fn worker_staging_parent(
    state_dir: &Path,
    workspace: &Path,
    uid: u32,
) -> Result<PathBuf, SetupError> {
    let state_dir = state_dir.canonicalize()?;
    let workspace = workspace.canonicalize()?;
    if state_dir.starts_with(&workspace)
        || state_dir.starts_with("/tmp")
        || state_dir == Path::new("/")
    {
        return Err(error(
            "worker staging must be outside the project and writable sandbox paths",
        ));
    }
    let state = std::fs::symlink_metadata(&state_dir)?;
    if !state.is_dir() || state.uid() != uid || state.mode() & 0o022 != 0 {
        return Err(error(
            "worker staging requires an owner-controlled state directory",
        ));
    }
    let parent = state_dir.join("isolated-workers");
    match std::fs::DirBuilder::new().mode(0o700).create(&parent) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = std::fs::symlink_metadata(&parent)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
        return Err(error("worker staging is not a private owned directory"));
    }
    Ok(parent)
}

async fn run_attempt(
    worker: &BrokeredWorker,
    manager: &Arc<JobManager>,
    workspace: Option<&Path>,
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
    let workspace = workspace.ok_or_else(|| error("worker needs a dedicated workspace"))?;
    let parent = worker_staging_parent(&manager.config().state_dir, workspace, uid)?;
    let staging = tempfile::Builder::new()
        .prefix("attempt-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let root = staging.path();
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
        .env("HARW_HOME", "/tmp/harw-worker")
        .env("HARW_EMBEDDED_CHILD_TRANSPORT_PROFILE", "local-broker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if worker.offline_echo {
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
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o500))?;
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
    let result = match broker {
        Ok(broker) => {
            drive_attempt(broker, spec, io, &worker.bundle_digest, Some(&job.status)).await
        }
        Err(error) => Err(error),
    };
    guard.stop().await?;
    result
}

async fn drive_attempt(
    broker: AdmittedWorkerIpc,
    spec: &ChildRunSpec,
    io: &dyn ChildIo,
    expected_bundle: &str,
    record: Option<&harw_tool_job::JobStatus>,
) -> Result<ChildRunOutcome, SetupError> {
    Ok(broker
        .run(
            &(record, spec, io, expected_bundle),
            |channel, (record, spec, io, expected_bundle)| {
                Box::pin(async move {
                    let operation = channel.operation();
                    let (read, mut write) = tokio::io::split(channel);
                    let mut reader = BrokerFrames {
                        frames: FrameReader::new(BufReader::new(read)),
                        operation,
                        expected_hello: (spec.agent_id.as_str(), *expected_bundle),
                        native_record: *record,
                    };
                    Ok(drive_protocol(&mut write, &mut reader, spec, *io).await)
                })
            },
        )
        .await?)
}

async fn run_container_attempt(
    image: &VerifiedWorkerImage,
    deployment: &BrokeredWorker,
    manager: &Arc<JobManager>,
    workspace: Option<&Path>,
    spec: &ChildRunSpec,
    io: &dyn ChildIo,
) -> Result<ChildRunOutcome, SetupError> {
    if spec.cancel.is_cancelled() || spec.continue_from.is_some() {
        return Err(error(
            "container worker attempt is cancelled or cannot resume",
        ));
    }
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 {
        return Err(error("rootful worker launch is refused"));
    }
    let workspace = workspace.ok_or_else(|| error("worker needs a dedicated workspace"))?;
    let parent = worker_staging_parent(&manager.config().state_dir, workspace, uid)?;
    let staging = tempfile::Builder::new()
        .prefix("attempt-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let (root, endpoint, listener) = container_mounts(staging.path())?;
    listener.set_nonblocking(true)?;
    let listener = UnixListener::from_std(listener)?;
    let run_id = format!("r{}", harw_types::WorkId::new().as_str());
    let config = RunConfig::new("/usr/bin/podman", &root, &run_id, spec.parent.as_str())?
        .with_env_allow(["HARW_HOME", "HARW_EMBEDDED_CHILD_TRANSPORT_PROFILE"])?;
    let mut command = vec![
        "--child".into(),
        spec.agent_id.clone(),
        "--child-protocol".into(),
        BOOTSTRAP_PROTOCOL.into(),
    ];
    if deployment.offline_echo {
        command.push("--offline-echo".into());
    }
    let request = RunRequest::new(image.0.clone(), Profile::Hermetic, command)?
        .with_env("HARW_HOME", "/tmp/harw-worker")?
        .with_env("HARW_EMBEDDED_CHILD_TRANSPORT_PROFILE", "local-broker")?
        .with_timeout_s(u32::try_from(attempt_limit(spec).as_secs()).unwrap_or(u32::MAX));
    let plan = ContainerPlan::for_broker_worker(
        &config,
        &request,
        &endpoint,
        manager.instance(),
        spec.child.as_str(),
    )?;
    let env = harw_tool_container::engine_environment(&|key| std::env::var(key).ok(), false);
    let engine = PodmanEngine::new(env)
        .with_lifecycle_dir(manager.config().state_dir.join("container-runs"));
    let mut worker = engine.boot_worker(plan, staging, &spec.cancel).await?;
    let broker = tokio::select! {
        biased;
        () = spec.cancel.cancelled() => Err(error("container worker cancelled during provisioning")),
        result = tokio::time::timeout(SETUP_TIMEOUT, provision_container(&mut worker, listener, uid, spec)) =>
            result.unwrap_or_else(|_| Err(error("container worker provisioning timed out"))),
    };
    let result = match broker {
        Ok(broker) => drive_attempt(broker, spec, io, &deployment.bundle_digest, None).await,
        Err(error) => Err(error),
    };
    worker.finish().await?;
    result
}

fn container_mounts(
    staging: &Path,
) -> Result<
    (
        HostPath,
        WorkerBrokerSocket,
        std::os::unix::net::UnixListener,
    ),
    SetupError,
> {
    let (endpoint, listener) = WorkerBrokerSocket::bind(staging)?;
    let workspace = staging.join("workspace");
    std::fs::DirBuilder::new().mode(0o700).create(&workspace)?;
    let workspace = workspace
        .to_str()
        .ok_or_else(|| error("worker workspace path is not UTF-8"))?;
    Ok((HostPath::canonicalize(workspace)?, endpoint, listener))
}

fn attempt_limit(spec: &ChildRunSpec) -> Duration {
    Duration::from_secs(
        spec.budget
            .as_ref()
            .and_then(|b| b.max_wall_secs)
            .unwrap_or(30 * 60)
            .min(30 * 60),
    )
}

async fn provision_container(
    worker: &mut BootedWorker,
    listener: UnixListener,
    uid: u32,
    spec: &ChildRunSpec,
) -> Result<AdmittedWorkerIpc, SetupError> {
    let (owner, run, id) = worker.attempt();
    let (broker_node, worker_node) = container_identities(owner, run, id)?;
    let broker = WorkloadIpcIdentity::generate(broker_node)?;
    provision_pin(
        &mut worker.stdin,
        PathBuf::from(WORKER_BROKER_DST),
        &broker,
        &worker_node,
    )
    .await?;
    let line = FrameReader::with_limit(BufReader::new(&mut worker.stdout), BOOTSTRAP_LIMIT)
        .next_frame()
        .await?
        .ok_or_else(|| error("container worker did not return its public pin"))?;
    let worker_pin = parse_worker_pin(worker_node, &line)?;
    let (stream, pid) = accept_peer(listener, uid).await?;
    let process = worker.bind_peer(pid).await?;
    Ok(AdmittedWorkerIpc::accept_container(
        process,
        stream,
        uid,
        broker,
        &worker_pin,
        Instant::now() + attempt_limit(spec),
        spec.cancel.clone(),
    )
    .await?)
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
    let broker = WorkloadIpcIdentity::generate(broker_node)?;
    provision_pin(&mut job.stdin, endpoint, &broker, &worker_node).await?;
    let public_pin = job
        .stdout_lines
        .recv()
        .await
        .ok_or_else(|| error("worker did not return its public pin"))??;
    let worker_pin = parse_worker_pin(worker_node, &public_pin)?;
    let (transport, pid) = accept_peer(listener, uid).await?;
    let binding = manager
        .bind_isolated_worker_ipc(&job.job_id, spec.parent.as_str(), spec.child.as_str(), pid)
        .ok_or_else(|| error("worker process is outside its isolated attempt"))?;
    let deadline = Instant::now() + attempt_limit(spec);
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

async fn provision_pin(
    stdin: &mut (impl AsyncWrite + Unpin),
    endpoint: PathBuf,
    broker: &WorkloadIpcIdentity,
    worker: &NodeId,
) -> Result<(), SetupError> {
    let pin = broker.pin();
    write_setup(
        stdin,
        &Bootstrap {
            protocol: BOOTSTRAP_PROTOCOL.into(),
            endpoint,
            broker: pin.node_id.clone(),
            worker: worker.clone(),
            broker_pin: pin.public_key.to_vec(),
        },
    )
    .await?;
    stdin.shutdown().await?;
    Ok(())
}

fn parse_worker_pin(node_id: NodeId, line: &str) -> Result<WorkloadIpcPin, SetupError> {
    let key: Vec<u8> = serde_json::from_str(line)?;
    let public_key = key.try_into().map_err(|_| error("invalid worker key"))?;
    Ok(WorkloadIpcPin {
        node_id,
        public_key,
    })
}

async fn accept_peer(
    listener: UnixListener,
    uid: u32,
) -> Result<(UnixStream, NonZeroU32), SetupError> {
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
    Ok((transport, pid))
}

struct BrokerFrames<'a, R> {
    frames: FrameReader<R>,
    operation: WorkerIpcOperation,
    expected_hello: (&'a str, &'a str),
    native_record: Option<&'a harw_tool_job::JobStatus>,
}

impl<R: AsyncBufRead + Unpin + Send> ProtocolLines for BrokerFrames<'_, R> {
    async fn next_line(&mut self) -> Result<Option<String>, FrameReadError> {
        let line = self.frames.next_frame().await?;
        if line.is_some() {
            self.operation.admit().map_err(FrameReadError::Io)?;
        }
        Ok(line)
    }

    fn on_hello(&mut self, agent: &str, digest: &str) -> io::Result<()> {
        if (agent, digest) != self.expected_hello {
            return Err(io::Error::other(
                "worker agent or bundle differs from its admitted attempt",
            ));
        }
        self.operation.record_protocol_ready()?;
        if let Some(record) = self.native_record {
            persist_milestone(record, "broker-ready")?;
        }
        Ok(())
    }

    fn on_result(&mut self) -> io::Result<()> {
        self.operation.record_protocol_handoff()?;
        if let Some(record) = self.native_record {
            persist_milestone(record, "broker-handoff")?;
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{KeyPair as _, ML_DSA_65_SIGNING, PqdsaKeyPair};

    #[test]
    fn native_staging_inside_project_is_refused_before_any_file_is_created()
    -> Result<(), SetupError> {
        let project = tempfile::tempdir()?;
        let state = project.path().join("state");
        std::fs::create_dir(&state)?;
        let uid = rustix::process::geteuid().as_raw();
        assert!(worker_staging_parent(&state, project.path(), uid).is_err());
        assert!(!state.join("isolated-workers").exists());
        Ok(())
    }

    #[test]
    fn container_worker_workspace_contains_only_private_scratch() -> Result<(), SetupError> {
        let project = tempfile::tempdir()?;
        let _foreign_socket =
            std::os::unix::net::UnixListener::bind(project.path().join("foreign.sock"))?;
        let staging = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let (workspace, _, _broker) = container_mounts(staging.path())?;
        let root = Path::new(workspace.as_str());
        assert_eq!(root, staging.path().join("workspace"));
        assert_eq!(std::fs::read_dir(root)?.count(), 0);
        assert!(!root.starts_with(project.path()));
        Ok(())
    }

    #[test]
    fn verified_worker_image_binds_publisher_digest_and_bundle() -> Result<(), SetupError> {
        let reference = format!("registry.example/worker@sha256:{}", "ab".repeat(32));
        let other_reference = format!("registry.example/worker@sha256:{}", "cd".repeat(32));
        let image = ImageRef::parse(&reference)?;
        let publisher = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[7; 32])
            .map_err(|_| error("fixture key"))?;
        let other_publisher = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[8; 32])
            .map_err(|_| error("second fixture key"))?;
        let mut signature = [0; ML_DSA_65_SIGNATURE_LEN];
        let len = publisher
            .sign(
                image_statement(&image, "bundle-a").as_bytes(),
                &mut signature,
            )
            .map_err(|_| error("fixture signature"))?;
        let signature = hex::encode(&signature[..len]);
        let key = hex::encode(publisher.public_key().as_ref());
        assert!(VerifiedWorkerImage::verify(&reference, "bundle-a", &key, &signature).is_ok());
        assert!(VerifiedWorkerImage::verify(&reference, "bundle-b", &key, &signature).is_err());
        assert!(
            VerifiedWorkerImage::verify(&other_reference, "bundle-a", &key, &signature).is_err()
        );
        let other_key = hex::encode(other_publisher.public_key().as_ref());
        assert!(
            VerifiedWorkerImage::verify(&reference, "bundle-a", &other_key, &signature).is_err()
        );
        Ok(())
    }
}
