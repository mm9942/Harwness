use super::*;
use crate::test_support::{TestError, TestResult, ctx};
use harw_job_runtime::{Budget, RetryPolicy};
use harw_plan::admission::RepoRevision;
use harw_plan::{InMemoryPlanStore, PlanAction, PlanId};
use harw_plan_bridge::{JobAdmissionTemplate, offset_from_timestamp};
use harw_session_store::{CancelRequest, ClaimRequest, CompleteRequest, RenewalRequest};
use harw_types::TurnId;
use jiff::SignedDuration;

fn fixture(
    root: &std::path::Path,
    predecessor_owner: &str,
) -> TestResult<(Dependencies, JobClaim)> {
    let plan = Arc::new(InMemoryPlanStore::new());
    let jobs = Arc::new(JobStore::new(root));
    let sandbox =
        harw_runtime::root_sandbox(EntryKind::JobPlanNode, root).map_err(ctx("sandbox"))?;
    let scope = |owner: &str| {
        JobScope::new(
            sandbox.workspace().tenant().clone(),
            sandbox.workspace().workspace().clone(),
            ApprovalActor::Operator {
                id: owner.to_owned(),
            },
        )
    };
    plan.create_for_tenant(
        PlanId::new("private-plan"),
        "private-goal".into(),
        Some(sandbox.workspace().tenant().clone()),
        "test",
    )
    .map_err(ctx("create plan"))?;
    for node in [
        harw_plan::plan_node!("private-input", write: ["src/input.rs"]),
        harw_plan::plan_node!("private-output", deps: ["private-input"], write: ["src/output.rs"]),
    ] {
        plan.apply(PlanAction::AddNode { node }, "test")
            .map_err(ctx("add node"))?;
    }

    let claim_ready = |owner: &str| -> TestResult<(TaskId, JobClaim)> {
        let delay = SignedDuration::from_secs(1);
        let template = JobAdmissionTemplate::new(
            scope(owner),
            Budget::unbounded(),
            RetryPolicy::try_new(1, delay, 1.0, delay).map_err(ctx("retry"))?,
            RepoRevision("private-base".into()),
            Timestamp::now(),
        );
        let admitted = PlanJobBridge::admit_ready_nodes(plan.as_ref(), &jobs, &template, "test")
            .map_err(ctx("admit ready node"))?;
        let [(task, work)] = admitted.as_slice() else {
            return Err(TestError::Missing("one ready node"));
        };
        let claim = jobs
            .claim(
                &WorkId::from_str(work),
                &ClaimRequest {
                    worker_id: WORKER_ID.to_owned(),
                    lease_ttl: SignedDuration::from_secs(60),
                    now: Timestamp::now(),
                },
            )
            .map_err(ctx("claim"))?;
        Ok((task.clone(), claim))
    };
    let (task, first) = claim_ready(predecessor_owner)?;
    PlanJobBridge::on_job_completed_claimed(
        plan.as_ref(),
        &jobs,
        &first.token,
        &task,
        0,
        "private-summary",
        "test",
        offset_from_timestamp(Timestamp::now()),
    )
    .map_err(ctx("attach receipt"))?;
    jobs.complete(
        &first.job.id,
        &CompleteRequest {
            token: first.token,
            completed_at: Timestamp::now(),
            outcome: JobOutcome::Succeeded {
                result: serde_json::json!({"private-result": true}),
            },
        },
    )
    .map_err(ctx("record completion"))?;
    let (_, recipient) = claim_ready("worker-owner")?;
    let record = jobs.get(&recipient.job.id).map_err(ctx("recipient"))?;
    let payload = PlanNodePayload::parse(&record.input).map_err(ctx("payload"))?;
    let revision = PlanJobBridge::execution_binding_revision(
        plan.as_ref(),
        &payload.plan_id,
        &payload.task_id,
        recipient.job.id.as_str(),
        payload.assignment_attempt,
    )
    .map_err(ctx("binding"))?;
    let services = PlanNodeServices::new(plan, sandbox, "test".into());
    let provider = for_claim(&recipient, &payload, revision, &services, &jobs)
        .ok_or(TestError::Missing("bound provider"))?;
    Ok((provider, recipient))
}

#[tokio::test]
async fn scoped_completed_receipts_are_opaque_and_live_until_revocation() -> TestResult {
    let root = tempfile::tempdir().map_err(ctx("tempdir"))?;
    let (provider, claim) = fixture(root.path(), "worker-owner")?;
    let input = TurnInputContext {
        session_id: provider.session.clone(),
        turn_id: TurnId::new(),
        metadata: serde_json::json!({"private-job": "ignored"}),
    };
    let request = ContextReadRequest {
        input: &input,
        outputs: Some(OUTPUTS),
        user_query: None,
    };
    let read = provider.read_context(&request).await;
    let [fragment] = read.fragments.as_slice() else {
        return Err(TestError::Missing("single receipt fragment"));
    };
    assert_eq!(fragment.trust, harw_context::TrustClass::Data);
    let body: serde_json::Value = serde_json::from_str(&fragment.body).map_err(ctx("body"))?;
    let alias = body
        .get("completed")
        .and_then(|v| v.get(0))
        .and_then(serde_json::Value::as_str)
        .ok_or(TestError::Missing("opaque receipt"))?;
    assert!(alias.parse::<ContentDigest>().is_ok());
    assert_eq!(body, serde_json::json!({"completed": [alias]}));
    assert!(!fragment.body.contains("plan-node-"));
    assert!(matches!(read.revision, ContextSourceRevision::Current(_)));
    assert_eq!(provider.context_revision(&request), read.revision);
    let mut stale = provider.clone();
    stale.proof = ContentDigest::of(b"another lease");
    assert_eq!(
        stale.context_revision(&request),
        ContextSourceRevision::Unavailable
    );
    let mut stale = provider.clone();
    stale.assignment = stale.assignment.saturating_add(1);
    assert_eq!(
        stale.context_revision(&request),
        ContextSourceRevision::Unavailable
    );
    assert!(
        ContextProvider::contribute(&provider, &input)
            .await
            .is_empty()
    );
    for outputs in [None, Some(&[][..])] {
        let suppressed = ContextReadRequest { outputs, ..request };
        assert!(
            provider
                .read_context(&suppressed)
                .await
                .fragments
                .is_empty()
        );
    }
    let foreign = TurnInputContext {
        session_id: SessionId::new(),
        ..input.clone()
    };
    let wrong = ContextReadRequest {
        input: &foreign,
        ..request
    };
    assert_eq!(
        provider.context_revision(&wrong),
        ContextSourceRevision::Unavailable
    );
    let next = TurnInputContext {
        turn_id: TurnId::new(),
        ..input.clone()
    };
    let next_request = ContextReadRequest {
        input: &next,
        ..request
    };
    assert_ne!(provider.context_revision(&next_request), read.revision);
    provider
        .jobs
        .renew(&RenewalRequest {
            token: claim.token.clone(),
            now: Timestamp::now(),
        })
        .map_err(ctx("heartbeat"))?;
    assert_eq!(provider.context_revision(&request), read.revision);
    provider
        .jobs
        .cancel(
            &claim.job.id,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: claim.scope.submitter().clone(),
                reason: "stop".to_owned(),
            },
        )
        .map_err(ctx("cancel recipient"))?;
    assert_eq!(
        provider.context_revision(&request),
        ContextSourceRevision::Unavailable
    );
    assert!(provider.read_context(&request).await.fragments.is_empty());
    Ok(())
}

#[test]
fn foreign_predecessor_and_revised_plan_have_no_projection() -> TestResult {
    for owner in ["other-owner", "worker-owner"] {
        let root = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let (provider, _) = fixture(root.path(), owner)?;
        let input = TurnInputContext {
            session_id: provider.session.clone(),
            ..Default::default()
        };
        let request = ContextReadRequest {
            input: &input,
            outputs: Some(OUTPUTS),
            user_query: None,
        };
        if owner == "worker-owner" {
            assert!(matches!(
                provider.context_revision(&request),
                ContextSourceRevision::Current(_)
            ));
            provider
                .plan
                .apply(
                    PlanAction::AddNode {
                        node: harw_plan::plan_node!("other", write: ["src/other.rs"]),
                    },
                    "test",
                )
                .map_err(ctx("advance plan"))?;
        }
        assert_eq!(
            provider.context_revision(&request),
            ContextSourceRevision::Unavailable
        );
    }
    Ok(())
}
