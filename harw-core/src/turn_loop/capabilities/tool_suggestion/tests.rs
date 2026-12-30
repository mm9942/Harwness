use super::*;
use crate::{activation::{SessionActivation, ToolProfile}, session::SpawnContext,
    test_support::{TestError, TestResult}, turn_loop::{TurnControl, TurnLimits}};
use harw_authority::{Permission, PermissionSet, SandboxSpec, WorkspaceRegistry, WorkspaceRegistration};
use harw_extension_api::{ExtensionRegistryBuilder, ToolProvider};
use harw_tools::{FunctionToolSpec, JsonSchema, ToolCall, ToolExecutionContext, ToolExecutor,
    ToolExecutorFuture, ToolOutput, ToolName};
use harw_types::{AgentRole, TenantId, WorkspaceId};
use std::sync::Arc;

struct Provider(Vec<ToolSpec>);
struct Executor;
impl ToolExecutor for Executor {
    fn execute<'a>(&'a self, _: &'a ToolExecutionContext, _: &'a ToolCall) -> ToolExecutorFuture<'a> {
        Box::pin(async { Ok(ToolOutput::Text { content: "fixture".into() }) })
    }
}
impl ToolProvider for Provider {
    fn tools(&self) -> Vec<ToolSpec> { self.0.clone() }
    fn executor(&self, name: &ToolName) -> Option<Arc<dyn ToolExecutor>> {
        (self.0.iter().any(|s| s.name() == name.as_str()) && name.as_str() != "metadata.only")
            .then(|| Arc::new(Executor) as Arc<dyn ToolExecutor>)
    }
}

fn fixture_idle() -> TestResult<AgentSession> {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = path.parent().ok_or(TestError::Missing("workspace root"))?;
    let tenant = TenantId::from_str("test-tenant");
    let workspace = WorkspaceId::from_str("tool-suggestion-fixture");
    let registry = WorkspaceRegistry::build(root, [WorkspaceRegistration {
        tenant: tenant.clone(), workspace: workspace.clone(), root: "harw-core".into(),
    }]).map_err(|e| TestError::Unexpected(e.to_string()))?;
    let resolved = registry.resolve(&tenant, &workspace)
        .map_err(|e| TestError::Unexpected(e.to_string()))?;
    let sandbox = SandboxSpec::from_resolved(resolved,
        PermissionSet::from_policy([Permission::ReadWorkspace]));
    let ir = crate::session::tests::agent_ir("worker", r#"
[tools]
admitted = ["fs.read", "metadata.only", "fs.write", "tool.discover", "tool.describe"]
forbidden = ["host.sudo_exec"]
"#)?;
    let names = ["fs.read", "metadata.only", "host.sudo_exec", "fs.write", "tool.discover", "tool.describe"];
    let provider = Arc::new(Provider(names.iter().map(|name| ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(*name), description: format!("fixture {name}"),
        parameters: JsonSchema::default(), strict: false,
    })).collect()));
    let (tx, _) = tokio::sync::mpsc::unbounded_channel();
    let session = AgentSession::new(AgentRole::Assistant, None,
        ExtensionRegistryBuilder::default().tool_provider(provider).build(), tx)
        .with_activation(SessionActivation::new(ToolProfile::Full))
        .with_executable_agent_ir(&ir)
        .with_spawn_context(SpawnContext {
            sandbox, suggestions: None, capability_snapshot: None, approval_actor: None,
            organizational_role: harw_agent_dsl::roles::AgentRoleId::Worker,
            allowed_child_orchestrators: Vec::new(), trace: None, ceiling: None,
        })
        .with_tool_permission_check(|name, _| if name == "fs.write" {
            Gate::Excluded
        } else { Gate::CheckAtDispatch });
    Ok(session)
}

fn fixture() -> TestResult<AgentSession> {
    let mut session=fixture_idle()?;
    session.try_start_turn().map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    session.set_active_turn_control(TurnControl::new().with_limits(TurnLimits {
        max_tool_calls: 2, ..TurnLimits::unlimited()
    }).with_tool_call_budget(1, 0));
    Ok(session)
}

#[test]
fn suggestions_only_offer_live_bound_visible_tools_and_select_ordinal() -> TestResult {
    let session = fixture()?;
    let round = SuggestionRound::capture(&session)?.ok_or(TestError::Missing("suggestion round"))?;
    assert_eq!(round.offers().iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), vec!["fs.read", "tool.describe", "tool.discover"]);
    let candidate = round.resolve(&session, Choice::Select(0))?.ok_or(TestError::Missing("candidate"))?;
    assert_eq!(candidate.name(), "fs.read");
    assert!(round.resolve(&session, Choice::Select(3)).is_err());
    assert!(round.resolve(&session, Choice::Abstain)?.is_none());
    assert_eq!(session.active_turn_control().map(TurnControl::tool_calls), Some(0));
    Ok(())
}

#[test]
fn suggestion_is_invalid_when_permission_or_remaining_budget_changes() -> TestResult {
    let mut session = fixture()?;
    let round = SuggestionRound::capture(&session)?.ok_or(TestError::Missing("suggestion round"))?;
    session.install_tool_permission_check(|_, _| Gate::Excluded);
    assert!(round.resolve(&session, Choice::Select(0)).is_err());
    assert!(SuggestionRound::capture(&session)?.is_none());

    let session = fixture()?;
    let round = SuggestionRound::capture(&session)?.ok_or(TestError::Missing("suggestion round"))?;
    session.active_turn_control().ok_or(TestError::Missing("control"))?.record_tool_calls(1);
    assert!(round.resolve(&session, Choice::Select(0)).is_err());
    assert!(SuggestionRound::capture(&session)?.is_none());
    Ok(())
}

#[test]
fn suggestions_do_not_activate_deferred_or_unverified_catalogs() -> TestResult {
    let mut session = fixture()?;
    session.set_progressive_tool_metadata(true);
    let round = SuggestionRound::capture(&session)?.ok_or(TestError::Missing("resident catalog"))?;
    assert_eq!(round.offers().iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), vec!["tool.describe", "tool.discover"]);
    let session = fixture()?.with_tool_permission_check(|_, _| Gate::Unknown);
    assert!(SuggestionRound::capture(&session)?.is_none());
    Ok(())
}

#[test]
fn actual_request_and_live_source_are_required_for_nonblocking_suggestion() -> TestResult {
    use super::port::{OfferStatus,SuggestionPort};
    use std::time::{Duration,Instant};
    let mut session=fixture()?;
    session.history_mut().push_user_text("read the report");
    let (tools,_,_)=crate::turn_loop::discovery::prepare_model_catalog(&session)?;
    let (port,mut receiver)=SuggestionPort::new(session.id().clone(),
        ContentDigest::of(b"read the report"),"approved literal intent".to_owned(),
        Duration::from_secs(2),2).ok_or(TestError::Missing("port"))?;
    let token=session.active_turn_control().ok_or(TestError::Missing("control"))?.cancel_token().clone();
    let now=Instant::now();
    assert_eq!(port.try_offer_at(&session,&[],1,&token,now),OfferStatus::NotEligible);
    assert_eq!(port.try_offer_at(&session,&tools,1,&token,now),OfferStatus::Enqueued);
    let work=receiver.try_recv().map_err(|e|TestError::Unexpected(e.to_string()))?;
    assert_eq!(work.intent(),"approved literal intent");
    assert_eq!(work.round().offers()[0].name,"fs.read");
    assert_eq!(work.round().offers_digest()?,ContentDigest::of(&serde_json::to_vec(work.round().offers())?));
    assert_eq!(port.try_offer_at(&session,&tools,2,&token,now),OfferStatus::Busy);
    let finished=work.complete_at(Choice::Select(0),now).ok_or(TestError::Missing("finished"))?;
    assert_eq!(finished.resolve_at(&session,&tools,1,now)?.map(|c|c.name().to_owned()),Some("fs.read".to_owned()));
    session.history_mut().push_user_text("new instruction");
    assert!(finished.resolve_at(&session,&tools,1,now).is_err());
    Ok(())
}

#[test]
fn expired_offer_retains_reservation_until_real_owner_drops_ticket() -> TestResult {
    use super::port::{OfferStatus,SuggestionPort};
    use std::time::{Duration,Instant};
    let mut session=fixture()?;
    session.history_mut().push_user_text("read the report");
    let (tools,_,_)=crate::turn_loop::discovery::prepare_model_catalog(&session)?;
    let (port,mut receiver)=SuggestionPort::new(session.id().clone(),
        ContentDigest::of(b"read the report"),"approved intent".to_owned(),
        Duration::from_secs(1),2).ok_or(TestError::Missing("port"))?;
    let token=session.active_turn_control().ok_or(TestError::Missing("control"))?.cancel_token().clone();
    let now=Instant::now();
    let later=now.checked_add(Duration::from_secs(2)).ok_or(TestError::Missing("time"))?;
    assert_eq!(port.try_offer_at(&session,&tools,1,&token,now),OfferStatus::Enqueued);
    let work=receiver.try_recv().map_err(|e|TestError::Unexpected(e.to_string()))?;
    assert!(!work.live_at(later));
    assert_eq!(port.try_offer_at(&session,&tools,2,&token,later),OfferStatus::Busy);
    assert!(work.complete_at(Choice::Select(0),later).is_none());
    assert_eq!(port.try_offer_at(&session,&tools,2,&token,later),OfferStatus::Enqueued);
    drop(receiver.try_recv().map_err(|e|TestError::Unexpected(e.to_string()))?);
    assert_eq!(port.try_offer_at(&session,&tools,3,&token,later),OfferStatus::Budget);
    Ok(())
}

#[tokio::test]
async fn real_model_dispatch_enqueues_advice_without_waiting_for_worker() -> TestResult {
    use super::port::SuggestionPort;
    use crate::{state_store::InMemoryStateStore,testing::RecordingModelProvider,
        turn_loop::{run_turn,TurnInput,TurnOutcome}};
    use std::time::Duration;
    let mut session=fixture_idle()?;
    let (port,mut receiver)=SuggestionPort::new(session.id().clone(),
        ContentDigest::of(b"read the report"),"approved literal intent".to_owned(),
        Duration::from_secs(2),1).ok_or(TestError::Missing("port"))?;
    let control=TurnControl::new().with_tool_suggestion_port(Arc::new(port));
    let provider=RecordingModelProvider::with_response("foreground complete");
    let store=InMemoryStateStore::new();
    let result=run_turn(&mut session,&provider,&store,TurnInput::user("read the report").with_control(control)).await?;
    assert!(matches!(result,TurnOutcome::Completed));
    let work=receiver.try_recv().map_err(|e|TestError::Unexpected(e.to_string()))?;
    assert_eq!(work.intent(),"approved literal intent");
    let recorded=provider.recorded();
    let request=recorded.iter().find(|r|r.tools.iter().any(|t|t.name()=="fs.read"))
        .ok_or(TestError::Missing("foreground request"))?;
    assert!(!work.is_live());
    let abort = work.abort_probe();
    assert!(abort(), "the actual foreground turn completed");
    assert!(work.complete(Choice::Select(0)).is_none());
    assert!(session.current_turn().is_none());
    assert!(request.tools.iter().any(|t| t.name() == "fs.read"));
    Ok(())
}

#[test]
fn ticket_probe_stops_on_parent_cancel_deadline_and_retirement() -> TestResult {
    use super::port::{OfferStatus, SuggestionPort};
    use crate::cancel::{CancelToken, CancelReason};
    use std::time::{Duration, Instant};
    let mut session = fixture()?;
    session.history_mut().push_user_text("read the report");
    let (tools, _, _) = crate::turn_loop::discovery::prepare_model_catalog(&session)?;
    let parent = CancelToken::new();
    let token = parent.child();
    let make = || SuggestionPort::new(session.id().clone(),
        ContentDigest::of(b"read the report"), "approved intent".to_owned(),
        Duration::from_secs(60), 2).ok_or(TestError::Missing("port"));
    let (port, mut receiver) = make()?;
    let now = Instant::now();
    assert_eq!(port.try_offer_at(&session, &tools, 1, &token, now), OfferStatus::Enqueued);
    let work = receiver.try_recv().map_err(|e| TestError::Unexpected(e.to_string()))?;
    let probe = work.abort_probe();
    assert!(!probe());
    parent.cancel(CancelReason::User);
    assert!(probe());
    assert!(work.complete_at(Choice::Select(0), now).is_none());
    let (port, mut receiver) = make()?;
    let token = CancelToken::new();
    let past = now.checked_sub(Duration::from_secs(61)).ok_or(TestError::Missing("time"))?;
    assert_eq!(port.try_offer_at(&session, &tools, 1, &token, past), OfferStatus::Enqueued);
    let work = receiver.try_recv().map_err(|e| TestError::Unexpected(e.to_string()))?;
    assert!(work.abort_probe()());
    drop(work);
    assert_eq!(port.try_offer_at(&session, &tools, 2, &token, now), OfferStatus::Enqueued);
    let work = receiver.try_recv().map_err(|e| TestError::Unexpected(e.to_string()))?;
    let probe = work.abort_probe();
    assert!(!probe());
    port.retire();
    assert!(probe());
    assert!(work.complete_at(Choice::Select(0), now).is_none());
    assert_eq!(port.try_offer_at(&session, &tools, 3, &token, now), OfferStatus::Closed);
    Ok(())
}
