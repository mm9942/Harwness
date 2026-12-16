//! Exercise the file-backed publication check through the host's public ports.
//! The reader returns fixed text in memory. No transport or filesystem tool runs.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use harw_authority::{Permission, PermissionSet, WorkspaceRegistration, WorkspaceRegistry};
use harw_protocol::session_wire::{
    AttachParams, CreateParams, HelloParams, TOOL_GATEWAY_WIRE_MINOR, ToolCallParams,
    ToolListParams,
};
use harw_protocol::{
    ClientCaps, ResultTrust, SessionFrame, SessionPort, StreamProfile, ToolApproval,
    ToolCallResult, ToolPort, TurnEvent,
};
use harw_session_host::approvals::MemoryApprovals;
use harw_session_host::replay::MemoryTranscripts;
use harw_session_host::{
    AgentCredential, AgentPrincipal, ClientIdentity, ConnectionId, HostConfig, HostConnection,
    SessionHost, ToolGrant, ToolHost, ToolRegistration, WorkspaceGatewaySandbox,
    WorkspaceSandboxConfig,
};
use harw_tools::{
    FunctionToolSpec, JsonSchema, JsonSchemaType, ToolCall, ToolExecutionContext, ToolExecutor,
    ToolExecutorFuture, ToolName, ToolOutput, ToolSpec,
};
use harw_types::{
    ApprovalActor, AuthStrength, IngressSurface, PermissionTier, Principal, PrincipalKind,
    TenantId, ToolCallId, TrustZone, TurnId, WorkspaceId,
};
use serde_json::json;
use tokio::sync::Notify;

use super::super::tests::{NoopDriver, fixture_key};
use super::{POLICY, PublishedPolicy, read_private_policy};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Default)]
struct PendingRead {
    entered: Notify,
    finish: Notify,
    returned: AtomicUsize,
}

impl ToolExecutor for PendingRead {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            assert_eq!(call.arguments, json!({"path": "fixture.txt"}));
            assert_eq!(context.sandbox().workspace().workspace().as_str(), "docs");
            assert_eq!(
                context.sandbox().permissions(),
                &PermissionSet::from_policy([Permission::ReadWorkspace])
            );
            self.entered.notify_one();
            self.finish.notified().await;
            self.returned.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::text("synthetic read payload"))
        })
    }
}

async fn connect(
    host: &SessionHost,
    tenant: &TenantId,
    agent: Option<AgentPrincipal>,
) -> TestResult<HostConnection> {
    let (kind, id, surface, tier, caps) = match &agent {
        Some(agent) => (
            PrincipalKind::Model,
            agent.id.as_str(),
            IngressSurface::Gateway,
            PermissionTier::Observer,
            ClientCaps::TOOL_CALL,
        ),
        None => (
            PrincipalKind::Human,
            "fixture-owner",
            IngressSurface::Tui,
            PermissionTier::Operator,
            ClientCaps {
                steer: true,
                ..ClientCaps::OBSERVE
            },
        ),
    };
    let port = host.connect(ClientIdentity {
        principal: Principal::trusted_ingress(kind, id.to_owned(), surface, tier),
        tenant: Some(tenant.clone()),
        caps,
        device: None,
        authenticated_node: None,
        authenticated_key_fingerprint: None,
        actor: ApprovalActor::Operator { id: id.into() },
        label: id.into(),
        zone: TrustZone::Local,
        strength: AuthStrength::PeerCredential,
        connection: ConnectionId::next(),
        agent,
    })?;
    let hello = port
        .hello(HelloParams {
            client_label: "withdrawal fixture".into(),
            wire_minor: TOOL_GATEWAY_WIRE_MINOR,
            features: Vec::new(),
            requested_caps: Some(caps),
        })
        .await?;
    assert_eq!(hello.granted, caps);
    Ok(port)
}

#[tokio::test]
async fn workspace_policy_file_removal_during_read_suppresses_payload_in_reply_and_event()
-> TestResult {
    tokio::time::timeout(Duration::from_secs(5), exercise()).await?
}

async fn exercise() -> TestResult {
    const ORIGINAL: &str = r#"tools = ["fs.read"]"#;
    let (root, tenant, workspace, registry) = tokio::task::spawn_blocking(|| -> TestResult<_> {
        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        fixture_key(&root.path().join(POLICY), ORIGINAL.as_bytes())?;
        let tenant = TenantId::try_from_str("fixture")?;
        let workspace = WorkspaceId::try_from_str("docs")?;
        fs::create_dir(root.path().join("docs"))?;
        let registry = WorkspaceRegistry::build(
            root.path(),
            [WorkspaceRegistration {
                tenant: tenant.clone(),
                workspace: workspace.clone(),
                root: "docs".into(),
            }],
        )?;
        Ok((root, tenant, workspace, registry))
    })
    .await??;
    let policy = Arc::new(PublishedPolicy::new(root.path(), ORIGINAL));
    let monitor = Arc::clone(&policy);
    // The test backend serves only the gated, in-memory reader below.
    let sandbox = WorkspaceGatewaySandbox::new(
        WorkspaceSandboxConfig {
            registry,
            permissions: PermissionSet::from_policy([Permission::ReadWorkspace]),
            default_tenant: tenant.clone(),
            default_workspace: workspace.clone(),
        },
        true,
    );
    let read = Arc::new(PendingRead::default());
    let arguments = json!({"path": "fixture.txt"});
    let spec = ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new("fs.read"),
        description: "Synthetic workspace read".into(),
        parameters: JsonSchema {
            schema_type: Some(JsonSchemaType::Object),
            enum_values: Some(vec![arguments.clone()]),
            ..JsonSchema::default()
        },
        strict: true,
    });
    let grant = ToolGrant::from_names(["fs.read"]);
    let tools = ToolHost::builder(Arc::new(sandbox))
        .uia_ceiling(grant.clone())
        .tool(ToolRegistration::new(spec, read.clone()).approval(ToolApproval::Never))
        .build()?
        .with_workspace_policy(move || monitor.current())?;
    let host = SessionHost::open_with_tools(
        HostConfig::new(root.path().join("state")),
        Arc::new(NoopDriver),
        Arc::new(MemoryTranscripts::new()),
        Arc::new(MemoryApprovals::new()),
        tools,
    )?;
    let owner = connect(&host, &tenant, None).await?;
    let session = owner
        .create(CreateParams {
            workspace: Some(workspace.as_str().into()),
            ..CreateParams::default()
        })
        .await?
        .session_id;
    let principal = host.agents().enroll_uia(
        AgentCredential::new("fixture-only")?,
        "fixture-reader",
        Some(tenant.clone()),
        &grant,
    )?;
    host.bind_tool_agent(&session, &principal.id)?;
    let reader = connect(&host, &tenant, Some(principal)).await?;
    let (_, mut frames) = owner
        .attach(AttachParams {
            session_id: session.clone(),
            from: None,
            profile: StreamProfile::Full,
            tail_items: 1,
        })
        .await?;
    let listed = reader
        .list_tools(ToolListParams {
            session_id: session.clone(),
        })
        .await?;
    assert!(matches!(listed.tools.as_slice(), [tool] if tool.name == "fs.read"));

    let call_id = ToolCallId::try_from_str("fixture-read")?;
    let turn_id = TurnId::try_from_str("fixture-turn")?;
    let mut running = reader.call_tool(ToolCallParams {
        session_id: session.clone(),
        turn_id: turn_id.clone(),
        call_id: call_id.clone(),
        tool_name: "fs.read".into(),
        arguments,
        parent_call_id: None,
    });
    tokio::select! {
        () = read.entered.notified() => {},
        _ = &mut running => return Err("read ended before withdrawal".into()),
    }
    assert_eq!(host.tool_host().in_flight(), 1);
    tokio::fs::remove_file(root.path().join(POLICY)).await?;
    // Nothing else checks the file. The result check must detect the withdrawal.
    read.finish.notify_one();
    let reply = running.await?;
    assert_eq!(read.returned.load(Ordering::SeqCst), 1);
    assert_eq!(host.tool_host().in_flight(), 0);
    assert_eq!(reply.call_id, call_id);
    assert_eq!(reply.trust, ResultTrust::Runtime);
    assert_eq!(
        reply.result,
        ToolCallResult::error("workspace tool policy revoked")
    );
    loop {
        let frame = frames.next().await?.ok_or("missing tool completion")?;
        assert_eq!(frame.session_id, session);
        if let SessionFrame::Turn(TurnEvent::ToolCallCompleted {
            turn_id: completed_turn,
            call_id: completed_call,
            result,
            ..
        }) = frame.frame
        {
            assert_eq!(completed_turn, turn_id);
            assert_eq!(completed_call, call_id);
            assert_eq!(result, reply.result);
            break;
        }
    }
    tokio::task::spawn_blocking(move || -> TestResult {
        fixture_key(&root.path().join(POLICY), ORIGINAL.as_bytes())?;
        assert_eq!(read_private_policy(root.path())?, ORIGINAL);
        assert!(!policy.current());
        Ok(())
    })
    .await?
}
