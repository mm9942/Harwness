//! Reviewed-only, one-attempt dispatch. The durable input cannot describe a
//! command, script, path, environment, grant, output sink or recovery action.
use super::*;
use crate::coordinator::StartedAttempt;
use harw_job_core::ResourceRequest;
use harw_types::ContentDigest;

/// Constructible only by the coordinator. Store callbacks cannot be
/// initiated by an arbitrary caller holding a JobClaim.
pub struct DispatchKey(pub(super) ());

pub(super) fn denied() -> RuntimeError {
    RuntimeError::PermissionDenied {
        operation: "reviewed Python dispatch",
        detail: "missing or mismatched reviewed attempt authority".into(),
    }
}

pub(super) fn kind(kind: &JobKind) -> bool {
    matches!(kind, JobKind::Custom(name) if name == JobKind::PYTHON_REVIEWED)
}

/// Version belongs to the reserved JobKind. The commitment binds the approved
/// request, scope, sealed program, resources, reviewer and process authority.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ReviewedPythonSpec {
    commitment: ContentDigest,
    resources: ResourceRequest,
}

impl<'de> serde::Deserialize<'de> for ReviewedPythonSpec {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            commitment: ContentDigest,
            resources: ResourceRequest,
        }
        let wire = <Wire as serde::Deserialize>::deserialize(decoder)?;
        Self::new(wire.commitment, wire.resources).map_err(serde::de::Error::custom)
    }
}

impl ReviewedPythonSpec {
    pub fn new(commitment: ContentDigest, resources: ResourceRequest) -> Result<Self, RuntimeError> {
        resources.validate()?;
        let timeout = resources.wall_timeout.ok_or_else(denied)?;
        Deadline::after(Timestamp::now(), timeout).map_err(|_| denied())?;
        if !resources.require_rlimits || resources.memory_max.is_none()
            || resources.pids_max.is_none() || resources.cpu_time_max.is_none()
            || resources.file_size_max.is_none()
            || resources.memory_high.is_some() || resources.cpu_weight.is_some()
            || resources.cpu_max.is_some() || resources.io_weight.is_some()
            || resources.address_space_max.is_some() || resources.process_count_max.is_some()
            || resources.open_files_max.is_some()
        {
            return Err(denied());
        }
        Ok(Self { commitment, resources })
    }

    pub fn commitment(&self) -> ContentDigest { self.commitment }
    pub fn resources(&self) -> &ResourceRequest { &self.resources }

    pub(super) fn from_record(stored: &StoredJob) -> Result<Self, RuntimeError> {
        let spec: Self = serde_json::from_value(stored.input.clone()).map_err(|_| denied())?;
        if !kind(&stored.job.kind) || stored.job.retry.max_attempts != 1
            || stored.job.budget.max_tokens != Some(0) || stored.job.budget.max_tool_calls != Some(0)
            || stored.job.budget.max_wall != spec.resources.wall_timeout
            || serde_json::to_value(&spec).map_err(|_| denied())? != stored.input
        {
            return Err(denied());
        }
        Ok(spec)
    }

    pub(in crate::coordinator) fn same_claim(&self, current: &StoredJob, claim: &JobClaim) -> bool {
        current.scope == claim.scope && current.job == claim.job
            && current.job.state == JobState::Running && current.lease_epoch == 1
            && current.job.attempts == 0 && current.cancellation.is_none() && current.completion.is_none()
            && current.lease.as_ref().is_some_and(|l| l.token() == claim.token
                && l.holder == claim.lease.holder && l.acquired_at == claim.lease.acquired_at
                && l.heartbeat_at >= l.acquired_at && l.heartbeat_at <= Timestamp::now())
            && Self::from_record(current).as_ref().is_ok_and(|s| s == self)
    }
}

/// The trusted adapter verifies the actual isolated, paused worker before
/// releasing it. No command executor, probe or reattach interface is exposed.
pub trait ReviewedPythonExecutor: Send + Sync + 'static {
    fn start(&self, spec: &ReviewedPythonSpec, ctx: &AttemptContext)
        -> Result<StartedAttempt<()>, RuntimeError>;
}

/// Internal closed dispatch. A process spec never enters the typed adapter.
pub(super) trait Dispatch<E: Executor>: Send + Sync + 'static {
    fn process(&self) -> Option<&JobSpec>;
    fn requirement(&self) -> SandboxRequirement;
    fn wall_timeout(&self) -> Option<SignedDuration>;
    fn launch(&self, executor: &E, ctx: &AttemptContext)
        -> Result<StartedAttempt<E::Identity>, RuntimeError>;
}

impl<E: Executor> Dispatch<E> for JobSpec {
    fn process(&self) -> Option<&JobSpec> { Some(self) }
    fn requirement(&self) -> SandboxRequirement { self.sandbox }
    fn wall_timeout(&self) -> Option<SignedDuration> { self.resources.wall_timeout }
    fn launch(&self, executor: &E, ctx: &AttemptContext)
        -> Result<StartedAttempt<E::Identity>, RuntimeError>
    {
        executor.start(self, ctx)
    }
}

// Shares heartbeat, cancellation, terminal sidecars and lifecycle code. All
// platform process entry points are closed even to accidental internal calls.
struct Driver<E>(E);

impl<E: ReviewedPythonExecutor> Executor for Driver<E> {
    type Identity = ();
    fn start(&self, _: &JobSpec, _: &AttemptContext) -> Result<StartedAttempt<()>, RuntimeError> {
        Err(denied())
    }
    fn probe(&self, _: &()) -> Result<Probe, RuntimeError> { Err(denied()) }
    fn reattach(&self, _: &(), _: &AttemptContext) -> Result<AttemptRun, RuntimeError> {
        Err(denied())
    }
}

impl<E: ReviewedPythonExecutor> Dispatch<Driver<E>> for ReviewedPythonSpec {
    fn process(&self) -> Option<&JobSpec> { None }
    fn requirement(&self) -> SandboxRequirement { SandboxRequirement::Required }
    fn wall_timeout(&self) -> Option<SignedDuration> { self.resources.wall_timeout }
    fn launch(&self, driver: &Driver<E>, ctx: &AttemptContext)
        -> Result<StartedAttempt<()>, RuntimeError>
    {
        if ctx.output_files.is_some() || ctx.stdio_handoff.is_some() || ctx.lease_epoch != 1 {
            return Err(denied());
        }
        driver.0.start(self, ctx)
    }
}

/// One fresh review per instance, shared across all clones. No submit,
/// retry, recovery, command or redirection API.
pub struct PythonCoordinator<S, E>(Coordinator<S, Driver<E>>);

impl<S, E> Clone for PythonCoordinator<S, E> {
    fn clone(&self) -> Self { Self(self.0.clone()) }
}

impl<S: CoordinatorStore, E: ReviewedPythonExecutor> PythonCoordinator<S, E> {
    pub fn new(store: S, executor: E, config: CoordinatorConfig) -> Result<Self, RuntimeError> {
        if config.retry.max_attempts != 1 { return Err(denied()); }
        Coordinator::new(store, Driver(executor), config).map(Self)
    }

    pub fn store(&self) -> &S { self.0.store() }
    pub fn executor(&self) -> &E { &self.0.executor().0 }
    pub fn cancel(&self, job: &WorkId) -> bool { self.0.cancel(job) }

    pub async fn start_reviewed_existing(
        &self, stored: StoredJob, review: ExistingJobReview,
    ) -> Result<JobHandle, RuntimeError> {
        if stored.scope != self.0.config().scope || stored.job.state != JobState::Ready
            || stored.lease_epoch != 0 || stored.lease.is_some() || stored.job.attempts != 0
            || stored.job.usage != BudgetUsage::default()
            || stored.cancellation.is_some() || stored.completion.is_some()
        {
            return Err(denied());
        }
        let spec = ReviewedPythonSpec::from_record(&stored)?;
        let job = stored.job.id.clone();
        attempt_id_for(&job, 1)?;
        self.0.inner.python.set((job.clone(), spec.clone())).map_err(|_| denied())?;
        self.0.start_record(job, spec, SubmitOptions::default(), Some((stored, Some(review))))
            .await.map(|(handle, _)| handle)
    }

    pub fn finalized_attempt(&self, job: &WorkId, attempt: &AttemptId)
        -> Result<Option<JobResult>, RuntimeError>
    {
        let Some((bound, _)) = self.0.inner.python.get() else { return Ok(None) };
        if job != bound || &attempt_id_for(job, 1)? != attempt { return Ok(None); }
        self.0.finalized_attempt(job, attempt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::{AttemptControl, AttemptEvents};
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_job_core::EnforcementState;
    use harw_job_store::{FsJobRecordStore, JobRecordStore};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn resources() -> ResourceRequest {
        ResourceRequest {
            memory_max: Some(4096), pids_max: Some(1), cpu_time_max: Some(1),
            wall_timeout: Some(SignedDuration::from_secs(10)), file_size_max: Some(128),
            require_rlimits: true, ..ResourceRequest::default()
        }
    }

    fn fixture(config: &CoordinatorConfig) -> TestResult<StoredJob> {
        let spec = ReviewedPythonSpec::new(ContentDigest::of(b"sealed"), resources())
            .map_err(ctx("reviewed spec"))?;
        let now = Timestamp::now();
        let budget = Budget { max_tokens: Some(0), max_tool_calls: Some(0),
            max_wall: spec.resources().wall_timeout };
        let mut job = Job::new(WorkId::new(), JobKind::Custom(JobKind::PYTHON_REVIEWED.into()),
            budget, config.retry.clone(), now);
        job.mark_ready(now).map_err(ctx("ready"))?;
        Ok(StoredJob {
            job, scope: config.scope.clone(), submitted_at: now, not_before: now,
            input: serde_json::to_value(spec).map_err(ctx("typed input"))?,
            lease: None, lease_epoch: 0, cancellation: None, completion: None, revision: 0,
            trace: None,
        })
    }

    #[test]
    fn reviewed_spec_rejects_program_unknowns_missing_limits_and_budget_drift() -> TestResult {
        let config = CoordinatorConfig::new(RunnerId::new("runner").map_err(ctx("runner"))?, "/");
        let record = fixture(&config)?;
        assert!(ReviewedPythonSpec::from_record(&record).is_ok());
        for key in ["program", "args", "spec", "python", "env", "grant"] {
            let mut bad = record.clone();
            bad.input[key] = serde_json::Value::Null;
            assert!(ReviewedPythonSpec::from_record(&bad).is_err());
        }
        for key in ["memory_max", "pids_max", "wall_timeout", "cpu_time_max", "file_size_max",
            "require_rlimits", "memory_high"]
        {
            let mut bad = record.clone();
            bad.input["resources"][key] = serde_json::Value::Null;
            assert!(ReviewedPythonSpec::from_record(&bad).is_err());
        }
        let mut bad = record.clone();
        bad.job.budget.max_wall = Some(SignedDuration::from_secs(11));
        assert!(ReviewedPythonSpec::from_record(&bad).is_err());
        bad = record.clone();
        bad.job.kind = JobKind::Custom("process".into());
        assert!(ReviewedPythonSpec::from_record(&bad).is_err());
        bad = record;
        bad.job.retry.max_attempts = 2;
        assert!(ReviewedPythonSpec::from_record(&bad).is_err());
        Ok(())
    }

    struct Control;
    impl AttemptControl for Control { fn cancel(&self) {} }

    struct OneExit {
        calls: AtomicUsize,
        late: Option<SandboxReport>,
        emit_bytes: bool,
    }

    impl ReviewedPythonExecutor for OneExit {
        fn start(&self, spec: &ReviewedPythonSpec, context: &AttemptContext)
            -> Result<StartedAttempt<()>, RuntimeError>
        {
            if spec.commitment() != ContentDigest::of(b"sealed") || context.lease_epoch != 1
                || self.calls.fetch_add(1, Ordering::SeqCst) != 0
            {
                return Err(denied());
            }
            let (send, events) = AttemptEvents::channel(2);
            let sandbox = self.late;
            let bytes = self.emit_bytes;
            tokio::spawn(async move {
                if bytes { let _ = send.send(AttemptEvent::Stdout(vec![1])).await; }
                let _ = send.send(AttemptEvent::Exited {
                    outcome: ExitOutcome::Exited(0), sandbox,
                }).await;
            });
            Ok(StartedAttempt {
                identity: None, pid: None, sandbox: Some(SandboxReport::uniform(EnforcementState::Enforced)),
                run: AttemptRun::new(events, Arc::new(Control)),
            })
        }
    }

    #[tokio::test]
    async fn python_requires_locked_review_one_claim_and_matching_terminal_report() -> TestResult {
        let enforced = Some(SandboxReport::uniform(EnforcementState::Enforced));
        let weak = Some(SandboxReport::uniform(EnforcementState::Partial));
        for (reviewed, late, bytes, success) in [
            (false, enforced, false, false), (true, enforced, false, true),
            (true, None, false, false), (true, weak, false, false), (true, enforced, true, false),
        ] {
            let temp = tempfile::tempdir().map_err(ctx("temp"))?;
            let config = CoordinatorConfig::new(RunnerId::new("runner").map_err(ctx("runner"))?, temp.path());
            let record = fixture(&config)?;
            let store = FsJobRecordStore::create_ambient(&temp.path().join("store")).map_err(ctx("store"))?;
            store.create_job(record.clone()).map_err(ctx("persist"))?;
            let adapter = OneExit { calls: AtomicUsize::new(0), late, emit_bytes: bytes };
            let c = PythonCoordinator::new(store, adapter, config).map_err(ctx("coordinator"))?;
            let id = record.job.id.clone();
            let expected = record.clone();
            let started = c.start_reviewed_existing(record.clone(), Box::new(move |locked| {
                if reviewed && locked == &expected { Ok(()) } else {
                    Err(StoreError::Unsupported { operation: "test", detail: "denied".into() })
                }
            })).await;
            if !reviewed {
                assert!(started.is_err());
                assert_eq!(c.store().load_job(&id).map_err(ctx("unclaimed"))?, record);
                assert_eq!(c.executor().calls.load(Ordering::SeqCst), 0);
                continue;
            }
            let handle = started.map_err(ctx("reviewed"))?;
            let attempt = handle.attempt_id().clone();
            assert!(c.clone().start_reviewed_existing(record, Box::new(|_| Ok(()))).await.is_err());
            let result = handle.wait().await.map_err(ctx("wait"))?;
            assert_eq!(result.is_success(), success);
            assert_eq!(result.stdout_total_bytes(), 0);
            let durable = c.finalized_attempt(&id, &attempt).map_err(ctx("terminal"))?
                .ok_or(TestError::Missing("terminal attempt"))?;
            assert_eq!(durable, result);
            assert_eq!(c.executor().calls.load(Ordering::SeqCst), 1);
            let raw = c.store().read_attempt(attempt.as_str()).map_err(ctx("read"))?
                .ok_or(TestError::Missing("sidecar"))?;
            let mut wrong = AttemptRecord::<()>::from_bytes(attempt.as_str(), &raw)
                .map_err(ctx("decode"))?;
            wrong.python_commitment = Some(ContentDigest::of(b"substitution"));
            c.store().write_attempt(attempt.as_str(), &wrong.to_bytes().map_err(ctx("encode"))?)
                .map_err(ctx("write"))?;
            assert!(c.finalized_attempt(&id, &attempt).map_err(ctx("tamper"))?.is_none());
        }
        Ok(())
    }
}
