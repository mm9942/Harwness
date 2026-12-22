//! One coordinator-authorized handoff to the existing read-only Intent Cycle.
//! The issuer reviews the exact payload and records an ApprovedOnce decision.
//! The coordinator serializes source and grant revocation with admission.

use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
};

use harw_authority::{WorkspaceBinding, WorkspaceReference};
use harw_job_core::StoredJob;
use harw_macros::HarwError;
use harw_session_store::{
    ApprovalStore, JobStore, SessionStoreError, TriggerAdmissionStore, TriggerFence, TriggerKey,
    TriggerOccurrence, TriggerSchedule, TriggerStoreError,
    trigger::{TriggerJobStatus, TriggerPendingAdmission},
};
use harw_types::{
    ApprovalActor, ContentDigest, ItemId, PermissionTier, Principal, PrincipalKind, ReviewDecision,
    SessionId, ToolCallId, WorkId,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cycle_job::{
    CycleJobAdmissionError, INTENT_CYCLE_INPUT_SCHEMA_VERSION, IntentCycleJobInput,
    build_ready_cycle_job,
};
use crate::{CycleSpecError, ReadOnlyCycleSpec};

mod observation;
pub use observation::{TriggerJobObservationAuthority, observe_admitted_job};

const REVIEW_PURPOSE: &str = "harw.trigger.read-only-intent-cycle.once/v1";

/// Exact identity of the durable human review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerCycleApprovalRef {
    pub session: SessionId,
    pub request: ItemId,
    pub call: ToolCallId,
}

/// One proposed trigger revision, scoped to the source that justified it.
/// A coordinator must resolve the fields from its own authoritative state.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerCycleRequest {
    pub key: TriggerKey,
    pub fence: TriggerFence,
    pub source: ContentDigest,
    pub source_revision: NonZeroU64,
    pub due_at: Timestamp,
    /// End of this explicitly reviewed admission window.
    pub expires_at: Timestamp,
    pub approval: TriggerCycleApprovalRef,
    pub spec: ReadOnlyCycleSpec,
    pub token_budget: NonZeroU64,
}

/// Review material prepared from a trusted workspace and human principal.
/// Preparation does not prove that the reviewer approved or still has authority.
pub struct TriggerCycleReview {
    request: TriggerCycleRequest,
    workspace: WorkspaceReference,
    canonical_root: PathBuf,
    operator: String,
    schedule: TriggerSchedule,
    payload: Value,
}

#[derive(Serialize)]
struct ReviewPayload<'a> {
    purpose: &'static str,
    request: &'a TriggerCycleRequest,
    workspace: &'a WorkspaceReference,
    canonical_root: &'a Path,
    operator: &'a str,
}

impl TriggerCycleReview {
    /// Builds the exact one-shot review material. The approval issuer must
    /// persist this payload with the bound human and display its effective scope.
    pub fn prepare(
        request: TriggerCycleRequest,
        workspace: &WorkspaceBinding,
        principal: &Principal,
    ) -> TriggerCycleResult<Self> {
        require_operator(principal)?;
        if workspace.tenant() != &request.key.tenant
            || request.fence.owner_epoch == 0
            || request.fence.grant_revision == 0
            || request.fence.trigger_revision == 0
            || request.expires_at <= request.due_at
        {
            return Err(TriggerCycleError::Authority);
        }
        request.spec.plan("trigger-review")?;
        let canonical_root = workspace.canonical_root().to_path_buf();
        let workspace = workspace.reference();
        let operator = principal.id().to_owned();
        let payload = serde_json::to_value(ReviewPayload {
            purpose: REVIEW_PURPOSE,
            request: &request,
            workspace: &workspace,
            canonical_root: &canonical_root,
            operator: &operator,
        })?;
        let schedule = TriggerSchedule {
            key: request.key.clone(),
            fence: request.fence,
            source: request.source,
            source_revision: request.source_revision.get(),
            approval: ContentDigest::of(&serde_json::to_vec(&payload)?),
            due_at: Some(request.due_at),
        };
        Ok(Self {
            request,
            workspace,
            canonical_root,
            operator,
            schedule,
            payload,
        })
    }

    #[must_use]
    pub fn request(&self) -> &TriggerCycleRequest {
        &self.request
    }

    #[must_use]
    pub fn schedule(&self) -> &TriggerSchedule {
        &self.schedule
    }

    #[must_use]
    pub fn approval_payload(&self) -> &Value {
        &self.payload
    }

    #[must_use]
    pub fn operator(&self) -> &str {
        &self.operator
    }

    fn verify_receipt(&self, approvals: &ApprovalStore, now: Timestamp) -> TriggerCycleResult<()> {
        if now >= self.request.expires_at || self.approved_at(approvals)? > now {
            return Err(TriggerCycleError::Approval);
        }
        Ok(())
    }

    fn approved_at(&self, approvals: &ApprovalStore) -> TriggerCycleResult<Timestamp> {
        let reference = &self.request.approval;
        let resolution = approvals
            .resolution(&reference.session, &reference.request)?
            .ok_or(TriggerCycleError::Approval)?;
        if resolution.resolved_at >= self.request.expires_at
            || resolution.tenant.as_ref() != Some(&self.schedule.key.tenant)
            || resolution.call_id != reference.call
            || !matches!(&resolution.actor, ApprovalActor::Operator { id } if id == &self.operator)
            || resolution.decision != ReviewDecision::ApprovedOnce
            || approvals
                .payload(&reference.session, &reference.request)?
                .as_ref()
                != Some(&self.payload)
        {
            return Err(TriggerCycleError::Approval);
        }
        Ok(resolution.resolved_at)
    }

    fn verify_origin(
        &self,
        workspace: &WorkspaceBinding,
        principal: &Principal,
    ) -> TriggerCycleResult<()> {
        require_operator(principal)?;
        if principal.id() != self.operator.as_str()
            || !self.workspace.matches(workspace)
            || workspace.canonical_root() != self.canonical_root.as_path()
        {
            return Err(TriggerCycleError::Authority);
        }
        Ok(())
    }
}

/// Coordinator authority for this exact review. Implementations resolve a
/// live source revision, owner epoch, workspace, and revocable grant for this
/// read-only operation and budget. Keep their ordering guard through the
/// callback, including JobStore admission, so revocation and handoff cannot race.
pub trait TriggerCycleAuthority {
    fn with_current<T>(
        &self,
        review: &TriggerCycleReview,
        operation: impl FnOnce(&WorkspaceBinding, &Principal, Timestamp) -> TriggerCycleResult<T>,
    ) -> TriggerCycleResult<T>;
}

#[derive(Debug, HarwError)]
pub enum TriggerCycleError {
    #[msg("trigger cycle scope, source or owner grant is unavailable")]
    Authority,
    #[msg("exact one-time trigger cycle approval is unavailable")]
    Approval,
    #[from]
    ReviewSpec(CycleSpecError),
    #[from]
    JobDefinition(CycleJobAdmissionError),
    #[from]
    ApprovalStore(SessionStoreError),
    #[from]
    TriggerStore(TriggerStoreError),
    #[from]
    Codec(serde_json::Error),
}

/// Production handoff and status for Personal UIA's explicitly approved
/// one-shot work. The coordinator supplies the existing workspace, approval,
/// trigger and job authorities. JobStore workers own execution and recovery.
pub struct PersonalTriggerCycles<'a> {
    approvals: &'a ApprovalStore,
    triggers: &'a TriggerAdmissionStore,
    jobs: &'a JobStore,
}

const LEGACY_PERSONAL_MAX_ATTEMPTS: u32 = 2;

impl<'a> PersonalTriggerCycles<'a> {
    #[must_use]
    pub const fn new(
        approvals: &'a ApprovalStore,
        triggers: &'a TriggerAdmissionStore,
        jobs: &'a JobStore,
    ) -> Self {
        Self {
            approvals,
            triggers,
            jobs,
        }
    }

    /// Validate the exact durable owner approval before creating or reopening
    /// the first schedule. Only the same reviewed occurrence can be retried.
    /// Call from a blocking coordinator task with live, held launch authority.
    pub fn submit(
        &self,
        authority: &impl TriggerCycleAuthority,
        review: &TriggerCycleReview,
    ) -> TriggerCycleResult<TriggerOccurrence> {
        with_reviewed_job(
            authority,
            review,
            self.approvals,
            true,
            |principal, now, job| {
                if principal.tier() != PermissionTier::Owner {
                    return Err(TriggerCycleError::Authority);
                }
                if now < review.request.due_at {
                    return Err(TriggerStoreError::NotDue.into());
                }
                let schedule = review.schedule();
                self.triggers.create_or_verify(schedule)?;
                let job = self.retain_existing_personal_policy(schedule, job)?;
                admit_reviewed_job(schedule, &job, now, self.triggers, self.jobs)
            },
        )
    }

    /// Inspect an unacknowledged historical handoff in explicit local Owner
    /// recovery. `review` must be reconstructed from the original owner review,
    /// including the original epoch, grant, approval and approved workspace.
    /// Current authority is independently required for observation. An expired
    /// historical admission window never renews or authorizes this occurrence.
    pub fn pending_admission(
        &self,
        authority: &impl TriggerJobObservationAuthority,
        work_id: &WorkId,
        review: &TriggerCycleReview,
    ) -> TriggerCycleResult<Option<TriggerPendingAdmission>> {
        let expected = review.schedule();
        if expected.occurrence_id().as_ref() != Some(work_id) {
            return Err(TriggerCycleError::Authority);
        }
        authority.with_current_job_observation(
            &expected.key,
            work_id,
            |schedule, workspace, owner| {
                if schedule != expected || owner.tier() != PermissionTier::Owner {
                    return Err(TriggerCycleError::Authority);
                }
                review.verify_origin(workspace, owner)?;
                review.approved_at(self.approvals)?;
                // Lifecycle timestamps are not in the immutable job commitment.
                let job = build_reviewed_job(review, workspace, review.request.due_at, true)?;
                let job = self.retain_existing_personal_policy(schedule, job)?;
                Ok(self
                    .triggers
                    .read_pending_admission(schedule, &job, self.jobs)?)
            },
        )
    }

    /// Preserve the immutable policy of an exact old handoff. No legacy
    /// policy is chosen for a new job or a different approved payload.
    fn retain_existing_personal_policy(
        &self,
        schedule: &TriggerSchedule,
        mut job: StoredJob,
    ) -> TriggerCycleResult<StoredJob> {
        let limit = job.job.retry.max_attempts;
        job.job.retry.max_attempts = LEGACY_PERSONAL_MAX_ATTEMPTS;
        if !self
            .triggers
            .matches_existing_job_commitment(schedule, &job)?
        {
            job.job.retry.max_attempts = limit;
        }
        Ok(job)
    }

    /// Read bounded lifecycle metadata using an independent, current activity
    /// grant. The authority must resolve the exact original workspace and
    /// owner binding. This can reconcile the display after a coordinator
    /// restart without scheduling a job or writing its admission ledger.
    pub fn status(
        &self,
        authority: &impl TriggerJobObservationAuthority,
        key: &TriggerKey,
        work_id: &WorkId,
    ) -> TriggerCycleResult<Option<TriggerJobStatus>> {
        observation::with_observed_job(authority, key, work_id, |schedule, scope, kind| {
            Ok(self
                .triggers
                .read_existing_single_attempt_job(schedule, scope, kind, work_id, self.jobs)?)
        })
    }
}

/// Verify and admit one due occurrence through its durable outbox. Call from
/// the coordinator's blocking I/O path. The returned receipt acknowledges job
/// admission; the existing worker owns all execution and reports its result.
pub fn admit_once(
    authority: &impl TriggerCycleAuthority,
    review: &TriggerCycleReview,
    approvals: &ApprovalStore,
    triggers: &TriggerAdmissionStore,
    jobs: &JobStore,
) -> TriggerCycleResult<TriggerOccurrence> {
    with_reviewed_job(authority, review, approvals, false, |_, now, job| {
        admit_reviewed_job(review.schedule(), &job, now, triggers, jobs)
    })
}

fn with_reviewed_job<T>(
    authority: &impl TriggerCycleAuthority,
    review: &TriggerCycleReview,
    approvals: &ApprovalStore,
    personal: bool,
    operation: impl FnOnce(&Principal, Timestamp, StoredJob) -> TriggerCycleResult<T>,
) -> TriggerCycleResult<T> {
    authority.with_current(review, |workspace, principal, now| {
        review.verify_origin(workspace, principal)?;
        review.verify_receipt(approvals, now)?;
        operation(
            principal,
            now,
            build_reviewed_job(review, workspace, now, personal)?,
        )
    })
}

fn build_reviewed_job(
    review: &TriggerCycleReview,
    workspace: &WorkspaceBinding,
    now: Timestamp,
    personal: bool,
) -> TriggerCycleResult<StoredJob> {
    let schedule = review.schedule();
    let work_id = schedule
        .occurrence_id()
        .ok_or(TriggerCycleError::Authority)?;
    let input = IntentCycleJobInput {
        schema_version: INTENT_CYCLE_INPUT_SCHEMA_VERSION,
        cycle_id: work_id.as_str().to_owned(),
        intent_id: format!("intent-{}", work_id.as_str()),
        spec: review.request.spec.clone(),
        requested_by: review.operator.clone(),
        tenant: Some(schedule.key.tenant.clone()),
        workspace_root: Some(review.canonical_root.clone()),
        learning_root: None,
        personal_execution: personal.then_some(schedule.source),
    };
    Ok(build_ready_cycle_job(
        workspace,
        work_id,
        &input,
        Some(review.request.token_budget.get()),
        now,
        review.request.due_at,
    )?)
}

fn admit_reviewed_job(
    schedule: &TriggerSchedule,
    job: &StoredJob,
    now: Timestamp,
    triggers: &TriggerAdmissionStore,
    jobs: &JobStore,
) -> TriggerCycleResult<TriggerOccurrence> {
    let occurrence = match triggers.commit_due(schedule, job, now) {
        Err(TriggerStoreError::PreviousAdmissionPending) => {
            triggers.reconcile(&schedule.key, jobs)?;
            triggers.commit_due(schedule, job, now)?
        }
        other => other?,
    };
    match triggers.claim(schedule, &occurrence)? {
        Some(claim) => Ok(claim.admit_or_reconcile(jobs, job)?),
        None if occurrence.admitted() => Ok(occurrence),
        None => Ok(triggers.commit_due(schedule, job, now)?),
    }
}

fn require_operator(principal: &Principal) -> TriggerCycleResult<()> {
    if principal.kind() != PrincipalKind::Human
        || principal.tier() < PermissionTier::Operator
        || principal.id().trim().is_empty()
    {
        return Err(TriggerCycleError::Authority);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ContentCheck,
        test_support::{TestError, TestResult, ctx},
    };
    use harw_authority::{WorkspaceRegistration, WorkspaceRegistry};
    use harw_session_store::ApprovalRecord;
    use harw_types::{Clock, IngressSurface, TenantId, WorkId, WorkspaceId};
    use std::collections::BTreeMap;

    struct Epoch;

    impl Clock for Epoch {
        fn now(&self) -> Timestamp {
            Timestamp::UNIX_EPOCH
        }
    }

    struct Authority {
        workspace: WorkspaceBinding,
        principal: Principal,
        active: bool,
        epoch: u64,
    }

    impl TriggerCycleAuthority for Authority {
        fn with_current<T>(
            &self,
            review: &TriggerCycleReview,
            operation: impl FnOnce(&WorkspaceBinding, &Principal, Timestamp) -> TriggerCycleResult<T>,
        ) -> TriggerCycleResult<T> {
            if !self.active || self.epoch != review.schedule().fence.owner_epoch {
                return Err(TriggerCycleError::Authority);
            }
            operation(&self.workspace, &self.principal, Epoch.now())
        }
    }

    struct Observation<'a> {
        origin: &'a Authority,
        triggers: &'a TriggerAdmissionStore,
        allowed: bool,
    }

    impl TriggerJobObservationAuthority for Observation<'_> {
        fn with_current_job_observation<T>(
            &self,
            key: &TriggerKey,
            work_id: &WorkId,
            operation: impl FnOnce(
                &TriggerSchedule,
                &WorkspaceBinding,
                &Principal,
            ) -> TriggerCycleResult<T>,
        ) -> TriggerCycleResult<T> {
            if !self.allowed || !self.origin.active {
                return Err(TriggerCycleError::Authority);
            }
            let schedule = self
                .triggers
                .get(key)?
                .ok_or(TriggerCycleError::Authority)?;
            if schedule.occurrence_id().as_ref() != Some(work_id) {
                return Err(TriggerCycleError::Authority);
            }
            operation(&schedule, &self.origin.workspace, &self.origin.principal)
        }
    }

    #[test]
    fn one_shot_requires_exact_durable_review_and_current_coordinator_authority() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("fixture root"))?;
        std::fs::create_dir(root.path().join("workspace")).map_err(ctx("fixture workspace"))?;
        let tenant = TenantId::from_str("tenant");
        let workspace = WorkspaceId::from_str("workspace");
        let registry = WorkspaceRegistry::build(
            root.path(),
            [WorkspaceRegistration {
                tenant: tenant.clone(),
                workspace: workspace.clone(),
                root: PathBuf::from("workspace"),
            }],
        )
        .map_err(ctx("fixture registry"))?;
        let mut authority = Authority {
            workspace: registry
                .resolve(&tenant, &workspace)
                .map_err(ctx("workspace binding"))?,
            principal: Principal::trusted_ingress(
                PrincipalKind::Human,
                "owner",
                IngressSurface::Tui,
                PermissionTier::Owner,
            ),
            active: true,
            epoch: 1,
        };
        let request = TriggerCycleRequest {
            key: TriggerKey {
                tenant: tenant.clone(),
                instance: WorkId::from_str("assistant"),
                trigger: WorkId::from_str("check"),
            },
            fence: TriggerFence {
                owner_epoch: 1,
                grant_revision: 2,
                trigger_revision: 1,
            },
            source: ContentDigest::of(b"test source"),
            source_revision: NonZeroU64::MIN,
            due_at: Epoch.now(),
            expires_at: Timestamp::from_second(60).map_err(ctx("review expiry"))?,
            approval: TriggerCycleApprovalRef {
                session: SessionId::from_str("session"),
                request: ItemId::from_str("request"),
                call: ToolCallId::from_str("call"),
            },
            spec: ReadOnlyCycleSpec::new(
                "verify the status file".to_owned(),
                BTreeMap::from([("status".to_owned(), "status.txt".to_owned())]),
                BTreeMap::from([(
                    "ok".to_owned(),
                    ContentCheck {
                        target: "status".to_owned(),
                        must_contain: vec!["ok".to_owned()],
                        must_not_contain: Vec::new(),
                    },
                )]),
                None,
            ),
            token_budget: NonZeroU64::MIN,
        };
        let review = TriggerCycleReview::prepare(
            request.clone(),
            &authority.workspace,
            &authority.principal,
        )
        .map_err(ctx("build review"))?;
        let approvals = ApprovalStore::new(root.path());
        let triggers = TriggerAdmissionStore::new(root.path());
        let jobs = JobStore::new(root.path());
        let personal = PersonalTriggerCycles::new(&approvals, &triggers, &jobs);
        assert!(matches!(
            personal.submit(&authority, &review),
            Err(TriggerCycleError::Approval)
        ));
        assert!(
            triggers
                .get(&review.schedule().key)
                .map_err(ctx("read unapproved trigger"))?
                .is_none()
        );
        let work_id = review
            .schedule()
            .occurrence_id()
            .ok_or(TestError::Missing("work id"))?;
        assert!(matches!(
            jobs.get(&work_id),
            Err(SessionStoreError::JobNotFound { .. })
        ));

        let actor = ApprovalActor::Operator {
            id: "owner".to_owned(),
        };
        approvals
            .issue_with_payload(
                &ApprovalRecord {
                    request: request.approval.request.clone(),
                    session: request.approval.session.clone(),
                    call_id: request.approval.call.clone(),
                    actor: actor.clone(),
                    issued_at: Epoch.now(),
                    tenant: Some(tenant),
                },
                review.approval_payload(),
            )
            .map_err(ctx("issue exact review"))?;
        approvals
            .resolve(
                &request.approval.session,
                &request.approval.request,
                ReviewDecision::ApprovedOnce,
                None,
                &actor,
                &Epoch,
            )
            .map_err(ctx("approve exact review"))?;

        let mut changed = request;
        changed.spec.objective = "read a changed request".to_owned();
        let changed =
            TriggerCycleReview::prepare(changed, &authority.workspace, &authority.principal)
                .map_err(ctx("prepare changed review"))?;
        assert!(matches!(
            personal.submit(&authority, &changed),
            Err(TriggerCycleError::Approval)
        ));
        authority.active = false;
        assert!(matches!(
            personal.submit(&authority, &review),
            Err(TriggerCycleError::Authority)
        ));
        authority.active = true;
        let lower_tier = Principal::trusted_ingress(
            PrincipalKind::Human,
            "owner",
            IngressSurface::Tui,
            PermissionTier::Operator,
        );
        let owner = std::mem::replace(&mut authority.principal, lower_tier);
        assert!(matches!(
            personal.submit(&authority, &review),
            Err(TriggerCycleError::Authority)
        ));
        authority.principal = owner;

        // The first coordinator commits the outbox and disappears before the
        // JobStore write. The replacement can inspect but cannot reuse epoch 1.
        let mut unsubmitted = build_reviewed_job(&review, &authority.workspace, Epoch.now(), true)
            .map_err(ctx("build original reviewed job"))?;
        assert_eq!(unsubmitted.job.retry.max_attempts, 1);
        // Keep the earlier immutable retry policy on this exact old handoff.
        unsubmitted.job.retry.max_attempts = LEGACY_PERSONAL_MAX_ATTEMPTS;
        triggers
            .create_or_verify(review.schedule())
            .map_err(ctx("persist original schedule"))?;
        triggers
            .commit_due(review.schedule(), &unsubmitted, Epoch.now())
            .map_err(ctx("commit outbox before simulated crash"))?;
        let recovered_triggers = TriggerAdmissionStore::new(root.path());
        let recovered_jobs = JobStore::new(root.path());
        let restarted = Authority {
            workspace: authority.workspace.clone(),
            principal: authority.principal.clone(),
            active: true,
            epoch: 2,
        };
        let mut recovery = Observation {
            origin: &restarted,
            triggers: &recovered_triggers,
            allowed: false,
        };
        let recovery_cycles =
            PersonalTriggerCycles::new(&approvals, &recovered_triggers, &recovered_jobs);
        assert!(matches!(
            recovery_cycles.pending_admission(&recovery, &work_id, &review),
            Err(TriggerCycleError::Authority)
        ));
        recovery.allowed = true;
        let pending = recovery_cycles
            .pending_admission(&recovery, &work_id, &review)
            .map_err(ctx(
                "recover original pre-write occurrence under current Owner authority",
            ))?
            .ok_or(TestError::Missing("pending occurrence"))?;
        assert_eq!(pending.work_id, work_id);
        assert_eq!(pending.original_fence.owner_epoch, 1);
        assert!(matches!(
            recovery_cycles.submit(&restarted, &review),
            Err(TriggerCycleError::Authority)
        ));
        assert!(matches!(
            recovered_jobs.get(&work_id),
            Err(SessionStoreError::JobNotFound { .. })
        ));

        // The matching coordinator path can still recover and admit exactly once.
        let receipt = personal
            .submit(&authority, &review)
            .map_err(ctx("admit exact trigger"))?;
        assert!(receipt.admitted());
        assert_eq!(receipt.work_id(), &work_id);
        assert!(matches!(
            admit_once(&authority, &review, &approvals, &triggers, &jobs),
            Err(TriggerCycleError::TriggerStore(
                TriggerStoreError::PayloadConflict
            ))
        ));
        assert_eq!(
            personal
                .submit(&authority, &review)
                .map_err(ctx("retry personal trigger"))?,
            receipt
        );
        let job = jobs.get(&work_id).map_err(ctx("read admitted job"))?;
        let input =
            IntentCycleJobInput::from_job(&job).map_err(ctx("decode normal worker input"))?;
        assert_eq!(input.spec.objective, "verify the status file");
        assert_eq!(job.not_before, review.request().due_at);
        assert_eq!(job.job.retry, unsubmitted.job.retry);
        assert_eq!(job.job.budget.max_tokens, Some(1));
        assert!(input.learning_root.is_none());
        assert_eq!(input.personal_execution, Some(review.schedule().source));

        let reopened = TriggerAdmissionStore::new(root.path());
        let personal = PersonalTriggerCycles::new(&approvals, &reopened, &jobs);
        let mut observation = Observation {
            origin: &authority,
            triggers: &reopened,
            allowed: false,
        };
        let key = &review.schedule().key;
        assert!(matches!(
            personal.status(&observation, key, &work_id),
            Err(TriggerCycleError::Authority)
        ));
        observation.allowed = true;
        let status = personal
            .status(&observation, key, &work_id)
            .map_err(ctx("read separately authorized job"))?
            .ok_or(TestError::Missing("acknowledged job status"))?;
        assert_eq!(status.work_id, work_id);
        assert_eq!(status.revision, job.revision);
        Ok(())
    }
}
