use super::*;
use crate::work_driver::{BudgetUsageSnapshot, WorkDriveLimits};
use harw_job_runtime::{Budget, Job, JobKind, JobScope, RetryPolicy, StoredJob};
use harw_plan::goal::{GoalId, evaluate_goal_with_evidence};
use harw_plan::{PlanId, RevisionId};
use harw_session_store::{JobStore, job_store::ClaimRequest};
use harw_types::{ApprovalActor, TenantId, WorkId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};
use time::OffsetDateTime;

#[test]
fn exact_native_fence_requires_real_live_job_lease_and_fresh_store_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let store = JobStore::new(dir.path());
    let now = Timestamp::now();
    let id = WorkId::new();
    let mut job = Job::new(
        id.clone(),
        JobKind::Custom("work_driver".into()),
        Budget::unbounded(),
        RetryPolicy {
            max_attempts: 1,
            base_delay: SignedDuration::from_secs(1),
            factor: 1.0,
            max_delay: SignedDuration::from_secs(1),
            jitter: 0.0,
        },
        now,
    );
    job.mark_ready(now).unwrap();
    let tenant = TenantId::from_str("tenant-fixture");
    let scope = JobScope::new(
        tenant.clone(),
        WorkspaceId::from_str("workspace-fixture"),
        ApprovalActor::Operator {
            id: "fixture-owner".into(),
        },
    );
    let row = StoredJob {
        job,
        scope: scope.clone(),
        input: serde_json::json!({"synthetic":true}),
        submitted_at: now,
        not_before: now,
        lease: None,
        lease_epoch: 0,
        completion: None,
        cancellation: None,
        revision: 0,
        trace: None,
    };
    store.admit(&row).unwrap();
    let claim = store
        .claim(
            &id,
            &ClaimRequest {
                worker_id: "fixture-worker".into(),
                lease_ttl: SignedDuration::from_secs(60),
                now,
            },
        )
        .unwrap();
    let mut goal = Goal::draft(
        GoalId::new("goal-fixture"),
        "synthetic goal".into(),
        Some(tenant.clone()),
    );
    goal.revision = 1;
    goal.status = GoalStatus::Active;
    goal.plan_id = Some(PlanId::new("plan-fixture"));
    goal.plan_revision = Some(RevisionId::new(1));
    let plan = Plan {
        id: PlanId::new("plan-fixture"),
        revision: RevisionId::new(1),
        parent_revision: None,
        goal_statement: goal.statement.clone(),
        goal_id: Some(goal.id.as_str().into()),
        nodes: vec![],
        created_at: OffsetDateTime::UNIX_EPOCH,
        updated_at: OffsetDateTime::UNIX_EPOCH,
        tenant: Some(tenant),
    };
    let report = evaluate_goal_with_evidence(&goal, Some(&plan));
    let input = WorkDriveInput {
        goal: &goal,
        report: &report,
        iteration: 0,
        workers: &[],
        scope_hints: &[],
        usage: BudgetUsageSnapshot {
            tokens_used: 0,
            started_at: OffsetDateTime::UNIX_EPOCH,
            iterations_without_progress: 0,
        },
        limits: WorkDriveLimits::default(),
        verification: &VerificationState::NotRun,
        judge: None,
        worker_role: None,
        effective_parallel: None,
        now: OffsetDateTime::UNIX_EPOCH,
    };
    let expected = exact_work_source_receipt(&input, &plan).unwrap();
    let fence = read_claimed_work_fence(
        &store,
        &claim.token,
        &scope,
        &input,
        &plan,
        || true,
        || Some((goal.clone(), plan.clone())),
    )
    .unwrap();
    assert_eq!(fence.lease, claim.token.endpoint_commitment());
    assert_eq!(fence.source, expected);
    assert_ne!(fence.scope, fence.lease);
    let mut false_plan = plan.clone();
    false_plan.goal_statement.push_str(" changed");
    assert!(
        read_claimed_work_fence(
            &store,
            &claim.token,
            &scope,
            &input,
            &false_plan,
            || true,
            || Some((goal.clone(), plan.clone()))
        )
        .is_err()
    );
    let mut stale_token = claim.token.clone();
    stale_token.epoch += 1;
    assert!(
        read_claimed_work_fence(
            &store,
            &stale_token,
            &scope,
            &input,
            &plan,
            || true,
            || Some((goal.clone(), plan.clone()))
        )
        .is_err()
    );
    let foreign = JobScope::new(
        TenantId::from_str("other"),
        WorkspaceId::from_str("workspace-fixture"),
        ApprovalActor::Operator {
            id: "fixture-owner".into(),
        },
    );
    assert!(
        read_claimed_work_fence(
            &store,
            &claim.token,
            &foreign,
            &input,
            &plan,
            || true,
            || Some((goal.clone(), plan.clone()))
        )
        .is_err()
    );
    let mut checks = 0;
    assert!(
        read_claimed_work_fence(
            &store,
            &claim.token,
            &scope,
            &input,
            &plan,
            || {
                checks += 1;
                checks == 1
            },
            || Some((goal.clone(), plan.clone()))
        )
        .is_err()
    );

    // A real renewal changes no submitted data and keeps the same token.
    // It must still invalidate the interrupted read and rotate owner scope.
    let renewed = read_claimed_work_fence(
        &store, &claim.token, &scope, &input, &plan,
        || true,
        || {
            store.renew(&harw_session_store::job_store::RenewalRequest {
                token: claim.token.clone(), now: Timestamp::now(),
            }).unwrap();
            Some((goal.clone(), plan.clone()))
        },
    );
    assert_eq!(renewed, Err(NativeWorkProjectionError::Denied));
    let current = || read_claimed_work_fence(
        &store, &claim.token, &scope, &input, &plan,
        || true, || Some((goal.clone(), plan.clone())),
    ).unwrap();
    let next = current();
    assert_eq!(next.lease, fence.lease);
    assert_eq!(next.source, fence.source);
    assert_ne!(next.scope, fence.scope);
    let mut usage = store.get(&id).unwrap().job.usage;
    usage.tool_calls = 1;
    store.record_usage(&id, &claim.token, &usage).unwrap();
    let charged = current();
    assert_eq!(charged.lease, next.lease);
    assert_eq!(charged.source, next.source);
    assert_ne!(charged.scope, next.scope);
    assert_eq!(charged, current());
}
