//! Owner-local execution of an approved offline Cargo binary build.

use std::ffi::OsStr;
use std::fs::File;
use std::future::Future;
use std::io::{self, Read, Write};
use std::num::NonZeroU64;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harw_agent_artifact::ArtifactDigest;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, atomic::write_atomic_file_at_with_outcome,
    open_beneath, open_dir_at, open_dir_nofollow, write_atomic_at_with_outcome,
};
use harw_job_core::spec::JobWriteScope;
use harw_job_core::{
    AttemptId, ExitOutcome, JobOutcome, JobSpec, JobSpecEnvelope, SandboxRequirement, StoredJob,
    WorkspacePath,
};
use harw_job_runtime::coordinator::{
    AttemptContext, AttemptPreparation, AttemptRun, Probe, StartedAttempt,
};
use harw_job_runtime::{
    Coordinator, CoordinatorConfig, CoordinatorStore, Executor, JobHandle, JobResult,
    LinuxExecutor, LinuxExecutorOptions, LinuxSandboxBackend, RuntimeError,
};
use harw_job_store::{Conflict, FsJobRecordStore, StoreError};
use harw_placement_model::{RuntimeBackend, UnixMillis};
use harw_session_store::ApprovalStore;
use harw_types::{ContentDigest, Principal, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::materialize::{MaterializedCompile, OUTPUT, SOURCE, TOOLCHAIN, open_private_root};
use super::{
    CloudWorkloadPolicy, CompileLimits, CompilePlacement, CompilePreflightError,
    CompileRegistration, ObservedDeployment, OwnerCompileIntent, PinnedCompileInputs,
    WorkloadDecision, bound_payload, expected_job_input, timestamp,
};

const RECIPE: &str = "harw.owner-local.compile.cargo-binary-locked-offline.v1";
const MAX_PLATFORM_FILE: u64 = 64 * 1024 * 1024;
const MAX_PLATFORM_FILES: usize = 32;
const WATCH_TICK: Duration = Duration::from_secs(1);
const MAX_RECEIPT_BYTES: u64 = 16 * 1024;
const TMPFS_SUPER_MAGIC: i64 = 0x0102_1994;

/// One local-owner-selected Cargo binary and pinned build target. The request
/// surface can only identify a previously reviewed registration.
#[derive(Debug)]
pub struct CargoBinary {
    name: String,
    target: String,
    platform: Vec<PlatformFile>,
    bwrap: PlatformFile,
    trampoline: PlatformFile,
    registration: Option<ContentDigest>,
}

/// Exact bytes of one root-owned loader, system library, or trusted launcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlatformFile {
    /// Canonical path independently configured by the local operator.
    pub path: PathBuf,
    /// Digest of that exact regular file.
    pub digest: ContentDigest,
}

impl CargoBinary {
    /// Binds the executable name and platform to an explicit trusted recipe.
    /// Every platform file must be a canonical file under a system library
    /// tree. An empty list requires a fully self-contained toolchain.
    pub fn new(
        name: String,
        target: String,
        platform: Vec<PlatformFile>,
        bwrap: PlatformFile,
        trampoline: PlatformFile,
    ) -> Result<Self, CompilePreflightError> {
        let valid = |name: &str| {
            !name.is_empty()
                && name.len() <= 96
                && name.as_bytes()[0].is_ascii_alphanumeric()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        };
        if !valid(&name)
            || !valid(&target)
            || platform.len() > MAX_PLATFORM_FILES
            || platform.windows(2).any(|pair| pair[0].path >= pair[1].path)
            || platform.iter().any(|file| !library_path(&file.path))
            || !bwrap.path.is_absolute()
            || !trampoline.path.is_absolute()
        {
            return Err(CompilePreflightError::Binding);
        }
        Ok(Self {
            name,
            target,
            platform,
            bwrap,
            trampoline,
            registration: None,
        })
    }

    /// Binds the exact independently provisioned remote-to-local registration.
    #[must_use]
    pub fn with_local_registration(mut self, registration: ContentDigest) -> Self {
        self.registration = Some(registration);
        self
    }

    pub(super) fn bound_approval(
        &self,
        mut payload: serde_json::Value,
        policy: ContentDigest,
        dependencies: Option<ContentDigest>,
        limits: CompileLimits,
    ) -> serde_json::Value {
        payload["domain"] = serde_json::json!(RECIPE);
        payload["binary"] = serde_json::json!(self.name);
        payload["target"] = serde_json::json!(self.target);
        payload["platform"] = serde_json::json!(self.platform);
        payload["bwrap"] = serde_json::json!(self.bwrap);
        payload["trampoline"] = serde_json::json!(self.trampoline);
        payload["policy_digest"] = serde_json::json!(policy);
        payload["local_registration"] = serde_json::json!(self.registration);
        payload["dependencies"] = serde_json::json!(dependencies);
        payload["limits"] = serde_json::json!(limits);
        payload
    }

    fn artifact_path(&self) -> PathBuf {
        PathBuf::from("target")
            .join(&self.target)
            .join("debug")
            .join(&self.name)
    }
}

impl CompileRegistration {
    /// Creates an exact approval payload and an inert process envelope for a
    /// fixed offline build. Only the dedicated owner can install the pinned
    /// executable and fixed output directory on a claimed attempt.
    pub fn prepare_cargo_binary(
        intent: OwnerCompileIntent,
        binary: CargoBinary,
        owner: &Principal,
        inputs: &PinnedCompileInputs,
        placement: CompilePlacement<'_>,
    ) -> Result<Self, CompilePreflightError> {
        if !super::owner_matches(owner, &intent.scope) {
            return Err(CompilePreflightError::Owner);
        }
        if !inputs.matches(&intent) {
            return Err(CompilePreflightError::InputPin);
        }
        if placement.advice.candidate().runtime().backend != RuntimeBackend::Bwrap {
            return Err(CompilePreflightError::Placement);
        }
        let policy = placement.policy.digest();
        let limits = inputs.limits();
        let payload = binary.bound_approval(
            bound_payload(&intent, owner, placement)?,
            policy,
            inputs.dependency_digest(),
            limits,
        );
        let mut spec = expected_job_input(&intent.scope, &payload)?.spec;
        // The persisted template is deliberately inert in generic executors.
        spec.program = "/".to_owned();
        spec.args = [
            "build",
            "--locked",
            "--offline",
            "--bin",
            &binary.name,
            "--target",
            &binary.target,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        spec.resources.file_size_max = Some(limits.artifact_bytes);
        spec.resources.cpu_max = Some(harw_job_core::spec::CpuBandwidth::cpus(limits.cpu_count));
        spec.resources.memory_max = Some(limits.memory_bytes);
        spec.resources.pids_max = Some(limits.process_count);
        spec.resources.wall_timeout = Some(jiff::SignedDuration::from_secs(i64::from(
            limits.runtime_seconds,
        )));
        let job_input = JobSpecEnvelope::new(spec).map_err(|_| CompilePreflightError::Binding)?;
        Ok(Self {
            intent,
            approval_payload: payload,
            job_input,
            binary: Some(binary),
        })
    }
}

/// Fresh local authorization and independently verified placement for this
/// registered original worker. This is obtained from the worker owner and may
/// include an additional Fleet identity/role check before it is returned.
pub struct CurrentCompileAuthority {
    /// Current authenticated local Owner.
    pub owner: Principal,
    /// Current owner policy snapshot used for the advice.
    pub policy: Arc<CloudWorkloadPolicy>,
    /// Independently observed original worker mount and runtime.
    pub worker: ObservedDeployment,
    /// Fresh exact placement advice from the current policy.
    pub advice: WorkloadDecision,
}

/// The trusted worker's current-role reader. A Fleet application can add its
/// enrolment/grant check here but cannot use the network caller as local Owner.
/// Implementations must be bounded, read-only and never read the job store.
pub trait CompileAuthority: Send + Sync + 'static {
    /// Current local authority for the exact registered work, or revoke it.
    fn current(&self, work: &WorkId) -> Option<CurrentCompileAuthority>;
}

/// Additional sealed service authority. The registered local Owner and its
/// approval are still resolved independently on every gated operation.
pub struct CompileEffectFences {
    /// Valid current initial placement/generation through process activation.
    pub before_launch: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Rechecks the original current Worker and caller across Hub handover.
    pub while_owned: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Obtain the service owner's fresh placement confirmation after staging.
    pub confirm: Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>,
    /// Verifies the recent confirmation immediately before activation.
    pub confirmed: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// Local composition paths and launch binary pins. No request can override
/// any of these values.
pub struct CompileOwnerConfig {
    /// Stable dedicated runner and exact approved job scope.
    pub coordinator: CoordinatorConfig,
    /// Strict Linux BwrapTrampoline, delegated cgroup and exit status store.
    pub linux: LinuxExecutorOptions,
    /// Private durable artifact/receipt directory, outside the build mount.
    pub artifacts: PathBuf,
}

/// Returned after the exact durable claim. Transport retries can refer to
/// this original attempt without starting another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompileStarted {
    pub work: WorkId,
    pub attempt: AttemptId,
}

/// Provenance of one successfully built executable in the owner artifact root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompileArtifact {
    pub original: CompileStarted,
    pub recipe: String,
    pub job_binding: ContentDigest,
    pub source: ContentDigest,
    pub toolchain: ContentDigest,
    pub dependencies: Option<ContentDigest>,
    pub target: String,
    pub binary: String,
    pub digest: ArtifactDigest,
    pub sha256: [u8; 32],
    pub bytes: u64,
}

/// Read-only status of a registered original attempt.
pub enum CompileReadOutcome {
    Pending(CompileStarted),
    Artifact(CompileArtifact),
    Failed(CompileStarted),
    ArtifactUnverified {
        original: CompileStarted,
        problem: CompileArtifactProblem,
    },
    OutcomeUnknown,
}

/// Why an authoritative successful job could not prove an immutable artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompileArtifactProblem {
    SandboxProofMissing,
    InputVerificationFailed,
    ExpectedExecutableMissingOrUnsafe,
    ArtifactPublicationFailed,
    ReceiptUnavailable,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnverifiedArtifact {
    original: CompileStarted,
    job_binding: ContentDigest,
    problem: CompileArtifactProblem,
}

struct ApprovedBuild {
    registration: CompileRegistration,
    inputs: PinnedCompileInputs,
    approvals: ApprovalStore,
    authority: Arc<dyn CompileAuthority>,
    stage: PathBuf,
    artifacts: PathBuf,
    fences: Mutex<Option<Arc<CompileEffectFences>>>,
}

impl ApprovedBuild {
    fn binary(&self) -> &CargoBinary {
        self.registration
            .binary
            .as_ref()
            .expect("checked compile recipe")
    }

    fn check(&self, fresh_approval: bool) -> Result<Timestamp, CompilePreflightError> {
        if self.fences()?.is_some_and(|fences| {
            !(fences.while_owned)() || (fresh_approval && !(fences.before_launch)())
        }) {
            return Err(CompilePreflightError::Owner);
        }
        let intent = &self.registration.intent;
        let current = self
            .authority
            .current(&intent.work)
            .ok_or(CompilePreflightError::Owner)?;
        let now = UnixMillis(
            u64::try_from(Timestamp::now().as_millisecond())
                .map_err(|_| CompilePreflightError::Placement)?,
        );
        let placement = CompilePlacement {
            policy: &current.policy,
            advice: &current.advice,
            worker: &current.worker,
            now,
        };
        if fresh_approval {
            self.registration.verify_authority(
                &current.owner,
                &self.inputs,
                placement,
                &self.approvals,
            )?;
        } else {
            let payload = self.binary().bound_approval(
                bound_payload(intent, &current.owner, placement)?,
                current.policy.digest(),
                self.inputs.dependency_digest(),
                self.inputs.limits(),
            );
            if !super::owner_matches(&current.owner, &intent.scope)
                || payload != self.registration.approval_payload
            {
                return Err(CompilePreflightError::Owner);
            }
        }
        timestamp(now)
    }

    fn fences(&self) -> Result<Option<Arc<CompileEffectFences>>, CompilePreflightError> {
        self.fences
            .lock()
            .map(|fences| fences.clone())
            .map_err(|_| CompilePreflightError::Owner)
    }

    fn verify_platform(&self) -> io::Result<()> {
        let binary = self.binary();
        for file in binary
            .platform
            .iter()
            .chain([&binary.bwrap, &binary.trampoline])
        {
            verify_platform_file(file)?;
        }
        Ok(())
    }

    fn binding(&self) -> io::Result<ContentDigest> {
        let bytes =
            serde_json::to_vec(&self.registration.approval_payload).map_err(io::Error::other)?;
        Ok(ContentDigest::of(&bytes))
    }

    fn finish(&self, result: JobResult) -> io::Result<()> {
        if !result.is_success() || result.job_id != self.registration.intent.work {
            return Ok(());
        }
        self.check(false).map_err(io::Error::other)?;
        let original = CompileStarted {
            work: result.job_id.clone(),
            attempt: result.attempt_id.clone(),
        };
        let verified = self.finish_verified(result, original.clone());
        if let Err(problem) = verified {
            self.check(false).map_err(io::Error::other)?;
            let store = open_private_root(&self.artifacts)?;
            rustix::fs::flock(&store, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
            let failure = format!("unverified-{}", original.work);
            let record = UnverifiedArtifact {
                original,
                problem,
                job_binding: self.binding()?,
            };
            publish(
                &store,
                &failure,
                &serde_json::to_vec(&record).map_err(io::Error::other)?,
            )?;
            tracing::warn!(?problem, "compile completed without a verified artifact");
        }
        Ok(())
    }

    fn finish_verified(
        &self,
        result: JobResult,
        original: CompileStarted,
    ) -> Result<(), CompileArtifactProblem> {
        use CompileArtifactProblem::{
            ArtifactPublicationFailed, ExpectedExecutableMissingOrUnsafe, InputVerificationFailed,
            SandboxProofMissing,
        };
        if result.exit != Some(ExitOutcome::Exited(0))
            || !result
                .sandbox
                .is_some_and(|report| report.satisfies(SandboxRequirement::Required))
        {
            return Err(SandboxProofMissing);
        }
        let stage = MaterializedCompile::reopen(&self.stage, &result.attempt_id)
            .map_err(|_| InputVerificationFailed)?;
        stage
            .verify(&self.inputs)
            .map_err(|_| InputVerificationFailed)?;
        let binary = self.binary();
        let output = binary.artifact_path();
        let max = self.inputs.limits().artifact_bytes;
        let hashes = stage
            .read_artifact(&output, max, |read, len| {
                hash_artifact(read, len, io::sink())
            })
            .map_err(|_| ExpectedExecutableMissingOrUnsafe)?;
        stage
            .verify(&self.inputs)
            .map_err(|_| InputVerificationFailed)?;
        self.verify_platform()
            .map_err(|_| InputVerificationFailed)?;
        self.persist_artifact(original, &stage, &output, hashes, max)
            .map_err(|_| ArtifactPublicationFailed)
    }

    fn persist_artifact(
        &self,
        original: CompileStarted,
        stage: &MaterializedCompile,
        output: &Path,
        hashes: ArtifactHashes,
        max: u64,
    ) -> io::Result<()> {
        self.check(false).map_err(io::Error::other)?;
        let binary = self.binary();
        let artifact = CompileArtifact {
            original,
            recipe: RECIPE.to_owned(),
            job_binding: self.binding()?,
            source: self.inputs.source_digest,
            toolchain: self.inputs.toolchain_digest,
            dependencies: self.inputs.dependency_digest(),
            target: binary.target.clone(),
            binary: binary.name.clone(),
            digest: hashes.blake3,
            sha256: hashes.sha256,
            bytes: hashes.bytes,
        };
        let store = open_private_root(&self.artifacts)?;
        rustix::fs::flock(&store, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
        let object = format!("artifact-{}", artifact.digest);
        match inspect_object(&store, &object, max, |read, len| {
            hash_artifact(read, len, io::sink())
        }) {
            Ok(existing) if existing == hashes => store.sync_all()?,
            Ok(_) => return Err(io::Error::from(io::ErrorKind::AlreadyExists)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let result = write_atomic_file_at_with_outcome(
                    store.as_fd(),
                    OsStr::new(&object),
                    AtomicWriteOptions::private(),
                    |file| {
                        let copied = stage.read_artifact(&output, max, |read, len| {
                            hash_artifact(read, len, file)
                        })?;
                        if copied != hashes {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "compiler output changed during publication",
                            ));
                        }
                        self.check(false).map_err(io::Error::other)?;
                        Ok(())
                    },
                )?;
                if let AtomicWriteOutcome::DurabilityUncertain(error) = result {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
        self.check(false).map_err(io::Error::other)?;
        let receipt = format!("receipt-{}", artifact.original.work);
        publish(
            &store,
            &receipt,
            &serde_json::to_vec(&artifact).map_err(io::Error::other)?,
        )
    }

    fn unverified_artifact_problem(
        &self,
        original: &CompileStarted,
    ) -> io::Result<CompileArtifactProblem> {
        let store = open_private_root(&self.artifacts)?;
        let failure = format!("unverified-{}", original.work);
        let bytes = read_object(&store, &failure, MAX_RECEIPT_BYTES)?;
        let row: UnverifiedArtifact = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if &row.original != original || row.job_binding != self.binding()? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unverified artifact receipt differs from original work",
            ));
        }
        Ok(row.problem)
    }
}

struct CompileExecutor {
    linux: LinuxExecutor,
    shared: Arc<ApprovedBuild>,
    prepared: Arc<Mutex<Option<MaterializedCompile>>>,
}

impl CompileExecutor {
    fn admits(&self, spec: &JobSpec, ctx: &AttemptContext) -> bool {
        ctx.job_id == self.shared.registration.intent.work
            && ctx.lease_epoch == 1
            && ctx.attempt_id.as_str() == format!("{}-e1", ctx.job_id)
            && ctx.workspace_root == self.shared.stage
            && ctx.output_files.is_none()
            && ctx.stdio_handoff.is_none()
            && spec == &self.shared.registration.job_input.spec
    }

    fn launch_spec(
        &self,
        spec: &JobSpec,
        stage: &MaterializedCompile,
    ) -> Result<JobSpec, RuntimeError> {
        let mut spec = spec.clone();
        let output = stage.path().join(OUTPUT);
        let toolchain = stage.path().join(TOOLCHAIN);
        spec.program = utf8(&toolchain.join("bin/cargo"))?;
        spec.working_dir = WorkspacePath::new(SOURCE)?;
        spec.env = [
            ("PATH", toolchain.join("bin")),
            ("CARGO_HOME", output.join("cargo-home")),
            ("CARGO_TARGET_DIR", output.join("target")),
            ("HOME", output.join("home")),
            ("RUSTC", toolchain.join("bin/rustc")),
            ("RUSTDOC", toolchain.join("bin/rustdoc")),
        ]
        .into_iter()
        .map(|(key, path)| Ok((key.to_owned(), utf8(&path)?)))
        .collect::<Result<_, RuntimeError>>()?;
        spec.write_scope = Some(JobWriteScope::new([output])?);
        spec.validate()?;
        Ok(spec)
    }
}

impl Executor for CompileExecutor {
    type Identity = <LinuxExecutor as Executor>::Identity;

    fn prepare(&self, spec: &JobSpec, ctx: &AttemptContext) -> Option<AttemptPreparation> {
        let admitted = self.admits(spec, ctx);
        let shared = Arc::clone(&self.shared);
        let prepared = Arc::clone(&self.prepared);
        let attempt = ctx.attempt_id.clone();
        let runtime = tokio::runtime::Handle::current();
        Some(Box::new(move || {
            if !admitted {
                return Err(refused("attempt differs from the approved offline compile"));
            }
            shared.check(true).map_err(authority_error)?;
            let available = verify_budget(&shared.stage, &shared.inputs).map_err(stage_error)?;
            if available < shared.inputs.minimum_workspace_bytes() {
                return Err(refused(
                    "compile workspace lacks space for the pinned inputs and approved artifact",
                ));
            }
            let staged = MaterializedCompile::create(&shared.stage, &attempt, &shared.inputs)
                .map_err(stage_error)?;
            shared.verify_platform().map_err(stage_error)?;
            if let Some(fences) = shared.fences().map_err(authority_error)?
                && !runtime.block_on((fences.confirm)())
            {
                return Err(refused(
                    "the original Hub did not confirm the compile launch",
                ));
            }
            *prepared
                .lock()
                .map_err(|_| refused("compile preparation lock"))? = Some(staged);
            Ok(())
        }))
    }

    fn start(
        &self,
        spec: &JobSpec,
        ctx: &AttemptContext,
    ) -> Result<StartedAttempt<Self::Identity>, RuntimeError> {
        let stage = self
            .prepared
            .lock()
            .map_err(|_| refused("compile preparation lock"))?
            .take()
            .ok_or_else(|| refused("no isolated workspace for the claimed compile"))?;
        if !self.admits(spec, ctx) {
            return Err(refused("attempt differs from the approved offline compile"));
        }
        stage.verify_location().map_err(stage_error)?;
        let executable = self.launch_spec(spec, &stage)?;
        self.shared.check(true).map_err(authority_error)?;
        if self
            .shared
            .fences()
            .map_err(authority_error)?
            .is_some_and(|fences| !(fences.confirmed)())
        {
            return Err(refused("compile launch confirmation expired"));
        }
        let attempt = AttemptContext {
            workspace_root: stage.path().to_path_buf(),
            ..ctx.clone()
        };
        self.linux.start(&executable, &attempt)
    }

    fn probe(&self, identity: &Self::Identity) -> Result<Probe, RuntimeError> {
        self.linux.probe(identity)
    }

    fn reattach(
        &self,
        identity: &Self::Identity,
        ctx: &AttemptContext,
    ) -> Result<AttemptRun, RuntimeError> {
        let run = self.linux.reattach(identity, ctx)?;
        if ctx.job_id != self.shared.registration.intent.work || self.shared.check(false).is_err() {
            run.cancel();
        }
        Ok(run)
    }

    fn recorded_exit(&self, ctx: &AttemptContext) -> Option<ExitOutcome> {
        self.linux.recorded_exit(ctx)
    }

    fn finished(&self, ctx: &AttemptContext) {
        self.linux.finished(ctx);
    }
}

/// This object owns one approved original work record and its real Linux job
/// coordinator. Only a trusted local admission owner constructs it.
#[derive(Clone)]
pub struct LinuxCompileOwner {
    coordinator: Coordinator<FsJobRecordStore, CompileExecutor>,
    shared: Arc<ApprovedBuild>,
}

impl LinuxCompileOwner {
    /// Connects a dedicated existing job store, strict launcher and bounded
    /// build mount. Unsupported or weaker hosts have no compile execution.
    pub fn new(
        mut config: CompileOwnerConfig,
        jobs: FsJobRecordStore,
        registration: CompileRegistration,
        inputs: PinnedCompileInputs,
        approvals: ApprovalStore,
        authority: Arc<dyn CompileAuthority>,
    ) -> Result<Self, RuntimeError> {
        let Some(binary) = registration.binary.as_ref() else {
            return Err(refused("a registered Cargo binary build is required"));
        };
        let stage = config.coordinator.workspace_root.clone();
        if config.coordinator.scope != registration.intent.scope
            || config.coordinator.retry.max_attempts != 1
            || stage.starts_with(&config.artifacts)
            || config.artifacts.starts_with(&stage)
            || config.linux.cgroup_root.is_none()
            || config.linux.exit_status_dir.is_none()
        {
            return Err(refused(
                "compile needs an exact scope, private bounded stage, durable store and delegated cgroup",
            ));
        }
        let LinuxSandboxBackend::BwrapTrampoline {
            bwrap, trampoline, ..
        } = &mut config.linux.sandbox
        else {
            return Err(refused("compile requires the bubblewrap trampoline"));
        };
        if bwrap.executable() != binary.bwrap.path.as_path()
            || *trampoline != binary.trampoline.path
        {
            return Err(refused("compile launcher differs from its reviewed pin"));
        }
        *bwrap = bwrap
            .clone()
            .with_tmpfs_size(
                NonZeroU64::new(inputs.limits().scratch_bytes)
                    .expect("validated compile scratch bound"),
            )
            .with_pinned_platform_files(
                binary
                    .platform
                    .iter()
                    .map(|file| file.path.clone())
                    .collect(),
            );
        verify_budget(&stage, &inputs).map_err(stage_error)?;
        open_private_root(&config.artifacts).map_err(stage_error)?;
        let shared = Arc::new(ApprovedBuild {
            registration,
            inputs,
            approvals,
            authority,
            stage,
            artifacts: config.artifacts,
            fences: Mutex::new(None),
        });
        shared.verify_platform().map_err(stage_error)?;
        let coordinator = Coordinator::new(
            jobs,
            CompileExecutor {
                linux: LinuxExecutor::new(config.linux)?,
                shared: Arc::clone(&shared),
                prepared: Arc::new(Mutex::new(None)),
            },
            config.coordinator,
        )?;
        Ok(Self {
            coordinator,
            shared,
        })
    }

    /// Starts this exact approved work. A lost client reply does not detach
    /// the program from its owner or repeat the claim.
    pub async fn start(&self) -> Result<CompileStarted, RuntimeError> {
        let owned = self.clone();
        tokio::spawn(async move { owned.claim().await })
            .await
            .map_err(|error| RuntimeError::TaskFailed {
                detail: error.to_string(),
            })?
    }

    /// Starts with the additional service fences of an independently
    /// authenticated admission. The service cannot replace the local
    /// approval, scope, command, pins or output policy.
    pub async fn start_scoped(
        &self,
        fences: CompileEffectFences,
    ) -> Result<CompileStarted, RuntimeError> {
        let owned = self.clone();
        tokio::spawn(async move {
            let fences = Arc::new(fences);
            {
                let mut current = owned
                    .shared
                    .fences
                    .lock()
                    .map_err(|_| refused("compile launch fence lock"))?;
                if current.is_some() {
                    return Err(refused(
                        "the original compile admission is already selected",
                    ));
                }
                *current = Some(Arc::clone(&fences));
            }
            let result = owned.claim().await;
            if result.is_err()
                && owned.bound_record().is_ok_and(|record| {
                    record.job.state == harw_job_core::JobState::Ready && record.lease_epoch == 0
                })
            {
                let mut current = owned
                    .shared
                    .fences
                    .lock()
                    .map_err(|_| refused("compile launch fence lock"))?;
                if current
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &fences))
                {
                    *current = None;
                }
            }
            result
        })
        .await
        .map_err(|error| RuntimeError::TaskFailed {
            detail: error.to_string(),
        })?
    }

    /// Reads the authoritative original attempt state without starting,
    /// repairing or renewing anything.
    pub fn outcome(&self) -> Result<CompileReadOutcome, RuntimeError> {
        let Some(original) = self.original_attempt()? else {
            return Ok(CompileReadOutcome::OutcomeUnknown);
        };
        let record = self.bound_record()?;
        if record.job.state == harw_job_core::JobState::Running {
            return Ok(
                if record
                    .lease
                    .as_ref()
                    .is_some_and(|lease| !lease.is_expired(Timestamp::now()))
                {
                    CompileReadOutcome::Pending(original)
                } else {
                    CompileReadOutcome::OutcomeUnknown
                },
            );
        }
        if record.job.state == harw_job_core::JobState::Succeeded {
            let problem = match self.artifact(&original) {
                Ok(Some(artifact)) => return Ok(CompileReadOutcome::Artifact(artifact)),
                Ok(None) => self
                    .shared
                    .unverified_artifact_problem(&original)
                    .unwrap_or(CompileArtifactProblem::ReceiptUnavailable),
                Err(error @ RuntimeError::PermissionDenied { .. }) => return Err(error),
                Err(_) => CompileArtifactProblem::ArtifactPublicationFailed,
            };
            self.shared.check(false).map_err(authority_error)?;
            return Ok(CompileReadOutcome::ArtifactUnverified { original, problem });
        }
        let final_result = self
            .coordinator
            .finalized_attempt(&original.work, &original.attempt)?;
        if final_result.is_some_and(|result| {
            matches!(
                result.state,
                harw_job_core::LifecycleState::Failed
                    | harw_job_core::LifecycleState::TimedOut
                    | harw_job_core::LifecycleState::Cancelled
            )
        }) {
            Ok(CompileReadOutcome::Failed(original))
        } else {
            Ok(CompileReadOutcome::OutcomeUnknown)
        }
    }

    async fn claim(&self) -> Result<CompileStarted, RuntimeError> {
        let shared = &self.shared;
        let now = shared.check(true).map_err(authority_error)?;
        let expected = self
            .coordinator
            .store()
            .load_job(&shared.registration.intent.work)
            .map_err(RuntimeError::Store)?;
        shared
            .registration
            .verify_ready_record(&expected, now)
            .map_err(authority_error)?;
        if expected.job.retry.max_attempts != 1 {
            return Err(refused("compile requires a single attempt"));
        }
        let shared = Arc::clone(shared);
        let handle = self
            .coordinator
            .start_reviewed_existing(
                expected,
                Box::new(move |actual| {
                    shared
                        .check(true)
                        .and_then(|now| shared.registration.verify_ready_record(actual, now))
                        .map_err(|error| StoreError::Conflict {
                            id: actual.job.id.as_str().to_owned(),
                            conflict: Conflict::Rejected {
                                detail: error.to_string(),
                            },
                        })
                }),
            )
            .await?;
        let original = CompileStarted {
            work: self.shared.registration.intent.work.clone(),
            attempt: handle.attempt_id().clone(),
        };
        self.supervise(handle);
        Ok(original)
    }

    /// Resumes actual coordinator supervision for the original runner.
    /// Interrupted staging has no activation and cannot start another attempt.
    pub async fn recover(&self) -> Result<(), RuntimeError> {
        let expected = self.bound_record()?;
        if expected.lease_epoch == 1
            && let Some(recovery) = self.coordinator.recover_reviewed_existing(expected).await?
            && let Some(handle) = recovery.handle
        {
            self.supervise(handle);
        }
        let owned = self.clone();
        tokio::task::spawn_blocking(move || {
            if owned.shared.check(false).is_err() {
                return Ok(());
            }
            if let Some(original) = owned.original_attempt()?
                && owned.artifact(&original)?.is_none()
                && let Some(result) = owned
                    .coordinator
                    .finalized_attempt(&original.work, &original.attempt)?
            {
                owned.shared.finish(result).map_err(stage_error)?;
            }
            Ok::<(), RuntimeError>(())
        })
        .await
        .map_err(|error| RuntimeError::TaskFailed {
            detail: error.to_string(),
        })??;
        Ok(())
    }

    /// Retrieves the existing durable claim after an uncertain start reply.
    /// Current authority and the exact registered scope are required.
    pub fn original_attempt(&self) -> Result<Option<CompileStarted>, RuntimeError> {
        let shared = &self.shared;
        shared.check(false).map_err(authority_error)?;
        let work = &shared.registration.intent.work;
        let record = self.bound_record()?;
        if record.lease_epoch != 1 {
            return Ok(None);
        }
        let attempt =
            AttemptId::new(format!("{work}-e1")).map_err(|error| refused(&error.to_string()))?;
        Ok(Some(CompileStarted {
            work: work.clone(),
            attempt,
        }))
    }

    fn bound_record(&self) -> Result<StoredJob, RuntimeError> {
        let shared = &self.shared;
        let record = self
            .coordinator
            .store()
            .load_job(&shared.registration.intent.work)
            .map_err(RuntimeError::Store)?;
        if record.scope != shared.registration.intent.scope
            || record.job.retry.max_attempts != 1
            || record.input
                != serde_json::to_value(&shared.registration.job_input)
                    .map_err(|error| refused(&error.to_string()))?
        {
            return Err(refused(
                "existing compile work differs from the approved binding",
            ));
        }
        Ok(record)
    }

    /// Reads the original artifact receipt under the current authority.
    /// Returning no receipt means completion could not yet be proven.
    pub fn artifact(
        &self,
        original: &CompileStarted,
    ) -> Result<Option<CompileArtifact>, RuntimeError> {
        let shared = &self.shared;
        shared.check(false).map_err(authority_error)?;
        if original.work != shared.registration.intent.work
            || original.attempt.as_str() != format!("{}-e1", original.work)
        {
            return Err(refused("compile receipt belongs to a different work"));
        }
        let record = self
            .coordinator
            .store()
            .load_job(&original.work)
            .map_err(RuntimeError::Store)?;
        let succeeded = record.completion.as_ref().is_some_and(|completion| {
            matches!(&completion.outcome, JobOutcome::Succeeded { result }
                if result.get("attempt_id").and_then(serde_json::Value::as_str) == Some(original.attempt.as_str()))
        });
        if !succeeded
            || record.scope != shared.registration.intent.scope
            || record.lease_epoch != 1
            || record.input
                != serde_json::to_value(&shared.registration.job_input)
                    .map_err(|error| refused(&error.to_string()))?
        {
            return Ok(None);
        }
        let store = open_private_root(&shared.artifacts).map_err(stage_error)?;
        rustix::fs::flock(&store, rustix::fs::FlockOperation::NonBlockingLockShared)
            .map_err(|error| stage_error(error.into()))?;
        let receipt = format!("receipt-{}", original.work);
        let receipt = match read_object(&store, &receipt, MAX_RECEIPT_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(stage_error(error)),
        };
        let artifact: CompileArtifact =
            serde_json::from_slice(&receipt).map_err(|error| refused(&error.to_string()))?;
        if &artifact.original != original
            || artifact.recipe != RECIPE
            || artifact.job_binding != shared.binding().map_err(stage_error)?
            || artifact.source != shared.inputs.source_digest
            || artifact.toolchain != shared.inputs.toolchain_digest
            || artifact.dependencies != shared.inputs.dependency_digest()
            || artifact.target != shared.binary().target
            || artifact.binary != shared.binary().name
        {
            return Err(refused(
                "compile artifact receipt differs from the approved work",
            ));
        }
        let name = format!("artifact-{}", artifact.digest);
        let hashes = inspect_object(
            &store,
            &name,
            shared.inputs.limits().artifact_bytes,
            |read, len| hash_artifact(read, len, io::sink()),
        )
        .map_err(stage_error)?;
        if hashes.bytes != artifact.bytes
            || hashes.blake3 != artifact.digest
            || hashes.sha256 != artifact.sha256
        {
            return Err(refused(
                "compile artifact bytes differ from the original receipt",
            ));
        }
        store.sync_all().map_err(stage_error)?;
        shared.check(false).map_err(authority_error)?;
        Ok(Some(artifact))
    }

    fn supervise(&self, handle: JobHandle) {
        let owned = self.clone();
        tokio::spawn(async move {
            let mut observed = Box::pin(handle.wait());
            let mut interval = tokio::time::interval(WATCH_TICK);
            loop {
                tokio::select! {
                    result = &mut observed => {
                        if let Ok(result) = result {
                            let shared = Arc::clone(&owned.shared);
                            let terminal = tokio::task::spawn_blocking(move || shared.finish(result)).await;
                            if !matches!(terminal, Ok(Ok(()))) {
                                tracing::warn!("compile result could not be durably verified");
                            }
                        }
                        break;
                    }
                    _ = interval.tick() => {
                        let shared = Arc::clone(&owned.shared);
                        let current = tokio::task::spawn_blocking(move || shared.check(false)).await;
                        if !matches!(current, Ok(Ok(_))) {
                            owned.coordinator.cancel(&owned.shared.registration.intent.work);
                        }
                    }
                }
            }
        });
    }
}

fn library_path(path: &Path) -> bool {
    ["/usr/lib", "/usr/lib64", "/lib", "/lib64", "/lib32"]
        .into_iter()
        .any(|tree| path.starts_with(tree) && path != Path::new(tree))
}

fn verify_platform_file(pin: &PlatformFile) -> io::Result<()> {
    let relative = pin.path.strip_prefix("/").map_err(io::Error::other)?;
    let parents = relative
        .parent()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let name = Path::new(
        relative
            .file_name()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?,
    );
    let mut system = File::from(open_dir_nofollow(Path::new("/"))?);
    for component in parents {
        system = open_dir_at(system.as_fd(), Path::new(component))?;
        let metadata = system.metadata()?;
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "compile platform path has a writable parent",
            ));
        }
    }
    let file = open_beneath(system.as_fd(), name, OpenMode::read_only())?;
    let meta = file.metadata()?;
    let secure = |meta: &std::fs::Metadata| {
        meta.is_file()
            && meta.uid() == 0
            && meta.nlink() == 1
            && meta.mode() & 0o7022 == 0
            && (0 < meta.len() && meta.len() <= MAX_PLATFORM_FILE)
    };
    if !secure(&meta) || pin.path.canonicalize()? != pin.path {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "compile platform file is not root-owned and canonical",
        ));
    }
    let mut bytes = Vec::new();
    (&file).take(meta.len() + 1).read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    if !secure(&after)
        || after.len() != bytes.len() as u64
        || after.ctime() != meta.ctime()
        || after.ctime_nsec() != meta.ctime_nsec()
        || ContentDigest::of(&bytes) != pin.digest
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "compile platform pin mismatch",
        ));
    }
    Ok(())
}

fn verify_budget(path: &Path, inputs: &PinnedCompileInputs) -> io::Result<u64> {
    let root = open_private_root(path)?;
    let stat = rustix::fs::fstatfs(&root)?;
    let capacity = rustix::fs::fstatvfs(&root)?;
    let limits = inputs.limits();
    if i128::from(stat.f_type) != i128::from(TMPFS_SUPER_MAGIC)
        || capacity.f_frsize.saturating_mul(capacity.f_blocks) > limits.workspace_bytes
        || capacity.f_frsize == 0
        || capacity.f_blocks == 0
        || capacity.f_files == 0
        || capacity.f_files > limits.workspace_inodes
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "compile workspace needs a bounded private tmpfs",
        ));
    }
    Ok(capacity.f_frsize.saturating_mul(capacity.f_bavail))
}

fn read_object(root: &File, name: &str, max: u64) -> io::Result<Vec<u8>> {
    inspect_object(root, name, max, |reader, _| {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

fn inspect_object<T>(
    root: &File,
    name: &str,
    max: u64,
    read: impl FnOnce(&mut dyn Read, u64) -> io::Result<T>,
) -> io::Result<T> {
    match harw_fsutil::entry_type_at(root.as_fd(), Path::new(name))? {
        Some(harw_fsutil::EntryType::File) => {}
        None => return Err(io::Error::from(io::ErrorKind::NotFound)),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsafe compile artifact",
            ));
        }
    }
    let file = open_beneath(root.as_fd(), Path::new(name), OpenMode::read_only())?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != root.metadata()?.uid()
        || meta.nlink() != 1
        || meta.mode() & 0o7777 != 0o600
        || meta.len() == 0
        || meta.len() > max
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsafe compile artifact",
        ));
    }
    let mut reader = (&file).take(meta.len());
    let result = read(&mut reader, meta.len())?;
    let after = file.metadata()?;
    if reader.limit() != 0
        || meta.len() != after.len()
        || meta.ctime() != after.ctime()
        || meta.ctime_nsec() != after.ctime_nsec()
        || !harw_fsutil::same_file_at(root.as_fd(), Path::new(name), &file)?
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "changed compile artifact",
        ));
    }
    Ok(result)
}

#[derive(PartialEq, Eq)]
struct ArtifactHashes {
    bytes: u64,
    sha256: [u8; 32],
    blake3: ArtifactDigest,
}

fn hash_artifact(
    reader: &mut dyn Read,
    len: u64,
    mut sink: impl Write,
) -> io::Result<ArtifactHashes> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    if header != *b"\x7fELF" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "compiler did not produce an ELF artifact",
        ));
    }
    let mut sha256 = Sha256::new();
    let mut blake3 = blake3::Hasher::new();
    sha256.update(header);
    blake3.update(&header);
    sink.write_all(&header)?;
    let mut remaining = len
        .checked_sub(4)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
    let mut buffer = vec![0; 128 * 1024];
    while remaining != 0 {
        let count =
            usize::try_from(remaining.min(buffer.len() as u64)).map_err(io::Error::other)?;
        let part = &mut buffer[..count];
        reader.read_exact(part)?;
        sha256.update(&*part);
        blake3.update(part);
        sink.write_all(part)?;
        remaining -= count as u64;
    }
    Ok(ArtifactHashes {
        bytes: len,
        sha256: sha256.finalize().into(),
        blake3: ArtifactDigest::from_bytes(*blake3.finalize().as_bytes()),
    })
}

fn publish(root: &File, name: &str, bytes: &[u8]) -> io::Result<()> {
    match read_object(root, name, bytes.len() as u64) {
        Ok(existing) if existing != bytes => {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        Ok(_) => return root.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match write_atomic_at_with_outcome(
        root.as_fd(),
        OsStr::new(name),
        bytes,
        AtomicWriteOptions::private(),
    )? {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(error) => Err(error),
    }
}

fn utf8(path: &Path) -> Result<String, RuntimeError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| refused("compile requires UTF-8 owner paths"))
}

fn refused(detail: &str) -> RuntimeError {
    RuntimeError::InvalidConfig {
        detail: detail.to_owned(),
    }
}

fn authority_error(error: CompilePreflightError) -> RuntimeError {
    RuntimeError::PermissionDenied {
        operation: "approved offline compile",
        detail: error.to_string(),
    }
}

fn stage_error(error: io::Error) -> RuntimeError {
    RuntimeError::Os {
        operation: "verified compile workspace or artifact",
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> PlatformFile {
        PlatformFile {
            path: PathBuf::from(path),
            digest: ContentDigest::of(path.as_bytes()),
        }
    }

    #[test]
    fn offline_compile_registration_binds_binary_platform_and_launchers() {
        let bwrap = file("/usr/bin/bwrap");
        let trampoline = file("/usr/bin/harw-job-exec");
        let library = file("/usr/lib/glibc/ld-linux.so.2");
        let target = "x86_64-unknown-linux-gnu".to_owned();
        assert!(
            CargoBinary::new(
                "--bin".to_owned(),
                target.clone(),
                vec![],
                bwrap.clone(),
                trampoline.clone()
            )
            .is_err()
        );
        assert!(
            CargoBinary::new(
                "fixture".to_owned(),
                "../bad-target".to_owned(),
                vec![],
                bwrap.clone(),
                trampoline.clone()
            )
            .is_err()
        );
        assert!(
            CargoBinary::new(
                "fixture".to_owned(),
                target.clone(),
                vec![file("/etc/credentials")],
                bwrap.clone(),
                trampoline.clone()
            )
            .is_err()
        );
        let binary = CargoBinary::new(
            "fixture".to_owned(),
            target,
            vec![library.clone()],
            bwrap.clone(),
            trampoline.clone(),
        )
        .unwrap();
        let policy = ContentDigest::of(b"owner placement configuration");
        let payload = binary.bound_approval(
            serde_json::json!({}),
            policy,
            None,
            CompileLimits::default(),
        );
        assert_eq!(payload["domain"], RECIPE);
        assert_eq!(payload["binary"], "fixture");
        assert_eq!(payload["target"], "x86_64-unknown-linux-gnu");
        assert_eq!(payload["platform"], serde_json::json!([library]));
        assert_eq!(payload["bwrap"], serde_json::json!(bwrap));
        assert_eq!(payload["trampoline"], serde_json::json!(trampoline));
        assert_eq!(payload["policy_digest"], serde_json::json!(policy));
        assert_eq!(
            binary.artifact_path(),
            Path::new("target/x86_64-unknown-linux-gnu/debug/fixture")
        );
    }
}
