//! Durable agent-job adapter.
//!
//! Agent delegation is a logical job, not a UI concern. This adapter admits
//! every detached agent run into the shared durable job ledger and drives it
//! through `DurableJobRunner` so WorkId, fencing, heartbeat and cancellation
//! are identical to other governed work.

#![forbid(unsafe_code)]

use harw_agent_dsl::roles::AgentRoleId;
use harw_core::state_store::CORE_REPLACED_REASON;
use harw_core::{
    BackgroundStatus, ChildRecoveryView, DurableJobRunner, ExecutionControl, JobExecutionRegistry,
    ManagedAgentSpawner, RecoveredChildDisposition, StateStore, TurnInput, TurnOutcome,
};
use harw_extension_api::{AgentJobFuture, AgentJobHandle, AgentJobSubmitter, AgentSpawnError};
use harw_job_core::{Budget, Job, JobKind, JobOutcome, JobScope, JobState, RetryPolicy, StoredJob};
use harw_session_store::{ApprovalStore, CancelRequest, ClaimRequest, JobListQuery, JobStore};
use harw_types::cancel::CancelReason;
use harw_types::{ApprovalActor, SessionId, TenantId, WorkId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, watch};

const AGENT_JOB_KIND: &str = "agent";
const AGENT_RECOVERY_SCHEMA: &str = "harw.agent-job.recovery/v1";
const AGENT_JOB_WORKER: &str = "harw-agent-runtime";
const AGENT_JOB_LEASE_SECS: i64 = 30;
const AGENT_JOB_MAX_ATTEMPTS: u32 = 3;
const AGENT_RECOVERY_POLL: Duration = Duration::from_secs(5);
const AGENT_RECOVERY_PAGE: usize = 100;
const AGENT_PENDING_STALE_SECS: i64 = 60;

struct AgentExecutionControl {
    spawner: Arc<ManagedAgentSpawner>,
    child: harw_types::SessionId,
    completion_rx: watch::Receiver<bool>,
}

impl ExecutionControl for AgentExecutionControl {
    fn request_graceful_cancel(&self) {
        let _ = self.spawner.request_cancellation(&self.child);
    }

    fn force_abort(&self) {
        // ManagedAgentSpawner owns the child session. Its cancellation token
        // is the only safe abort primitive; bypassing it would strand manager
        // state or violate the child lease.
        let _ = self.spawner.request_cancellation(&self.child);
    }

    fn completion(&self) -> watch::Receiver<bool> {
        self.completion_rx.clone()
    }
}

/// Runtime-wide durable submitter for admitted child agents.
pub struct RuntimeAgentJobSubmitter {
    spawner: Arc<ManagedAgentSpawner>,
    state_store: Arc<dyn StateStore>,
    approval_store: Option<Arc<ApprovalStore>>,
    job_store: Arc<JobStore>,
    runner: Arc<DurableJobRunner>,
    scope: JobScope,
    /// Recovery touches durable work only once this is open.
    recovery_open: AtomicBool,
    /// Wakes the idle recovery task: gate opened, job admitted, or dropped.
    recovery_wake: Arc<Notify>,
    /// Hosted sessions share a transcript root with ordinary chats, so their
    /// child transcripts must open as internal ones.
    declare_child_transcripts: bool,
    #[cfg(all(target_os = "linux", feature = "eop-dual-plane"))]
    remote_dispatch: Option<crate::deployment::network::RemoteChildDispatch>,
}

impl Drop for RuntimeAgentJobSubmitter {
    fn drop(&mut self) {
        // The recovery task holds no strong reference; let it end now.
        self.recovery_wake.notify_one();
    }
}

impl RuntimeAgentJobSubmitter {
    #[must_use]
    #[allow(clippy::too_many_arguments)] // explicit dependency injection boundary
    pub fn new(
        spawner: Arc<ManagedAgentSpawner>,
        state_store: Arc<dyn StateStore>,
        approval_store: Option<Arc<ApprovalStore>>,
        job_store: Arc<JobStore>,
        executions: Arc<JobExecutionRegistry>,
        actor: ApprovalActor,
        tenant: TenantId,
        workspace: WorkspaceId,
    ) -> Self {
        let runner = Arc::new(DurableJobRunner::new(Arc::clone(&job_store), executions));
        Self {
            spawner,
            state_store,
            approval_store,
            job_store,
            runner,
            scope: JobScope::new(tenant, workspace, actor),
            recovery_open: AtomicBool::new(true),
            recovery_wake: Arc::new(Notify::new()),
            declare_child_transcripts: false,
            #[cfg(all(target_os = "linux", feature = "eop-dual-plane"))]
            remote_dispatch: None,
        }
    }

    #[cfg(all(target_os = "linux", feature = "eop-dual-plane"))]
    pub(crate) fn with_remote_dispatch(
        mut self,
        dispatch: Option<crate::deployment::network::RemoteChildDispatch>,
    ) -> Self {
        self.remote_dispatch = dispatch;
        self
    }

    /// Prepares the submitter for one of many hosted sessions on a shared
    /// store: recovery waits for [`AgentJobSubmitter::start_recovery`], and
    /// child transcripts are declared internal before their first write.
    #[must_use]
    pub(crate) fn with_hosted_recovery(mut self) -> Self {
        self.recovery_open = AtomicBool::new(false);
        self.declare_child_transcripts = true;
        self
    }

    /// Starts the process-local supervisor for durable agent work.
    ///
    /// Each pass reconciles expired JobStore leases, claims Ready agent jobs,
    /// and rehydrates their child sessions. The WorkId fence is acquired by
    /// DurableJobRunner before any child recovery occurs.
    ///
    /// The task does nothing while the recovery gate is closed. Once open it
    /// runs one pass, polls while this root has an open job and otherwise
    /// waits for a submission. It holds no strong reference while waiting and
    /// ends with the submitter.
    pub fn start_recovery_worker(self: &Arc<Self>) {
        // A stored child snapshot never authorizes a fresh remote launch.
        // The owner retains the original durable reservation and receipt.
        #[cfg(all(target_os = "linux", feature = "eop-dual-plane"))]
        if self.remote_dispatch.is_some() {
            return;
        }
        if let Err(error) = tokio::runtime::Handle::try_current() {
            tracing::debug!(%error, "agent_job.recovery_worker.no_tokio_runtime");
            return;
        }
        let weak = Arc::downgrade(self);
        let wake = Arc::clone(&self.recovery_wake);
        tokio::spawn(async move {
            let mut next_pass = tokio::time::Instant::now();
            loop {
                // Register before looking at the gate and the open jobs, so a
                // wake-up in between is not lost.
                let notified = wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let Some(runtime) = weak.upgrade() else {
                    return;
                };
                if !runtime.recovery_open.load(Ordering::Acquire) {
                    drop(runtime);
                    // `next_pass` stays: opening the gate runs a pass at once.
                    notified.await;
                    continue;
                }
                let mut poll = false;
                if tokio::time::Instant::now() >= next_pass {
                    if let Err(error) = runtime.recovery_pass().await {
                        tracing::warn!(%error, "agent_job.recovery_pass_failed");
                        poll = true;
                    }
                    next_pass = tokio::time::Instant::now() + AGENT_RECOVERY_POLL;
                }
                if !poll {
                    poll = match runtime.has_open_job().await {
                        Ok(open) => open,
                        Err(error) => {
                            // Unknown is not idle: keep polling.
                            tracing::warn!(%error, "agent_job.recovery_listing_failed");
                            true
                        }
                    };
                }
                drop(runtime);
                if poll {
                    tokio::select! {
                        () = tokio::time::sleep_until(next_pass) => {}
                        () = &mut notified => {}
                    }
                } else {
                    notified.await;
                    // A pass right after a submission would race the new child
                    // between listing and its terminal commit.
                    next_pass = tokio::time::Instant::now() + AGENT_RECOVERY_POLL;
                }
            }
        });
    }

    /// Whether this root still has a job that a recovery pass could act on.
    /// Blocked jobs do not count: no pass can move them.
    async fn has_open_job(&self) -> Result<bool, String> {
        let open = self
            .list_jobs_in_states(vec![JobState::Pending, JobState::Ready, JobState::Running])
            .await?;
        Ok(open.iter().any(|record| self.may_recover(record)))
    }

    async fn recovery_pass(self: &Arc<Self>) -> Result<(), String> {
        self.reconcile_expired_jobs().await?;
        self.cleanup_terminal_child_leases().await?;
        self.cleanup_stale_pending().await?;
        let ready = self.list_jobs_in_states(vec![JobState::Ready]).await?;
        let now = Timestamp::now();
        for record in ready {
            if !self.may_recover(&record) {
                continue;
            }
            if record.not_before > now {
                continue;
            }
            let snapshot = match Self::recovery_snapshot(&record) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    tracing::error!(
                        work_id = %record.job.id,
                        %error,
                        "agent_job.recovery_snapshot_invalid"
                    );
                    self.fail_unrecoverable_ready(&record, &error).await?;
                    continue;
                }
            };
            if self.spawner.child_record(&snapshot.child).is_some() {
                // Fresh same-process submission: its local runner owns this
                // already-admitted child and will claim this Ready job.
                continue;
            }
            match self
                .spawner
                .child_lease_owned_by(&snapshot.child, &record.job.id)
            {
                Ok(true) => {}
                Ok(false) => {
                    let reason = "durable child lease is not owned by this WorkId";
                    tracing::error!(
                        work_id = %record.job.id,
                        child = %snapshot.child,
                        "agent_job.recovery_owner_mismatch"
                    );
                    self.fail_unrecoverable_ready(&record, reason).await?;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        work_id = %record.job.id,
                        child = %snapshot.child,
                        error = %error,
                        "agent_job.recovery_owner_probe_failed"
                    );
                    continue;
                }
            }
            // Declarations live only in memory, and the interrupted child may
            // not have written anything yet.
            self.declare_child_transcript(&snapshot.child).await;
            self.spawn_recovery_run(record.job.id.clone(), snapshot);
        }
        Ok(())
    }

    async fn reconcile_expired_jobs(&self) -> Result<(), String> {
        // Profile jobs also include detached workers, other tenants, other
        // root sessions and interactive approval checkpoints. The agent
        // reaper has no authority to expire those leases, even if they look
        // abandoned.
        let now = Timestamp::now();
        let mut observed = self.list_jobs_in_states(vec![JobState::Running]).await?;
        observed.retain(|row| {
            self.may_recover(row)
                && row
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.holder == AGENT_JOB_WORKER && lease.is_expired(now))
        });
        if observed.is_empty() {
            return Ok(());
        }
        let store = Arc::clone(&self.job_store);
        tokio::task::spawn_blocking(move || {
            for row in observed {
                store
                    .reconcile_expired_exact(&row)
                    .map_err(|error| error.to_string())?;
            }
            Ok::<(), String>(())
        })
        .await
        .map_err(|error| format!("reconcile task failed: {error}"))?
    }

    async fn list_jobs_in_states(&self, states: Vec<JobState>) -> Result<Vec<StoredJob>, String> {
        let store = Arc::clone(&self.job_store);
        tokio::task::spawn_blocking(move || {
            let mut cursor = None;
            let mut records = Vec::new();
            loop {
                let page = store
                    .list(&JobListQuery {
                        states: Some(states.clone()),
                        holder: None,
                        limit: AGENT_RECOVERY_PAGE,
                        cursor: cursor.clone(),
                    })
                    .map_err(|error| error.to_string())?;
                records.extend(page.jobs);
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            Ok::<Vec<StoredJob>, String>(records)
        })
        .await
        .map_err(|error| format!("list task failed: {error}"))?
    }

    async fn cleanup_terminal_child_leases(&self) -> Result<(), String> {
        let terminal = self
            .list_jobs_in_states(vec![
                JobState::Completed,
                JobState::Failed,
                JobState::Cancelled,
            ])
            .await?;
        for record in terminal {
            if !self.may_recover(&record) {
                continue;
            }
            let Some(child) = Self::stored_child_id(&record) else {
                continue;
            };
            if self.spawner.child_record(&child).is_some() {
                // The same-process runner has committed and still owns final
                // projection/lease cleanup. Never race that finalizer.
                continue;
            }
            if self
                .spawner
                .child_lease_owned_by(&child, &record.job.id)
                .unwrap_or(false)
            {
                let _ = self.spawner.close_child_durable(&child, Timestamp::now());
            }
        }
        Ok(())
    }

    async fn cleanup_stale_pending(&self) -> Result<(), String> {
        let pending = self.list_jobs_in_states(vec![JobState::Pending]).await?;
        let now = Timestamp::now();
        for record in pending {
            if !self.may_recover(&record) {
                continue;
            }
            let stale = record
                .submitted_at
                .checked_add(SignedDuration::from_secs(AGENT_PENDING_STALE_SECS))
                .is_ok_and(|deadline| deadline <= now);
            if !stale {
                continue;
            }
            if let Some(child) = Self::stored_child_id(&record)
                && self.spawner.child_record(&child).is_some()
            {
                continue;
            }
            let snapshot = Self::recovery_snapshot(&record).ok();
            let store = Arc::clone(&self.job_store);
            let work_id = record.job.id.clone();
            let cancelled_by = self.scope.submitter().clone();
            tokio::task::spawn_blocking(move || {
                store.cancel(
                    &work_id,
                    &CancelRequest {
                        cancelled_at: Timestamp::now(),
                        cancelled_by,
                        reason: "stale pending agent job after process interruption".to_owned(),
                    },
                )
            })
            .await
            .map_err(|error| format!("pending cleanup task failed: {error}"))?
            .map_err(|error| error.to_string())?;
            if let Some(snapshot) = snapshot {
                let _ = self
                    .spawner
                    .close_child_durable(&snapshot.child, Timestamp::now());
            }
        }
        Ok(())
    }

    async fn fail_unrecoverable_ready(
        &self,
        record: &StoredJob,
        detail: &str,
    ) -> Result<(), String> {
        let store = Arc::clone(&self.job_store);
        let work_id = record.job.id.clone();
        let cancelled_by = self.scope.submitter().clone();
        let reason = format!("unrecoverable durable agent job: {detail}");
        tokio::task::spawn_blocking(move || {
            store.cancel(
                &work_id,
                &CancelRequest {
                    cancelled_at: Timestamp::now(),
                    cancelled_by,
                    reason,
                },
            )
        })
        .await
        .map_err(|error| format!("unrecoverable cleanup task failed: {error}"))?
        .map_err(|error| error.to_string())?;

        if let Some(child) = Self::stored_child_id(record)
            && self
                .spawner
                .child_lease_owned_by(&child, &record.job.id)
                .unwrap_or(false)
        {
            let _ = self.spawner.close_child_durable(&child, Timestamp::now());
        }
        Ok(())
    }

    fn stored_child_id(record: &StoredJob) -> Option<SessionId> {
        record
            .input
            .get("child_id")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(|value| SessionId::from_str(value.to_owned()))
    }

    fn owns_record(&self, record: &StoredJob) -> bool {
        record.scope.tenant() == self.scope.tenant()
            && record.scope.workspace() == self.scope.workspace()
    }

    fn is_agent_record(record: &StoredJob) -> bool {
        matches!(&record.job.kind, JobKind::Custom(kind) if kind == AGENT_JOB_KIND)
    }

    /// Whether the record was submitted below this submitter's root session.
    ///
    /// Several roots can share one store. A record written before the field
    /// existed counts as before. A present field must name exactly this root;
    /// anything else, or no registered root, is treated as foreign.
    fn belongs_to_this_root(&self, record: &StoredJob) -> bool {
        record.input.get("root_session_id").is_none_or(|value| {
            value.as_str().is_some_and(|stored| {
                self.spawner
                    .external_root_session_id()
                    .is_some_and(|root| root.as_str() == stored)
            })
        })
    }

    /// The complete filter in front of every recovery or cleanup effect.
    fn may_recover(&self, record: &StoredJob) -> bool {
        self.owns_record(record)
            && Self::is_agent_record(record)
            && self.belongs_to_this_root(record)
    }

    /// Declares a hosted child's transcript as internal. A failure only costs
    /// the marker, so it is logged and the child still runs.
    async fn declare_child_transcript(&self, child: &SessionId) {
        if !self.declare_child_transcripts {
            return;
        }
        if let Err(error) = self.state_store.declare_internal_session(child).await {
            tracing::warn!(
                child = %child,
                error = %error,
                "agent_job.child_transcript_declaration_failed"
            );
        }
    }

    fn recovery_snapshot(record: &StoredJob) -> Result<ChildRecoveryView, String> {
        if record.input.get("kind").and_then(serde_json::Value::as_str) != Some(AGENT_JOB_KIND) {
            return Err("stored agent job kind marker is missing".to_owned());
        }
        let recovery = record
            .input
            .get("recovery")
            .ok_or_else(|| "stored agent job has no recovery envelope".to_owned())?;
        if recovery.get("schema").and_then(serde_json::Value::as_str) != Some(AGENT_RECOVERY_SCHEMA)
        {
            return Err("unsupported agent recovery schema".to_owned());
        }
        let value = recovery
            .get("snapshot")
            .cloned()
            .ok_or_else(|| "stored agent job has no recovery snapshot".to_owned())?;
        let snapshot: ChildRecoveryView = serde_json::from_value(value)
            .map_err(|error| format!("invalid agent recovery snapshot: {error}"))?;
        let child_id = record
            .input
            .get("child_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "stored agent job has no child_id".to_owned())?;
        if snapshot.child.as_str() != child_id {
            return Err("stored child_id does not match recovery snapshot child".to_owned());
        }
        Ok(snapshot)
    }

    fn spawn_recovery_run(self: &Arc<Self>, work_id: WorkId, snapshot: ChildRecoveryView) {
        let spawner = Arc::clone(&self.spawner);
        let state_store = Arc::clone(&self.state_store);
        let approvals = self.approval_store.clone();
        let runner = Arc::clone(&self.runner);
        tokio::spawn(async move {
            let child = snapshot.child.clone();
            let request = ClaimRequest {
                worker_id: AGENT_JOB_WORKER.to_owned(),
                lease_ttl: SignedDuration::from_secs(AGENT_JOB_LEASE_SECS),
                now: Timestamp::now(),
            };
            let spawner_for_run = Arc::clone(&spawner);
            let child_for_run = child.clone();
            let result = runner
                .run_with_cancel(&work_id, &request, move |_claim, job_cancel| {
                    let (completion_tx, completion_rx) = watch::channel(false);
                    let control: Arc<dyn ExecutionControl> =
                        Arc::new(AgentExecutionControl {
                            spawner: Arc::clone(&spawner_for_run),
                            child: child_for_run.clone(),
                            completion_rx,
                        });
                    let future = async move {
                        let outcome = match spawner_for_run
                            .recover_root_child(&snapshot, state_store.as_ref())
                            .await
                        {
                            Err(error) => JobOutcome::Failed {
                                reason: format!("agent recovery rejected: {error}"),
                            },
                            Ok(recovered) => {
                                // Rebuild the background projection before
                                // interpreting the recovered transcript so
                                // every terminal disposition can emit the same
                                // parent/UI notice as a non-restarted run.
                                if let Err(error) = spawner_for_run
                                    .detach_for_background(&recovered.child, None)
                                {
                                    JobOutcome::Failed {
                                        reason: format!(
                                            "agent recovery could not restore background ownership: {}",
                                            error.message
                                        ),
                                    }
                                } else {
                                    match recovered.disposition {
                                        RecoveredChildDisposition::UnsafeInterruptedToolCalls { count } => {
                                            JobOutcome::Failed {
                                                reason: format!(
                                                    "agent recovery found {count} interrupted tool call(s); side effects are ambiguous, so automatic continuation is refused"
                                                ),
                                            }
                                        }
                                        RecoveredChildDisposition::AlreadyCompleted { text } => {
                                            recovered_completion(
                                                snapshot.organizational_role,
                                                &recovered.child,
                                                text,
                                            )
                                        }
                                        RecoveredChildDisposition::Continue => {
                                            if job_cancel.is_cancelled() {
                                                JobOutcome::Cancelled {
                                                    reason: "agent recovery cancelled before continuation".to_owned(),
                                                }
                                            } else {
                                                match spawner_for_run
                                                    .run_child_with_declared_budget(
                                                        &recovered.child,
                                                        state_store.as_ref(),
                                                        approvals.as_deref(),
                                                        TurnInput::default(),
                                                    )
                                                    .await
                                                {
                                                    Ok(run) => match run.outcome {
                                                        TurnOutcome::Completed => JobOutcome::Succeeded {
                                                            result: serde_json::json!({
                                                                "child_id": recovered.child.as_str(),
                                                                "text": run.full_text.unwrap_or_else(|| "completed".to_owned()),
                                                                "budget_exhausted": run.budget_exhausted,
                                                                "recovered": true,
                                                            }),
                                                        },
                                                        TurnOutcome::Cancelled { reason } => {
                                                            cancelled_outcome(
                                                                state_store.as_ref(),
                                                                &recovered.child,
                                                                reason,
                                                            )
                                                        }
                                                        other => JobOutcome::Failed {
                                                            reason: format!(
                                                                "recovered agent ended without terminal completion: {other:?}"
                                                            ),
                                                        },
                                                    },
                                                    Err(error) => failed_run_outcome(
                                                        &spawner_for_run,
                                                        state_store.as_ref(),
                                                        &recovered.child,
                                                        error.to_string(),
                                                    ),
                                                }
                                            }
                                        }
                                    }
                                }
                            },
                        };
                        completion_tx.send_replace(true);
                        outcome
                    };
                    (control, future)
                })
                .await;

            match result {
                Ok(completion) => {
                    let projection = match &completion.outcome {
                        JobOutcome::Succeeded { result } => Some((
                            BackgroundStatus::Completed,
                            result
                                .get("text")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("agent completed")
                                .to_owned(),
                        )),
                        JobOutcome::Failed { reason } => {
                            Some((BackgroundStatus::Failed, reason.clone()))
                        }
                        JobOutcome::Cancelled { reason } => {
                            Some((BackgroundStatus::Cancelled, reason.clone()))
                        }
                        JobOutcome::Blocked { reason } => {
                            tracing::error!(
                                work_id = %work_id,
                                child = %child,
                                reason,
                                "agent_job.recovery_blocked_without_resume_owner"
                            );
                            None
                        }
                    };
                    if let Some((status, text)) = projection {
                        if let Err(error) =
                            spawner.close_child_durable(&child, completion.completed_at)
                        {
                            tracing::error!(
                                work_id = %work_id,
                                child = %child,
                                error = %error,
                                "agent_job.recovery_child_lease_completion_failed"
                            );
                        } else {
                            let _ = spawner.finish_background_child(&child, status, text);
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        work_id = %work_id,
                        child = %child,
                        error = %error,
                        "agent_job.recovery_run_failed"
                    );
                }
            }
        });
    }

    fn rejection(detail: impl Into<String>) -> AgentSpawnError {
        AgentSpawnError {
            kind: Default::default(),
            message: detail.into(),
        }
    }
}

/// How a cancelled agent run is recorded. A child that ended only because the
/// core of its hosted session was replaced gets its own reason; every other
/// inherited cancellation keeps the general one.
fn cancelled_outcome(
    state_store: &dyn StateStore,
    child: &SessionId,
    reason: CancelReason,
) -> JobOutcome {
    JobOutcome::Cancelled {
        reason: if reason == CancelReason::Parent && state_store.core_replaced(child) {
            CORE_REPLACED_REASON.to_owned()
        } else {
            format!("agent cancelled: {reason:?}")
        },
    }
}

/// How an agent run that ended with an error is recorded. A child cancelled
/// before its first step ends like this too, but only a replaced core makes
/// that an orderly end.
fn failed_run_outcome(
    spawner: &ManagedAgentSpawner,
    state_store: &dyn StateStore,
    child: &SessionId,
    error: String,
) -> JobOutcome {
    let inherited = spawner
        .child_cancel_token(child)
        .is_some_and(|token| token.reason() == Some(CancelReason::Parent));
    if inherited && state_store.core_replaced(child) {
        cancelled_outcome(state_store, child, CancelReason::Parent)
    } else {
        JobOutcome::Failed { reason: error }
    }
}

/// The outcome of a recovered child whose transcript ends with an answer. An
/// orchestrator also answers while it waits for its own agents or for a
/// right, so its last message proves no result.
fn recovered_completion(role: AgentRoleId, child: &SessionId, text: String) -> JobOutcome {
    if role == AgentRoleId::ChildOrchestrator {
        return JobOutcome::Failed {
            reason: format!(
                "the orchestrator may still have waited for agents or for a right when the process ended; its last message is not a confirmed result and nothing was repeated. Last message: {text}"
            ),
        };
    }
    JobOutcome::Succeeded {
        result: serde_json::json!({
            "child_id": child.as_str(),
            "text": text,
            "budget_exhausted": false,
            "recovered_without_replay": true,
        }),
    }
}

/// Hängt an die Fehlermeldung eines gescheiterten Hintergrund-Kindes den
/// `continue_from`-Hinweis, sofern seine Übergabe im Fortsetzungsbuch liegt.
///
/// # Description
/// Der Elternteil (oft der Root-Orchestrator) bekam bisher nur
/// `JobOutcome::Failed { reason }` zu sehen — ohne Hinweis, dass und wie er
/// das Kind samt Übergabe fortsetzen kann. Ohne vorgehaltene Übergabe bleibt
/// der Text unverändert.
fn with_continuation_hint(
    spawner: &ManagedAgentSpawner,
    child: &harw_types::SessionId,
    reason: &str,
) -> String {
    match spawner.budget_handoff_record(child) {
        Some(record) if !reason.contains("continue_from") => format!(
            "{reason}\n\n[HARW-CONT-010] Fortsetzbar mit Übergabe: transfer_to_{role} mit \
             {{\"continue_from\": \"{child}\"}} oder ein delegate_wave-Ziel \
             {{\"role\": \"{role}\", \"continue_from\": \"{child}\"}}.",
            role = record.role,
        ),
        _ => reason.to_owned(),
    }
}

impl AgentJobSubmitter for RuntimeAgentJobSubmitter {
    fn start_recovery(&self) {
        if !self.recovery_open.swap(true, Ordering::AcqRel) {
            self.recovery_wake.notify_one();
        }
    }

    fn submit_child<'a>(
        &'a self,
        child: &'a harw_types::SessionId,
        task: Option<&'a str>,
    ) -> AgentJobFuture<'a> {
        Box::pin(async move {
            let child = child.clone();
            let task = task
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("Continue the delegated task.")
                .to_owned();

            let recovery = match self.spawner.child_recovery_view(&child) {
                Some(recovery) => recovery,
                None => {
                    let reason = format!(
                        "child {child} has no complete trusted recovery view before durable admission"
                    );
                    if let Err(error) = self.spawner.release_child(&child) {
                        tracing::error!(
                            child = %child,
                            error = %error,
                            "agent_job.recovery_snapshot_release_failed"
                        );
                    }
                    return Err(Self::rejection(reason));
                }
            };
            let trace = recovery.trace.clone();

            let limits = (AGENT_JOB_MAX_ATTEMPTS, Budget::unbounded());
            #[cfg(all(target_os = "linux", feature = "eop-dual-plane"))]
            let limits = if let Some(dispatch) = self.remote_dispatch.as_ref() {
                let Some(budget) = dispatch.admit(&recovery, &task) else {
                    let _ = self.spawner.release_child(&child);
                    return Err(Self::rejection(
                        "remote child is outside the current approval",
                    ));
                };
                (1, budget)
            } else {
                limits
            };
            self.declare_child_transcript(&child).await;
            let work_id = WorkId::new();
            let now = Timestamp::now();
            let retry = RetryPolicy::try_new(
                limits.0,
                SignedDuration::from_secs(1),
                2.0,
                SignedDuration::from_secs(10),
            )
            .map_err(|error| Self::rejection(error.to_string()))?;
            // Phase 1: persist the work as Pending. A Pending record is
            // durable but not claimable, so a crash before ownership transfer
            // cannot start an agent whose background lifecycle was never
            // established.
            let job = Job::new(
                work_id.clone(),
                JobKind::Custom(AGENT_JOB_KIND.to_owned()),
                limits.1,
                retry,
                now,
            );
            let mut input = serde_json::json!({
                "kind": AGENT_JOB_KIND,
                "child_id": child.as_str(),
                "task": task,
                "recovery": {
                    "schema": AGENT_RECOVERY_SCHEMA,
                    "snapshot": recovery,
                },
            });
            // The root of the tree, not the direct parent: nested children
            // are recovered and cleaned up by the same root session.
            if let Some(root) = self.spawner.external_root_session_id() {
                input["root_session_id"] = serde_json::json!(root.as_str());
            }
            let record = StoredJob {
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
                trace,
            };

            let store = Arc::clone(&self.job_store);
            let record_for_admit = record.clone();
            tokio::task::spawn_blocking(move || store.admit(&record_for_admit))
                .await
                .map_err(|error| {
                    Self::rejection(format!("agent job admission task failed: {error}"))
                })?
                .map_err(|error| Self::rejection(format!("agent job admission failed: {error}")))?;
            // From here on this root has an open job, even if a later step
            // fails and leaves it Pending.
            self.recovery_wake.notify_one();

            // Phase 2: transfer the already-admitted child to the background
            // owner. Only after this succeeds may the durable record become
            // claimable.
            if let Err(error) = self.spawner.detach_for_background(&child, Some(&task)) {
                let reason = format!(
                    "agent background ownership transfer failed: {}",
                    error.message
                );
                let store = Arc::clone(&self.job_store);
                let work_id_for_cancel = work_id.clone();
                let cancelled_by = self.scope.submitter().clone();
                let reason_for_cancel = reason.clone();
                let cleanup = tokio::task::spawn_blocking(move || {
                    store.cancel(
                        &work_id_for_cancel,
                        &CancelRequest {
                            cancelled_at: Timestamp::now(),
                            cancelled_by,
                            reason: reason_for_cancel,
                        },
                    )
                })
                .await;
                match cleanup {
                    Err(join_error) => tracing::error!(
                        work_id = %work_id,
                        error = %join_error,
                        "agent_job.pending_cleanup_task_failed"
                    ),
                    Ok(Err(cancel_error)) => tracing::error!(
                        work_id = %work_id,
                        error = %cancel_error,
                        "agent_job.pending_cleanup_failed"
                    ),
                    Ok(Ok(_)) => {
                        if let Err(release_error) = self.spawner.release_child(&child) {
                            tracing::error!(
                                work_id = %work_id,
                                child = %child,
                                error = %release_error,
                                "agent_job.pending_child_release_failed"
                            );
                        }
                    }
                }
                return Err(Self::rejection(reason));
            }

            // Once background ownership exists, transfer restart ownership of
            // the child lease to this WorkId. From this point the generic child
            // reaper must not race the job runtime for recovery.
            if let Err(error) = self.spawner.bind_child_job_owner(&child, &work_id) {
                let reason = format!(
                    "agent child/job ownership binding failed: {}",
                    error.message
                );
                let store = Arc::clone(&self.job_store);
                let work_id_for_cancel = work_id.clone();
                let cancelled_by = self.scope.submitter().clone();
                let reason_for_cancel = reason.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    store.cancel(
                        &work_id_for_cancel,
                        &CancelRequest {
                            cancelled_at: Timestamp::now(),
                            cancelled_by,
                            reason: reason_for_cancel,
                        },
                    )
                })
                .await;
                let _ = self.spawner.release_child(&child);
                return Err(Self::rejection(reason));
            }

            // Phase 3: Ready means durable admission, background ownership and
            // durable child/job correlation are established.
            let store = Arc::clone(&self.job_store);
            let work_id_for_ready = work_id.clone();
            let activation = tokio::task::spawn_blocking(move || {
                store.mark_ready(&work_id_for_ready, Timestamp::now())
            })
            .await;
            let activation_error = match activation {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some(format!("agent job activation failed: {error}")),
                Err(error) => Some(format!("agent job activation task failed: {error}")),
            };
            if let Some(reason) = activation_error {
                let store = Arc::clone(&self.job_store);
                let work_id_for_cancel = work_id.clone();
                let cancelled_by = self.scope.submitter().clone();
                let reason_for_cancel = reason.clone();
                let cleanup = tokio::task::spawn_blocking(move || {
                    store.cancel(
                        &work_id_for_cancel,
                        &CancelRequest {
                            cancelled_at: Timestamp::now(),
                            cancelled_by,
                            reason: reason_for_cancel,
                        },
                    )
                })
                .await;
                match cleanup {
                    Err(join_error) => tracing::error!(
                        work_id = %work_id,
                        error = %join_error,
                        "agent_job.activation_cleanup_task_failed"
                    ),
                    Ok(Err(cancel_error)) => tracing::error!(
                        work_id = %work_id,
                        error = %cancel_error,
                        "agent_job.activation_cleanup_failed"
                    ),
                    Ok(Ok(completion)) => {
                        if let Err(release_error) = self
                            .spawner
                            .close_child_durable(&child, completion.completion.completed_at)
                        {
                            tracing::error!(
                                work_id = %work_id,
                                child = %child,
                                error = %release_error,
                                "agent_job.activation_child_lease_completion_failed"
                            );
                        } else {
                            let _ = self.spawner.finish_background_child(
                                &child,
                                BackgroundStatus::Failed,
                                reason.clone(),
                            );
                        }
                    }
                }
                return Err(Self::rejection(reason));
            }

            let spawner = Arc::clone(&self.spawner);
            let state_store = Arc::clone(&self.state_store);
            let approvals = self.approval_store.clone();
            let runner = Arc::clone(&self.runner);
            let work_id_for_run = work_id.clone();
            let child_for_run = child.clone();
            // Der bei der Admission hinterlegte Auftrag (bei `continue_from`
            // die Fortsetzung samt Übergabe des Vorgängers) hat Vorrang vor
            // dem rohen Auftragstext des Modells; früher verdrängte
            // `TurnInput::user(task)` ihn, und die Fortsetzung begann ohne
            // Übergabe von vorn (HARW-CONT-002).
            let input_for_run = if self.spawner.has_pending_task(&child) {
                TurnInput::default()
            } else {
                TurnInput::user(task.clone())
            };

            tokio::spawn(async move {
                let request = ClaimRequest {
                    worker_id: AGENT_JOB_WORKER.to_owned(),
                    lease_ttl: SignedDuration::from_secs(AGENT_JOB_LEASE_SECS),
                    now: Timestamp::now(),
                };
                let spawner_for_run = Arc::clone(&spawner);
                let child_for_cleanup = child_for_run.clone();
                let result = runner
                    .run_with_cancel(
                        &work_id_for_run,
                        &request,
                        move |_claim, _job_cancel| {
                            let (completion_tx, completion_rx) = watch::channel(false);
                            let control: Arc<dyn ExecutionControl> =
                                Arc::new(AgentExecutionControl {
                                    spawner: Arc::clone(&spawner_for_run),
                                    child: child_for_run.clone(),
                                    completion_rx,
                                });
                            let future = async move {
                                let run = spawner_for_run
                                    .run_child_with_declared_budget(
                                        &child_for_run,
                                        state_store.as_ref(),
                                        approvals.as_deref(),
                                        input_for_run,
                                    )
                                    .await;

                                // This future returns only the durable job
                                // outcome. Background projection and child
                                // lease finalization happen *after* the runner
                                // has fenced and committed that outcome.
                                let outcome = match run {
                                    Ok(result) => match result.outcome {
                                        TurnOutcome::Completed => {
                                            let text = result
                                                .full_text
                                                .unwrap_or_else(|| "completed".to_owned());
                                            JobOutcome::Succeeded {
                                                result: serde_json::json!({
                                                    "child_id": child_for_run.as_str(),
                                                    "text": text,
                                                    "budget_exhausted": result.budget_exhausted,
                                                }),
                                            }
                                        }
                                        TurnOutcome::Cancelled { reason } => cancelled_outcome(
                                            state_store.as_ref(),
                                            &child_for_run,
                                            reason,
                                        ),
                                        TurnOutcome::AwaitingApproval { .. } => {
                                            JobOutcome::Failed {
                                                reason: "agent paused on an unresolved approval after the durable approval relay exhausted; no resumable agent-job dependency owner is installed"
                                                    .to_owned(),
                                            }
                                        }
                                        TurnOutcome::AwaitingChild {
                                            child: nested_child,
                                            role,
                                            ..
                                        } => {
                                            // Synchronous nested delegation is
                                            // an explicit compatibility mode.
                                            // The durable agent-job driver has
                                            // no dependency re-driver yet, so
                                            // never publish a fake Blocked
                                            // record that can be set Ready with
                                            // nobody left to claim it.
                                            let cleanup = spawner_for_run
                                                .release_child(&nested_child)
                                                .err()
                                                .map(|error| format!("; nested child cleanup failed: {error}"))
                                                .unwrap_or_default();
                                            JobOutcome::Failed {
                                                reason: format!(
                                                    "agent paused on inline handoff to '{role}'; nested inline pauses do not yet have a durable resume owner—use async delegation or a durable work graph{cleanup}"
                                                ),
                                            }
                                        }
                                        other => JobOutcome::Failed {
                                            reason: format!(
                                                "agent ended without terminal completion: {other:?}"
                                            ),
                                        },
                                    },
                                    Err(error) => failed_run_outcome(
                                        &spawner_for_run,
                                        state_store.as_ref(),
                                        &child_for_run,
                                        error.to_string(),
                                    ),
                                };
                                completion_tx.send_replace(true);
                                outcome
                            };
                            (control, future)
                        },
                    )
                    .await;

                match result {
                    Ok(completion) => {
                        // WorkId is the source of truth. Only after its
                        // terminal outcome is durable may the subordinate
                        // child lease be completed and the in-memory
                        // background projection emit its terminal notice.
                        let projection = match &completion.outcome {
                            JobOutcome::Succeeded { result } => Some((
                                BackgroundStatus::Completed,
                                result
                                    .get("text")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("agent completed")
                                    .to_owned(),
                            )),
                            JobOutcome::Failed { reason } => Some((
                                BackgroundStatus::Failed,
                                with_continuation_hint(&spawner, &child_for_cleanup, reason),
                            )),
                            JobOutcome::Cancelled { reason } => {
                                Some((BackgroundStatus::Cancelled, reason.clone()))
                            }
                            JobOutcome::Blocked { reason } => {
                                tracing::error!(
                                    work_id = %work_id_for_run,
                                    child = %child_for_cleanup,
                                    reason,
                                    "agent_job.blocked_without_resume_owner"
                                );
                                None
                            }
                        };

                        if let Some((status, text)) = projection {
                            if let Err(error) = spawner
                                .close_child_durable(&child_for_cleanup, completion.completed_at)
                            {
                                tracing::error!(
                                    work_id = %work_id_for_run,
                                    child = %child_for_cleanup,
                                    error = %error,
                                    "agent_job.child_lease_completion_failed"
                                );
                            } else {
                                let _ = spawner.finish_background_child(
                                    &child_for_cleanup,
                                    status,
                                    text,
                                );
                            }
                        }
                    }
                    Err(error) => {
                        // A failed runner may mean lease loss or a rejected
                        // fenced commit. Do not synthesize a terminal child
                        // projection here: recovery owns that decision.
                        tracing::error!(
                            work_id = %work_id_for_run,
                            child = %child_for_cleanup,
                            error = %error,
                            "agent_job.runtime_failed"
                        );
                    }
                }
            });

            Ok(AgentJobHandle { work_id, child })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use harw_core::{
        ChildLimits, InMemoryStateStore, SessionActivation, SessionManager, SpawnContext,
    };
    use harw_session_store::ChildLeaseStore;
    use std::path::PathBuf;
    use std::sync::Mutex;

    const ROOT_A: &str = "root-a";
    const ROOT_B: &str = "root-b";
    /// Far beyond [`AGENT_PENDING_STALE_SECS`] and the lease TTL.
    const SUBMITTED_SECS_AGO: i64 = 300;

    /// One job store (its directory does not exist yet) for several roots.
    struct Fixture {
        dir: tempfile::TempDir,
        jobs: Arc<JobStore>,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let dir = tempfile::tempdir()?;
            let jobs = Arc::new(JobStore::new(&dir.path().join("state")));
            Ok(Self { dir, jobs })
        }

        fn submitter(&self, root: Option<&str>) -> TestResult<RuntimeAgentJobSubmitter> {
            let (tenant, workspace) = scope_ids();
            let path = self.dir.path().join("ws");
            std::fs::create_dir_all(&path)?;
            let binding = harw_authority::WorkspaceRegistry::build(
                self.dir.path(),
                [harw_authority::WorkspaceRegistration {
                    tenant: tenant.clone(),
                    workspace: workspace.clone(),
                    root: path,
                }],
            )
            .map_err(ctx("workspace registry"))?
            .resolve(&tenant, &workspace)
            .map_err(ctx("workspace binding"))?;
            let sandbox = harw_authority::SandboxSpec::from_resolved(
                binding,
                harw_authority::PermissionSet::from_policy([
                    harw_authority::Permission::ReadWorkspace,
                ]),
            );
            let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
            let lease_root = self.dir.path().join("state");
            let mut spawner = ManagedAgentSpawner::new(
                Arc::new(Mutex::new(SessionManager::new(events))),
                ChildLimits::conservative(),
            )
            .with_lease_store(Arc::new(ChildLeaseStore::new(&lease_root)));
            if let Some(root) = root {
                spawner = spawner
                    .with_external_root_parent(
                        SessionId::from_str(root),
                        SpawnContext {
                            sandbox,
                            suggestions: None,
                            capability_snapshot: None,
                            approval_actor: Some(actor()),
                            organizational_role:
                                harw_agent_dsl::roles::AgentRoleId::RootOrchestrator,
                            allowed_child_orchestrators: Vec::new(),
                            trace: None,
                            ceiling: None,
                        },
                        None,
                        SessionActivation::default(),
                    )
                    .map_err(ctx("external root"))?;
            }
            Ok(RuntimeAgentJobSubmitter::new(
                Arc::new(spawner),
                Arc::new(InMemoryStateStore::new()),
                None,
                Arc::clone(&self.jobs),
                Arc::new(JobExecutionRegistry::new()),
                actor(),
                tenant,
                workspace,
            ))
        }

        /// Admits an agent job without a usable recovery envelope.
        fn admit(&self, root: Option<serde_json::Value>, state: JobState) -> TestResult<WorkId> {
            let submitted = Timestamp::now()
                .checked_sub(SignedDuration::from_secs(SUBMITTED_SECS_AGO))
                .map_err(ctx("submission time"))?;
            let (tenant, workspace) = scope_ids();
            let work_id = WorkId::new();
            let mut input = serde_json::json!({
                "kind": AGENT_JOB_KIND,
                "child_id": format!("child-of-{}", work_id.as_str()),
                "task": "fixture",
            });
            if let Some(root) = root {
                input["root_session_id"] = root;
            }
            self.jobs
                .admit(&StoredJob {
                    job: Job::new(
                        work_id.clone(),
                        JobKind::Custom(AGENT_JOB_KIND.to_owned()),
                        Budget::unbounded(),
                        RetryPolicy::try_new(
                            AGENT_JOB_MAX_ATTEMPTS,
                            SignedDuration::from_secs(60),
                            2.0,
                            SignedDuration::from_secs(60),
                        )
                        .map_err(ctx("retry policy"))?,
                        submitted,
                    ),
                    scope: JobScope::new(tenant, workspace, actor()),
                    input,
                    submitted_at: submitted,
                    not_before: submitted,
                    lease: None,
                    lease_epoch: 0,
                    completion: None,
                    cancellation: None,
                    revision: 0,
                    trace: None,
                })
                .map_err(ctx("admit fixture job"))?;
            if matches!(state, JobState::Ready | JobState::Running) {
                self.jobs
                    .mark_ready(&work_id, submitted)
                    .map_err(ctx("ready fixture job"))?;
            }
            if state == JobState::Running {
                self.jobs
                    .claim(
                        &work_id,
                        &ClaimRequest {
                            worker_id: AGENT_JOB_WORKER.to_owned(),
                            lease_ttl: SignedDuration::from_secs(AGENT_JOB_LEASE_SECS),
                            now: submitted,
                        },
                    )
                    .map_err(ctx("claim fixture job"))?;
            }
            Ok(work_id)
        }

        fn state(&self, work_id: &WorkId) -> TestResult<JobState> {
            Ok(self.jobs.get(work_id).map_err(ctx("load job"))?.job.state)
        }

        fn record_path(&self, work_id: &WorkId) -> PathBuf {
            self.jobs
                .root()
                .join("records")
                .join(format!("{}.json", work_id.as_str()))
        }
    }

    fn scope_ids() -> (TenantId, WorkspaceId) {
        (TenantId::from_str("t"), WorkspaceId::from_str("ws"))
    }

    fn actor() -> ApprovalActor {
        ApprovalActor::Operator {
            id: "agent-job-test".to_owned(),
        }
    }

    #[tokio::test]
    async fn a_pass_never_touches_the_jobs_of_another_root() -> TestResult {
        let fixture = Fixture::new()?;
        let mut own = Vec::new();
        let mut foreign = Vec::new();
        for state in [JobState::Ready, JobState::Pending, JobState::Running] {
            own.push(fixture.admit(Some(serde_json::json!(ROOT_A)), state)?);
            let other = fixture.admit(Some(serde_json::json!(ROOT_B)), state)?;
            let bytes = std::fs::read(fixture.record_path(&other))?;
            foreign.push((other, bytes));
        }
        let submitter = Arc::new(fixture.submitter(Some(ROOT_A))?);

        submitter
            .recovery_pass()
            .await
            .map_err(ctx("recovery pass"))?;

        assert_eq!(fixture.state(&own[0])?, JobState::Cancelled);
        assert_eq!(fixture.state(&own[1])?, JobState::Cancelled);
        assert_eq!(
            fixture.state(&own[2])?,
            JobState::Ready,
            "the own expired lease is reconciled and waits for its retry"
        );
        for (work_id, before) in foreign {
            assert_eq!(std::fs::read(fixture.record_path(&work_id))?, before);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_record_without_the_field_counts_as_own_and_a_malformed_one_as_foreign() -> TestResult
    {
        let fixture = Fixture::new()?;
        let legacy = fixture.admit(None, JobState::Pending)?;
        let null = fixture.admit(Some(serde_json::Value::Null), JobState::Pending)?;
        let number = fixture.admit(Some(serde_json::json!(7)), JobState::Pending)?;
        let named = fixture.admit(Some(serde_json::json!(ROOT_A)), JobState::Pending)?;

        let without_root = Arc::new(fixture.submitter(None)?);
        assert!(
            !without_root
                .belongs_to_this_root(&fixture.jobs.get(&named).map_err(ctx("named job"))?)
        );
        without_root
            .recovery_pass()
            .await
            .map_err(ctx("recovery pass without root"))?;
        assert_eq!(fixture.state(&legacy)?, JobState::Cancelled);
        assert_eq!(fixture.state(&named)?, JobState::Pending);

        Arc::new(fixture.submitter(Some(ROOT_A))?)
            .recovery_pass()
            .await
            .map_err(ctx("recovery pass"))?;
        assert_eq!(fixture.state(&named)?, JobState::Cancelled);
        assert_eq!(fixture.state(&null)?, JobState::Pending);
        assert_eq!(fixture.state(&number)?, JobState::Pending);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_gate_claims_nothing_until_recovery_starts() -> TestResult {
        let fixture = Fixture::new()?;
        let job = fixture.admit(Some(serde_json::json!(ROOT_A)), JobState::Pending)?;
        let submitter = Arc::new(fixture.submitter(Some(ROOT_A))?.with_hosted_recovery());
        submitter.start_recovery_worker();

        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(fixture.state(&job)?, JobState::Pending);

        submitter.start_recovery();
        submitter.start_recovery();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(fixture.state(&job)?, JobState::Cancelled);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_root_does_not_poll_and_polls_again_after_a_wake_up() -> TestResult {
        let fixture = Fixture::new()?;
        assert!(!fixture.jobs.root().exists(), "nothing was submitted yet");
        let submitter = Arc::new(fixture.submitter(Some(ROOT_A))?);
        submitter.start_recovery_worker();
        tokio::time::sleep(Duration::from_secs(1)).await;

        let job = fixture.admit(Some(serde_json::json!(ROOT_A)), JobState::Pending)?;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(
            fixture.state(&job)?,
            JobState::Pending,
            "an idle root must not list the store on a timer"
        );

        submitter.recovery_wake.notify_one();
        tokio::time::sleep(AGENT_RECOVERY_POLL + Duration::from_secs(1)).await;
        assert_eq!(fixture.state(&job)?, JobState::Cancelled);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_submitter_ends_the_recovery_task() -> TestResult {
        let fixture = Fixture::new()?;
        for hosted in [false, true] {
            let submitter = fixture.submitter(Some(ROOT_A))?;
            let submitter = Arc::new(if hosted {
                submitter.with_hosted_recovery()
            } else {
                submitter
            });
            submitter.start_recovery_worker();
            tokio::time::sleep(Duration::from_secs(1)).await;

            let wake = Arc::clone(&submitter.recovery_wake);
            let weak = Arc::downgrade(&submitter);
            assert_eq!(Arc::strong_count(&wake), 3);
            drop(submitter);
            assert!(weak.upgrade().is_none(), "hosted: {hosted}");
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(Arc::strong_count(&wake), 1, "hosted: {hosted}");
        }
        Ok(())
    }

    #[test]
    fn only_a_replaced_core_gets_its_own_cancellation_reason() -> TestResult {
        let dir = tempfile::tempdir()?;
        let store = harw_core::TranscriptStateStore::new(
            harw_session_store::TranscriptStore::new(dir.path()),
            |session| harw_types::ThreadRef::from_str(session.as_str()),
        );
        let replaced = SessionId::from_str("replaced");
        let other = SessionId::from_str("other");
        store
            .declare_core_replaced(&replaced)
            .map_err(ctx("declare replaced core"))?;
        let reason = |child: &SessionId, reason: CancelReason| {
            match cancelled_outcome(&store, child, reason) {
                JobOutcome::Cancelled { reason } => reason,
                other => format!("not cancelled: {other:?}"),
            }
        };
        assert_eq!(
            reason(&replaced, CancelReason::Parent),
            CORE_REPLACED_REASON
        );
        assert_eq!(
            reason(&other, CancelReason::Parent),
            "agent cancelled: Parent"
        );
        assert_eq!(
            reason(&replaced, CancelReason::User),
            "agent cancelled: User"
        );

        // Without a cancelled token an error stays an error.
        let fixture = Fixture::new()?;
        let submitter = fixture.submitter(None)?;
        assert!(matches!(
            failed_run_outcome(&submitter.spawner, &store, &replaced, "broken".to_owned()),
            JobOutcome::Failed { reason } if reason == "broken"
        ));
        Ok(())
    }

    #[test]
    fn a_recovered_orchestrator_is_never_reported_as_finished() {
        let child = SessionId::from_str("recovered");
        let JobOutcome::Failed { reason } = recovered_completion(
            AgentRoleId::ChildOrchestrator,
            &child,
            "waiting for two agents".to_owned(),
        ) else {
            panic!("an orchestrator's last message is no result");
        };
        assert!(reason.contains("not a confirmed result"), "{reason}");
        assert!(reason.contains("nothing was repeated"), "{reason}");
        assert!(reason.ends_with("waiting for two agents"), "{reason}");
        assert!(matches!(
            recovered_completion(AgentRoleId::Worker, &child, "done".to_owned()),
            JobOutcome::Succeeded { result } if result["text"] == "done"
        ));
    }

    #[test]
    fn starting_recovery_without_a_tokio_runtime_is_harmless() -> TestResult {
        let fixture = Fixture::new()?;
        let submitter = Arc::new(fixture.submitter(Some(ROOT_A))?.with_hosted_recovery());
        submitter.start_recovery_worker();
        submitter.start_recovery();
        submitter.start_recovery();
        assert!(submitter.recovery_open.load(Ordering::Acquire));
        Ok(())
    }
}
