use std::sync::atomic::{AtomicUsize, Ordering};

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
}

impl AgentToolPort for Gateway {
    fn hello_agent_tools(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
        Box::pin(async { Err(PortError::Protocol("fixture already negotiated".into())) })
    }

    fn list_scoped_tools(&self) -> PortFuture<'_, ScopedTools> {
        Box::pin(async { Ok(self.catalog.clone()) })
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
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolCallResultFrame {
                call_id: params.call.call_id,
                result: ToolCallResult::success(json!("selected")),
                placement: expected_placement(&self.catalog.scope),
                duration_ms: 3,
                trust: self.trust,
            })
        })
    }

    fn cancel_bound_tool(&self, _: ToolCancelParams) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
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
    let wire = Arc::new(Gateway {
        calls: AtomicUsize::new(0),
        catalog,
        trust: ResultTrust::Untrusted,
    });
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
        let wire = Arc::new(Gateway {
            calls: AtomicUsize::new(0),
            catalog: changed,
            trust: ResultTrust::Untrusted,
        });
        assert!(
            ScopedToolClient::connect(wire, &target).await.is_err(),
            "accepted {variant}"
        );
    }
    let mut forged = catalog.clone();
    forged.tools[0].input_schema["properties"]["host"] = json!({"type":"string"});
    forged.scope.descriptors = digest(&forged.tools)?;
    let wire = Arc::new(Gateway {
        calls: AtomicUsize::new(0),
        catalog: forged,
        trust: ResultTrust::Untrusted,
    });
    assert!(ScopedToolClient::connect(wire, &target).await.is_err());
    let wire = Arc::new(Gateway {
        calls: AtomicUsize::new(0),
        catalog,
        trust: ResultTrust::Runtime,
    });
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
