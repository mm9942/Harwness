use harw_core::{ModelError, ModelFuture, ModelProvider, ModelRequest};
use harw_protocol::agent_tools::{
    AgentToolPort, BoundToolCall, RuntimeBinding, RuntimeInstanceId, ScopedTools, ToolScope, digest,
};
use harw_protocol::session_wire::{HelloAck, HelloParams};
use harw_tool_remote::{ScopedToolClient, ScopedToolTarget};
use harw_types::{ContentDigest, ModelId, NodeId, ProviderId};
use serde_json::json;

use super::*;

struct Model;

impl ModelProvider for Model {
    fn respond(&self, _: ModelRequest) -> ModelFuture<'_> {
        Box::pin(async { Err(ModelError::EmptyResponse) })
    }

    fn pinned_model_id(&self) -> Option<String> {
        Some("fixture-model".into())
    }
    fn pinned_provider_id(&self) -> Option<String> {
        Some("fixture-provider".into())
    }
}

// These fake-wire cases exercise routing, catalog transitions and assembly.
// Tokio's paused clock keeps synchronous fixture setup time out of the
// three-second source confirmation window. The proxy tests exercise its expiry.
struct ScopedGateway {
    tools: ScopedTools,
    calls: Arc<AtomicUsize>,
    live_checks: AtomicUsize,
}

impl AgentToolPort for ScopedGateway {
    fn require_current(&self) -> Result<(), PortError> {
        self.live_checks
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                remaining.checked_sub(1)
            })
            .map(|_| ())
            .map_err(|_| PortError::Revoked)
    }

    fn hello_agent_tools(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
        Box::pin(async { Err(PortError::Protocol("fixture already negotiated".into())) })
    }

    fn list_scoped_tools(&self) -> PortFuture<'_, ScopedTools> {
        Box::pin(async { Ok(self.tools.clone()) })
    }

    fn call_bound_tool(&self, params: BoundToolCall) -> PortFuture<'_, ToolCallResultFrame> {
        Box::pin(async move {
            if params.call.tool_name != "fs.read"
                || !params.matches(&self.tools.scope).unwrap_or(false)
            {
                return Err(PortError::Denied("wrong source".into()));
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(PortError::Revoked)
        })
    }

    fn cancel_bound_tool(&self, _: ToolCancelParams) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

async fn scoped(
    calls: Arc<AtomicUsize>,
    session: SessionId,
) -> TestResult<(RemoteToolProvider, Arc<ScopedGateway>)> {
    let source_key = ContentDigest::of(b"selected gateway key");
    let scope = ScopedToolTarget {
        node: NodeId::from_str("gw-test"),
        node_key: *source_key.as_bytes(),
        caller: NodeId::from_str("a1"),
        caller_key: ContentDigest::of(b"agent key"),
        runtime: RuntimeBinding::StandaloneSession {
            instance: RuntimeInstanceId::new(),
        },
        tenant: TenantId::from_str("tenant"),
        session,
        workspace: WorkspaceId::from_str("export"),
        host_epoch: 7,
        publication: None,
    };
    let mut read = descriptor("fs.read");
    read.approval = ToolApproval::Never;
    read.input_schema = json!({"type":"object", "properties": {"path": {"type":"string"}}, "required":["path"], "additionalProperties":false});
    let tools = vec![read];
    let descriptors = digest(&tools).map_err(ctx("catalog digest"))?;
    let gateway = Arc::new(ScopedGateway {
        calls,
        live_checks: AtomicUsize::new(usize::MAX),
        tools: ScopedTools {
            scope: ToolScope {
                node: scope.node.clone(),
                node_key: source_key,
                caller: scope.caller.clone(),
                caller_key: scope.caller_key,
                agent: "agent:a1".into(),
                runtime: scope.runtime.clone(),
                tenant: scope.tenant.clone(),
                session: scope.session.clone(),
                workspace: scope.workspace.clone(),
                host_epoch: scope.host_epoch,
                connection: 10,
                publication: None,
                policy: ContentDigest::of(b"policy"),
                grant_revision: 3,
                descriptors,
            },
            tools,
        },
    });
    let scoped = ScopedToolClient::connect(gateway.clone(), &scope)
        .await
        .map_err(ctx("authenticated scoped catalog"))?;
    let provider = RemoteToolProvider::from_scoped_client(Arc::new(scoped), "test")
        .map_err(ctx("scoped provider"))?;
    Ok((provider, gateway))
}

fn configured_fixture() -> TestResult<Fixture> {
    let fixture = fixture()?;
    let profile = fixture.home.join("profiles/default");
    std::fs::create_dir_all(profile.join("providers"))
        .map_err(ctx("provider fixture directory"))?;
    std::fs::create_dir_all(profile.join("models")).map_err(ctx("model fixture directory"))?;
    std::fs::write(
        profile.join("providers/fixture-provider.toml"),
        br#"
name = "fixture-provider"
api = "openai-chat"
base_url = "http://127.0.0.1:19999/v1"
enabled = true
"#,
    )
    .map_err(ctx("provider fixture config"))?;
    std::fs::write(
        profile.join("models/fixture-model.toml"),
        br#"
id = "fixture-model"
provider = "fixture-provider"
context_window = 32768
[capabilities]
tool_calling = true
"#,
    )
    .map_err(ctx("model fixture config"))?;
    Ok(fixture)
}

#[tokio::test(start_paused = true)]
async fn mixed_registry_keeps_local_read_and_never_falls_back_after_revocation() -> TestResult {
    let fixture = configured_fixture()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let (provider, _) = scoped(calls.clone(), SessionId::new()).await?;
    let remote_name = provider
        .tool_names()
        .first()
        .ok_or(TestError::Missing("scoped read name"))?
        .to_string();
    let remote_name = ToolName::new(remote_name);
    let (events, _) = tokio::sync::mpsc::unbounded_channel::<SessionEventAlias>();
    let (turn_events, _) = tokio::sync::mpsc::unbounded_channel::<TurnEventAlias>();
    let assembly = RuntimeAssembly::builder(spec_for(&fixture))
        .model(ModelSource::Override(Arc::new(Model)))
        .stores(RuntimeStores {
            state_store: Arc::new(InMemoryStateStore::new()),
            job_store: None,
            approval_store: None,
        })
        .session_events(events.clone())
        .mixed_remote_tools(provider)
        .build()
        .map_err(TestError::Runtime)?;
    let mut session = assembly
        .new_root_session(
            assembly.root_session_id().clone(),
            events,
            turn_events,
            None,
        )
        .map_err(ctx("mixed root session"))?
        .session;
    let specs =
        harw_core::turn_loop::collect_tools(&session).map_err(ctx("admitted mixed tools"))?;
    assert!(specs.iter().any(|tool| tool.name() == "fs.read"));
    assert!(specs.iter().any(|tool| tool.name() == remote_name.as_str()));
    session.set_active_model(Some(ModelId::from("unsupported")));
    assert!(harw_core::turn_loop::find_executor(&session, &remote_name).is_none());
    assert!(harw_core::turn_loop::find_executor(&session, &ToolName::new("fs.read")).is_some());
    session.set_active_model(None);
    session.set_active_provider(Some(ProviderId::from("wrong-provider")));
    assert!(harw_core::turn_loop::find_executor(&session, &remote_name).is_none());
    session.set_active_provider(None);
    let selected = harw_core::turn_loop::find_executor(&session, &remote_name)
        .ok_or(TestError::Missing("scoped executor"))?;
    let call = ToolCall {
        id: ToolCallId::new(),
        name: remote_name.clone(),
        arguments: json!({"path":"Cargo.toml"}),
    };
    let placed = selected
        .execute_placed(&execution_context(&fixture)?, &call)
        .await;
    assert!(matches!(placed.output, Ok(ToolOutput::Error { .. })));
    assert!(placed.placement.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let after =
        harw_core::turn_loop::collect_tools(&session).map_err(ctx("retired mixed tools"))?;
    assert!(after.iter().any(|tool| tool.name() == "fs.read"));
    assert!(!after.iter().any(|tool| tool.name() == remote_name.as_str()));
    assert!(harw_core::turn_loop::find_executor(&session, &remote_name).is_none());
    Ok(())
}

async fn assert_retired_catalog_snapshot_is_hidden(live_checks: usize) -> TestResult {
    let fixture = configured_fixture()?;
    let (provider, gateway) = scoped(Arc::new(AtomicUsize::new(0)), SessionId::new()).await?;
    let remote_name = ToolName::new(
        *provider
            .tool_names()
            .first()
            .ok_or(TestError::Missing("scoped read name"))?,
    );
    let (events, _) = tokio::sync::mpsc::unbounded_channel::<SessionEventAlias>();
    let (turn_events, _) = tokio::sync::mpsc::unbounded_channel::<TurnEventAlias>();
    let assembly = RuntimeAssembly::builder(spec_for(&fixture))
        .model(ModelSource::Override(Arc::new(Model)))
        .stores(RuntimeStores {
            state_store: Arc::new(InMemoryStateStore::new()),
            job_store: None,
            approval_store: None,
        })
        .session_events(events.clone())
        .mixed_remote_tools(provider)
        .build()
        .map_err(TestError::Runtime)?;
    let mut session = assembly
        .new_root_session(
            assembly.root_session_id().clone(),
            events,
            turn_events,
            None,
        )
        .map_err(ctx("mixed root session"))?
        .session;

    session.set_compact_tool_schemas(true);
    let unchanged =
        harw_core::turn_loop::collect_tools(&session).map_err(ctx("admitted mixed tools"))?;
    assert!(
        unchanged
            .iter()
            .any(|tool| tool.name() == remote_name.as_str())
    );

    // The pinned channel changes state between synchronous reads in this
    // collection. No timer, scheduler, or extra model turn is involved.
    gateway.live_checks.store(live_checks, Ordering::Release);
    let collected = harw_core::turn_loop::collect_tools(&session)
        .map_err(ctx("collect tools racing source retirement"))?;
    assert!(collected.iter().any(|tool| tool.name() == "fs.read"));
    assert!(
        !collected
            .iter()
            .any(|tool| tool.name() == remote_name.as_str()),
        "a descriptor copied from the retired source reached the model"
    );
    assert!(harw_core::turn_loop::find_executor(&session, &remote_name).is_none());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn source_retirement_after_catalog_snapshot_hides_the_scoped_tool() -> TestResult {
    assert_retired_catalog_snapshot_is_hidden(1).await
}

#[tokio::test(start_paused = true)]
async fn source_retirement_during_projection_hides_the_scoped_tool() -> TestResult {
    assert_retired_catalog_snapshot_is_hidden(2).await
}

#[tokio::test(start_paused = true)]
async fn duplicate_source_scoped_alias_fails_assembly() -> TestResult {
    let fixture = configured_fixture()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let session = SessionId::new();
    let (first, _) = scoped(calls.clone(), session.clone()).await?;
    let (second, _) = scoped(calls, session).await?;
    let (events, _) = tokio::sync::mpsc::unbounded_channel::<SessionEventAlias>();
    let result = RuntimeAssembly::builder(spec_for(&fixture))
        .model(ModelSource::Override(Arc::new(Model)))
        .stores(RuntimeStores {
            state_store: Arc::new(InMemoryStateStore::new()),
            job_store: None,
            approval_store: None,
        })
        .session_events(events)
        .mixed_remote_tools(first)
        .mixed_remote_tools(second)
        .build();
    assert!(
        matches!(result, Err(harw_runtime::error::RuntimeError::Config { detail }) if detail.contains("ambiguous remote tool alias"))
    );
    Ok(())
}
