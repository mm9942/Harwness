//! The rootless container owner's attached worker path. The model-visible
//! engine entry refuses these plans.

use std::{
    num::NonZeroU32,
    os::{fd::OwnedFd, unix::fs::MetadataExt as _},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use harw_command::{CommandStdin, StartedCommand};
use harw_job_linux::{LinuxProcess, proc::snapshot};
use tokio::{
    io::unix::AsyncFd,
    process::{ChildStdin, ChildStdout},
    sync::oneshot,
};

use super::*;

type MountedWorker = (
    ContainerId,
    ChildStdin,
    ChildStdout,
    Arc<WorkerLifetime>,
    Arc<ContainerReceipt>,
);

struct WorkerLifetime {
    active: Mutex<bool>,
    retired: CancelToken,
    owner_cancel: CancelToken,
}

impl WorkerLifetime {
    fn new(owner_cancel: &CancelToken) -> Arc<Self> {
        Arc::new(Self {
            active: Mutex::new(true),
            retired: CancelToken::new(),
            owner_cancel: owner_cancel.clone(),
        })
    }

    fn retire(&self) {
        if let Ok(mut ready) = self.active.lock() {
            *ready = false;
        }
        self.retired.cancel(CancelReason::Parent);
    }
}

// A panicking or cancelled engine owner cannot keep its IPC authority live.
struct RetireWorker(Arc<WorkerLifetime>);

impl Drop for RetireWorker {
    fn drop(&mut self) {
        self.0.retire();
    }
}

/// The current Podman owner's booted worker and its protected provisioning
/// pipes. Dropping this handle retires the owner and starts removal.
pub struct BootedWorker {
    /// Inherited bootstrap channel. The owner writes only its bounded pin
    /// provision here before sending application data over secure IPC.
    pub stdin: ChildStdin,
    /// The worker's bounded public pin is returned on this pipe.
    pub stdout: ChildStdout,
    id: ContainerId,
    plan: ContainerPlan,
    engine: PodmanEngine,
    live: Arc<WorkerLifetime>,
    receipt: Arc<ContainerReceipt>,
    cancel: CancelOwnerOnDrop,
    settled: oneshot::Receiver<Result<(), EngineError>>,
    peer_bound: bool,
}

impl BootedWorker {
    /// Source-qualified identity of this actually booted container (persistent
    /// labels and the exact full ID observed at create).
    #[must_use]
    pub fn attempt(&self) -> (&str, &str, &ContainerId) {
        let (owner, run) = self.plan.run_owner();
        (owner, run, &self.id)
    }

    /// Binds the socket peer to the running container's actual init PID. A
    /// different process in its cgroup cannot reuse the bootstrap.
    ///
    /// # Errors
    /// The running container or its confinement cannot be verified.
    pub async fn bind_peer(
        &mut self,
        pid: NonZeroU32,
    ) -> Result<ContainerWorkerBinding, EngineError> {
        if self.peer_bound || self.cancel.0.is_cancelled() {
            return Err(unverified("container worker already bound or retired"));
        }
        let output = self
            .engine
            .short(&self.plan, Stage::Inspect(&self.id))
            .await?;
        if !output.is_success() || output.truncated {
            return Err(unverified("cannot inspect running worker"));
        }
        let facts = parse_inspect(&String::from_utf8_lossy(&output.stdout))
            .map_err(EngineError::Unverified)?;
        let confined = self.plan.authorize_start(&self.id, &facts).is_ok();
        if !confined || !running_worker_matches(&output.stdout, &self.plan, &self.id, pid) {
            return Err(unverified(
                "socket peer is not the exact confined running container",
            ));
        }
        let controlled = ContainerWorkerBinding::new(pid, self)
            .ok_or_else(|| unverified("worker pidfd, cgroup or no-egress namespace unavailable"))?;
        if self.cancel.0.is_cancelled() {
            return Err(unverified("container worker retired while binding"));
        }
        self.peer_bound = true;
        Ok(controlled)
    }

    /// Retires this worker and waits for confirmed removal.
    ///
    /// # Errors
    /// The engine could not confirm absence. The owner retains custody.
    pub async fn finish(self) -> Result<(), EngineError> {
        self.live.retire();
        self.cancel.0.cancel(CancelReason::Parent);
        self.settled
            .await
            .map_err(|_| pending(&self.plan, "worker owner ended"))?
    }
}

/// Local runtime witness tied to one rootless owner's active exact attempt.
pub struct ContainerWorkerBinding {
    pid: NonZeroU32,
    owner: String,
    run: String,
    id: ContainerId,
    plan: ContainerPlan,
    receipt: Arc<ContainerReceipt>,
    process: LinuxProcess,
    readiness: AsyncFd<OwnedFd>,
    start_ticks: u64,
    cgroup: String,
    network: (u64, u64),
    live: Arc<WorkerLifetime>,
}

impl ContainerWorkerBinding {
    fn new(pid: NonZeroU32, owner: &BootedWorker) -> Option<Self> {
        let (owner_label, run, id) = owner.attempt();
        let process = LinuxProcess::open(pid.get()).ok()?;
        let observed = snapshot(pid.get()).ok()?;
        // tokio deprecates the safe constructors (RUSTSEC-2026-0386) for an
        // `inner` whose fd can change or close behind the reactor. This
        // `OwnedFd` is owned by the `AsyncFd` for its whole lifetime, and the
        // unsafe replacement is not allowed here.
        #[allow(deprecated)]
        let readiness = AsyncFd::new(process.readiness_fd().ok()?).ok()?;
        let cgroup = observed.cgroup_v2_path?;
        let scope = format!("libpod-{}", id.as_str());
        if !cgroup
            .split('/')
            .any(|part| part == scope || part.strip_suffix(".scope") == Some(scope.as_str()))
        {
            return None;
        }
        let network = namespace(pid.get())?;
        if network == namespace(std::process::id())? {
            return None;
        }
        let binding = Self {
            pid,
            owner: owner_label.to_owned(),
            run: run.to_owned(),
            id: id.clone(),
            plan: owner.plan.clone(),
            receipt: Arc::clone(&owner.receipt),
            process,
            readiness,
            start_ticks: observed.start_time_ticks,
            cgroup,
            network,
            live: Arc::clone(&owner.live),
        };
        binding.while_live(|| ()).map(|()| binding)
    }

    /// The actual peer process in the engine owner's namespace.
    #[must_use]
    pub fn pid(&self) -> NonZeroU32 {
        self.pid
    }

    /// Exact durable source label, run label and container ID.
    #[must_use]
    pub fn attempt(&self) -> (&str, &str, &ContainerId) {
        (&self.owner, &self.run, &self.id)
    }

    /// Polls a nonblocking transport under the owner's retirement fence.
    pub fn while_live<T>(&self, poll: impl FnOnce() -> T) -> Option<T> {
        let active = self.live.active.lock().ok()?;
        if !*active
            || self.live.owner_cancel.is_cancelled()
            || self.process.has_exited().ok() != Some(false)
        {
            return None;
        }
        let observed = snapshot(self.pid.get()).ok()?;
        let live = !observed.state.has_terminated()
            && observed.start_time_ticks == self.start_ticks
            && observed.cgroup_v2_path.as_deref() == Some(self.cgroup.as_str())
            && namespace(self.pid.get()) == Some(self.network)
            && self.process.has_exited().ok() == Some(false);
        live.then(poll)
    }

    /// Persists the ready milestone after the owner authenticates the socket.
    ///
    /// # Errors
    /// The attempt is no longer live or its receipt cannot be written.
    pub fn record_authenticated(&self) -> Result<(), EngineError> {
        self.record("broker-ready")
    }

    /// Persists a result returned within the authenticated application lease.
    ///
    /// # Errors
    /// The attempt is no longer live or its receipt cannot be written.
    pub fn record_handoff(&self) -> Result<(), EngineError> {
        self.record("broker-handoff")
    }

    fn record(&self, phase: &str) -> Result<(), EngineError> {
        self.while_live(|| self.receipt.update(&self.plan, Some(&self.id), phase))
            .ok_or_else(|| unverified("worker retired before recording progress"))?
            .map_err(|error| pending(&self.plan, error))
    }

    /// Resolves on owner retirement or the exact peer's exit.
    pub async fn revoked(&self) {
        tokio::select! {
            () = self.live.retired.cancelled() => {}
            () = self.live.owner_cancel.cancelled() => {}
            _ = self.readiness.readable() => {}
        }
    }
}

fn namespace(pid: u32) -> Option<(u64, u64)> {
    let metadata = std::fs::metadata(format!("/proc/{pid}/ns/net")).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

fn running_worker_matches(
    bytes: &[u8],
    plan: &ContainerPlan,
    id: &ContainerId,
    peer: NonZeroU32,
) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return false;
    };
    let Some([object]) = value.as_array().map(Vec::as_slice) else {
        return false;
    };
    let state = &object["State"];
    id.as_str().len() == 64
        && recovered_container_id(bytes, plan).as_ref() == Some(id)
        && worker_image_matches(object, plan)
        && state["Running"].as_bool() == Some(true)
        && state["Pid"].as_u64() == Some(u64::from(peer.get()))
}

pub(super) fn verified_worker_image(bytes: &[u8], plan: &ContainerPlan) -> bool {
    serde_json::from_slice::<Vec<serde_json::Value>>(bytes).is_ok_and(
        |objects| matches!(objects.as_slice(), [object] if worker_image_matches(object, plan)),
    )
}

fn worker_image_matches(object: &serde_json::Value, plan: &ContainerPlan) -> bool {
    let Some((source, child)) = plan.worker_origin() else {
        return false;
    };
    let labels = &object["Config"]["Labels"];
    labels["harw.worker-source"].as_str() == Some(source)
        && labels["harw.worker-child"].as_str() == Some(child)
        && object["ImageDigest"]
            .as_str()
            .and_then(|d| d.strip_prefix("sha256:"))
            == Some(plan.image().hex())
}

fn unverified(reason: &'static str) -> EngineError {
    EngineError::Unverified(reason.to_owned())
}

fn staging_owns_mounts(plan: &ContainerPlan, staging: &std::path::Path) -> bool {
    use harw_tool_container::{MountKind, WORKER_BROKER_DST, WORKSPACE_DST};
    let mounts = &plan.expected().mounts;
    let owned = |name, destination| {
        let path = staging.join(name);
        mounts.iter().any(|mount| {
            mount.kind == MountKind::Bind
                && mount.read_only
                && mount.destination == destination
                && path.to_str() == Some(mount.source.as_str())
        })
    };
    mounts.len() == 2
        && owned("broker.sock", WORKER_BROKER_DST)
        && owned("workspace", WORKSPACE_DST)
}

impl PodmanEngine {
    /// Starts one already-admitted worker through the existing rootless
    /// container lifecycle owner. The owner survives the boot caller's drop.
    ///
    /// # Errors
    /// The selected worker cannot be confined, booted or owned safely.
    pub async fn boot_worker(
        &self,
        plan: ContainerPlan,
        staging: tempfile::TempDir,
        caller: &CancelToken,
    ) -> Result<BootedWorker, EngineError> {
        if rustix::process::geteuid().as_raw() == 0
            || !plan.has_worker_broker()
            || plan.connection().is_some()
        {
            return Err(unverified("worker requires a local rootless broker plan"));
        }
        if !staging_owns_mounts(&plan, staging.path()) {
            return Err(unverified(
                "worker staging does not own both planned mounts",
            ));
        }
        let engine = self.clone().with_command_port(self.port()?);
        let cancel = caller.child();
        let waiting = CancelOwnerOnDrop(cancel.clone());
        let (ready, mounted) = oneshot::channel();
        let (settled, cleanup) = oneshot::channel();
        let owned_plan = plan.clone();
        let owned_cancel = cancel.clone();
        let owned_engine = engine.clone();
        tokio::spawn(async move {
            let stderr = staging.path().join("stderr.log");
            // Keep the source alive through startup, handoff and removal.
            let result = owned_engine
                .boot_worker_owned(&owned_plan, stderr, &owned_cancel, ready)
                .await;
            if matches!(result, Err(EngineError::CleanupPending { .. })) {
                let _retained = staging.keep();
            }

            let _ = settled.send(result);
        });
        let (id, stdin, stdout, live, receipt) = match mounted.await {
            Ok(mounted) => mounted,
            Err(_) => {
                cleanup
                    .await
                    .map_err(|_| pending(&plan, "worker owner ended"))??;
                return Err(unverified("worker ended before provisioning"));
            }
        };
        Ok(BootedWorker {
            stdin,
            stdout,
            id,
            plan,
            engine,
            live,
            receipt,
            cancel: waiting,
            settled: cleanup,
            peer_bound: false,
        })
    }

    async fn boot_worker_owned(
        &self,
        plan: &ContainerPlan,
        private_stderr: PathBuf,
        cancel: &CancelToken,
        ready: oneshot::Sender<MountedWorker>,
    ) -> Result<(), EngineError> {
        let Some(CreatedContainer { id, receipt }) = self.create_owned(plan, cancel).await? else {
            return Err(unverified("worker cancelled before boot"));
        };
        let receipt = Arc::new(receipt);
        let result = self
            .start_worker(plan, &id, private_stderr, cancel, ready, &receipt)
            .await;
        self.finish_removal(plan, &id, &receipt).await?;
        result
    }

    async fn start_worker(
        &self,
        plan: &ContainerPlan,
        id: &ContainerId,
        private_stderr: PathBuf,
        cancel: &CancelToken,
        ready: oneshot::Sender<MountedWorker>,
        receipt: &Arc<ContainerReceipt>,
    ) -> Result<(), EngineError> {
        let (verified, _) = self.verify_created(plan, id).await?;
        if cancel.is_cancelled() {
            return Err(unverified("worker cancelled before start"));
        }
        let bound = Duration::from_secs(u64::from(plan.timeout_s())) + self.grace;
        let mut request = self.request(plan, Stage::Start(&verified), bound)?;
        request.stdin = CommandStdin::Pipe;
        request.output = CommandOutput::StdoutPipe {
            stderr: private_stderr,
        };
        let StartedCommand {
            stdin,
            stdout,
            done,
            cancel: stop_command,
            ..
        } = self
            .port()?
            .start(request)
            .await
            .map_err(EngineError::Spawn)?;
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            stop_command();
            return Err(unverified("worker did not inherit provisioning pipes"));
        };
        let live = WorkerLifetime::new(cancel);
        let _retire = RetireWorker(Arc::clone(&live));
        if ready
            .send((
                id.clone(),
                stdin,
                stdout,
                Arc::clone(&live),
                Arc::clone(receipt),
            ))
            .is_err()
        {
            live.retire();
            stop_command();
            return Ok(());
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                live.retire();
                stop_command();
            }
            _ = done => live.retire(),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_tool_container::{
        HostPath, ImageRef, Profile, RunConfig, RunRequest, WorkerBrokerSocket,
    };
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn running_worker_inspect_binds_pid_container_image_source_and_child()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let staging = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let (socket, _listener) = WorkerBrokerSocket::bind(staging.path())?;
        let path = home.path().to_str().ok_or("test path")?;
        let workspace = HostPath::canonicalize(path)?;
        let run = RunConfig::new("/usr/bin/podman", &workspace, "run1", "parent")?;
        let hash = "ab".repeat(32);
        let image = ImageRef::parse(&format!("registry.example/worker@sha256:{hash}"))?;
        let request = RunRequest::new(
            image,
            Profile::Hermetic,
            vec!["--child".into(), "test".into()],
        )?;
        let plan =
            ContainerPlan::for_broker_worker(&run, &request, &socket, "manager-inc-a", "child-a")?;
        let id = ContainerId::parse(&"cd".repeat(32))?;
        let pid = NonZeroU32::new(763).ok_or("test pid")?;
        let doc = serde_json::json!([{
            "Id": id.as_str(), "Name": plan.container_name(), "ImageDigest": format!("sha256:{hash}"),
            "Config": {"Labels": {
                "harw.owner": "parent", "harw.run": "run1", "harw.profile": "hermetic",
                "harw.worker-source": "manager-inc-a", "harw.worker-child": "child-a",
            }},
            "State": { "Running": true, "Pid": pid.get() },
        }]);
        let valid = |doc: &serde_json::Value| {
            running_worker_matches(doc.to_string().as_bytes(), &plan, &id, pid)
        };
        assert!(valid(&doc));
        let mut wrong_pid = doc.clone();
        wrong_pid[0]["State"]["Pid"] = serde_json::json!(764);
        assert!(!valid(&wrong_pid));
        let mut wrong_child = doc.clone();
        wrong_child[0]["Config"]["Labels"]["harw.worker-child"] = serde_json::json!("child-b");
        assert!(!valid(&wrong_child));
        let mut wrong_image = doc.clone();
        wrong_image[0]["ImageDigest"] = serde_json::json!("sha256:wrong");
        assert!(!valid(&wrong_image));
        let mut stopped = doc;
        stopped[0]["State"]["Running"] = serde_json::json!(false);
        assert!(!valid(&stopped));
        Ok(())
    }
}
