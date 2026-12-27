use std::collections::BTreeMap;
use std::io::Write as _;

use harw_core::{
    AgentSession, ApprovalResolution, CoreError, CoreResult, ModelError, ModelFuture,
    ModelProvider, ModelRequest, ModelResponse, TurnInput, TurnOutcome, resume_after_approval,
    run_turn,
};
use harw_extension_api::ApprovalMode;
use harw_protocol::agent_tools::{
    AgentToolPort, BoundToolCall, RuntimeBinding, RuntimeInstanceId, ScopedTools, ToolScope, digest,
};
use harw_protocol::items::TurnItem;
use harw_protocol::session_wire::{HelloAck, HelloParams};
use harw_tool_remote::{ScopedToolClient, ScopedToolTarget};
use harw_types::{ContentDigest, ItemId, ModelId, NodeId, ProviderId, ReviewDecision};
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

/// Asks for the same remote file until two calls have a result.
struct RepeatingReader {
    tool: ToolName,
}

impl ModelProvider for RepeatingReader {
    fn respond(&self, request: ModelRequest) -> ModelFuture<'_> {
        let results = request
            .history
            .items()
            .iter()
            .filter(|item| matches!(item, TurnItem::ToolResult(_)))
            .count();
        let response = if harw_core::is_compaction_call() || results >= 2 {
            ModelResponse::text("done")
        } else {
            ModelResponse {
                tool_calls: vec![ToolCall {
                    id: ToolCallId::new(),
                    name: self.tool.clone(),
                    arguments: json!({"path": "notes.md"}),
                }],
                ..ModelResponse::default()
            }
        };
        Box::pin(async move { Ok(response) })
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
    /// The served remote folder; `None` answers `Revoked`.
    export: Option<PathBuf>,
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
            match &self.export {
                Some(export) => serve_read(export, params.call),
                None => Err(PortError::Revoked),
            }
        })
    }

    fn cancel_bound_tool(&self, _: ToolCancelParams) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// Name of the journal the fixture keeps inside the remote folder.
const SERVED: &str = "served.log";

/// Reads one file of the remote folder and notes the read in the folder.
fn serve_read(export: &Path, call: ToolCallParams) -> Result<ToolCallResultFrame, PortError> {
    let failed = |error: std::io::Error| PortError::Protocol(error.to_string());
    let path = call.arguments["path"]
        .as_str()
        .ok_or_else(|| PortError::Protocol("fixture path is missing".into()))?;
    let content = std::fs::read_to_string(export.join(path)).map_err(failed)?;
    let mut journal = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(export.join(SERVED))
        .map_err(failed)?;
    writeln!(journal, "{path}").map_err(failed)?;
    Ok(ToolCallResultFrame {
        call_id: call.call_id,
        result: ToolCallResult::success(json!(content)),
        placement: ToolPlacement::Gateway {
            node: Some("gw-test".into()),
        },
        duration_ms: 1,
        trust: ResultTrust::Untrusted,
    })
}

/// Every file of the remote folder with its bytes.
fn folder(root: &Path) -> TestResult<BTreeMap<PathBuf, Vec<u8>>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        files.insert(
            PathBuf::from(entry.file_name()),
            std::fs::read(entry.path())?,
        );
    }
    Ok(files)
}

async fn scoped(
    calls: Arc<AtomicUsize>,
    session: SessionId,
) -> TestResult<(RemoteToolProvider, Arc<ScopedGateway>)> {
    scoped_export(calls, session, None).await
}

async fn scoped_export(
    calls: Arc<AtomicUsize>,
    session: SessionId,
    export: Option<PathBuf>,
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
        export,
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

/// The call and request ids of the question a turn paused on.
fn question(outcome: TurnOutcome) -> TestResult<(ToolCallId, ItemId)> {
    match outcome {
        TurnOutcome::AwaitingApproval { call_id, request } => Ok((call_id, request)),
        other => Err(TestError::Unexpected(format!("{other:?}"))),
    }
}

/// The call that waits for the user.
fn pending_call(session: &AgentSession) -> TestResult<ToolCall> {
    session
        .pending_approval()
        .map(|pending| pending.call.clone())
        .ok_or(TestError::Missing("a pending approval"))
}

fn tool_results(session: &AgentSession) -> Vec<ToolCallResult> {
    session
        .history()
        .items()
        .iter()
        .filter_map(|item| match item {
            TurnItem::ToolResult(result) => Some(result.result.clone()),
            _ => None,
        })
        .collect()
}

/// Answers as the user of the root session.
async fn answer(
    session: &mut AgentSession,
    model: &dyn ModelProvider,
    store: &dyn StateStore,
    decision: ReviewDecision,
) -> TestResult<CoreResult<TurnOutcome>> {
    let actor = session
        .spawn_context()
        .and_then(|context| context.approval_actor.clone())
        .ok_or(TestError::Missing("the root has an approval actor"))?;
    let resolution = ApprovalResolution::from(decision);
    Ok(Box::pin(resume_after_approval(
        session, model, store, actor, resolution,
    ))
    .await)
}

#[tokio::test(start_paused = true)]
async fn remote_read_allowed_once_is_refused_the_second_time_and_never_served_again() -> TestResult
{
    let fixture = configured_fixture()?;
    let remote = tempfile::tempdir()?;
    let notes = remote.path().join("notes.md");
    std::fs::write(&notes, "first remote text")?;
    let calls = Arc::new(AtomicUsize::new(0));
    let (provider, _) = scoped_export(
        calls.clone(),
        SessionId::new(),
        Some(remote.path().to_path_buf()),
    )
    .await?;
    let remote_name = ToolName::new(
        *provider
            .tool_names()
            .first()
            .ok_or(TestError::Missing("scoped read name"))?,
    );
    let model = Arc::new(RepeatingReader {
        tool: remote_name.clone(),
    });
    let store: Arc<dyn StateStore> = Arc::new(InMemoryStateStore::new());
    let mut spec = spec_for(&fixture);
    // Every call is the user's decision; no automatic classifier answers.
    spec.approval_override = Some(ApprovalMode::AlwaysAsk);
    let (events, _event_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEventAlias>();
    let (turn_events, _turn_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEventAlias>();
    let assembly = RuntimeAssembly::builder(spec)
        .model(ModelSource::Override(model.clone()))
        .stores(RuntimeStores {
            state_store: store.clone(),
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

    let outcome = Box::pin(run_turn(
        &mut session,
        model.as_ref(),
        store.as_ref(),
        TurnInput::user("Read the remote notes."),
    ))
    .await
    .map_err(ctx("the turn up to the first question"))?;
    let (first_call, first_request) = question(outcome)?;
    let first = pending_call(&session)?;
    assert_eq!(first.name, remote_name);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "served before any consent");
    assert_eq!(
        folder(remote.path())?,
        BTreeMap::from([(PathBuf::from("notes.md"), b"first remote text".to_vec())]),
        "the remote folder changed before any consent"
    );

    // The consent covers one call: the identical repeat asks again.
    let outcome = answer(
        &mut session,
        model.as_ref(),
        store.as_ref(),
        ReviewDecision::ApprovedOnce,
    )
    .await?
    .map_err(ctx("the turn up to the second question"))?;
    let (second_call, second_request) = question(outcome)?;
    assert_ne!(second_call, first_call);
    assert_ne!(second_request, first_request);
    let second = pending_call(&session)?;
    assert_eq!(second.name, first.name);
    assert_eq!(second.arguments, first.arguments);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one consent, one call");
    assert_eq!(
        std::fs::read_to_string(remote.path().join(SERVED))?,
        "notes.md\n",
        "one consent, one served read"
    );
    let results = tool_results(&session);
    assert!(
        matches!(
            results.as_slice(),
            [ToolCallResult::Success { value }] if value.to_string().contains("first remote text")
        ),
        "{results:?}"
    );

    // From here on a served repeat would show in the journal and the history.
    std::fs::write(&notes, "second remote text")?;
    let before = folder(remote.path())?;
    let outcome = answer(
        &mut session,
        model.as_ref(),
        store.as_ref(),
        ReviewDecision::Rejected,
    )
    .await?
    .map_err(ctx("the turn after the refusal"))?;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    let results = tool_results(&session);
    assert!(
        matches!(
            results.as_slice(),
            [ToolCallResult::Success { value }, ToolCallResult::Error { message }]
                if !value.to_string().contains("second remote text")
                    && message.contains("denied by user")
                    && !message.contains("second remote text")
        ),
        "{results:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the refused call was sent");
    assert_eq!(
        folder(remote.path())?,
        before,
        "the refused call reached the remote folder"
    );

    // A late duplicate of the first consent finds nothing to approve.
    let late = answer(
        &mut session,
        model.as_ref(),
        store.as_ref(),
        ReviewDecision::ApprovedOnce,
    )
    .await?;
    assert!(matches!(late, Err(CoreError::NotIdle { .. })), "{late:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "a late consent was used");
    assert_eq!(
        folder(remote.path())?,
        before,
        "a late consent reached the remote folder"
    );
    Ok(())
}
