//! Exercise the real call loop. The linked argument parser has its own tests
//! in harw-tool-explorer. These fixtures observe calls at the approval and
//! executor edges without reading the workspace.
use super::*;
use harw_tools::discovery::Gate;

const PROJECTS: &str = "explore.projects";

fn proposal() -> ToolCall {
    ToolCall {
        id: ToolCallId::new(),
        name: ToolName::new(PROJECTS),
        arguments: serde_json::json!({}),
    }
}

pub(super) fn projects(
    spec: &ToolSpec, call: Option<&ToolCall>,
) -> Option<harw_tools::exploration::Demand> {
    if spec.name() != PROJECTS || call.is_some_and(|call| call.name.as_str() != PROJECTS
        || !call.arguments.as_object().is_some_and(|fields| fields.is_empty()))
    { return None; }
    harw_tools::exploration::Demand::for_name(PROJECTS)
}

#[tokio::test]
async fn explorer_batch_refuses_bad_arguments_before_approval_or_parallel_execution() -> TestResult {
    let calls = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(CountingApproval::allow_everything());
    let provider = StubParallelProvider::instant(&[PROJECTS], Arc::clone(&calls));
    let mut session = guarded_session(provider, Arc::clone(&handler))?
        .with_tool_permission_check(|_, _| Gate::CheckAtDispatch)
        .with_explorer_check(projects);
    let mut invalid = proposal();
    invalid.arguments = serde_json::json!({"path": null});
    let valid = proposal();
    let model = ScriptedModel::new(vec![
        response_with(vec![invalid.clone(), valid.clone()]),
        crate::model::ModelResponse::text("done"),
    ]);
    let store = crate::state_store::InMemoryStateStore::new();
    run_turn(&mut session, &model, &store, TurnInput::user("projects"))
        .await.map_err(ctx("Explorer batch"))?;
    assert_eq!(handler.reviews_for(&invalid.id), 0);
    assert_eq!(handler.reviews_for(&valid.id), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(error_of(&error_results(&session), &invalid.id)
        .is_some_and(|s| s.contains(explorer_preflight::REFUSAL)));
    Ok(())
}

#[tokio::test]
async fn explorer_needs_an_offered_schema_validator_and_known_permission() -> TestResult {
    for case in 0..3 {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(CountingApproval::allow_everything());
        let provider = StubParallelProvider::instant(
            &[PROJECTS, "tool.discover", "tool.describe"], Arc::clone(&calls),
        );
        let mut session = guarded_session(provider, Arc::clone(&handler))?;
        if case != 0 { session = session.with_explorer_check(projects); }
        if case != 1 { session = session.with_tool_permission_check(|_, _| Gate::CheckAtDispatch); }
        session.set_progressive_tool_metadata(case == 2);
        let model = ScriptedModel::new(vec![
            response_with(vec![proposal()]),
            crate::model::ModelResponse::text("done"),
        ]);
        let store = crate::state_store::InMemoryStateStore::new();
        run_turn(&mut session, &model, &store, TurnInput::user("projects"))
            .await.map_err(ctx("unoffered Explorer"))?;
        assert_eq!(handler.total_reviews(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[tokio::test]
async fn explorer_approval_cannot_restore_an_expired_catalog_visit() -> TestResult {
    for rotate in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let proposed = proposal();
        let handler = Arc::new(CountingApproval::new(vec![(
            proposed.id.clone(), ApprovalDecision::AskUser(harw_types::ItemId::new()),
        )]));
        let provider = StubParallelProvider::instant(&[PROJECTS], Arc::clone(&calls));
        let mut session = guarded_session(provider, Arc::clone(&handler))?
            .with_tool_permission_check(|_, _| Gate::CheckAtDispatch)
            .with_explorer_check(projects);
        let model = ScriptedModel::new(vec![
            response_with(vec![proposed.clone()]),
            crate::model::ModelResponse::text("done"),
        ]);
        let store = crate::state_store::InMemoryStateStore::new();
        let outcome = run_turn(&mut session, &model, &store, TurnInput::user("projects"))
            .await.map_err(ctx("park Explorer"))?;
        assert!(matches!(outcome, TurnOutcome::AwaitingApproval { .. }));
        assert!(session.pending_explorer_offer.is_some());
        if rotate {
            session.set_mode(crate::mode::InteractionMode::Plan);
            session.set_mode(crate::mode::InteractionMode::Chat);
        }
        let actor = ApprovalActor::Operator { id: "test-operator".to_owned() };
        resume_after_approval(&mut session, &model, &store, actor, ApprovalResolution::Approve)
            .await.map_err(ctx("resume Explorer"))?;
        assert!(session.pending_explorer_offer.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(!rotate));
        assert_eq!(handler.total_reviews(), 1);
        assert_eq!(error_of(&error_results(&session), &proposed.id).is_some(), rotate);
    }
    Ok(())
}

#[tokio::test]
async fn explorer_approval_does_not_reset_or_double_charge_the_child_read_budget() -> TestResult {
    let calls = Arc::new(AtomicUsize::new(0));
    let first = proposal();
    let second = proposal();
    let handler = Arc::new(CountingApproval::new(vec![(
        first.id.clone(), ApprovalDecision::AskUser(harw_types::ItemId::new()),
    )]));
    let registry = ExtensionRegistryBuilder::default()
        .tool_provider(StubParallelProvider::instant(&[PROJECTS], calls.clone()))
        .approval_handler(handler.clone()).build();
    let (events, _) = mpsc::unbounded_channel();
    let mut session = AgentSession::new(AgentRole::Assistant, Some(SessionId::new()), registry, events)
        .with_spawn_context(test_spawn_context()?)
        .with_guard_policy(Some(crate::guard::GuardPolicy {
            orchestrator_read_limit: 1,
            ..Default::default()
        }))
        .with_tool_permission_check(|_, _| Gate::CheckAtDispatch)
        .with_explorer_check(projects);
    let model = ScriptedModel::new(vec![
        response_with(vec![first]),
        response_with(vec![second.clone()]),
        crate::model::ModelResponse::text("done"),
    ]);
    let store = crate::state_store::InMemoryStateStore::new();
    let outcome = run_turn(&mut session, &model, &store, TurnInput::user("projects"))
        .await.map_err(ctx("park first read"))?;
    assert!(matches!(outcome, TurnOutcome::AwaitingApproval { .. }));
    let actor = ApprovalActor::Operator { id: "test-operator".to_owned() };
    resume_after_approval(&mut session, &model, &store, actor, ApprovalResolution::Approve)
        .await.map_err(ctx("resume budgeted read"))?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(handler.reviews_for(&second.id), 0);
    assert!(error_of(&error_results(&session), &second.id)
        .is_some_and(|s| s.contains("Lesebudget erschöpft")));
    Ok(())
}

#[test]
fn required_explorer_needs_the_linked_parser_before_model_dispatch() -> TestResult {
    let ir = crate::session::tests::agent_ir("worker", r#"
[tools]
admitted = ["explore.projects"]
[selection]
requires = ["explore.projects"]
"#)?;
    let session = make_session(StubToolProvider::with_names(&[PROJECTS]),
        SessionActivation::new(ToolProfile::Full))
        .with_executable_agent_ir(&ir)
        .with_spawn_context(test_spawn_context()?)
        .with_tool_permission_check(|_, _| Gate::CheckAtDispatch);
    assert!(capabilities::registered_tool_revision(&session).is_err());
    let session = session.with_explorer_check(projects);
    assert!(capabilities::registered_tool_revision(&session).is_ok());
    let session = session.with_explorer_check(|_, _| None);
    assert!(discovery::prepare_model_catalog(&session).is_err());
    Ok(())
}

#[tokio::test]
async fn exploration_requires_the_exact_visible_persisted_pair_and_visit() -> TestResult {
    use crate::history::ConversationHistory;
    let mut session = make_session(StubToolProvider::with_names(&[PROJECTS]),
        SessionActivation::new(ToolProfile::Full))
        .with_spawn_context(test_spawn_context()?)
        .with_tool_permission_check(|_, _| Gate::CheckAtDispatch)
        .with_explorer_check(projects);
    session.try_start_turn().map_err(ctx("start Explorer turn"))?;
    session.history_mut().push_user_text("projects");
    let mut request = workflow_request(&session).await?;
    let revision = capabilities::registered_tool_revision(&session)?;
    let offer = explorer_preflight::Offer::capture(&session, &request, Some(revision))
        .ok_or(TestError::Missing("Explorer offer"))?;
    let call = proposal();
    let value = harw_tools::exploration::seal(PROJECTS, serde_json::json!({
        "projects": [], "total": 0, "summary": "none", "truncated": false,
    })).ok_or(TestError::Missing("observation"))?;
    let result = ToolCallResult::success(value);
    let observed = discovery::result_revision(PROJECTS, &result);
    session.history_mut().push_tool_call(call.id.clone(), PROJECTS, call.arguments.clone());
    session.history_mut().push_tool_result(call.id.clone(), result, 0);
    request.history = session.history().clone();
    assert!(discovery::explorer_predecessor(&session, &request)?.is_none());
    discovery::record_exploration(&mut session, &call, Some(harw_types::ContentDigest::of(b"edited")), None, Some(&offer));
    assert!(session.explorer_result.is_none());
    discovery::record_exploration(&mut session, &call, observed, None, Some(&offer));
    let prior = discovery::explorer_predecessor(&session, &request)?
        .ok_or(TestError::Missing("visible predecessor"))?;
    assert!(prior.current(&session));
    request.history = ConversationHistory::new();
    assert!(discovery::explorer_predecessor(&session, &request)?.is_none());
    let mut items = session.history().items().to_vec();
    for item in &mut items {
        if let harw_protocol::items::TurnItem::ToolCall(c) = item {
            c.arguments = serde_json::json!({"changed": true});
        }
    }
    request.history = ConversationHistory::from_items(items);
    assert!(discovery::explorer_predecessor(&session, &request).is_err());
    request.history = session.history().clone();
    session.set_progressive_tool_metadata(true);
    assert!(!prior.current(&session));
    assert!(discovery::explorer_predecessor(&session, &request).is_err());
    Ok(())
}

#[test]
fn discovery_exposes_the_linked_read_protocol_without_a_grant() -> TestResult {
    use harw_tools::discovery::{TOOL_DISCOVER_NAME, ToolDiscoveryResponse, Observation};
    use harw_tools::spec::TOOL_DESCRIBE_NAME;
    let provider = StubToolProvider::with_names(&[TOOL_DISCOVER_NAME, TOOL_DESCRIBE_NAME, PROJECTS]);
    let mut session = make_session(provider, SessionActivation::new(ToolProfile::Full))
        .with_spawn_context(test_spawn_context()?)
        .with_tool_permission_check(|_, _| Gate::CheckAtDispatch)
        .with_explorer_check(projects);
    session.set_progressive_tool_metadata(true);
    let context = ToolExecutionContext::new(session.id().clone(), TurnId::new(), test_sandbox()?);
    let query = discovery_call(serde_json::json!({"query":"explore."}));
    let (context, _) = prepare_tool_discovery(&session, context, &query);
    let Some(ToolDiscoveryResponse::Page(page)) = context.tool_discovery() else {
        return Err(TestError::Missing("Explorer discovery"));
    };
    let [entry] = page.capabilities.as_slice() else {
        return Err(TestError::Missing("one route"));
    };
    let demand = entry.exploration.ok_or(TestError::Missing("read protocol"))?;
    assert_eq!(demand.schema, "harw.explorer.read/v1");
    assert_eq!(demand.observation, Some(harw_tools::exploration::SCHEMA));
    assert_eq!(entry.outcome, Observation::InventoryOnly);
    assert_eq!(entry.invocation, Gate::CheckAtDispatch);
    Ok(())
}
