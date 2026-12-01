//! Locally approved compile composition for a single enrolled Worker.

use std::fs::File;
use std::io::Read;
use std::num::NonZeroU64;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use harw_cloud_gateway::fleet::wire::{
    CompileArtifactProblem, CompileArtifactSummary, CompileAttempt, CompileOutcome, CompileSelector,
};
use harw_cloud_gateway::fleet::{
    CompileAdmission, CompileFuture, CompileLookup, FleetCompileOwner, FleetError, FleetRuntime,
    FleetTrust, Member, PeerBinding, Role,
};
use harw_fsutil::{OpenMode, open_beneath, open_dir_at, open_dir_nofollow};
use harw_job_executor_bwrap::BwrapExecutor;
use harw_job_runtime::{
    Budget, CoordinatorConfig, HostReport, Job, JobKind, JobScope, LinuxExecutorOptions,
    LinuxSandboxBackend, RunnerId, RuntimeError, StoredJob,
};
use harw_job_store::{FsJobRecordStore, JobRecordStore};
use harw_placement_model::{
    DimensionStates, Enforcement, NodeOffer, NodeState, RequiredDimensions, RuntimeBackend,
    RuntimeOffer, RuntimeRequirements, UnixMillis,
};
use harw_runtime::deployment::DeploymentProfile;
use harw_runtime::deployment::cloud_compile_handoff::owner::{
    CargoBinary, CompileAuthority, CompileEffectFences, CompileOwnerConfig, CompileReadOutcome,
    CompileStarted, CurrentCompileAuthority, LinuxCompileOwner, PlatformFile,
};
use harw_runtime::deployment::cloud_compile_handoff::{
    CompileLimits, CompilePlacement, CompileRegistration, OwnerCompileIntent, PinnedCompileInputs,
};
use harw_runtime::deployment::cloud_placement::{
    CandidateSelection, CloudWorkload, CloudWorkloadPolicy, ObservedDeployment,
};
use harw_session_store::approval::{ApprovalRecord, ApprovalStore};
use harw_types::{
    ContentDigest, IngressSurface, ItemId, NodeId, PermissionTier, Principal, PrincipalKind,
    ReviewDecision, SessionId, SystemClock, TenantId, ToolCallId, WorkId, WorkspaceId,
};
use jiff::Timestamp;
use serde::Deserialize;

use super::super::{PreparedFleet, plain_absolute, private_directory};

const REGISTRATION_LIMIT: u64 = 128 * 1024;
const PROFILE: DeploymentProfile = DeploymentProfile::CompileHub;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalConfig {
    version: u8,
    local_owner_uid: u32,
    actor: Member,
    fleet: String,
    worker: PeerBinding,
    worker_epoch: NonZeroU64,
    registration: String,
    instance: String,
    tenant: TenantId,
    workspace: WorkspaceId,
    work: WorkId,
    approval_session: SessionId,
    approval_request: ItemId,
    approval_call: ToolCallId,
    policy: PathBuf,
    bundle_store: PathBuf,
    source: ContentDigest,
    toolchain: ContentDigest,
    dependencies: Option<ContentDigest>,
    #[serde(default)]
    limits: CompileLimits,
    binary: String,
    target: String,
    platform: Vec<FilePin>,
    bwrap: FilePin,
    trampoline: FilePin,
    jobs: PathBuf,
    approval_root: PathBuf,
    workspace_root: PathBuf,
    artifact_store: PathBuf,
    plans: PathBuf,
    exits: PathBuf,
    cgroup: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilePin {
    path: PathBuf,
    digest: ContentDigest,
}

impl From<FilePin> for PlatformFile {
    fn from(file: FilePin) -> Self {
        Self {
            path: file.path,
            digest: file.digest,
        }
    }
}

struct LiveOwner {
    registration_path: PathBuf,
    registration_digest: ContentDigest,
    policy_path: PathBuf,
    policy: Arc<CloudWorkloadPolicy>,
    cgroup: PathBuf,
    worker: NodeId,
    epoch: NonZeroU64,
    instance: String,
    local_uid: u32,
    expected_work: WorkId,
    fleet: Option<(Weak<FleetRuntime>, Member, CompileSelector)>,
}

impl LiveOwner {
    fn observe(&self) -> Option<CurrentCompileAuthority> {
        if self.local_uid != rustix::process::getuid().as_raw()
            || self.local_uid != rustix::process::geteuid().as_raw()
            || ContentDigest::of(
                read_root_config(&self.registration_path, REGISTRATION_LIMIT)
                    .ok()?
                    .as_bytes(),
            ) != self.registration_digest
            || ContentDigest::of(
                read_root_config(&self.policy_path, CloudWorkloadPolicy::MAX_BYTES as u64)
                    .ok()?
                    .as_bytes(),
            ) != self.policy.digest()
        {
            return None;
        }
        let current = || {
            self.fleet
                .as_ref()
                .is_none_or(|(runtime, actor, selector)| {
                    runtime
                        .upgrade()
                        .is_some_and(|runtime| runtime.compile_subject_current(actor, selector))
                })
        };
        if !current() {
            return None;
        }
        let host = HostReport::probe_with_cgroup_root(Some(&self.cgroup));
        if host.target_os != "linux"
            || host.user_namespaces == Some(false)
            || host.landlock.usable_abi().is_none_or(|abi| abi < 5)
            || !host.cgroup_v2_delegated
        {
            return None;
        }
        let now = UnixMillis(u64::try_from(Timestamp::now().as_millisecond()).ok()?);
        let offer = NodeOffer {
            node: self.worker.as_str().to_owned(),
            state: NodeState::Active,
            last_seen: now,
            runtimes: vec![RuntimeOffer {
                backend: RuntimeBackend::Bwrap,
                dimensions: DimensionStates::uniform(Enforcement::Enforced),
                observed: now,
                ttl_ms: 5_000,
            }],
        };
        let worker = ObservedDeployment::from_trusted_mount(
            &self.worker,
            &self.instance,
            self.epoch,
            &[PROFILE],
            PROFILE.mounts(),
            offer,
        )
        .ok()?;
        let advice = self
            .policy
            .advise(
                CloudWorkload::Compile,
                std::slice::from_ref(&worker),
                RuntimeRequirements {
                    backend: RuntimeBackend::Bwrap,
                    required: RequiredDimensions::default(),
                    allow_rootful: false,
                    max_silence_ms: 5_000,
                },
                CandidateSelection::Exact {
                    node: &self.worker,
                    instance: &self.instance,
                },
                now,
            )
            .ok()?;
        if !current() {
            return None;
        }
        // This is the kernel-witnessed UID named by an independent root-owned
        // local grant. The remote Fleet Member only participates in current().
        let owner = Principal::trusted_ingress(
            PrincipalKind::Human,
            format!("uid:{}", self.local_uid),
            IngressSurface::Cli,
            PermissionTier::Owner,
        );
        Some(CurrentCompileAuthority {
            owner,
            policy: Arc::clone(&self.policy),
            worker,
            advice,
        })
    }
}

impl CompileAuthority for LiveOwner {
    fn current(&self, work: &WorkId) -> Option<CurrentCompileAuthority> {
        if work != &self.expected_work {
            return None;
        }
        self.observe()
    }
}

struct Loaded {
    actor: Member,
    selector: CompileSelector,
    work: WorkId,
    scope: JobScope,
    approval_session: SessionId,
    approval_request: ItemId,
    approval_call: ToolCallId,
    job_root: PathBuf,
    approvals: ApprovalStore,
    input: PinnedCompileInputs,
    registration: CompileRegistration,
    approval_digest: ContentDigest,
    owner_config: CompileOwnerConfig,
    authority: LiveOwner,
}

impl Loaded {
    fn read(path: &Path) -> Result<Self, String> {
        let raw = read_root_config(path, REGISTRATION_LIMIT)?;
        let config: LocalConfig =
            toml::from_str(&raw).map_err(|_| "invalid local compile registration")?;
        let registration_digest = ContentDigest::of(raw.as_bytes());
        let mut selector = CompileSelector {
            fleet: config.fleet,
            worker: config.worker,
            worker_epoch: config.worker_epoch,
            registration: config.registration,
            approval: *registration_digest.as_bytes(),
        };
        if config.version != 1
            || !config.actor.valid()
            || config.actor.tenant != config.tenant.as_str()
            || !selector.valid()
            || config.actor.node == selector.worker.node
            || config.actor.fingerprint == selector.worker.fingerprint
            || config.local_owner_uid != rustix::process::getuid().as_raw()
            || config.local_owner_uid != rustix::process::geteuid().as_raw()
            || [
                &config.jobs,
                &config.approval_root,
                &config.bundle_store,
                &config.workspace_root,
                &config.artifact_store,
                &config.plans,
                &config.exits,
            ]
            .into_iter()
            .any(|path| private_directory(path).is_none())
            || !plain_absolute(&config.cgroup)
        {
            return Err(
                "compile registration violates the local Owner, Worker or storage boundary".into(),
            );
        }
        let authority = LiveOwner {
            registration_path: path.to_path_buf(),
            registration_digest,
            policy_path: config.policy.clone(),
            policy: Arc::new(
                CloudWorkloadPolicy::load_from_str(&read_root_config(
                    &config.policy,
                    CloudWorkloadPolicy::MAX_BYTES as u64,
                )?)
                .map_err(|error| error.to_string())?,
            ),
            cgroup: config.cgroup.clone(),
            worker: NodeId::try_from_str(&selector.worker.node)
                .map_err(|error| error.to_string())?,
            epoch: selector.worker_epoch,
            local_uid: config.local_owner_uid,
            instance: config.instance,
            expected_work: config.work.clone(),
            fleet: None,
        };
        let input = PinnedCompileInputs::load_reviewed(
            &config.bundle_store,
            config.source,
            config.toolchain,
            config.dependencies,
            config.limits,
        )
        .map_err(|error| error.to_string())?;
        let bwrap = BwrapExecutor::discover().map_err(|error| error.to_string())?;
        if bwrap.executable() != config.bwrap.path.as_path() {
            return Err("installed bubblewrap does not match the reviewed launcher path".into());
        }
        let linux = LinuxExecutorOptions {
            sandbox: LinuxSandboxBackend::BwrapTrampoline {
                bwrap,
                trampoline: config.trampoline.path.clone(),
                plan_dir: config.plans,
            },
            cgroup_root: Some(config.cgroup),
            exit_status_dir: Some(config.exits),
            ..LinuxExecutorOptions::default()
        };
        let binary = CargoBinary::new(
            config.binary,
            config.target,
            config.platform.into_iter().map(Into::into).collect(),
            config.bwrap.into(),
            config.trampoline.into(),
        )
        .map_err(|error| error.to_string())?
        .with_local_registration(registration_digest);
        let current = authority
            .observe()
            .ok_or("compile registration has no eligible local runtime")?;
        let actor = current
            .owner
            .approval_actor()
            .ok_or("local approval actor unavailable")?;
        let scope = JobScope::new(config.tenant, config.workspace, actor);
        let now = UnixMillis(
            u64::try_from(Timestamp::now().as_millisecond())
                .map_err(|_| "compile clock unavailable")?,
        );
        let registration = CompileRegistration::prepare_cargo_binary(
            OwnerCompileIntent {
                scope: scope.clone(),
                work: config.work.clone(),
                record_revision: 0,
                source: config.source,
                toolchain: config.toolchain,
                approval_session: config.approval_session.clone(),
                approval_request: config.approval_request.clone(),
                approval_call: config.approval_call.clone(),
            },
            binary,
            &current.owner,
            &input,
            CompilePlacement {
                policy: &current.policy,
                advice: &current.advice,
                worker: &current.worker,
                now,
            },
        )
        .map_err(|error| error.to_string())?;
        let approval_digest = ContentDigest::of(
            &serde_json::to_vec(registration.approval_payload())
                .map_err(|error| error.to_string())?,
        );
        selector.approval = *approval_digest.as_bytes();
        let mut coordinator = CoordinatorConfig::new(
            RunnerId::new(format!("compile-{}", config.work)).map_err(|error| error.to_string())?,
            config.workspace_root,
        );
        coordinator.scope = scope.clone();
        Ok(Self {
            actor: config.actor,
            selector,
            work: config.work,
            scope,
            approval_session: config.approval_session,
            approval_request: config.approval_request,
            approval_call: config.approval_call,
            job_root: config.jobs,
            approvals: ApprovalStore::new(&config.approval_root),
            input,
            registration,
            approval_digest,
            owner_config: CompileOwnerConfig {
                coordinator,
                linux,
                artifacts: config.artifact_store,
            },
            authority,
        })
    }

    fn approve(&self) -> Result<(), String> {
        let now = Timestamp::now();
        let mut job = Job::new(
            self.work.clone(),
            JobKind::Custom("process".to_owned()),
            Budget::unbounded(),
            self.owner_config.coordinator.retry.clone(),
            now,
        );
        job.mark_ready(now).map_err(|error| error.to_string())?;
        let input = serde_json::to_value(self.registration.job_input())
            .map_err(|error| error.to_string())?;
        let jobs =
            FsJobRecordStore::create_ambient(&self.job_root).map_err(|error| error.to_string())?;
        jobs.create_job(StoredJob {
            job,
            scope: self.scope.clone(),
            input,
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        })
        .map_err(|error| error.to_string())?;
        let approvals = &self.approvals;
        let actor = self.scope.submitter();
        approvals
            .issue_with_payload(
                &ApprovalRecord {
                    request: self.approval_request.clone(),
                    session: self.approval_session.clone(),
                    call_id: self.approval_call.clone(),
                    actor: actor.clone(),
                    issued_at: now,
                    tenant: Some(self.scope.tenant().clone()),
                },
                self.registration.approval_payload(),
            )
            .map_err(|error| error.to_string())?;
        approvals
            .resolve(
                &self.approval_session,
                &self.approval_request,
                ReviewDecision::ApprovedOnce,
                None,
                actor,
                &SystemClock,
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

pub(in super::super) fn review(
    prepared: &PreparedFleet,
    approved: Option<&str>,
) -> Result<(), String> {
    let path = prepared
        .config
        .compile_registration
        .as_ref()
        .ok_or("no local compile registration selected")?;
    let loaded = Loaded::read(path)?;
    if prepared.config.local.role != Role::Worker
        || prepared.local_binding != loaded.selector.worker
        || prepared.config.fleet != loaded.selector.fleet
        || prepared.trust.worker_epoch(&loaded.selector.worker)
            != Some(loaded.selector.worker_epoch)
        || !prepared.trust.owner_is_current(&loaded.actor)
    {
        return Err(
            "compile review requires the exact current Worker and remote Owner enrollment".into(),
        );
    }
    let journal = harw_cloud_gateway::fleet::WorkerStore::open(
        &prepared.config.journal,
        &prepared.config.fleet,
        &prepared.local_binding,
    )
    .map_err(|error| error.to_string())?;
    let enrolled = journal
        .read(|state| state.enrollment())
        .map_err(|error| error.to_string())?;
    if enrolled.tenant != loaded.actor.tenant || enrolled.epoch != loaded.selector.worker_epoch {
        return Err("compile review requires the exact durable Worker enrollment".into());
    }
    println!("{}", review_loaded(&loaded, approved)?);
    Ok(())
}

/// Trusted local embedding entry point for inspecting or approving one
/// root-provisioned compile registration against the actual Fleet Worker.
pub fn review_local_fleet_compile(
    runtime: &FleetRuntime,
    path: &Path,
    approved: Option<&str>,
) -> Result<serde_json::Value, String> {
    let loaded = Loaded::read(path)?;
    if !runtime.compile_subject_current(&loaded.actor, &loaded.selector) {
        return Err(
            "compile review requires the exact current Worker and remote Owner enrollment".into(),
        );
    }
    review_loaded(&loaded, approved)
}

fn review_loaded(loaded: &Loaded, approved: Option<&str>) -> Result<serde_json::Value, String> {
    let digest = loaded.approval_digest;
    if let Some(approval) = approved {
        if approval != digest.to_string() {
            return Err("the local compile approval digest changed; review the new payload".into());
        }
        loaded.approve()?;
    }
    Ok(serde_json::json!({
        "state": if approved.is_some() { "approved_once" } else { "review_required" },
        "digest": digest,
        "registration": loaded.selector.registration,
        "actor": loaded.actor,
        "approval": loaded.registration.approval_payload(),
    }))
}

/// Mounts the locally reviewed owner on its independently selected Worker.
/// The registration must be root-owned and grant the exact kernel caller UID.
pub async fn mount_local_fleet_compile(
    runtime: &Arc<FleetRuntime>,
    path: &Path,
) -> Result<(), String> {
    let mut loaded = Loaded::read(path)?;
    if !runtime.compile_original_worker(&loaded.actor, &loaded.selector) {
        return Err("compile registration does not match this original enrolled Worker".into());
    }
    loaded.authority.fleet = Some((
        Arc::downgrade(runtime),
        loaded.actor.clone(),
        loaded.selector.clone(),
    ));
    let jobs =
        FsJobRecordStore::create_ambient(&loaded.job_root).map_err(|error| error.to_string())?;
    let owner = LinuxCompileOwner::new(
        loaded.owner_config,
        jobs,
        loaded.registration,
        loaded.input,
        loaded.approvals,
        Arc::new(loaded.authority),
    )
    .map_err(|error| error.to_string())?;
    owner.recover().await.map_err(|error| error.to_string())?;
    runtime
        .mount_compile_owner(Arc::new(Mounted {
            owner,
            actor: loaded.actor,
            selector: loaded.selector,
        }))
        .map_err(|error| error.to_string())
}

struct Mounted {
    owner: LinuxCompileOwner,
    actor: Member,
    selector: CompileSelector,
}

impl FleetCompileOwner for Mounted {
    fn start(&self, request: CompileAdmission) -> CompileFuture<'_> {
        Box::pin(async move {
            if request.actor() != &self.actor || request.selector() != &self.selector {
                return Err(FleetError::Denied);
            }
            self.owner
                .start_scoped(CompileEffectFences {
                    before_launch: request.before_launch(),
                    while_owned: request.while_owned(),
                    confirm: request.confirm(),
                    confirmed: request.confirmed(),
                })
                .await
                .map(|record| CompileOutcome::Pending(attempt(record)))
                .map_err(owner_error)
        })
    }

    fn lookup(&self, request: CompileLookup) -> CompileFuture<'_> {
        Box::pin(async move {
            if request.actor() != &self.actor || request.selector() != &self.selector {
                return Err(FleetError::Denied);
            }
            let current = request.current();
            let owner = self.owner.clone();
            tokio::task::spawn_blocking(move || {
                if !current() {
                    return Err(FleetError::Denied);
                }
                let result = owner.outcome().map_err(owner_error)?;
                if !current() {
                    return Err(FleetError::Denied);
                }
                Ok(match result {
                    CompileReadOutcome::Pending(record) => CompileOutcome::Pending(attempt(record)),
                    CompileReadOutcome::Failed(record) => CompileOutcome::Failed(attempt(record)),
                    CompileReadOutcome::OutcomeUnknown => CompileOutcome::OutcomeUnknown,
                    CompileReadOutcome::ArtifactUnverified { original, problem } => {
                        CompileOutcome::ArtifactUnverified {
                            original: attempt(original),
                            problem: artifact_problem(problem),
                        }
                    }
                    CompileReadOutcome::Artifact(artifact) => {
                        CompileOutcome::Artifact(CompileArtifactSummary {
                            original: attempt(artifact.original),
                            source: *artifact.source.as_bytes(),
                            toolchain: *artifact.toolchain.as_bytes(),
                            dependencies: artifact.dependencies.map(|pin| *pin.as_bytes()),
                            sha256: artifact.sha256,
                            bytes: artifact.bytes,
                            target: artifact.target,
                            binary: artifact.binary,
                        })
                    }
                })
            })
            .await
            .map_err(|_| FleetError::Unavailable)?
        })
    }
}

fn attempt(original: CompileStarted) -> CompileAttempt {
    CompileAttempt {
        work: original.work.as_str().to_owned(),
        attempt: original.attempt.as_str().to_owned(),
    }
}

fn artifact_problem(
    problem: harw_runtime::deployment::cloud_compile_handoff::owner::CompileArtifactProblem,
) -> CompileArtifactProblem {
    use harw_runtime::deployment::cloud_compile_handoff::owner::CompileArtifactProblem as LocalProblem;
    match problem {
        LocalProblem::SandboxProofMissing => CompileArtifactProblem::SandboxProofMissing,
        LocalProblem::InputVerificationFailed => CompileArtifactProblem::InputVerificationFailed,
        LocalProblem::ExpectedExecutableMissingOrUnsafe => {
            CompileArtifactProblem::ExpectedExecutableMissingOrUnsafe
        }
        LocalProblem::ArtifactPublicationFailed => {
            CompileArtifactProblem::ArtifactPublicationFailed
        }
        LocalProblem::ReceiptUnavailable => CompileArtifactProblem::ReceiptUnavailable,
    }
}

fn owner_error(error: RuntimeError) -> FleetError {
    match error {
        RuntimeError::PermissionDenied { .. } => FleetError::Denied,
        RuntimeError::StoreConflict(_) => FleetError::Conflict,
        _ => FleetError::Unavailable,
    }
}

fn read_root_config(path: &Path, max: u64) -> Result<String, String> {
    let refuse = || {
        "compile configuration must be a bounded root-owned file with protected ancestry".to_owned()
    };
    if !plain_absolute(path) {
        return Err(refuse());
    }
    let rel = path.strip_prefix("/").map_err(|_| refuse())?;
    let parent = rel.parent().ok_or_else(refuse)?;
    let leaf = Path::new(rel.file_name().ok_or_else(refuse)?);
    let mut dir = File::from(open_dir_nofollow(Path::new("/")).map_err(|_| refuse())?);
    for component in parent {
        dir = open_dir_at(dir.as_fd(), Path::new(component)).map_err(|_| refuse())?;
        let metadata = dir.metadata().map_err(|_| refuse())?;
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(refuse());
        }
    }
    let file = open_beneath(dir.as_fd(), leaf, OpenMode::read_only()).map_err(|_| refuse())?;
    let metadata = file.metadata().map_err(|_| refuse())?;
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.nlink() != 1
        || metadata.mode() & 0o7022 != 0
        || metadata.len() == 0
        || metadata.len() > max
    {
        return Err(refuse());
    }
    let mut text = String::new();
    (&file)
        .take(max + 1)
        .read_to_string(&mut text)
        .map_err(|_| refuse())?;
    let after = file.metadata().map_err(|_| refuse())?;
    if text.len() as u64 != metadata.len()
        || metadata.ctime() != after.ctime()
        || metadata.ctime_nsec() != after.ctime_nsec()
        || !harw_fsutil::same_file_at(dir.as_fd(), leaf, &file).map_err(|_| refuse())?
    {
        return Err(refuse());
    }
    Ok(text)
}
