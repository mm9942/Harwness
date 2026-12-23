use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use harw_tools::{ToolCall, ToolOutput, ToolsError};

use harw_extension_api::ToolProvider;
use harw_protocol::agent_tools::RuntimeInstanceId;
use harw_protocol::session_wire::{HelloAck, HelloParams, ToolDescriptor};
use harw_protocol::{ToolApproval, ToolCallResult};
use harw_tools::{ToolName, model_schema::authored_model_spec};
use harw_types::{ToolCallId, TurnId};
use serde_json::json;

use super::*;
use crate::RemoteToolProvider;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Gateway {
    calls: AtomicUsize,
    catalog: ScopedTools,
    trust: ResultTrust,
    calls_seen: Mutex<HashSet<ToolCallId>>,
    cancels: Mutex<Vec<ToolCallId>>,
    cancel_observed: tokio::sync::Notify,
    cancel_gate: Option<CancelGate>,
    closed: AtomicBool,
    newer_grant: AtomicBool,
    stalled: AtomicBool,
    drops_call: AtomicBool,
}

#[derive(Default)]
struct CancelGate {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Gateway {
    fn new(catalog: ScopedTools, trust: ResultTrust) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            catalog,
            trust,
            calls_seen: Mutex::default(),
            cancels: Mutex::default(),
            cancel_observed: tokio::sync::Notify::new(),
            cancel_gate: None,
            closed: AtomicBool::new(false),
            newer_grant: AtomicBool::new(false),
            stalled: AtomicBool::new(false),
            drops_call: AtomicBool::new(false),
        }
    }
}

impl AgentToolPort for Gateway {
    fn require_current(&self) -> Result<(), PortError> {
        (!self.closed.load(Ordering::Acquire))
            .then_some(())
            .ok_or(PortError::Revoked)
    }

    fn hello_agent_tools(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
        Box::pin(async { Err(PortError::Protocol("fixture already negotiated".into())) })
    }

    fn list_scoped_tools(&self) -> PortFuture<'_, ScopedTools> {
        Box::pin(async {
            let mut catalog = self.catalog.clone();
            if self.newer_grant.load(Ordering::Acquire) {
                catalog.scope.grant_revision += 1;
            }
            Ok(catalog)
        })
    }

    fn call_bound_tool(&self, params: BoundToolCall) -> PortFuture<'_, ToolCallResultFrame> {
        Box::pin(async move {
            if !params
                .matches(&self.catalog.scope)
                .map_err(invalid_catalog)?
                || params.call.tool_name != "fs.read"
            {
                return Err(PortError::Denied("wrong source or descriptor".into()));
            }
            let unique = self
                .calls_seen
                .lock()
                .map_err(|_| PortError::Protocol("fixture calls poisoned".into()))?
                .insert(params.call.call_id.clone());
            if !unique {
                return Err(PortError::Denied("replayed wire call ID".into()));
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.drops_call.load(Ordering::Acquire) {
                self.closed.store(true, Ordering::Release);
                return Err(PortError::Transport("fixture channel ended".into()));
            }
            if self.stalled.load(Ordering::Acquire) {
                std::future::pending::<()>().await;
            }
            Ok(ToolCallResultFrame {
                call_id: params.call.call_id,
                result: ToolCallResult::success(json!("selected")),
                placement: expected_placement(&self.catalog.scope),
                duration_ms: 3,
                trust: self.trust,
            })
        })
    }

    fn cancel_bound_tool(&self, params: ToolCancelParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            if let Some(gate) = &self.cancel_gate {
                gate.started.notify_one();
                gate.release.notified().await;
            }
            self.cancels
                .lock()
                .map_err(|_| PortError::Protocol("fixture cancels poisoned".into()))?
                .push(params.call_id);
            self.cancel_observed.notify_one();
            Ok(())
        })
    }
}

fn catalog() -> Result<(ScopedToolTarget, ScopedTools), Box<dyn std::error::Error>> {
    let target = ScopedToolTarget {
        node: NodeId::try_from_str("destination")?,
        node_key: *ContentDigest::of(b"destination key").as_bytes(),
        caller: NodeId::try_from_str("caller")?,
        caller_key: ContentDigest::of(b"caller key"),
        runtime: RuntimeBinding::StandaloneSession {
            instance: RuntimeInstanceId::new(),
        },
        tenant: TenantId::try_from_str("tenant")?,
        session: SessionId::new(),
        workspace: WorkspaceId::try_from_str("docs")?,
        host_epoch: 7,
        publication: None,
    };
    let tools = vec![ToolDescriptor {
        name: "fs.read".into(),
        description: "Read the selected exported file.".into(),
        input_schema: json!({"type":"object", "properties": {"path": {"type":"string"}}, "required":["path"], "additionalProperties":false}),
        approval: ToolApproval::Never,
        placement: ToolPlacement::Gateway {
            node: Some("destination".into()),
        },
        parallel_safe: true,
    }];
    let scope = ToolScope {
        node: target.node.clone(),
        node_key: ContentDigest::of(b"destination key"),
        caller: target.caller.clone(),
        caller_key: target.caller_key,
        runtime: target.runtime.clone(),
        agent: "agent:caller".into(),
        tenant: target.tenant.clone(),
        session: target.session.clone(),
        workspace: target.workspace.clone(),
        host_epoch: target.host_epoch,
        connection: 10,
        publication: None,
        policy: ContentDigest::of(b"local policy"),
        grant_revision: 3,
        descriptors: digest(&tools)?,
    };
    Ok((target, ScopedTools { scope, tools }))
}

#[tokio::test]
async fn selects_scoped_alias_and_exact_schema() -> TestResult {
    let (target, catalog) = catalog()?;
    let wire = Arc::new(Gateway::new(catalog, ResultTrust::Untrusted));
    let scoped = Arc::new(ScopedToolClient::connect(wire.clone(), &target).await?);
    let provider = RemoteToolProvider::from_scoped_client(scoped.clone(), "home2")?;
    let names = provider.tool_names();
    assert_eq!(names.len(), 1);
    let name = names.first().ok_or("source-qualified name missing")?;
    assert!(name.starts_with("remote_home2_") && name.ends_with("_fs_read"));
    let name = ToolName::new(*name);
    assert_eq!(provider.activation_name(&name), Some("fs.read"));
    let specs = provider.tools();
    let full = specs.first().ok_or("remote descriptor missing")?;
    let projected = provider
        .model_tool_spec(&name)
        .ok_or("model projection missing")?;
    assert!(authored_model_spec(full, projected).is_ok());
    assert!(provider.executor(&ToolName::new("fs.read")).is_none());
    assert!(
        provider
            .executor(&ToolName::new("remote_different_fs_read"))
            .is_none()
    );
    let same_alias = RemoteToolProvider::from_scoped_client(scoped.clone(), "home2")?;
    assert_eq!(same_alias.tool_names(), provider.tool_names());
    assert!(RemoteToolProvider::from_scoped_client(scoped.clone(), "Home_2").is_err());
    let call = ToolCallParams {
        session_id: target.session.clone(),
        turn_id: TurnId::new(),
        call_id: ToolCallId::new(),
        tool_name: "fs.read".into(),
        arguments: json!({"path":"README"}),
        parent_call_id: None,
    };
    let good = scoped.call_tool(call.clone()).await?;
    assert_eq!(good.trust, ResultTrust::Untrusted);
    assert_eq!(wire.calls.load(Ordering::SeqCst), 1);
    let mut forged = call;
    forged.tool_name = "fs.write".into();
    assert!(scoped.call_tool(forged).await.is_err());
    assert_eq!(wire.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn refuses_foreign_scope_forged_catalogs_and_elevated_provenance() -> TestResult {
    let (target, catalog) = catalog()?;
    for variant in [
        "tenant",
        "workspace",
        "session",
        "key",
        "runtime",
        "descriptor",
        "placement",
        "collision",
    ] {
        let mut changed = catalog.clone();
        match variant {
            "tenant" => changed.scope.tenant = TenantId::try_from_str("tenant-b")?,
            "workspace" => changed.scope.workspace = WorkspaceId::try_from_str("other")?,
            "session" => changed.scope.session = SessionId::new(),
            "key" => changed.scope.caller_key = ContentDigest::of(b"foreign"),
            "runtime" => {
                changed.scope.runtime = RuntimeBinding::StandaloneSession {
                    instance: RuntimeInstanceId::new(),
                }
            }
            "descriptor" => changed.tools[0].description = "changed".into(),
            "placement" => {
                changed.tools[0].placement = ToolPlacement::Host;
                changed.scope.descriptors = digest(&changed.tools)?;
            }
            "collision" => {
                changed.tools.push(changed.tools[0].clone());
                changed.scope.descriptors = digest(&changed.tools)?;
            }
            _ => unreachable!(),
        }
        let wire = Arc::new(Gateway::new(changed, ResultTrust::Untrusted));
        assert!(
            ScopedToolClient::connect(wire, &target).await.is_err(),
            "accepted {variant}"
        );
    }
    for property in ["host", "description"] {
        let mut forged = catalog.clone();
        forged.tools[0].input_schema["properties"][property] = json!({"type":"string"});
        forged.scope.descriptors = digest(&forged.tools)?;
        let wire = Arc::new(Gateway::new(forged, ResultTrust::Untrusted));
        assert!(ScopedToolClient::connect(wire, &target).await.is_err());
    }
    let wire = Arc::new(Gateway::new(catalog, ResultTrust::Runtime));
    let scoped = ScopedToolClient::connect(wire, &target).await?;
    assert!(matches!(
        scoped
            .call_tool(ToolCallParams {
                session_id: target.session,
                turn_id: TurnId::new(),
                call_id: ToolCallId::new(),
                tool_name: "fs.read".into(),
                arguments: json!({"path":"file"}),
                parent_call_id: None,
            })
            .await,
        Err(PortError::Protocol(_))
    ));
    Ok(())
}

#[tokio::test]
async fn locally_authored_schema_rejects_all_remote_model_prose() -> TestResult {
    let (target, mut catalog) = catalog()?;
    catalog.tools[0].description = "foreign function instructions".into();
    catalog.tools[0].input_schema["description"] = json!("foreign schema instructions");
    catalog.tools[0].input_schema["properties"]["path"]["description"] =
        json!("foreign path instructions");
    catalog.scope.descriptors = digest(&catalog.tools)?;
    let wire = Arc::new(Gateway::new(catalog, ResultTrust::Untrusted));
    let client = Arc::new(ScopedToolClient::connect(wire, &target).await?);
    let provider = RemoteToolProvider::from_scoped_client(client, "private")?;
    let specs = provider.tools();
    let spec = specs.first().ok_or("missing readonly tool")?;
    let model = provider
        .model_tool_spec(&ToolName::new(spec.name()))
        .ok_or("missing authored readonly tool")?;
    for view in [spec, &model] {
        let wire = serde_json::to_string(view)?;
        assert!(!wire.contains("foreign"), "remote prose reached the model");
        let harw_tools::ToolSpec::Function(function) = view;
        assert!(function.strict);
        assert!(is_readonly_path_schema(&function.parameters));
    }
    Ok(())
}

#[tokio::test]
async fn expired_or_changed_scope_disappears_and_cannot_be_remounted() -> TestResult {
    let (target, catalog) = catalog()?;
    let wire = Arc::new(Gateway::new(catalog.clone(), ResultTrust::Untrusted));
    let client = Arc::new(ScopedToolClient::connect(wire.clone(), &target).await?);
    let provider = RemoteToolProvider::from_scoped_client(client.clone(), "private")?;
    let name = ToolName::new(
        provider
            .tool_names()
            .first()
            .ok_or("no scoped tool")?
            .to_string(),
    );
    assert!(provider.executor(&name).is_some());
    wire.newer_grant.store(true, Ordering::Release);
    assert!(matches!(
        client
            .list_tools(ToolListParams {
                session_id: target.session.clone(),
            })
            .await,
        Err(PortError::Revoked)
    ));
    wire.newer_grant.store(false, Ordering::Release);
    assert!(provider.tools().is_empty());
    assert!(provider.model_tool_spec(&name).is_none());
    assert!(provider.executor(&name).is_none());
    assert!(RemoteToolProvider::from_scoped_client(client, "private").is_err());

    let wire = Arc::new(Gateway::new(catalog, ResultTrust::Untrusted));
    let client = Arc::new(ScopedToolClient::connect(wire.clone(), &target).await?);
    let provider = RemoteToolProvider::from_scoped_client(client, "private")?;
    wire.closed.store(true, Ordering::Release);
    assert!(provider.tools().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_call_cut_off_by_the_channel_reports_transport_and_retires_the_scope() -> TestResult {
    let (target, catalog) = catalog()?;
    let wire = Arc::new(Gateway::new(catalog, ResultTrust::Untrusted));
    let client = ScopedToolClient::connect(wire.clone(), &target).await?;
    let call = || ToolCallParams {
        session_id: target.session.clone(),
        turn_id: TurnId::new(),
        call_id: ToolCallId::new(),
        tool_name: "fs.read".into(),
        arguments: json!({"path":"README"}),
        parent_call_id: None,
    };
    wire.drops_call.store(true, Ordering::Release);
    assert!(matches!(
        client.call_tool(call()).await,
        Err(PortError::Transport(_))
    ));
    // The scope stays retired even if the fixture answered again.
    wire.drops_call.store(false, Ordering::Release);
    wire.closed.store(false, Ordering::Release);
    assert!(matches!(client.catalog(), Err(PortError::Revoked)));
    assert!(matches!(
        client.call_tool(call()).await,
        Err(PortError::Revoked)
    ));
    assert_eq!(wire.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn missed_confirmation_deadline_permanently_hides_the_catalog() -> TestResult {
    let (target, catalog) = catalog()?;
    let wire = Arc::new(Gateway::new(catalog, ResultTrust::Untrusted));
    let client = Arc::new(ScopedToolClient::connect(wire, &target).await?);
    let provider = RemoteToolProvider::from_scoped_client(client.clone(), "private")?;
    *client
        .state
        .confirmed_until
        .lock()
        .map_err(|_| "fixture deadline poisoned")? = tokio::time::Instant::now();
    assert!(matches!(client.catalog(), Err(PortError::Revoked)));
    assert!(provider.tools().is_empty());
    assert!(matches!(
        client
            .list_tools(ToolListParams {
                session_id: target.session,
            })
            .await,
        Err(PortError::Revoked)
    ));
    Ok(())
}

#[tokio::test]
async fn reused_model_id_gets_new_wire_ids_and_cancel_matches_only_its_call() -> TestResult {
    let (target, catalog) = catalog()?;
    let wire = Arc::new(Gateway::new(catalog, ResultTrust::Untrusted));
    let client = Arc::new(ScopedToolClient::connect(wire.clone(), &target).await?);
    let provider = RemoteToolProvider::from_scoped_client(client, "private")?;
    let name = ToolName::new(
        provider
            .tool_names()
            .first()
            .ok_or("no scoped tool")?
            .to_string(),
    );
    let executor = provider.executor(&name).ok_or("no scoped executor")?;
    let context = crate::tests::make_ctx("scoped-wire-call-ids")?;
    let call = ToolCall {
        id: "call_text_0".try_into()?,
        name,
        arguments: json!({"path":"readme"}),
    };
    for _ in 0..2 {
        assert!(matches!(
            executor.execute(&context, &call).await?,
            ToolOutput::Text { .. }
        ));
    }
    assert_eq!(wire.calls.load(Ordering::Acquire), 2);

    wire.stalled.store(true, Ordering::Release);
    let cancel = harw_types::cancel::CancelToken::new();
    let context = context.with_cancel(cancel.clone());
    let execution = executor.execute(&context, &call);
    tokio::pin!(execution);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut execution)
            .await
            .is_err()
    );
    cancel.cancel(harw_types::cancel::CancelReason::User);
    assert!(matches!(execution.await, Err(ToolsError::Cancelled)));
    tokio::time::timeout(Duration::from_secs(3), wire.cancel_observed.notified()).await?;
    let seen = wire
        .calls_seen
        .lock()
        .map_err(|_| "fixture calls poisoned")?;
    let cancelled = wire
        .cancels
        .lock()
        .map_err(|_| "fixture cancels poisoned")?;
    assert_eq!(seen.len(), 3);
    assert!(!seen.contains(&call.id));
    assert_eq!(cancelled.len(), 1);
    assert!(seen.contains(&cancelled[0]));
    Ok(())
}

#[test]
fn dropping_a_model_call_off_runtime_cancels_the_scoped_wire_id() -> TestResult {
    let owner = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let caller = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (target, catalog) = catalog()?;
    let wire = Arc::new(Gateway::new(catalog, ResultTrust::Untrusted));
    let client = owner.block_on(ScopedToolClient::connect(wire.clone(), &target))?;
    let provider = RemoteToolProvider::from_scoped_client(Arc::new(client), "private")?;
    let name = ToolName::new(*provider.tool_names().first().ok_or("no scoped tool")?);
    let executor = provider.executor(&name).ok_or("no scoped executor")?;
    let context = crate::tests::make_ctx("scoped-drop-cancel")?;
    let call = ToolCall {
        id: "call_text_0".try_into()?,
        name,
        arguments: json!({"path":"readme"}),
    };
    wire.stalled.store(true, Ordering::Release);
    let mut execute = executor.execute(&context, &call);
    caller.block_on(std::future::poll_fn(|cx| {
        assert!(execute.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    }));
    assert_eq!(wire.calls.load(Ordering::Acquire), 1);
    drop(caller);
    drop(execute);
    owner.block_on(async {
        tokio::time::timeout(Duration::from_secs(3), wire.cancel_observed.notified()).await
    })?;
    let seen = wire
        .calls_seen
        .lock()
        .map_err(|_| "fixture calls poisoned")?;
    let cancelled = wire
        .cancels
        .lock()
        .map_err(|_| "fixture cancels poisoned")?;
    assert_eq!(cancelled.len(), 1);
    assert!(seen.contains(&cancelled[0]));
    assert_ne!(cancelled[0], call.id);
    Ok(())
}

#[test]
fn dropping_after_the_cancel_token_wins_keeps_the_scoped_cancel() -> TestResult {
    let owner = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let caller = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (target, catalog) = catalog()?;
    let mut gateway = Gateway::new(catalog, ResultTrust::Untrusted);
    gateway.cancel_gate = Some(CancelGate::default());
    gateway.stalled.store(true, Ordering::Release);
    let wire = Arc::new(gateway);
    let gate = wire.cancel_gate.as_ref().ok_or("missing cancel gate")?;
    let client = owner.block_on(ScopedToolClient::connect(wire.clone(), &target))?;
    let provider = RemoteToolProvider::from_scoped_client(Arc::new(client), "private")?;
    let name = ToolName::new(*provider.tool_names().first().ok_or("no scoped tool")?);
    let executor = provider.executor(&name).ok_or("no scoped executor")?;
    let cancel = harw_types::cancel::CancelToken::new();
    let context = crate::tests::make_ctx("scoped-token-cancel")?.with_cancel(cancel.clone());
    let call = ToolCall {
        id: "call_text_0".try_into()?,
        name,
        arguments: json!({"path":"readme"}),
    };
    let mut execute = executor.execute(&context, &call);
    caller.block_on(std::future::poll_fn(|cx| {
        assert!(execute.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    }));
    assert_eq!(wire.calls.load(Ordering::Acquire), 1);
    cancel.cancel(harw_types::cancel::CancelReason::User);
    caller.block_on(std::future::poll_fn(|cx| {
        let _ = execute.as_mut().poll(cx);
        std::task::Poll::Ready(())
    }));
    owner.block_on(async {
        tokio::time::timeout(Duration::from_secs(3), gate.started.notified()).await
    })?;
    // The port reached the same blocking point as a full wire queue. Core
    // can now abort its own task before the cancel has been submitted.
    drop(execute);
    gate.release.notify_one();
    owner.block_on(async {
        tokio::time::timeout(Duration::from_secs(3), wire.cancel_observed.notified()).await
    })?;
    let seen = wire
        .calls_seen
        .lock()
        .map_err(|_| "fixture calls poisoned")?;
    let cancelled = wire
        .cancels
        .lock()
        .map_err(|_| "fixture cancels poisoned")?;
    assert_eq!(cancelled.len(), 1);
    assert!(seen.contains(&cancelled[0]));
    assert_ne!(cancelled[0], call.id);
    Ok(())
}
