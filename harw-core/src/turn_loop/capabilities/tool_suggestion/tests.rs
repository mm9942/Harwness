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

fn fixture() -> TestResult<AgentSession> {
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
    let mut session = AgentSession::new(AgentRole::Assistant, None,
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
