//! One coordinator-authorized handoff to the existing read-only Intent Cycle.
//! The issuer reviews the exact payload and records an ApprovedOnce decision.
//! The coordinator serializes source and grant revocation with admission.

use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
};

use harw_authority::{WorkspaceBinding, WorkspaceReference};
use harw_macros::HarwError;
use harw_session_store::{
    ApprovalStore, JobStore, SessionStoreError, TriggerAdmissionStore, TriggerFence, TriggerKey,
    TriggerOccurrence, TriggerSchedule, TriggerStoreError,
};
use harw_types::{
    ApprovalActor, ContentDigest, ItemId, PermissionTier, Principal, PrincipalKind, ReviewDecision,
    SessionId, ToolCallId,
};
use jiff::Timestamp;
use serde::Serialize;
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TriggerCycleApprovalRef {
    pub session: SessionId,
    pub request: ItemId,
    pub call: ToolCallId,
}

/// One proposed trigger revision, scoped to the source that justified it.
/// A coordinator must resolve the fields from its own authoritative state.
#[derive(Clone, Debug, Serialize)]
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
        let reference = &self.request.approval;
        let resolution = approvals
            .resolution(&reference.session, &reference.request)?
            .ok_or(TriggerCycleError::Approval)?;
        if now >= self.request.expires_at
            || resolution.tenant.as_ref() != Some(&self.schedule.key.tenant)
            || resolution.call_id != reference.call
            || !matches!(&resolution.actor, ApprovalActor::Operator { id } if id == &self.operator)
            || resolution.decision != ReviewDecision::ApprovedOnce
            || resolution.resolved_at > now
            || approvals
                .payload(&reference.session, &reference.request)?
                .as_ref()
                != Some(&self.payload)
        {
            return Err(TriggerCycleError::Approval);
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
    authority.with_current(review, |workspace, principal, now| {
        require_operator(principal)?;
        if principal.id() != review.operator.as_str()
            || !review.workspace.matches(workspace)
            || workspace.canonical_root() != review.canonical_root.as_path()
        {
            return Err(TriggerCycleError::Authority);
        }
        review.verify_receipt(approvals, now)?;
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
        };
        let job = build_ready_cycle_job(
            workspace,
            work_id,
            &input,
            Some(review.request.token_budget.get()),
            now,
            review.request.due_at,
        )?;
        let occurrence = match triggers.commit_due(schedule, &job, now) {
            Err(TriggerStoreError::PreviousAdmissionPending) => {
                triggers.reconcile(&schedule.key, jobs)?;
                triggers.commit_due(schedule, &job, now)?
            }
            other => other?,
        };
        match triggers.claim(schedule, &occurrence)? {
            Some(claim) => Ok(claim.admit_or_reconcile(jobs, &job)?),
            None if occurrence.admitted() => Ok(occurrence),
            None => Ok(triggers.commit_due(schedule, &job, now)?),
        }
    })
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
    }

    impl TriggerCycleAuthority for Authority {
        fn with_current<T>(
            &self,
            _review: &TriggerCycleReview,
            operation: impl FnOnce(&WorkspaceBinding, &Principal, Timestamp) -> TriggerCycleResult<T>,
        ) -> TriggerCycleResult<T> {
            if !self.active {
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
            let schedule = self.triggers.get(key)?.ok_or(TriggerCycleError::Authority)?;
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
        triggers
            .create(review.schedule())
            .map_err(ctx("create trigger"))?;
        assert!(matches!(
            admit_once(&authority, &review, &approvals, &triggers, &jobs),
            Err(TriggerCycleError::Approval)
        ));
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
            admit_once(&authority, &changed, &approvals, &triggers, &jobs),
            Err(TriggerCycleError::Approval)
        ));
        authority.active = false;
        assert!(matches!(
            admit_once(&authority, &review, &approvals, &triggers, &jobs),
            Err(TriggerCycleError::Authority)
        ));
        authority.active = true;
        let receipt = admit_once(&authority, &review, &approvals, &triggers, &jobs)
            .map_err(ctx("admit exact trigger"))?;
        assert!(receipt.admitted());
        assert_eq!(receipt.work_id(), &work_id);
        assert_eq!(
            admit_once(&authority, &review, &approvals, &triggers, &jobs)
                .map_err(ctx("replay exact trigger"))?,
            receipt,
        );
        let job = jobs.get(&work_id).map_err(ctx("read admitted job"))?;
        let input =
            IntentCycleJobInput::from_job(&job).map_err(ctx("decode normal worker input"))?;
        assert_eq!(input.spec.objective, "verify the status file");
        assert_eq!(job.not_before, review.request().due_at);
        assert_eq!(job.job.budget.max_tokens, Some(1));
        assert!(input.learning_root.is_none());

        let reopened = TriggerAdmissionStore::new(root.path());
        let mut observation = Observation { origin: &authority, triggers: &reopened, allowed: false };
        let key = &review.schedule().key;
        assert!(matches!(
            observe_admitted_job(&observation, key, &work_id, &reopened, &jobs),
            Err(TriggerCycleError::Authority)
        ));
        observation.allowed = true;
        let status = observe_admitted_job(&observation, key, &work_id, &reopened, &jobs)
            .map_err(ctx("read separately authorized job"))?
            .ok_or(TestError::Missing("acknowledged job status"))?;
        assert_eq!(status.work_id, work_id);
        assert_eq!(status.revision, job.revision);
        Ok(())
    }
}
