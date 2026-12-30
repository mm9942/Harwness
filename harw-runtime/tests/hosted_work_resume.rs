//! Real registered WorkDriver operation through the actual Core approval
//! resume and durable ToolResult path, under an isolated trusted fixture
//! composition. This is not a production CoreTurnDriver, scheduler claim,
//! native model run, or proof of a detached worker handoff.
#![cfg(unix)]

use harw_agent_dsl::roles::AgentRoleId;
use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
use harw_context_ledger::FileLedger;
use harw_core::{
    activation::{SessionActivation, ToolProfile},
    model::{ModelFuture, ModelProvider, ModelRequest, ModelResponse},
    session::{AgentSession, SpawnContext, TurnHandle},
    state_store::TranscriptStateStore,
    turn_loop::{
        ApprovalResolution, TurnControl, TurnInput, TurnOutcome, resume_after_resolved_approval,
        run_turn_durable,
        work_turn::{HostedWorkVisitor, WorkTurn},
    },
};
use harw_extension_api::{
    ApprovalDecision, ApprovalHandler, ContextFragment, ContextProvider, ExtFuture,
    ExtensionRegistryBuilder, TurnInputContext,
};
use harw_job_runtime::JobState;
use harw_operations::{
    adapter::ModelToolProvider,
    context::{OpContext, ServiceMap},
    registry::OperationRegistry,
};
use harw_ops::work_driver::{ApprovedWork, HostedWorkEnqueueStore, WorkDriverCaller, WorkDriverJobInput};
use harw_plan::{
    FileGoalStore, FilePlanStore, Goal, GoalAction, GoalId, GoalStatus, GoalStore, PlanAction,
    PlanApproval, PlanId, PlanStore, PlanToolConfig,
};
use harw_protocol::TurnItem;
use harw_session_store::{
    ApprovalStore, JobStore, TranscriptStore, approval::HostedApprovalResponse,
    job_store::JobListQuery,
};
use harw_tools::{ToolCall, ToolName};
use harw_types::{
    AgentRole, ApprovalActor, IngressSurface, ItemId, PermissionTier, Principal, PrincipalKind,
    ReviewDecision, SystemClock, TenantId, ThreadRef, ToolCallId, WorkspaceId,
};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use std::num::NonZeroU64;

const ENQUEUE: &str = "work_driver.enqueue";

struct OneCall(Mutex<Option<ToolCall>>);
impl ModelProvider for OneCall {
    fn respond<'a>(&'a self, _request: ModelRequest) -> ModelFuture<'a> {
        let next = self.0.lock().ok().and_then(|mut slot| slot.take());
        Box::pin(async move {
            Ok(match next {
                Some(call) => ModelResponse {
                    tool_calls: vec![call],
                    ..Default::default()
                },
                None => ModelResponse::text("fixture reply"),
            })
        })
    }
}

/// A real Core approval pause. The fixture host later attaches the exact
/// human response to the pending durable record (not a synthetic return).
struct Pause(ItemId);
impl ApprovalHandler for Pause {
    fn review<'a>(&'a self, call: &'a ToolCall) -> ExtFuture<'a, ApprovalDecision> {
        let request = self.0.clone();
        let correct = call.name.as_str() == ENQUEUE;
        Box::pin(async move {
            assert!(correct);
            ApprovalDecision::AskUser(request)
        })
    }
}

/// One synthetic context fragment processed through the ordinary Core
/// ledger hook; no direct ledger observation is manufactured.
struct FixtureContext;
impl ContextProvider for FixtureContext {
    fn contribute<'a>(
        &'a self,
        _ctx: &'a TurnInputContext,
    ) -> ExtFuture<'a, Vec<ContextFragment>> {
        Box::pin(async {
            vec![ContextFragment {
                label: "fixture".into(),
                content: "isolated demonstration context".into(),
            }]
        })
    }

    fn namespace(&self) -> &'static str {
        "hosted-work-fixture.context"
    }
}

#[tokio::test]
async fn actual_workdriver_enqueue_reaches_original_durable_resume_visitor()
    -> Result<(), Box<dyn std::error::Error>>
{
    // An approved, exact enqueue creates a real Ready row. An ordinary
    // resolved response without the extra human witness may admit the job
    // but cannot export optional hosted review data. The separate narrow
    // mount refuses unattested, stale, wrong-session and ambiguous mounts
    // before publication. A stale approved Goal cannot admit either route.
    for (attested, stale_goal, narrow, wrong_binding, ambiguous) in [
        (true, false, false, false, false), (false, false, false, false, false),
        (true, true, false, false, false), (true, false, true, false, false),
        (false, false, true, false, false), (true, true, true, false, false),
        (true, false, true, true, false), (true, false, true, false, true),
    ] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        std::fs::create_dir(root.join("workspace"))?;
        let tenant = TenantId::from_str("fixture-tenant");
        let workspace = WorkspaceId::from_str("fixture-workspace");
        let registry = WorkspaceRegistry::build(root, [WorkspaceRegistration {
            tenant: tenant.clone(),
            workspace: workspace.clone(),
            root: "workspace".into(),
        }])?;
        let sandbox = SandboxSpec::from_resolved(
            registry.resolve(&tenant, &workspace)?,
            PermissionSet::empty(),
        );
        let actor = ApprovalActor::Operator { id: "fixture-owner".into() };
        let principal = Principal::trusted_ingress(
            PrincipalKind::Human, "fixture-owner", IngressSurface::Gateway,
            PermissionTier::Operator,
        );

        let mut config = PlanToolConfig::enabled_defaults();
        config.persist = true;
        let plans: Arc<dyn PlanStore> = Arc::new(FilePlanStore::with_config(
            &root.join("plans"), config.clone(),
        )?);
        let plan_id = PlanId::new("fixture-plan");
        plans.create_for_tenant(plan_id.clone(), "fixture plan".into(),
            Some(tenant.clone()), "human:fixture-owner")?;
        plans.apply(PlanAction::BindGoal { goal_id: "fixture-goal".into() },
            "human:fixture-owner")?;
        plans.set_approval(&plan_id, PlanApproval::Confirmed, "human:fixture-owner")?;
        let plan = plans.current()?;
        let goals: Arc<dyn GoalStore> = Arc::new(FileGoalStore::new(root.join("goals"))?);
        goals.apply(GoalAction::Set { goal: Goal {
            id: GoalId::new("fixture-goal"),
            revision: 0,
            statement: "fixture goal".into(),
            non_goals: vec![], invariants: vec![], constraints: vec![],
            open_questions: vec![], acceptance_criteria: vec![], evidence: vec![],
            status: GoalStatus::Active,
            plan_id: Some(plan_id.clone()),
            plan_revision: Some(plan.revision),
            tenant: Some(tenant.clone()),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            updated_at: time::OffsetDateTime::UNIX_EPOCH,
        } }, "human:fixture-owner")?;
        let goal = goals.current()?;
        let jobs = Arc::new(JobStore::new(&root.join("state")));

        // Real operation registry and adapter, exact scoped context from
        // ToolExecutionContext, not a fake WorkDriver ToolExecutor.
        let mut operations = OperationRegistry::new();
        assert!(harw_ops::register_work_driver_tools(&mut operations, &config) > 0);
        let operations=if narrow { harw_ops::work_driver::restrict_hosted_enqueue_registry(&operations) }
            else { operations };
        let operation = operations.find_by_name(ENQUEUE)
            .ok_or("registered enqueue")?.clone();
        let bound_session = Arc::new(OnceLock::new());
        let provider = Arc::new(ModelToolProvider::new([operation], {
            let jobs = jobs.clone();
            let goals = goals.clone();
            let plans = plans.clone();
            let tenant = tenant.clone();
            let principal = principal.clone();
            let config = config.clone();
            let bound_session = bound_session.clone();
            let sandbox = sandbox.clone();
            move |ctx| {
                let mut services = ServiceMap::new();
                if narrow {
                    let sid: &harw_types::SessionId = bound_session.get().expect("bound original session");
                    let hosted = HostedWorkEnqueueStore::new(jobs.clone(), sid.clone(), sandbox.clone(), principal.clone())
                        .expect("authorized fixture binding");
                    services.insert(Arc::new(hosted));
                    assert!(services.get::<Arc<JobStore>>().is_none());
                    if ambiguous { services.insert(jobs.clone()); }
                } else { services.insert(jobs.clone()); }
                services.insert(goals.clone());
                services.insert(plans.clone());
                services.insert(config.clone());
                services.insert(principal.clone());
                services.insert(Arc::new(WorkDriverCaller::for_uia(None)));
                let context = OpContext::new(
                    ctx.session_id().clone(), ctx.turn_id().clone(),
                    ctx.sandbox().clone(), services,
                ).with_tenant(tenant.clone());
                match ctx.cancel() {
                    Some(cancel) => context.with_cancel_token(cancel.clone()),
                    None => context,
                }
            }
        }));
        assert_eq!(provider.approval_policy(&ToolName::new(ENQUEUE)),
            Some(harw_operations::operation::ApprovalPolicy::Always));
        let call = ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new(ENQUEUE),
            arguments: serde_json::json!({
                "goal_id": goal.id.as_str(),
                "expected_goal_revision": goal.revision + u64::from(stale_goal),
                "plan_id": plan.id.as_str(),
                "frozen_scope": {"plan_revision": plan.revision.value(),
                                 "scope_summary": "fixture scope"},
                "hosted_review": {
                    "purpose": "encode_goal_history_v1",
                    "asset": "a".repeat(64), "release": "b".repeat(64),
                    "partition": "c".repeat(64), "through_revision": 3
                }
            }),
        };
        let call_id = call.id.clone();
        let request = ItemId::new();
        let model = OneCall(Mutex::new(Some(call)));
        let ledger = Arc::new(FileLedger::open(&root.join("ledger"), 4096)?);
        let extensions = ExtensionRegistryBuilder::default()
            .context_provider(Arc::new(FixtureContext))?
            .tool_provider(provider)
            .approval_handler(Arc::new(Pause(request.clone())))
            .build();
        let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut session = AgentSession::new(AgentRole::Assistant, None, extensions, events)
            .with_activation(SessionActivation::new(ToolProfile::Full))
            .with_spawn_context(SpawnContext {
                sandbox, approval_actor: Some(actor.clone()), suggestions: None,
                capability_snapshot: None, organizational_role: AgentRoleId::RootOrchestrator,
                allowed_child_orchestrators: Vec::new(), trace: None, ceiling: None,
            })
            .with_context_ledger(Some(ledger));
        let sid = session.id().clone();
        bound_session.set(if wrong_binding { harw_types::SessionId::new() } else { sid.clone() })
            .map_err(|_| "original session")?;
        let state = TranscriptStateStore::new(TranscriptStore::new(root),
            |_| ThreadRef::from_str("fixture-thread"));
        let approvals = Arc::new(ApprovalStore::new(root));
        let visits = Arc::new(AtomicUsize::new(0));
        let control_slot: Arc<OnceLock<TurnControl>> = Arc::new(OnceLock::new());
        let visitor: Arc<HostedWorkVisitor> = Arc::new({
            let jobs = jobs.clone();
            let visits = visits.clone();
            let weak = Arc::downgrade(&control_slot);
            let archive = TranscriptStore::new(root);
            let call_id = call_id.clone();
            let goal_id = goal.id.clone();
            let plan_id = plan.id.clone();
            move |session, handle| {
                let Some(slot) = weak.upgrade() else { return; };
                let Some(control) = slot.get() else { return; };
                let Some(current) = control.current_work(session, handle) else { return; };
                let Some((source, ..)) = current.observation::<ApprovedWork>(session, handle)
                    else { return; };
                assert!(source.owns_store(&jobs));
                let Some((live_goal,live_plan))=source.latest() else {return;};
                assert_eq!(live_goal.id, goal_id);
                assert_eq!(live_plan.id, plan_id);
                let Ok(page)=jobs.list(&JobListQuery::default()) else {return;};
                assert_eq!(page.jobs.len(), 1);
                assert_eq!(page.jobs[0].job.state, JobState::Ready);
                assert_eq!(page.jobs[0].revision, 0);
                assert!(page.jobs[0].lease.is_none());
                let Ok(input)=WorkDriverJobInput::from_job(&page.jobs[0]) else {return;};
                assert_eq!(input.goal_id, goal_id.as_str());
                assert_eq!(input.plan_id.as_deref(), Some(plan_id.as_str()));
                // The visitor runs after the exact successful result was
                // persisted. No waiting, claiming, or executing a job here.
                let mut count = 0;
                let Ok(reader)=archive.reader(session.id()) else {return;};
                for record in reader {
                    let Ok(record)=record else {return;};
                    if let Ok(TurnItem::ToolResult(item)) =
                        serde_json::from_value::<TurnItem>(record.payload)
                        && item.call_id == call_id
                    {
                        assert!(item.result.is_success());
                        count += 1;
                    }
                }
                assert_eq!(count, 1);
                visits.fetch_add(1, Ordering::AcqRel);
            }
        });
        let work = Arc::new(WorkTurn::new(NonZeroU64::MIN, Box::new({
            let approvals = approvals.clone();
            let sid = sid.clone();
            let principal = principal.clone();
            let tenant = tenant.clone();
            move |pending, turn, checked_principal| {
                if checked_principal != &principal { return None; }
                let resolution = approvals.resolution(&sid, &pending.request).ok()??;
                let wire = approvals.payload(&sid, &pending.request).ok()??;
                let notice=harw_types::hosted_work_review::HostedReview::from_arguments(
                    &pending.call.arguments)?.notice()?;
                if !wire["summary"].as_str()?.starts_with(notice.as_str())
                    || !wire["decisions"].as_array()?.iter().any(|value|value=="approved")
                    || resolution.session != sid || resolution.call_id != pending.call.id
                    || resolution.actor != pending.actor || resolution.tenant.as_ref() != Some(&tenant)
                    || wire["kind"]["turn_id"].as_str() != Some(turn.as_str())
                    || wire["kind"]["tool_name"].as_str() != Some(pending.call.name.as_str())
                    || wire["kind"]["arguments"] != pending.call.arguments
                    || wire["requested_at"] != serde_json::to_value(pending.requested_at).ok()?
                    || wire["timeout_at"] != serde_json::to_value(pending.timeout_at).ok()?
                    || !approvals.witnessed_goal_history(&resolution, &wire, &SystemClock)
                { return None; }
                Some(resolution)
            }
        })).with_visitor(Some(visitor)));
        let control = TurnControl::new().with_work_turn(Some(work.clone()));
        control_slot.set(control.clone()).map_err(|_| "control slot")?;

        let paused = run_turn_durable(&mut session, &model, &state, &approvals,
            TurnInput::user("fixture request").with_control(control.clone())).await?;
        assert!(matches!(paused, TurnOutcome::AwaitingApproval {
            call_id: ref id, request: ref pending
        } if id == &call_id && pending == &request));
        assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
        let pending = session.pending_approval().ok_or("original approval")?.clone();
        let handle = TurnHandle {
            session_id: sid.clone(),
            turn_id: session.current_turn().ok_or("original turn")?.clone(),
        };
        assert_eq!(pending.call.id, call_id);
        let notice = harw_types::hosted_work_review::HostedReview::from_arguments(
            &pending.call.arguments).and_then(|review| review.notice()).ok_or("review notice")?;
        let wire = serde_json::json!({
            "id": pending.request.as_str(),
            "requested_at": pending.requested_at,
            "timeout_at": pending.timeout_at,
            "summary": format!("{notice}Admit fixture job"),
            "decisions": ["approved", "rejected"],
            "kind": {"kind":"dynamic_tool", "tool_name":ENQUEUE,
                     "turn_id":handle.turn_id.as_str(), "arguments":pending.call.arguments}
        });
        approvals.mark_hosted_turn(&sid, &pending.request)?;
        approvals.bind_pending_payload(&sid, &pending.request, &wire)?;
        let response = HostedApprovalResponse { actor: &actor, payload: &wire };
        let decision = if attested {
            approvals.resolve_hosted_human(&sid, &pending.request, ReviewDecision::Approved,
                None, response, &SystemClock, &principal, &tenant)?
        } else {
            approvals.resolve_hosted_response(&sid, &pending.request, ReviewDecision::Approved,
                None, response, &SystemClock)?
        };
        assert_eq!(approvals.witnessed_goal_history(&decision, &wire, &SystemClock), attested);
        let outcome = resume_after_resolved_approval(&mut session, &model, &state,
            &approvals, actor, ApprovalResolution::Approve).await?;
        assert!(matches!(outcome, TurnOutcome::Completed));
        let admitted = !stale_goal && (!narrow || attested) && !wrong_binding && !ambiguous;
        assert_eq!(visits.load(Ordering::Acquire), usize::from(attested && admitted));
        let rows = jobs.list(&JobListQuery::default())?.jobs;
        assert_eq!(rows.len(), usize::from(admitted));
        if let Some(row) = rows.first() {
            assert_eq!(row.job.state, JobState::Ready);
            assert_eq!(row.revision, 0);
            assert!(row.lease.is_none());
        }
        let result = session.history().items().iter().find_map(|item| match item {
            TurnItem::ToolResult(item) if item.call_id == call_id => Some(&item.result),
            _ => None,
        }).ok_or("actual tool result")?;
        assert_eq!(result.is_success(), admitted);
        assert!(work.observation::<ApprovedWork>(&session, &handle).is_none());
        assert!(work.operator_review().is_none());
    }
    Ok(())
}
