//! An explicitly selected DualPlane child. Only the authenticated creator
//! of the named root can use this backend. The owner admits the job before
//! the independent worker requests a boot. Its answer returns to core only
//! if it matches the signed receipt. Its questions and approval requests
//! reach the parent through `ChildIo` and never widen the worker's rights.
//! The parent's messages are plain text the worker fetches, and change no
//! permit, lease or budget.
//!
//! With an operator launch profile the gateway also starts the admitted
//! worker itself and stops it afterwards. Without one it waits for a worker
//! somebody else starts.
use std::{
    fs::File,
    io::Read as _,
    num::{NonZeroU32, NonZeroU64},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use harw_authority::{
    PermissionSet, SandboxSpec, WorkspaceBinding, WorkspaceRegistration, WorkspaceRegistry,
};
use harw_core::{
    ChildUsage,
    admission::{
        AdmissionContext, AdmissionDisposition, IdempotencyKey, JobAdmissionError,
        JobAdmissionPolicy, JobAdmissionService, JobIntent, ResolvedAdmission, SubmitOptions,
    },
    child_backend::{
        ChildBackend, ChildBackendFuture, ChildIo, ChildRunOutcome, ChildRunSpec, ChildRunStatus,
    },
    child_comms::RemoteMailbox,
};
use harw_job_runtime::{Budget, JobKind, JobOutcome, JobState, RetryPolicy};
use harw_job_store::RecordStore;
use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_protocol::{
    internal_probe::runtime::{Permit, ResultBody},
    onion_rollover::{HandoverState, MAX_ROLLOVER_STATE, RolloverPlane, SignedOffer},
};
use harw_runtime::{ChildBackendHandle, RuntimeSpec, deployment::network::RemoteChildDispatch};
use harw_session_host::driver::ExecutionAdmission;
use harw_session_remote::rollover::{MAX_RECOVERY_BUNDLE_BYTES, RecoveryBundle};
use harw_session_store::{CancelRequest, ClaimRequest, CompleteRequest, JobStore};
use harw_types::{
    ContentDigest, DeviceId, NodeId, PermissionTier, SessionId, TenantId, WorkId, WorkspaceId,
    cancel::CancelReason,
};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::worker_launch::{self, Attempt, Launch, LaunchRef, Profile, Step, Terms};
use crate::{
    embedded_uia::profiled,
    job_worker::native_worker::{self, ChildApproval, ChildMailbox, WorkerLineage, execute_child},
    onion_rollover::PrivateDirectory,
};

const REFUSED: &str = "remote child admission or worker receipt unavailable";
const WORKER: &str = "remote-child-owner-v1";
const MAX_POLICY: u64 = 8192;
/// Current step of the worker's recipient role in its exchange directory.
const HANDOVER: &str = "agent-onion-rollover-v1.json";
static SELECTION: OnceLock<Arc<Selection>> = OnceLock::new();

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    version: u8,
    revision: NonZeroU64,
    tenant: TenantId,
    device: DeviceId,
    caller: NodeId,
    caller_key: ContentDigest,
    root: SessionId,
    workspace: WorkspaceId,
    job_root: PathBuf,
    role: String,
    worker: NodeId,
    worker_key: ContentDigest,
    permit: Permit,
    wall_seconds: NonZeroU32,
    valid_until_ms: NonZeroU64,
    /// Signed address records of this owner for exactly this worker.
    #[serde(default)]
    address: Option<Address>,
    /// How this gateway starts the worker. Without it somebody else does.
    #[serde(default)]
    launch: Option<LaunchRef>,
}

/// Exchange directory of the worker's own recipient role and the commitment
/// of its scope. It is read only and grants the worker nothing.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Address {
    directory: PathBuf,
    scope: ContentDigest,
}

impl Address {
    fn valid(&self, job_root: &Path) -> bool {
        self.directory.is_absolute()
            && !self
                .directory
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            && !self.directory.starts_with(job_root)
            && !job_root.starts_with(&self.directory)
            && self.scope.as_bytes() != &[0; 32]
    }

    /// Whether the record was made for this worker. Its signatures are not
    /// judged here. The worker verifies them with its own pinned authority.
    fn owns(&self, signed: &SignedOffer, worker: &NodeId, key: &ContentDigest) -> bool {
        let scope = &signed.offer.scope;
        scope
            .commitment()
            .is_ok_and(|commitment| commitment == *self.scope.as_bytes())
            && scope.plane == RolloverPlane::Internal
            && scope.recipient_node == worker.as_str()
            && scope.recipient_fingerprint == *key.as_bytes()
    }

    /// The one signed step after the lineage `after`. `Unknown` only if the
    /// readable records of this worker contain none, `None` if any of them
    /// is unreadable or foreign.
    fn next(
        &self,
        worker: &NodeId,
        key: &ContentDigest,
        after: ContentDigest,
    ) -> Option<ResultBody> {
        let directory = PrivateDirectory::open(&self.directory).ok()?;
        // Read the present step first. A step that is archived in between is
        // then still found in the history.
        let present = retained(&directory, HANDOVER, MAX_ROLLOVER_STATE)?;
        let history = retained(
            &directory,
            &format!("agent-recovery-{}.json", self.scope),
            MAX_RECOVERY_BUNDLE_BYTES,
        )?;
        directory.still_owned().ok()?;
        let follows = |signed: &SignedOffer| signed.offer.prior_lineage == *after.as_bytes();
        if let Some(bytes) = history {
            let bundle = RecoveryBundle::from_json(&bytes).ok()?;
            let rows = bundle.transitions();
            if !rows.iter().all(|(offer, _)| self.owns(offer, worker, key)) {
                return None;
            }
            if let Some((offer, decision)) = rows.iter().find(|(offer, _)| follows(offer)) {
                return Some(ResultBody::Address {
                    offer: Box::new(offer.clone()),
                    decision: Some(Box::new(decision.clone())),
                });
            }
        }
        if let Some(bytes) = present {
            let state = HandoverState::from_wire(&bytes).ok()?;
            if !self.owns(&state.offer, worker, key) {
                return None;
            }
            if follows(&state.offer) {
                return Some(ResultBody::Address {
                    offer: Box::new(state.offer),
                    decision: state.decision.map(Box::new),
                });
            }
        }
        Some(ResultBody::Unknown)
    }
}

/// `Some(None)` only if the file does not exist.
fn retained(directory: &PrivateDirectory, name: &str, limit: usize) -> Option<Option<Vec<u8>>> {
    let Some(file) = directory.file(name).ok()? else {
        return Some(None);
    };
    let mut bytes = Vec::new();
    (&file)
        .take(u64::try_from(limit).ok()?.checked_add(1)?)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= limit && directory.same_file(name, &file).ok()?).then_some(Some(bytes))
}

impl Policy {
    fn bounds(&self) -> Option<(u64, SignedDuration)> {
        let Permit::StartWorker {
            agent,
            artifact,
            task,
            max_tokens,
            max_seconds,
            ..
        } = &self.permit
        else {
            return None;
        };
        let empty = |digest: &ContentDigest| digest.as_bytes() == &[0; 32];
        let invalid = |name: &str| {
            name.is_empty() || name.len() > 256 || name.trim() != name || name.contains('\0')
        };
        // execute_child uses the same ceiling as every supervised prompt.
        // Reject an impossible reservation before creating either job.
        let limits = harw_mcp_server::supervisor::McpJobBudgetLimits::server_default();
        let wall = SignedDuration::from_secs(i64::from(self.wall_seconds.get()));
        if self.version != 1
            || self.caller == self.worker
            || self.caller_key == self.worker_key
            || empty(&self.worker_key)
            || empty(&self.caller_key)
            || invalid(&self.role)
            || invalid(agent)
            || empty(artifact)
            || empty(task)
            || wall > limits.max_wall()
            || max_tokens.get() > limits.max_tokens()
            || self.wall_seconds.get() <= max_seconds.get()
            || self
                .address
                .as_ref()
                .is_some_and(|address| !address.valid(&self.job_root))
        {
            return None;
        }
        Some((max_tokens.get(), wall))
    }

    fn accepts(&self, spec: &ChildRunSpec) -> Option<(u64, SignedDuration)> {
        let (tokens, wall) = self.bounds()?;
        let Permit::StartWorker { task, .. } = &self.permit else {
            return None;
        };
        if spec.parent != self.root
            || spec.child == spec.parent
            || spec.agent_id != self.role
            || !spec.live_mode
            || spec.cancel.is_cancelled()
            || spec.continue_from.is_some()
            || spec
                .context
                .as_ref()
                .is_some_and(|v| !v.is_null() && !v.as_object().is_some_and(|map| map.is_empty()))
            || spec.task.trim().is_empty()
            || spec.task.len() > 16 * 1024
            || spec.task.contains('\0')
            || ContentDigest::of(spec.task.as_bytes()) != *task
            || spec.budget.as_ref().is_some_and(|budget| {
                budget.max_tokens.is_some_and(|cap| cap < tokens)
                    || budget
                        .max_wall_secs
                        .is_some_and(|cap| cap < u64::from(self.wall_seconds.get()))
                    || budget.effort_cap.is_some()
            })
        {
            return None;
        }
        // No parent tool, host, project, model-export or approval capability
        // is forwarded. The worker mount independently enforces zero tools.
        Some((tokens, wall))
    }

    fn key(&self) -> Option<IdempotencyKey> {
        // A newly allocated child id, grant refresh, worker key rotation or
        // replacement executable cannot spend the same operator revision.
        let bytes =
            serde_json::to_vec(&("harw.remote.child/v1", &self.root, self.revision)).ok()?;
        IdempotencyKey::parse(&ContentDigest::of(&bytes).to_string()).ok()
    }

    /// What a launch takes from this policy. Nothing of it comes from a child.
    fn terms(&self) -> Terms {
        Terms {
            revision: self.revision,
            tenant: self.tenant.clone(),
            workspace: self.workspace.clone(),
            root: self.root.clone(),
            job_root: self.job_root.clone(),
            worker: self.worker.clone(),
            worker_key: self.worker_key,
            permit: self.permit.clone(),
            wall_seconds: self.wall_seconds,
            valid_until_ms: self.valid_until_ms,
        }
    }
}

type Directory = (u64, u64);
fn directory(path: &Path) -> Option<Directory> {
    let file = File::from(harw_fsutil::open_dir_nofollow(path).ok()?);
    harw_fsutil::ensure_owned_directory(&file).ok()?;
    let metadata = file.metadata().ok()?;
    (path.is_absolute() && metadata.mode() & 0o077 == 0).then_some((metadata.dev(), metadata.ino()))
}

fn roots(root: &Path) -> Option<[Directory; 5]> {
    let paths = [
        directory(root)?,
        directory(&root.join("jobs"))?,
        directory(&root.join("workspace"))?,
        directory(&root.join("dispatch"))?,
        directory(&root.join("dispatch/jobs"))?,
    ];
    paths
        .iter()
        .enumerate()
        .all(|(i, entry)| !paths[..i].contains(entry))
        .then_some(paths)
}

fn member(remote: &Path, policy: &Policy) -> Option<DeviceRecord> {
    let rows = DeviceRegistry::new(remote).scan_bounded(1024 * 1024).ok()?;
    if !rows.rejected.is_empty() {
        return None;
    }
    let mut matched = rows
        .records
        .into_iter()
        .filter(|row| row.node_id == policy.caller || row.device == policy.device);
    let row = matched.next()?;
    (matched.next().is_none()
        && !row.revoked
        && row.node_id == policy.caller
        && row.device == policy.device
        && row.tenant == policy.tenant
        && row.tier >= PermissionTier::Operator)
        .then_some(row)
}

struct Selection {
    policy: Policy,
    path: PathBuf,
    digest: ContentDigest,
    roots: [Directory; 5],
    enrollment: DeviceRecord,
    remote: PathBuf,
    withdrawn: AtomicBool,
    deadline: Instant,
    launch: Option<Arc<Profile>>,
}

impl Selection {
    fn current(&self) -> bool {
        if self.withdrawn.load(Ordering::Acquire) {
            return false;
        }
        let current = profiled::gateway_mounted()
            && Instant::now() < self.deadline
            && roots(&self.policy.job_root) == Some(self.roots)
            && member(&self.remote, &self.policy).as_ref() == Some(&self.enrollment)
            && self.launch.as_ref().is_none_or(|profile| profile.current())
            && u64::try_from(Timestamp::now().as_millisecond())
                .is_ok_and(|now| now < self.policy.valid_until_ms.get());
        if !current {
            self.withdrawn.store(true, Ordering::Release);
        }
        !self.withdrawn.load(Ordering::Acquire)
    }

    fn address(&self, after: ContentDigest) -> Option<ResultBody> {
        let policy = &self.policy;
        let body = match &policy.address {
            Some(address) => address.next(&policy.worker, &policy.worker_key, after)?,
            None => ResultBody::Unknown,
        };
        self.current().then_some(body)
    }
}

/// Recheck membership on every signed refresh, including during the
/// interval before the ordinary revocation watcher next runs.
pub(crate) fn worker_current(root: &SessionId, permit: &Permit, lineage: &WorkerLineage) -> bool {
    let Some(selection) = SELECTION.get() else {
        return profiled::gateway_profile().is_none();
    };
    let policy = &selection.policy;
    root == &policy.root
        && lineage.parent == policy.root
        && lineage.root == policy.root
        && lineage.runtime == policy.worker
        && lineage.transport == policy.worker_key
        && permit == &policy.permit
        && selection.current()
}

/// The next signed address record for the enrolled worker of this exact
/// start. It carries no permit, key, lease or progress.
pub(crate) fn worker_address(
    root: &SessionId,
    permit: &Permit,
    lineage: &WorkerLineage,
    after: ContentDigest,
) -> Option<ResultBody> {
    let selection = SELECTION.get()?;
    if !worker_current(root, permit, lineage) {
        return None;
    }
    selection.address(after)
}

/// The profile under which this gateway starts workers itself, if any.
pub(super) fn launch_profile() -> Option<Arc<Profile>> {
    SELECTION.get()?.launch.clone()
}

/// Called after the deployment has retained the owner-only file and exact digest.
pub(crate) fn prepare(path: PathBuf, digest: ContentDigest, remote: &Path) -> Result<(), String> {
    let parent = File::from(
        harw_fsutil::open_dir_nofollow(path.parent().ok_or(REFUSED)?).map_err(|_| REFUSED)?,
    );
    let file = harw_fsutil::open_beneath(
        parent.as_fd(),
        Path::new(path.file_name().ok_or(REFUSED)?),
        harw_fsutil::OpenMode::read_only(),
    )
    .map_err(|_| REFUSED)?;
    harw_fsutil::ensure_private_regular(&file).map_err(|_| REFUSED)?;
    let mut bytes = vec![];
    file.take(MAX_POLICY + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| REFUSED)?;
    if bytes.len() as u64 > MAX_POLICY || ContentDigest::of(&bytes) != digest {
        return Err(REFUSED.into());
    }
    let policy: Policy = serde_json::from_slice(&bytes).map_err(|_| REFUSED)?;
    let (_, wall) = policy.bounds().ok_or(REFUSED)?;
    // A selected but unusable profile never falls back to a manual start.
    let launch = match &policy.launch {
        Some(reference) => {
            let attempts = std::env::var_os("HARW_INTERNAL_ATTEMPT_DIRECTORY").ok_or(REFUSED)?;
            Some(Arc::new(
                Profile::load(reference, &policy.terms(), Path::new(&attempts)).ok_or(REFUSED)?,
            ))
        }
        None => None,
    };
    let now = Timestamp::now();
    let expiry = Timestamp::from_millisecond(
        policy
            .valid_until_ms
            .get()
            .try_into()
            .map_err(|_| REFUSED)?,
    )
    .map_err(|_| REFUSED)?;
    if expiry.duration_since(now) < wall {
        return Err(REFUSED.into());
    }
    let deadline = Instant::now()
        .checked_add(Duration::try_from(expiry.duration_since(now)).map_err(|_| REFUSED)?)
        .ok_or(REFUSED)?;
    let roots = roots(&policy.job_root).ok_or(REFUSED)?;
    let enrollment = member(remote, &policy).ok_or(REFUSED)?;
    SELECTION
        .set(Arc::new(Selection {
            remote: remote.to_owned(),
            enrollment,
            withdrawn: AtomicBool::new(false),
            policy,
            path,
            digest,
            roots,
            deadline,
            launch,
        }))
        .map_err(|_| REFUSED.into())
}

pub(crate) fn attach(
    mut spec: RuntimeSpec,
    root: &SessionId,
    admission: Option<&ExecutionAdmission>,
    ceiling: PermissionTier,
) -> Result<(RuntimeSpec, Option<RemoteChildDispatch>), String> {
    let Some(selection) = SELECTION.get() else {
        return Ok((spec, None));
    };
    let policy = &selection.policy;
    if root != &policy.root {
        return Ok((spec, None));
    }
    let creator = admission.ok_or(REFUSED)?;
    if ceiling < PermissionTier::Operator
        || !selection.current()
        || spec.embedded.is_none()
        || spec.child_backend.is_some()
        || !creator.admits_remote_creator(
            &policy.tenant,
            &policy.device,
            &policy.caller,
            policy.caller_key.as_bytes(),
        )
    {
        return Err(REFUSED.into());
    }
    let parent = spec.embedded.as_ref().ok_or(REFUSED)?;
    let edges = &parent.bundle().root().ok_or(REFUSED)?.children;
    // This remote policy selects exactly one role. A sibling cannot use
    // this selection as evidence of a provider for its own edge.
    if edges.len() != 1 || edges[0].name != policy.role {
        return Err(REFUSED.into());
    }
    spec.child_backend = Some(ChildBackendHandle(Arc::new(RemoteChildBackend {
        image: parent.digest().to_string(),
        assignment: parent.assignment().to_vec(),
        selection: selection.clone(),
        actor: AdmissionContext::new(policy.tenant.clone(), creator.approval_actor().clone()),
    })));
    let control = selection.clone();
    let dispatch = RemoteChildDispatch::open(
        &selection.path,
        selection.digest,
        creator.approval_actor().clone(),
        Arc::new(move || control.current()),
    )
    .map_err(|_| REFUSED)?;
    Ok((spec, Some(dispatch)))
}

struct Fixed {
    actor: AdmissionContext,
    workspace: WorkspaceBinding,
    task: Value,
    tokens: u64,
    wall: SignedDuration,
}

impl JobAdmissionPolicy for Fixed {
    fn resolve(
        &self,
        context: &AdmissionContext,
        workspace: &WorkspaceBinding,
        task: &Value,
    ) -> Result<ResolvedAdmission, JobAdmissionError> {
        if context != &self.actor || workspace != &self.workspace || task != &self.task {
            return Err(JobAdmissionError::PolicyRejected(REFUSED.into()));
        }
        Ok(ResolvedAdmission {
            kind: JobKind::Worker,
            budget: Budget {
                max_tokens: Some(self.tokens),
                max_tool_calls: Some(0),
                max_wall: Some(self.wall),
            },
            retry: RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0, SignedDuration::ZERO)?,
            sandbox: SandboxSpec::from_resolved(workspace.clone(), PermissionSet::empty()),
        })
    }
}

/// Exists from fresh admission through fenced terminal commit. On a
/// disconnect, timer or dropped future it cancels only this exact job.
struct Pending<'a> {
    jobs: &'a JobStore,
    owner: &'a RemoteChildBackend,
    id: &'a WorkId,
    task: &'a Value,
    finished: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.finished
            || roots(&self.owner.selection.policy.job_root) != Some(self.owner.selection.roots)
        {
            return;
        }
        let Ok(record) = self.jobs.get(self.id) else {
            return;
        };
        let actor = &self.owner.actor;
        if record.scope.tenant() != actor.tenant()
            || record.scope.submitter() != actor.submitter()
            || record.scope.workspace() != &self.owner.selection.policy.workspace
            || record.job.kind != JobKind::Worker
            || record.job.attempts != 0
            || record.lease_epoch > 1
            || record.completion.is_some()
            || &record.input != self.task
            || !matches!(record.job.state, JobState::Ready | JobState::Running)
        {
            return;
        }
        let _ = self.jobs.cancel(
            self.id,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: actor.submitter().clone(),
                reason: "remote child owner ended".to_owned(),
            },
        );
    }
}

struct RemoteChildBackend {
    image: String,
    assignment: Vec<String>,
    selection: Arc<Selection>,
    actor: AdmissionContext,
}

/// Wait for the job's outcome while its worker is started and followed. The
/// outcome always comes first. A failed or unproven start ends the run.
async fn launched(
    run: impl Future<Output = Option<JobOutcome>>,
    mut launch: Launch,
    io: &dyn ChildIo,
) -> Option<JobOutcome> {
    tokio::pin!(run);
    let outcome = loop {
        tokio::select! {
            biased;
            outcome = &mut run => break outcome?,
            step = launch.next() => match step {
                Step::Stage(status) => {
                    io.on_event(json!({"type": "remote_child", "status": status}));
                }
                Step::Failed | Step::Uncertain => return None,
            },
        }
    };
    if matches!(outcome, JobOutcome::Succeeded { .. }) {
        launch.finish();
    }
    Some(outcome)
}

impl RemoteChildBackend {
    /// The digest and usage of the finished job, and the delivered answer if
    /// it is exactly the one the receipt names.
    async fn dispatch(
        &self,
        spec: &ChildRunSpec,
        io: &dyn ChildIo,
        messages: &RemoteMailbox,
        reserved: &mut u64,
    ) -> Option<(ContentDigest, Option<String>, u64)> {
        let config = &self.selection;
        let policy = &config.policy;
        let (tokens, wall) = policy.accepts(spec)?;
        let current = || !spec.cancel.is_cancelled() && config.current();
        let now = Timestamp::now();
        let stop = now.checked_add(wall).ok()?;
        if !current() || u64::try_from(stop.as_millisecond()).ok()? > policy.valid_until_ms.get() {
            return None;
        }
        let registry = WorkspaceRegistry::build(
            &policy.job_root,
            [WorkspaceRegistration {
                tenant: policy.tenant.clone(),
                workspace: policy.workspace.clone(),
                root: PathBuf::from("workspace"),
            }],
        )
        .ok()?;
        let workspace = registry.resolve(&policy.tenant, &policy.workspace).ok()?;
        if workspace.canonical_root() != policy.job_root.join("workspace") {
            return None;
        }
        let task = json!({"embedded_worker": policy.permit});
        let fixed = Fixed {
            actor: self.actor.clone(),
            workspace,
            task: task.clone(),
            tokens,
            wall,
        };
        let jobs = Arc::new(JobStore::new(&policy.job_root));
        let intent = JobIntent {
            workspace: policy.workspace.as_str().to_owned(),
            task,
        };
        let options = SubmitOptions {
            idempotency_key: Some(policy.key()?),
            requested_budget: None,
        };
        if !current() {
            return None;
        }
        let accepted = JobAdmissionService::new(jobs.clone(), Arc::new(registry), fixed)
            .submit(intent, &options, &self.actor, now)
            .ok()?;
        if accepted.disposition == AdmissionDisposition::Duplicate {
            // A retry never claims a partially admitted or completed job.
            // Reconciliation is a separately approved receipt operation.
            return None;
        }
        let record = &accepted.record;
        let mut pending = Pending {
            jobs: &jobs,
            owner: self,
            id: &record.job.id,
            task: &record.input,
            finished: false,
        };
        let admitted = Timestamp::now();
        if !current() || admitted < now || admitted >= stop {
            return None;
        }
        let claim = jobs
            .claim_exact(
                record,
                &ClaimRequest {
                    worker_id: WORKER.into(),
                    now: admitted,
                    lease_ttl: stop
                        .duration_since(admitted)
                        .checked_add(SignedDuration::from_secs(5))?,
                },
            )
            .ok()?;
        let token = claim.token.clone();
        let lease = token.endpoint_commitment();
        let expires = claim.lease.expires_at;
        let approval = ChildApproval {
            path: config.path.clone(),
            digest: config.digest,
            valid_until_ms: policy.valid_until_ms,
            permit: policy.permit.clone(),
            lineage: WorkerLineage {
                root: policy.root.clone(),
                parent: spec.parent.clone(),
                child: spec.child.clone(),
                runtime: policy.worker.clone(),
                transport: policy.worker_key,
            },
        };
        if !current() {
            return None;
        }
        *reserved = tokens;
        let status = match &config.launch {
            Some(_) => "admitted",
            None => "awaiting_worker",
        };
        io.on_event(json!({"type": "remote_child", "status": status}));
        let (_guard, cancellation) = watch::channel(false);
        let mailbox = ChildMailbox {
            io,
            tools: &spec.rights.tools,
            messages: Some(messages),
        };
        let run = execute_child(
            claim,
            &record.input,
            jobs.clone(),
            approval,
            cancellation,
            mailbox,
        );
        let outcome = match &config.launch {
            None => run.await?,
            Some(profile) => {
                let control = config.clone();
                let launch = worker_launch::start(Attempt {
                    profile: profile.clone(),
                    terms: policy.terms(),
                    child: spec.child.clone(),
                    parent: spec.parent.clone(),
                    work: record.job.id.clone(),
                    lease,
                    lease_epoch: token.epoch,
                    lease_until: expires,
                    stop,
                    current: Arc::new(move || control.current()),
                });
                launched(run, launch, io).await?
            }
        };
        let completed_at = Timestamp::now();
        if !current() || completed_at < admitted || completed_at >= stop {
            return None;
        }
        let terminal = jobs
            .complete_checked(
                &record.job.id,
                &CompleteRequest {
                    token,
                    completed_at,
                    outcome,
                },
                |deadline| deadline == expires && Timestamp::now() < stop && current(),
            )
            .ok()?;
        pending.finished = true;
        let JobOutcome::Succeeded { result } = terminal.outcome else {
            return None;
        };
        let digest: ContentDigest =
            serde_json::from_value(result.get("result_digest")?.clone()).ok()?;
        let used = result.get("tokens")?.as_u64()?;
        let stored = jobs.get(&record.job.id).ok()?;
        if !current()
            || stored.job.usage.tokens != used
            || used > tokens
            || stored.job.usage.tool_calls != 0
        {
            return None;
        }
        let text = RecordStore::<()>::create_ambient(jobs.root())
            .ok()
            .and_then(|store| {
                let key = native_worker::slot(&record.job.id, NonZeroU32::MIN)?;
                native_worker::body(&store, &key, lease, digest)
            });
        Some((digest, text, used))
    }

    async fn withdrawn(&self) {
        while self.selection.current() {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

impl ChildBackend for RemoteChildBackend {
    fn discover_job(
        &self, parent: harw_core::child_backend::discovery::Parent<'_>,
    ) -> Result<(), harw_core::child_backend::discovery::Block> {
        use harw_core::child_backend::discovery::Block;
        if parent.image != self.image || parent.assignment != self.assignment.as_slice()
            || !self.selection.current()
        {
            return Err(Block::Denied);
        }
        Ok(())
    }

    fn run<'a>(&'a self, spec: ChildRunSpec, io: &'a dyn ChildIo) -> ChildBackendFuture<'a> {
        Box::pin(async move {
            let since = Instant::now();
            let limit = Duration::from_secs(u64::from(self.selection.policy.wall_seconds.get()));
            let mut reserved = 0;
            // Outlives the select, so every end of the run closes it.
            let messages = RemoteMailbox::open(&spec.child);
            let (status, report) = tokio::select! {
                biased;
                () = spec.cancel.cancelled() => {
                    let reason = match spec.cancel.reason() {
                        Some(CancelReason::User) => "user",
                        Some(CancelReason::Parent) => "parent",
                        Some(CancelReason::Budget) => "budget",
                        Some(CancelReason::LeaseLost) => "lease_lost",
                        Some(CancelReason::Shutdown) => "shutdown",
                        None => "cancelled",
                    };
                    (ChildRunStatus::Cancelled { reason: reason.into() }, None)
                },
                () = self.withdrawn() => (ChildRunStatus::Cancelled { reason: "lease_lost".into() }, None),
                () = tokio::time::sleep(limit) => (ChildRunStatus::BudgetExhausted, None),
                result = self.dispatch(&spec, io, messages.mailbox(), &mut reserved) => match result {
                    Some((_, Some(text), used)) => {
                        (ChildRunStatus::Completed, Some((Some(text), used)))
                    }
                    // The worker finished and its usage is known, but there is
                    // no answer to report.
                    Some((digest, None, used)) => (
                        ChildRunStatus::Failed {
                            reason: format!(
                                "remote worker finished, but its verified result text is unavailable (digest {digest})"
                            ),
                        },
                        Some((None, used)),
                    ),
                    None => (ChildRunStatus::Failed { reason: REFUSED.into() }, None),
                }
            };
            // Failure after publication may leave an unobserved worker
            // turn. Never give its unknown token budget back to a sibling.
            let (text, tokens) = report.unwrap_or((None, reserved));
            ChildRunOutcome {
                status,
                text,
                usage: ChildUsage {
                    tokens,
                    tool_calls: 0,
                    wall_time_ms: u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX),
                },
                continuation: None,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};
    use harw_core::{
        admission::idempotent_work_id, child_backend::ChildAnswerFuture, child_comms::ChildComms,
    };
    use harw_protocol::{
        internal_probe::runtime::{WorkerOperation, WorkerProfile, WorkerText},
        onion_rollover::{
            DecisionKind, HandoverProgress, ML_DSA_87_SIGNATURE_BYTES, RouteDecision, RouteOffer,
            RouteScope, RouteVersion, SignedDecision, VERSION,
        },
    };
    use harw_types::{ApprovalActor, cancel::CancelToken};
    use std::{fs, os::unix::fs::PermissionsExt as _};

    struct Sink;
    impl ChildIo for Sink {
        fn on_event(&self, _: Value) {}
        fn on_question<'a>(&'a self, _: String, _: String) -> ChildAnswerFuture<'a> {
            Box::pin(async { String::new() })
        }
        fn on_approval_request<'a>(
            &'a self,
            _: String,
            _: String,
            _: String,
        ) -> ChildAnswerFuture<'a> {
            Box::pin(async { "deny".to_string() })
        }
    }

    fn fixture() -> TestResult<(tempfile::TempDir, RemoteChildBackend, ChildRunSpec)> {
        let home = tempfile::tempdir().map_err(ctx("private owner"))?;
        let root = home.path().to_path_buf();
        for path in [
            root.clone(),
            root.join("jobs"),
            root.join("workspace"),
            root.join("dispatch"),
            root.join("dispatch/jobs"),
        ] {
            fs::create_dir_all(&path).map_err(ctx("owner roots"))?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                .map_err(ctx("private roots"))?;
        }
        let path = root.join("child.json");
        fs::write(&path, b"private grant").map_err(ctx("owner file"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(ctx("private grant"))?;
        let parent = SessionId::new();
        let spec = ChildRunSpec {
            child: SessionId::new(),
            parent: parent.clone(),
            task: "review only".into(),
            agent_id: "reviewer".into(),
            context: None,
            continue_from: None,
            live_mode: true,
            rights: Default::default(),
            budget: Some(harw_agent_dsl::ir_v2::Budget {
                max_tokens: Some(40),
                max_wall_secs: Some(30),
                ..Default::default()
            }),
            cancel: CancelToken::new(),
        };
        let policy = Policy {
            version: 1,
            revision: NonZeroU64::MIN,
            tenant: TenantId::from_str("tenant"),
            workspace: WorkspaceId::from_str("workspace"),
            caller: NodeId::from_str("phone"),
            caller_key: ContentDigest::of(b"caller"),
            device: DeviceId::from_str("mobile"),
            root: parent,
            job_root: root.clone(),
            role: "reviewer".into(),
            worker: NodeId::from_str("worker"),
            worker_key: ContentDigest::of(b"worker key"),
            wall_seconds: some_or(NonZeroU32::new(25), "wall")?,
            valid_until_ms: NonZeroU64::MAX,
            address: None,
            launch: None,
            permit: Permit::StartWorker {
                profile: WorkerProfile::AgentOutbound,
                agent: "worker@1".into(),
                artifact: ContentDigest::of(b"worker artifact"),
                task: ContentDigest::of(spec.task.as_bytes()),
                max_tokens: some_or(NonZeroU64::new(40), "tokens")?,
                max_seconds: some_or(NonZeroU32::new(5), "run")?,
            },
        };
        let actor = AdmissionContext::new(
            policy.tenant.clone(),
            ApprovalActor::Operator {
                id: "device:mobile".into(),
            },
        );
        let enrollment = DeviceRecord {
            node_id: policy.caller.clone(),
            device: policy.device.clone(),
            tenant: policy.tenant.clone(),
            tier: PermissionTier::Operator,
            revoked: false,
            label: "fixture".into(),
            approve_optin: false,
        };
        DeviceRegistry::new(&root)
            .enroll(&enrollment)
            .map_err(ctx("creator enrollment"))?;
        let mut selection = Selection {
            enrollment,
            remote: root.clone(),
            withdrawn: AtomicBool::new(false),
            policy,
            path,
            digest: ContentDigest::of(b"private grant"),
            roots: some_or(roots(&root), "private roots")?,
            deadline: Instant::now() + Duration::from_secs(60),
            launch: None,
        };
        let expiry = Timestamp::now()
            .checked_add(SignedDuration::from_secs(60))
            .map_err(ctx("validity"))?;
        selection.policy.valid_until_ms = some_or(
            NonZeroU64::new(u64::try_from(expiry.as_millisecond()).map_err(ctx("expiry"))?),
            "future",
        )?;
        Ok((
            home,
            RemoteChildBackend {
                image: "test-bundle".to_owned(),
                assignment: vec!["root".to_owned()],
                selection: Arc::new(selection),
                actor,
            },
            spec,
        ))
    }

    #[test]
    fn job_probe_rejects_reassigned_remote_owner() -> TestResult {
        use harw_core::child_backend::discovery::{Block, Parent};
        let (_home, backend, _) = fixture()?;
        let foreign = ["another".to_owned()];
        let parent = Parent { image: "test-bundle", assignment: &foreign };
        assert_eq!(backend.discover_job(parent), Err(Block::Denied));
        Ok(())
    }

    #[test]
    fn operator_revocation_latches_before_another_refresh_or_boot() -> TestResult {
        let (home, backend, _) = fixture()?;
        assert!(backend.selection.current());
        let paths = home.path().join("node-devices.conf");
        let authorized = fs::read(&paths).map_err(ctx("enrollment"))?;
        fs::write(&paths, b"phone|mobile|tenant|observer|active|fixture\n")
            .map_err(ctx("downgrade"))?;
        assert!(!backend.selection.current());
        fs::write(&paths, authorized).map_err(ctx("reenroll"))?;
        assert!(!backend.selection.current());
        Ok(())
    }

    type Step = (SignedOffer, SignedDecision);

    /// One well-formed step for the fixture's worker. The parent does not
    /// verify signatures, so these are placeholders of the right length.
    fn step(policy: &Policy, generation: u64, prior_lineage: ContentDigest) -> TestResult<Step> {
        let route = |generation: u64| RouteVersion {
            generation,
            locator: format!("address-{generation}"),
        };
        let offer = RouteOffer {
            version: VERSION,
            scope: RouteScope {
                deployment: "deployment".into(),
                service: "agents".into(),
                plane: RolloverPlane::Internal,
                node: "owner".into(),
                transport_fingerprint: [1; 32],
                tenant: "tenant".into(),
                recipient_node: policy.worker.as_str().into(),
                recipient_fingerprint: *policy.worker_key.as_bytes(),
                enrollment_revision: 1,
                policy_revision: 1,
                authority_id: "locator-authority".into(),
                authority_version: 1,
            },
            prior: route(generation - 1),
            prior_record: [2; 32],
            prior_lineage: *prior_lineage.as_bytes(),
            prior_high_water: generation - 1,
            candidate: route(generation),
            rotation_id: [3; 16],
            probe_nonce: [4; 32],
            not_before_ms: 100,
            expires_at_ms: 200,
        };
        let decision = RouteDecision {
            version: VERSION,
            offer_digest: offer.commitment().map_err(ctx("offer"))?,
            rotation_id: offer.rotation_id,
            candidate_generation: generation,
            decided_at_ms: 150,
            decision_epoch: generation,
            kind: DecisionKind::Commit {
                drain_until_ms: 160,
            },
        };
        let signature = vec![7; ML_DSA_87_SIGNATURE_BYTES];
        Ok((
            SignedOffer {
                offer,
                signature: signature.clone(),
            },
            SignedDecision {
                decision,
                signature,
            },
        ))
    }

    fn publish(directory: &Path, name: &str, bytes: &[u8]) -> TestResult {
        let path = directory.join(name);
        fs::write(&path, bytes).map_err(ctx("exchange file"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(ctx("private exchange file"))
    }

    fn handover(offer: &SignedOffer, decision: Option<&SignedDecision>) -> TestResult<Vec<u8>> {
        serde_json::to_vec(&HandoverState {
            offer: offer.clone(),
            decision: decision.cloned(),
            progress: HandoverProgress {
                required: 1,
                staged: 0,
                committed: 0,
            },
        })
        .map_err(ctx("handover"))
    }

    fn body(offer: &SignedOffer, decision: Option<&SignedDecision>) -> ResultBody {
        ResultBody::Address {
            offer: Box::new(offer.clone()),
            decision: decision.map(|signed| Box::new(signed.clone())),
        }
    }

    /// The fixture with an empty exchange directory for its worker.
    fn exchange() -> TestResult<(tempfile::TempDir, tempfile::TempDir, RemoteChildBackend)> {
        let (home, mut backend, _) = fixture()?;
        let directory = tempfile::tempdir().map_err(ctx("exchange"))?;
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
            .map_err(ctx("private exchange"))?;
        let policy = &mut some_or(Arc::get_mut(&mut backend.selection), "unique policy")?.policy;
        let (offer, _) = step(policy, 2, ContentDigest::of(b"root"))?;
        let scope = offer.offer.scope.commitment().map_err(ctx("scope"))?;
        policy.address = Some(Address {
            directory: directory.path().to_owned(),
            scope: blake3::Hash::from_bytes(scope)
                .to_string()
                .parse()
                .map_err(ctx("scope digest"))?,
        });
        assert!(policy.bounds().is_some());
        Ok((home, directory, backend))
    }

    #[test]
    fn the_next_address_step_is_found_by_lineage_in_the_history_first() -> TestResult {
        let (_home, directory, backend) = exchange()?;
        let selection = &backend.selection;
        let policy = &selection.policy;
        let [root, first, second] =
            ["root", "first", "second"].map(|name| ContentDigest::of(name.as_bytes()));
        // Nothing was published yet.
        assert_eq!(selection.address(root), Some(ResultBody::Unknown));

        let rows = [step(policy, 2, root)?, step(policy, 3, first)?];
        let history = RecoveryBundle::to_json(&rows).map_err(ctx("history"))?;
        let scope = some_or(policy.address.as_ref(), "address")?.scope;
        publish(
            directory.path(),
            &format!("agent-recovery-{scope}.json"),
            &history,
        )?;
        let (open, decision) = step(policy, 4, second)?;
        publish(directory.path(), HANDOVER, &handover(&open, None)?)?;
        assert!(selection.address(root) == Some(body(&rows[0].0, Some(&rows[0].1))));
        assert!(selection.address(first) == Some(body(&rows[1].0, Some(&rows[1].1))));
        assert!(selection.address(second) == Some(body(&open, None)));
        assert_eq!(
            selection.address(ContentDigest::of(b"newest")),
            Some(ResultBody::Unknown)
        );
        publish(
            directory.path(),
            HANDOVER,
            &handover(&open, Some(&decision))?,
        )?;
        assert!(selection.address(second) == Some(body(&open, Some(&decision))));

        // The history wins over a present step after the same lineage.
        let (other, _) = step(policy, 5, root)?;
        publish(directory.path(), HANDOVER, &handover(&other, None)?)?;
        assert!(selection.address(root) == Some(body(&rows[0].0, Some(&rows[0].1))));
        Ok(())
    }

    #[test]
    fn a_foreign_or_damaged_address_record_is_not_reported_as_unknown() -> TestResult {
        let (_home, directory, backend) = exchange()?;
        let selection = &backend.selection;
        let root = ContentDigest::of(b"root");
        let (own, _) = step(&selection.policy, 2, root)?;
        let write = |bytes: &[u8]| publish(directory.path(), HANDOVER, bytes);
        write(&handover(&own, None)?)?;
        assert!(selection.address(root) == Some(body(&own, None)));

        let mut foreign = own.clone();
        foreign.offer.scope.recipient_node = "other-worker".into();
        write(&handover(&foreign, None)?)?;
        assert_eq!(selection.address(root), None);
        // The lineage of the request does not matter for a foreign record.
        assert_eq!(selection.address(ContentDigest::of(b"other")), None);
        for damaged in [b"{}".to_vec(), vec![b' '; MAX_ROLLOVER_STATE + 1]] {
            write(&damaged)?;
            assert_eq!(selection.address(root), None);
        }
        write(&handover(&own, None)?)?;
        fs::set_permissions(
            directory.path().join(HANDOVER),
            fs::Permissions::from_mode(0o644),
        )
        .map_err(ctx("shared file"))?;
        assert_eq!(selection.address(root), None);
        write(&handover(&own, None)?)?;
        let scope = some_or(selection.policy.address.as_ref(), "address")?.scope;
        publish(
            directory.path(),
            &format!("agent-recovery-{scope}.json"),
            b"[]",
        )?;
        assert_eq!(selection.address(root), None);
        Ok(())
    }

    #[test]
    fn no_address_record_leaves_a_withdrawn_selection() -> TestResult {
        let (_home, backend, _) = fixture()?;
        let after = ContentDigest::of(b"root");
        // Without an exchange directory there is nothing newer to know.
        assert_eq!(backend.selection.address(after), Some(ResultBody::Unknown));
        backend.selection.withdrawn.store(true, Ordering::Release);
        assert_eq!(backend.selection.address(after), None);

        let (_home, directory, backend) = exchange()?;
        let (own, _) = step(&backend.selection.policy, 2, after)?;
        publish(directory.path(), HANDOVER, &handover(&own, None)?)?;
        backend.selection.withdrawn.store(true, Ordering::Release);
        assert_eq!(backend.selection.address(after), None);
        Ok(())
    }

    #[test]
    fn the_address_directory_is_optional_and_apart_from_the_jobs() -> TestResult {
        let digest = |text: &str| ContentDigest::of(text.as_bytes()).to_string();
        let mut value = json!({
            "version": 1, "revision": 1, "tenant": "tenant", "device": "mobile",
            "caller": "phone", "caller_key": digest("caller"), "root": "root",
            "workspace": "workspace", "job_root": "/private/jobs", "role": "reviewer",
            "worker": "worker", "worker_key": digest("worker key"),
            "permit": {
                "permit": "start_worker", "profile": "agent-outbound", "agent": "worker@1",
                "artifact": digest("artifact"), "task": digest("task"),
                "max_tokens": 40, "max_seconds": 5,
            },
            "wall_seconds": 25, "valid_until_ms": 9_000,
        });
        let parse = |value: &Value| {
            serde_json::from_value::<Policy>(value.clone()).map_err(ctx("child policy"))
        };
        let policy = parse(&value)?;
        assert!(policy.address.is_none() && policy.bounds().is_some());
        for (directory, admitted) in [
            ("/private/exchange", true),
            ("exchange", false),
            ("/private/x/../exchange", false),
            ("/private/jobs", false),
            ("/private/jobs/exchange", false),
            ("/private", false),
        ] {
            value["address"] = json!({"directory": directory, "scope": digest("scope")});
            assert_eq!(parse(&value)?.bounds().is_some(), admitted, "{directory}");
        }
        value["address"] = json!({"directory": "/private/exchange", "scope": "0".repeat(64)});
        assert!(parse(&value)?.bounds().is_none());
        value["address"]["key"] = json!("extra");
        assert!(parse(&value).is_err());
        Ok(())
    }

    #[test]
    fn the_launch_profile_is_optional_and_exact() -> TestResult {
        let digest = |text: &str| ContentDigest::of(text.as_bytes()).to_string();
        let mut value = json!({
            "version": 1, "revision": 1, "tenant": "tenant", "device": "mobile",
            "caller": "phone", "caller_key": digest("caller"), "root": "root",
            "workspace": "workspace", "job_root": "/private/jobs", "role": "reviewer",
            "worker": "worker", "worker_key": digest("worker key"),
            "permit": {
                "permit": "start_worker", "profile": "agent-outbound", "agent": "worker@1",
                "artifact": digest("artifact"), "task": digest("task"),
                "max_tokens": 40, "max_seconds": 5,
            },
            "wall_seconds": 25, "valid_until_ms": 9_000,
        });
        let parse = |value: &Value| serde_json::from_value::<Policy>(value.clone());
        let policy = parse(&value).map_err(ctx("policy without a launch"))?;
        assert!(policy.launch.is_none() && policy.bounds().is_some());
        value["launch"] = json!({"path": "/private/launch.toml", "digest": digest("launch")});
        let policy = parse(&value).map_err(ctx("policy with a launch"))?;
        assert!(policy.launch.is_some() && policy.bounds().is_some());
        for field in ["image", "network", "idle_seconds"] {
            let mut wider = value.clone();
            wider["launch"][field] = json!("extra");
            assert!(parse(&wider).is_err(), "{field}");
        }
        value["launch"] = json!({"path": "/private/launch.toml"});
        assert!(parse(&value).is_err());
        Ok(())
    }

    /// Records the status of every event.
    #[derive(Default)]
    struct Statuses(std::sync::Mutex<Vec<Value>>);
    impl ChildIo for Statuses {
        fn on_event(&self, event: Value) {
            if let Ok(mut seen) = self.0.lock() {
                seen.push(event["status"].clone());
            }
        }
        fn on_question<'a>(&'a self, _: String, _: String) -> ChildAnswerFuture<'a> {
            Box::pin(async { String::new() })
        }
        fn on_approval_request<'a>(
            &'a self,
            _: String,
            _: String,
            _: String,
        ) -> ChildAnswerFuture<'a> {
            Box::pin(async { "deny".to_string() })
        }
    }

    #[tokio::test]
    async fn without_a_profile_the_run_still_awaits_a_foreign_worker() -> TestResult {
        let (_home, backend, spec) = fixture()?;
        let seen = Statuses::default();
        // Nobody serves the job, so this run only ever announces its wait.
        let waited = tokio::time::timeout(Duration::from_secs(1), backend.run(spec, &seen)).await;
        assert!(waited.is_err());
        let seen = seen.0.lock().map_err(ctx("events"))?;
        assert_eq!(*seen, [json!("awaiting_worker")]);
        Ok(())
    }

    #[test]
    fn refuses_policy_above_the_effective_job_worker_ceiling() -> TestResult {
        let (_home, mut backend, _) = fixture()?;
        let policy = &mut some_or(Arc::get_mut(&mut backend.selection), "unique policy")?.policy;
        let limits = harw_mcp_server::supervisor::McpJobBudgetLimits::server_default();
        let original = policy.wall_seconds;
        policy.wall_seconds = some_or(NonZeroU32::new(601), "wall")?;
        assert!(policy.bounds().is_none());
        policy.wall_seconds = original;
        if let Permit::StartWorker { max_tokens, .. } = &mut policy.permit {
            *max_tokens = some_or(NonZeroU64::new(limits.max_tokens() + 1), "tokens")?;
        }
        assert!(policy.bounds().is_none());
        Ok(())
    }

    #[test]
    fn refuses_ambient_context_replaced_parent_or_wider_budget() -> TestResult {
        let (_home, backend, spec) = fixture()?;
        let policy = &backend.selection.policy;
        assert!(policy.accepts(&spec).is_some());
        for other in [
            ChildRunSpec {
                parent: SessionId::new(),
                ..spec.clone()
            },
            ChildRunSpec {
                agent_id: "other".into(),
                ..spec.clone()
            },
            ChildRunSpec {
                task: "review only ".into(),
                ..spec.clone()
            },
            ChildRunSpec {
                continue_from: Some("replay".into()),
                ..spec.clone()
            },
            ChildRunSpec {
                context: Some(json!({"extra":true})),
                ..spec.clone()
            },
            ChildRunSpec {
                live_mode: false,
                ..spec.clone()
            },
            ChildRunSpec {
                budget: Some(harw_agent_dsl::ir_v2::Budget {
                    max_tokens: Some(39),
                    ..Default::default()
                }),
                ..spec.clone()
            },
        ] {
            assert!(policy.accepts(&other).is_none());
        }
        spec.cancel.cancel(CancelReason::Parent);
        assert!(policy.accepts(&spec).is_none());
        Ok(())
    }

    /// Runs the backend against a worker that delivers `body`, if any, and
    /// then hands off the digest of "private outcome".
    async fn handoff(
        home: &Path,
        backend: &RemoteChildBackend,
        spec: &ChildRunSpec,
        body: Option<&str>,
    ) -> TestResult<(WorkId, ChildRunOutcome)> {
        let policy = &backend.selection.policy;
        let key = some_or(policy.key(), "policy key")?;
        let work = idempotent_work_id(
            &policy.tenant,
            &policy.workspace,
            backend.actor.submitter(),
            &key,
        );
        let slot = some_or(native_worker::slot(&work, NonZeroU32::MIN), "worker slot")?;
        let jobs = JobStore::new(home);
        let store = RecordStore::create_ambient(jobs.root()).map_err(ctx("journal"))?;
        let lineage = WorkerLineage {
            root: spec.parent.clone(),
            parent: spec.parent.clone(),
            child: spec.child.clone(),
            runtime: policy.worker.clone(),
            transport: policy.worker_key,
        };
        let digest = ContentDigest::of(b"private outcome");
        let nonce = ContentDigest::of(b"boot");
        let remote = async {
            loop {
                if let Ok(job) = jobs.get(&work)
                    && let Some(stop_at) =
                        native_worker::held(&store, &slot, &job, &policy.permit, Some(&lineage))
                {
                    let lease = job.lease.as_ref()?.token().endpoint_commitment();
                    if let Some(text) = body {
                        native_worker::message(
                            &store,
                            &slot,
                            lease,
                            stop_at,
                            WorkerOperation::Deliver {
                                nonce,
                                outcome: digest,
                                bytes: NonZeroU32::new(text.len().try_into().ok()?)?,
                                offset: 0,
                                text: WorkerText::new(text)?,
                            },
                            &|| true,
                        )?;
                    }
                    return native_worker::received(
                        &store,
                        &slot,
                        lease,
                        WorkerOperation::Finish {
                            nonce,
                            outcome: digest,
                            tokens: 9,
                            completed: true,
                        },
                        &|| true,
                    );
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let (result, receipt) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(backend.run(spec.clone(), &Sink), remote)
        })
        .await
        .map_err(ctx("worker handoff"))?;
        some_or(receipt, "durable worker receipt")?;
        Ok((work, result))
    }

    #[tokio::test]
    async fn fenced_handoff_updates_usage_and_cannot_restart_a_new_child() -> TestResult {
        let (home, backend, spec) = fixture()?;
        let (work, result) = handoff(home.path(), &backend, &spec, Some("private outcome")).await?;
        assert_eq!(result.status, ChildRunStatus::Completed);
        assert_eq!(result.usage.tokens, 9);
        assert_eq!(result.text.as_deref(), Some("private outcome"));
        // A late message is refused and not left in a mailbox nobody reads.
        let late = Arc::new(ChildComms::default()).deliver_to_remote_child(
            &spec.child,
            "uia",
            None,
            "one more thing",
        );
        assert!(some_or(late, "closed mailbox")?.is_err());
        let replay = backend
            .run(
                ChildRunSpec {
                    child: SessionId::new(),
                    ..spec
                },
                &Sink,
            )
            .await;
        assert!(matches!(replay.status, ChildRunStatus::Failed { .. }));
        assert_eq!(replay.usage.tokens, 0);
        let job = JobStore::new(home.path())
            .get(&work)
            .map_err(ctx("terminal job"))?;
        assert_eq!(job.lease_epoch, 1);
        assert_eq!(job.job.usage.tokens, 9);
        Ok(())
    }

    #[tokio::test]
    async fn handoff_without_its_text_fails_with_the_known_usage() -> TestResult {
        let (home, backend, spec) = fixture()?;
        let (_, result) = handoff(home.path(), &backend, &spec, None).await?;
        let ChildRunStatus::Failed { reason } = &result.status else {
            return Err(crate::test_support::TestError::Unexpected(
                "a digest is not an answer".into(),
            ));
        };
        assert!(reason.contains(&ContentDigest::of(b"private outcome").to_string()));
        assert_eq!(result.text, None);
        assert_eq!(result.usage.tokens, 9);
        Ok(())
    }
}
