//! The existing job-backed child protocol over per-attempt encrypted IPC.

use std::{
    io::{self, Read as _, Write as _},
    num::NonZeroU32,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use aws_lc_rs::signature::{ML_DSA_65, UnparsedPublicKey};
use harw_agent_artifact::{ArtifactDigest, Bundle, EmbeddedArtifact, TransportProfile};
use harw_core::child_backend::{ChildIo, ChildRunOutcome, ChildRunSpec, ChildRunStatus};
use harw_node_transport::{
    ML_DSA_65_PUBLIC_KEY_LEN, ML_DSA_65_SIGNATURE_LEN,
    workload_ipc::{WorkloadIpcClient, WorkloadIpcIdentity, WorkloadIpcPin},
};
use harw_runtime::deployment::worker_ipc::{
    AdmittedWorkerIpc, WorkerIpcOperation, container_identities, provisioned_identities,
};
use harw_runtime::deployment::worker_project::{
    WorkerProjectOffer, WorkerProjectPolicy, WorkerProjectSnapshot,
};
use harw_tool_container::{
    ContainerPlan, HostPath, ImageRef, Profile, RunConfig, RunRequest, WORKER_BROKER_DST,
    WorkerBrokerSocket,
};
use harw_tool_container_run::{PodmanEngine, engine::BootedWorker};
use harw_tool_job::{
    Caller, JobId, JobManager, JobOrigin, JobSignal, JobState, PipedJob, StartRequest,
    launcher::isolated_worker_launch,
};
use harw_types::NodeId;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    time::Instant,
};

use crate::{
    child_protocol::{FrameReadError, FrameReader},
    job_child_backend::{ProtocolLines, drive_protocol, prepare_brokered_worker},
    worker_model::WorkerModelBroker,
};

pub(crate) const BOOTSTRAP_PROTOCOL: &str = "local-broker-v1";
pub(crate) const SETUP_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_NATIVE_WORKER_BYTES: u64 = 1024 * 1024 * 1024;
const BOOTSTRAP_LIMIT: usize = 16 * 1024;
type SetupError = Box<dyn std::error::Error + Send + Sync>;

pub(crate) struct MountedWorkerChildren;

impl harw_core::child_backend::ChildBackend for MountedWorkerChildren {
    fn discover_job(
        &self, _: harw_core::child_backend::discovery::Parent<'_>,
    ) -> Result<(), harw_core::child_backend::discovery::Block> {
        Err(harw_core::child_backend::discovery::Block::Denied)
    }

    fn run<'a>(
        &'a self,
        _: ChildRunSpec,
        _: &'a dyn ChildIo,
    ) -> harw_core::child_backend::ChildBackendFuture<'a> {
        Box::pin(async {
            ChildRunOutcome {
                status: ChildRunStatus::Failed {
                    reason: "nested workers require independent owner admission".to_owned(),
                },
                text: None,
                usage: Default::default(),
                continuation: None,
            }
        })
    }
}

#[derive(Clone)]
pub(crate) enum WorkerMode {
    Native,
    RequiredNative(VerifiedWorkerExecutable),
    RootlessContainer(VerifiedWorkerImage),
}

pub(crate) struct BrokeredWorker {
    pub(crate) mode: WorkerMode,
    pub(crate) offline_echo: bool,
    pub(crate) model_export: bool,
    pub(crate) project_export: Option<WorkerProjectPolicy>,
    pub(crate) bundle_digest: String,
}

/// The exact image reference has been signed by the publisher pinned in
/// trusted deployment input. The image is selected outside the model path.
#[derive(Clone)]
pub(crate) struct VerifiedWorkerImage(ImageRef);

/// An operator-selected executable whose signed identity is specific to one
/// indexed artifact root and its LocalBroker deployment role.
#[derive(Clone)]
pub(crate) struct VerifiedWorkerExecutable {
    path: PathBuf,
    executable_digest: ArtifactDigest,
    bundle: ArtifactDigest,
    agent: String,
}

impl WorkerMode {
    pub(crate) fn from_deployment(bundle_digest: &str) -> Result<Self, SetupError> {
        if rustix::process::geteuid().as_raw() == 0 {
            return Err(error("rootful worker launch is refused"));
        }
        let image = deployment_value("HARW_EMBEDDED_CHILD_WORKER_IMAGE")?;
        let native = deployment_value("HARW_EMBEDDED_CHILD_WORKER_EXECUTABLE")?;
        let executable_digest = deployment_value("HARW_EMBEDDED_CHILD_WORKER_EXECUTABLE_DIGEST")?;
        let artifact = deployment_value("HARW_EMBEDDED_CHILD_WORKER_ARTIFACT_DIGEST")?;
        let agent = deployment_value("HARW_EMBEDDED_CHILD_WORKER_AGENT")?;
        let publisher = deployment_value("HARW_EMBEDDED_CHILD_WORKER_PUBLISHER")?;
        let signature = deployment_value("HARW_EMBEDDED_CHILD_WORKER_SIGNATURE")?;
        match (
            image,
            native,
            executable_digest,
            artifact,
            agent,
            publisher,
            signature,
        ) {
            (None, None, None, None, None, None, None) => Ok(Self::Native),
            (Some(image), None, None, None, None, Some(publisher), Some(signature)) => {
                Ok(Self::RootlessContainer(VerifiedWorkerImage::verify(
                    &image,
                    bundle_digest,
                    &publisher,
                    &signature,
                )?))
            }
            (
                None,
                Some(path),
                Some(digest),
                Some(bundle),
                Some(agent),
                Some(publisher),
                Some(signature),
            ) => Ok(Self::RequiredNative(VerifiedWorkerExecutable::verify(
                PathBuf::from(path),
                digest.parse()?,
                bundle.parse()?,
                agent,
                &publisher,
                &signature,
            )?)),
            _ => Err(error("incomplete or conflicting signed worker deployment")),
        }
    }
}

fn deployment_value(key: &str) -> Result<Option<String>, SetupError> {
    match std::env::var(key) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl VerifiedWorkerExecutable {
    fn verify(
        path: PathBuf,
        executable_digest: ArtifactDigest,
        bundle: ArtifactDigest,
        agent: String,
        publisher: &str,
        signature: &str,
    ) -> Result<Self, SetupError> {
        if !path.is_absolute() || agent.is_empty() || agent.len() > 256 || agent.contains('\0') {
            return Err(error("invalid configured native worker identity"));
        }
        verify_publisher(
            &native_statement(executable_digest, bundle, &agent),
            publisher,
            signature,
        )?;
        Ok(Self {
            path,
            executable_digest,
            bundle,
            agent,
        })
    }

    fn stage(&self, destination: &Path) -> Result<(), SetupError> {
        use rustix::fs::{Mode, OFlags, open};

        let mut source = std::fs::File::from(open(
            &self.path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let source_size = source.metadata()?;
        if !source_size.is_file() || source_size.len() > MAX_NATIVE_WORKER_BYTES {
            return Err(error(
                "native worker executable exceeds the admitted file bounds",
            ));
        }
        let mut staged = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o500)
            .open(destination)?;
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0; 64 * 1024];
        let mut remaining = source_size.len();
        while remaining != 0 {
            let count = remaining.min(buffer.len() as u64) as usize;
            source.read_exact(&mut buffer[..count])?;
            staged.write_all(&buffer[..count])?;
            hasher.update(&buffer[..count]);
            remaining -= count as u64;
        }
        if source.read(&mut buffer[..1])? != 0
            || hasher.finalize().as_bytes() != self.executable_digest.as_bytes()
        {
            return Err(error(
                "native worker executable differs from the signed deployment",
            ));
        }
        drop(staged);
        let embedded = EmbeddedArtifact::from_path(destination)?;
        let artifact = embedded.artifact();
        let agent =
            harw_runtime::EmbeddedAgent::from_bundle(Bundle::from_artifact(artifact)?, artifact)?;
        if *agent.digest() != self.bundle
            || agent.root_id() != self.agent
            || agent.agent_ids().count() != 1
            || !agent
                .transport()
                .is_some_and(|profile| profile.profile == TransportProfile::LocalBroker)
        {
            return Err(error(
                "native worker artifact differs from the signed LocalBroker scope",
            ));
        }
        Ok(())
    }
}

fn native_statement(executable: ArtifactDigest, bundle: ArtifactDigest, agent: &str) -> String {
    format!("harw.native-worker-artifact.v1\0{executable}\0{bundle}\0{agent}\0local-broker")
}

fn verify_publisher(statement: &str, publisher: &str, signature: &str) -> Result<(), SetupError> {
    let mut key = [0; ML_DSA_65_PUBLIC_KEY_LEN];
    let mut proof = [0; ML_DSA_65_SIGNATURE_LEN];
    hex::decode_to_slice(publisher, &mut key).map_err(|_| error("invalid worker publisher key"))?;
    hex::decode_to_slice(signature, &mut proof).map_err(|_| error("invalid worker signature"))?;
    UnparsedPublicKey::new(&ML_DSA_65, key.as_slice())
        .verify(statement.as_bytes(), &proof)
        .map_err(|_| error("worker publisher verification failed"))
}

impl VerifiedWorkerImage {
    fn verify(
        reference: &str,
        bundle_digest: &str,
        publisher: &str,
        signature: &str,
    ) -> Result<Self, SetupError> {
        let reference = ImageRef::parse(reference)?;
        verify_publisher(
            &image_statement(&reference, bundle_digest),
            publisher,
            signature,
        )?;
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
    let outcome = if (worker.model_export || worker.project_export.is_some())
        && !matches!(&worker.mode, WorkerMode::RequiredNative(_))
    {
        Err(error(
            "worker exports require an enrolled native LocalBroker worker",
        ))
    } else if worker.model_export && worker.project_export.is_some() {
        Err(error("text model export cannot carry a project read tool"))
    } else {
        match &worker.mode {
            WorkerMode::Native => run_attempt(worker, None, manager, workspace, spec, io).await,
            WorkerMode::RequiredNative(native) => {
                run_attempt(worker, Some(native), manager, workspace, spec, io).await
            }
            WorkerMode::RootlessContainer(image) => {
                run_container_attempt(image, worker, manager, workspace, spec, io).await
            }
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
    required: Option<&VerifiedWorkerExecutable>,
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
    if required.is_some_and(|native| native.agent != spec.agent_id) {
        return Err(error("native worker deployment does not admit this child"));
    }
    let project = worker
        .project_export
        .as_ref()
        .map(|policy| {
            io.project_export()
                .map(|grant| (grant, policy.clone(), spec.clone()))
                .ok_or_else(|| error("worker project export has no admitted read scope"))
        })
        .transpose()?;
    let direct_read = worker
        .project_export
        .as_ref()
        .is_some_and(|policy| policy.read().is_some());
    if direct_read && spec.budget.as_ref().and_then(|b| b.max_tool_calls) == Some(0) {
        return Err(error("worker project read has no remaining tool budget"));
    }
    let model_export = if worker.model_export {
        Some(WorkerModelBroker::prepare(spec, io)?)
    } else {
        if required.is_some() && !worker.offline_echo && !direct_read {
            return Err(error("required worker has no admitted provider export"));
        }
        None
    };
    let workspace = workspace.ok_or_else(|| error("worker needs a dedicated workspace"))?;
    let bound_workspace = project.as_ref().map_or(workspace, |(grant, _, _)| {
        grant.root.workspace.canonical_root()
    });
    let parent = worker_staging_parent(&manager.config().state_dir, bound_workspace, uid)?;
    let staging = tempfile::Builder::new()
        .prefix("attempt-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let executable = staging.path().join("runner");
    let launch = isolated_worker_launch(
        manager,
        prepare_brokered_worker(
            &executable,
            &spec.agent_id,
            required.is_some(),
            worker.offline_echo && model_export.is_none() && !direct_read,
        ),
        staging.path(),
    )
    .map_err(io::Error::other)?;
    if spec.cancel.is_cancelled() {
        return Err(error("worker attempt cancelled before boot"));
    }
    let required_worker = required.cloned();
    let (staging, project_export) = tokio::task::spawn_blocking(move || {
        if let Some(native) = required_worker {
            native.stage(&executable)?;
        } else {
            // /proc/self/exe pins the artifact inode that is already executing.
            std::fs::copy("/proc/self/exe", &executable)?;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o500))?;
        }
        let project = project
            .map(|(grant, policy, spec)| {
                WorkerProjectSnapshot::stage(grant, &spec, &policy, staging.path())
            })
            .transpose()?;
        Ok::<_, SetupError>((staging, project))
    })
    .await??;
    // Keep ownership through startup even if the caller's biased cancellation
    // drops this future while the command port is returning the process.
    let request = StartRequest {
        name: format!("agent-child-{}", spec.agent_id),
        command: "isolated compiled worker".into(),
        cwd: Some(staging.path().to_path_buf()),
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
    let mount = required.map(|native| native.bundle);
    let bundle = mount.map(|digest| digest.to_string());
    let expected_bundle = bundle.as_deref().unwrap_or(&worker.bundle_digest);
    let scoped_spec = project_export.as_ref().map(|_| {
        let mut scoped = spec.clone();
        scoped.rights = harw_core::child_backend::ChildBackendRights {
            tools: ["fs.read".to_owned()].into_iter().collect(),
            ..Default::default()
        };
        scoped
    });
    let result = match broker {
        Ok(broker) => {
            drive_attempt(
                broker,
                scoped_spec.as_ref().unwrap_or(spec),
                io,
                expected_bundle,
                mount,
                Some(&job.status),
                AttemptExports {
                    model: model_export,
                    project: project_export,
                },
            )
            .await
        }
        Err(error) => Err(error),
    };
    guard.stop().await?;
    result
}

#[derive(Default)]
struct AttemptExports {
    model: Option<WorkerModelBroker>,
    project: Option<WorkerProjectSnapshot>,
}

async fn drive_attempt(
    broker: AdmittedWorkerIpc,
    spec: &ChildRunSpec,
    io: &dyn ChildIo,
    expected_bundle: &str,
    mount: Option<ArtifactDigest>,
    record: Option<&harw_tool_job::JobStatus>,
    exports: AttemptExports,
) -> Result<ChildRunOutcome, SetupError> {
    Ok(broker
        .run(
            &(record, spec, io, expected_bundle, mount),
            move |channel, (record, spec, io, expected_bundle, mount)| {
                Box::pin(async move {
                    if let Some(bundle) = mount {
                        tokio::time::timeout(
                            SETUP_TIMEOUT,
                            channel.admit_mounted_worker(*bundle, &spec.agent_id),
                        )
                        .await
                        .map_err(io::Error::other)??;
                    }
                    let operation = channel.operation();
                    if let Some(model) = &exports.model {
                        model.attach(operation.clone());
                    }
                    let (read, mut write) = tokio::io::split(channel);
                    let mut reader = BrokerFrames {
                        frames: FrameReader::new(BufReader::new(read)),
                        operation,
                        expected_hello: (spec.agent_id.as_str(), *expected_bundle),
                        native_record: *record,
                        exports,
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
        Ok(broker) => {
            drive_attempt(
                broker,
                spec,
                io,
                &deployment.bundle_digest,
                None,
                None,
                AttemptExports::default(),
            )
            .await
        }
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
    let listener = bind_private_broker(&endpoint).await?;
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

async fn bind_private_broker(endpoint: &Path) -> io::Result<UnixListener> {
    let listener = UnixListener::bind(endpoint)?;
    tokio::fs::set_permissions(endpoint, std::fs::Permissions::from_mode(0o600)).await?;
    Ok(listener)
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
    exports: AttemptExports,
}

impl<R: AsyncBufRead + Unpin + Send> ProtocolLines for BrokerFrames<'_, R> {
    fn take_model_export(&mut self) -> Option<WorkerModelBroker> {
        self.exports.model.take()
    }

    fn project_offer(&self) -> io::Result<Option<WorkerProjectOffer>> {
        self.exports
            .project
            .as_ref()
            .map(|project| {
                self.operation.admit()?;
                let job = self.native_record.ok_or_else(|| {
                    io::Error::other("project export lacks its native job record")
                })?;
                project.offer(job)
            })
            .transpose()
    }

    fn project_read(&self) -> io::Result<Option<&str>> {
        let Some(project) = &self.exports.project else {
            return Ok(None);
        };
        self.operation.admit()?;
        project.check_current()?;
        Ok(project.read())
    }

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
        if let Some(project) = &self.exports.project {
            project.check_current()?;
        }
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

    #[tokio::test]
    async fn private_broker_is_restricted_before_accepting_the_owner_peer() -> Result<(), SetupError>
    {
        use std::os::unix::fs::FileTypeExt as _;

        let staging = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let endpoint = staging.path().join("broker.sock");
        let listener = bind_private_broker(&endpoint).await?;
        let metadata = tokio::fs::symlink_metadata(&endpoint).await?;
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        let uid = rustix::process::geteuid().as_raw();
        assert_eq!(metadata.uid(), uid);

        let _client = UnixStream::connect(&endpoint).await?;
        let (_, pid) = tokio::time::timeout(SETUP_TIMEOUT, accept_peer(listener, uid)).await??;
        assert_eq!(pid.get(), std::process::id());
        Ok(())
    }

    #[test]
    fn native_worker_signature_binds_the_exact_executable_bundle_and_child()
    -> Result<(), SetupError> {
        let path = PathBuf::from("/operator/runner");
        let binary = ArtifactDigest::of(b"compiled worker");
        let artifact = ArtifactDigest::of(b"bundle");
        let (publisher, proof) = native_fixture_signature(binary, artifact, "worker")?;
        let verify = |digest, bundle, agent: &str| {
            VerifiedWorkerExecutable::verify(
                path.clone(),
                digest,
                bundle,
                agent.to_owned(),
                &publisher,
                &proof,
            )
        };
        assert!(verify(binary, artifact, "worker").is_ok());
        assert!(verify(ArtifactDigest::of(b"other"), artifact, "worker").is_err());
        assert!(verify(binary, ArtifactDigest::of(b"other"), "worker").is_err());
        assert!(verify(binary, artifact, "different-worker").is_err());
        Ok(())
    }

    fn native_fixture_signature(
        executable: ArtifactDigest,
        bundle: ArtifactDigest,
        agent: &str,
    ) -> Result<(String, String), SetupError> {
        let publisher = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[9; 32])
            .map_err(|_| error("native fixture key"))?;
        let mut signature = [0; ML_DSA_65_SIGNATURE_LEN];
        let len = publisher
            .sign(
                native_statement(executable, bundle, agent).as_bytes(),
                &mut signature,
            )
            .map_err(|_| error("native fixture signature"))?;
        Ok((
            hex::encode(publisher.public_key().as_ref()),
            hex::encode(&signature[..len]),
        ))
    }

    #[test]
    #[ignore = "requires an actual root owner to exercise launch refusal"]
    fn root_owner_is_refused_before_worker_provisioning() -> Result<(), SetupError> {
        if rustix::process::geteuid().as_raw() != 0 {
            return Err(error("fixture requires an actual root owner"));
        }
        let refused = WorkerMode::from_deployment("fixture");
        assert!(
            matches!(refused, Err(error) if error.to_string() == "rootful worker launch is refused")
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a disposable nonroot delegated cgroup and the built runner binary"]
    async fn required_native_worker_runs_through_the_real_mounted_job_owner()
    -> Result<(), SetupError> {
        run_required_worker(FixtureCase::Offline).await
    }

    #[tokio::test]
    #[ignore = "requires a disposable nonroot delegated cgroup and the built runner binary"]
    async fn required_native_worker_consumes_the_admitted_parent_model_over_ipc()
    -> Result<(), SetupError> {
        run_required_worker(FixtureCase::Provider).await
    }

    #[tokio::test]
    #[ignore = "requires a disposable nonroot delegated cgroup and the built runner binary"]
    async fn required_native_worker_reads_the_owner_snapshot_without_a_model()
    -> Result<(), SetupError> {
        run_required_worker(FixtureCase::Project).await
    }

    #[derive(Clone, Copy)]
    enum FixtureCase {
        Offline,
        Provider,
        Project,
    }

    async fn run_required_worker(case: FixtureCase) -> Result<(), SetupError> {
        use harw_agent_compiler::{AgentInput, Compiler, CompilerEnv, CompilerOptions};
        use harw_command::{HostPortOptions, JobCommandPort};
        use harw_core::child_backend::{
            ChildAnswerFuture, ChildBackend, ChildBackendRights, ChildModelAdmission,
            ChildModelExport, ChildModelRoute, ChildProjectGrant, ChildProjectRoot,
        };
        use harw_types::{SessionId, cancel::CancelToken};
        use jiff::Timestamp;

        let model_export = matches!(case, FixtureCase::Provider);
        let project_read = matches!(case, FixtureCase::Project);
        let offline_echo = !project_read;

        struct FixtureIo {
            parent: SessionId,
            child: SessionId,
            role: String,
            model_export: bool,
            project: Option<ChildProjectRoot>,
            cancel: CancelToken,
            expires: Timestamp,
        }

        impl ChildIo for FixtureIo {
            fn project_export(&self) -> Option<ChildProjectGrant> {
                Some(ChildProjectGrant {
                    root: self.project.clone()?,
                    parent: self.parent.clone(),
                    child: self.child.clone(),
                    role: self.role.clone(),
                    cancel: self.cancel.clone(),
                    expires_at: self.expires,
                })
            }

            fn model_export(&self, admission: ChildModelAdmission) -> Option<ChildModelExport> {
                self.model_export.then(|| ChildModelExport {
                    route: ChildModelRoute {
                        provider: Arc::new(harw_core::EchoModelProvider::new(
                            "encrypted parent model export",
                        )),
                        provider_id: None,
                        model_id: None,
                        output_cap: 256,
                    },
                    admission,
                    root: self.parent.clone(),
                    parent: self.parent.clone(),
                    child: self.child.clone(),
                    role: self.role.clone(),
                })
            }

            fn on_event(&self, _: serde_json::Value) {}

            fn on_question<'a>(&'a self, _: String, _: String) -> ChildAnswerFuture<'a> {
                Box::pin(async { String::new() })
            }

            fn on_approval_request<'a>(
                &'a self,
                _: String,
                _: String,
                _: String,
            ) -> ChildAnswerFuture<'a> {
                Box::pin(async { "deny: fixture has no approval grants".into() })
            }
        }

        let configured = |key| -> Result<PathBuf, SetupError> {
            std::env::var_os(key)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .ok_or_else(|| error(key))
        };
        if rustix::process::geteuid().as_raw() == 0 {
            return Err(error("fixture requires a nonroot operator"));
        }
        let root = configured("HARW_TEST_WORKER_ROOT")?;
        let delegated = configured("HARW_TEST_CGROUP_ROOT")?;
        let trampoline = configured("HARW_TEST_TRAMPOLINE")?;
        let runner = configured("HARW_TEST_WORKER_ELF")?;
        let fixture = tempfile::Builder::new().prefix("lm-").tempdir_in(&root)?;
        let project = fixture.path().join("project");
        let state = fixture.path().join("state");
        let home = fixture.path().join("compile-home");
        let definition = home.join("agents/brokerleaf");
        std::fs::create_dir(&project)?;
        std::fs::create_dir_all(&definition)?;
        std::fs::write(
            definition.join("definition.toml"),
            r#"schema = "harwness.agent/v1"
version = "1.0.0"
id = "acme.agent.brokerleaf@1"
specialization = "brokerleaf"
extends = { id = "harwness.agent.worker-base@1" }
role = "worker"
[binary]
interfaces = ["cli"]
default_interface = "cli"
[tools]
admitted = ["fs.read"]
"#,
        )?;
        harw_registry_defaults::compiler_defaults::install();
        let mut compiler = Compiler::new(
            CompilerEnv::isolated(home, project.clone()),
            CompilerOptions {
                transport_profile: Some(TransportProfile::LocalBroker),
                ..CompilerOptions::default()
            },
        )?;
        let compiled = compiler.compile_input(&AgentInput::Name("brokerleaf".into()))?;
        let bundle = compiled.artifact.digest();
        let worker_agent = Bundle::from_artifact(&compiled.artifact)?.header.root;
        let bytes =
            harw_agent_artifact::append_to_executable(&std::fs::read(runner)?, &compiled.artifact);
        let executable = ArtifactDigest::of(&bytes);
        let path = fixture.path().join("enrolled");
        harw_agent_artifact::write_executable(&path, &bytes)?;
        drop(bytes);
        let (public_key, signature) = native_fixture_signature(executable, bundle, &worker_agent)?;
        let enrolled = VerifiedWorkerExecutable::verify(
            path,
            executable,
            bundle,
            worker_agent.clone(),
            &public_key,
            &signature,
        )?;
        let options = HostPortOptions {
            cgroup_root: Some(delegated.clone()),
            trampoline: Some(trampoline),
        };
        if options.delegated_cgroup_root().as_deref() != Some(delegated.as_path()) {
            return Err(error("fixture cgroup is not delegated to this operator"));
        }
        let port = Arc::new(
            JobCommandPort::host_with(&fixture.path().join("runtime"), &options)
                .map_err(io::Error::other)?,
        );
        let manager = JobManager::with_command_port(
            harw_tool_job::JobManagerConfig::new(state),
            Arc::new(harw_tool_job::NoopNotifier),
            port,
        )?;
        let project_export = if project_read {
            std::fs::write(
                project.join("approved.txt"),
                b"worker read approved project bytes\n",
            )?;
            std::fs::write(project.join("private.txt"), b"outside snapshot")?;
            Some(WorkerProjectPolicy::parse(
                r#"{"files":["approved.txt"],"read":"approved.txt"}"#,
            )?)
        } else {
            None
        };
        let project_scope = if project_read {
            let sandbox =
                harw_runtime::sandbox::root_sandbox(harw_runtime::EntryKind::OneShot, &project)?;
            Some(ChildProjectRoot {
                workspace: sandbox.workspace().clone(),
                directory: Arc::new(std::fs::File::open(sandbox.workspace().canonical_root())?),
            })
        } else {
            None
        };
        let backend = crate::job_child_backend::JobChildBackend::new(manager.clone(), offline_echo)
            .with_workspace_root(project)
            .with_brokered_worker(BrokeredWorker {
                mode: WorkerMode::RequiredNative(enrolled),
                offline_echo,
                model_export,
                project_export,
                bundle_digest: ArtifactDigest::of(b"independent parent").to_string(),
            });
        let parent = SessionId::new();
        let child = SessionId::new();
        let cancel = CancelToken::new();
        let caller = FixtureIo {
            parent: parent.clone(),
            child: child.clone(),
            role: worker_agent.clone(),
            model_export,
            project: project_scope,
            cancel: cancel.clone(),
            expires: Timestamp::now().checked_add(Duration::from_secs(60))?,
        };
        let outcome = tokio::time::timeout(
            Duration::from_secs(40),
            backend.run(
                ChildRunSpec {
                    child,
                    parent: parent.clone(),
                    agent_id: worker_agent,
                    task: "mounted worker echo".to_owned(),
                    context: None,
                    continue_from: None,
                    rights: if project_read {
                        ChildBackendRights {
                            tools: ["fs.read".to_owned()].into_iter().collect(),
                            ..Default::default()
                        }
                    } else {
                        ChildBackendRights::default()
                    },
                    budget: (model_export || project_read).then(|| harw_agent_dsl::ir_v2::Budget {
                        max_tokens: model_export.then_some(4096),
                        max_tool_calls: project_read.then_some(1),
                        ..Default::default()
                    }),
                    live_mode: false,
                    cancel,
                },
                &caller,
            ),
        )
        .await?;
        let jobs = manager.list(Caller::Agent(parent.as_str()));
        assert_eq!(jobs.len(), 1, "{outcome:?}");
        let record = &jobs[0];
        let ready = record.log_dir.join("broker-ready").is_file();
        let handoff = record.log_dir.join("broker-handoff").is_file();
        if outcome.status != ChildRunStatus::Completed {
            // The disposable fixture directory is about to be removed.
            // Read only this worker's bounded stderr, never its setup pipe.
            let stderr = harw_tool_job::logs::read_log(
                &record.log_dir.join(harw_tool_job::model::STDERR_LOG),
                &harw_tool_job::LogQuery {
                    tail: Some(12),
                    max_lines: 12,
                    max_bytes: 4096,
                    ..harw_tool_job::LogQuery::default()
                },
            )
            .map(|log| log.lines)
            .map_err(|error| error.to_string());
            return Err(io::Error::other(format!(
                "delegated worker outcome {outcome:?}, job={} state={:?} exit={:?} signal={:?} \
                 launch_error={:?} stdout_lines={} stderr_lines={} broker_ready={ready} \
                 broker_handoff={handoff}, worker stderr={stderr:?}",
                record.meta.job_id,
                record.meta.state,
                record.meta.exit_code,
                record.meta.signal,
                record.meta.launch_error,
                record.stdout_lines,
                record.stderr_lines,
            ))
            .into());
        }
        let expected = match case {
            FixtureCase::Offline => "offline echo",
            FixtureCase::Provider => "encrypted parent model export",
            FixtureCase::Project => "worker read approved project bytes\n",
        };
        assert_eq!(outcome.text.as_deref(), Some(expected));
        if project_read {
            assert_eq!(outcome.usage.tool_calls, 1);
            let staged = record
                .meta
                .cwd
                .as_deref()
                .ok_or_else(|| error("worker lost its staged cwd"))?;
            assert!(
                !Path::new(staged).exists(),
                "terminal worker stage survived cleanup"
            );
        }
        assert!(record.meta.state.is_terminal());
        assert!(ready);
        assert!(handoff);
        Ok(())
    }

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
