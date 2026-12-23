use std::convert::Infallible;
use std::future::{Future, Ready, ready};
use std::pin::Pin;
use std::task::{Context, Poll};

use harw_node_transport::{node_key_fingerprint, owner_process_channel_binding_of};
use harw_protocol::agent_tools::{
    self, BoundToolCall, RuntimeBinding, RuntimeInstanceId, ScopedTools,
};
use harw_protocol::session_wire::{CreateParams, ToolCallParams, ToolCallResultFrame, error_codes};
use harw_protocol::{ClientCaps, ResultTrust, ToolCallResult};
use harw_session_host::ToolGrant;
use harw_session_host::remote_agents::{AgentEnrollment, BoundAgentTools, RemoteAgents, read_only};
use harw_session_ws::codec::CloseReason;
use harw_session_ws::conn::{ConnectionAdmission, serve_admitted_scoped_connection_until};
use harw_session_ws::dispatch::Ports;
use harw_types::{ContentDigest, ToolCallId, TurnId, WorkspaceId};
use http::{Request, Response, StatusCode};
use serde_json::{Value, json};

use super::*;

const PROOF: [u8; 32] = [41; 32];

/// Test-only trusted no-Tor composition. The request peer witness comes
/// from the production NodeTransport service adapter and exact TLS channel.
#[derive(Clone)]
struct LocalFixture {
    agents: Arc<RemoteAgents>,
}

struct LocalToolAdmission(Arc<BoundAgentTools>);

impl ConnectionAdmission for LocalToolAdmission {
    fn admit_request(&self) -> Result<(), CloseReason> {
        self.0.current().then_some(()).ok_or(CloseReason::Revoked)
    }

    fn admit_reply(&self) -> Result<(), CloseReason> {
        self.admit_request()
    }

    fn retired(&self) -> Pin<Box<dyn Future<Output = CloseReason> + Send + '_>> {
        Box::pin(async move {
            loop {
                if let Err(reason) = self.admit_request() {
                    return reason;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
    }
}

impl tower_service::Service<Request<Incoming>> for LocalFixture {
    type Response = Response<Empty<Bytes>>;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        let admitted = (|| {
            let witness = owner_process_channel_binding_of(&request)?;
            if !witness.is_live() || witness.is_dialer() {
                return None;
            }
            let key = witness.verified_peer_key_fingerprint()?;
            let node = witness.peer().node_id.clone();
            let agents = self.agents.clone();
            let limits = WsLimits::default();
            upgrade::upgrade_server_for(
                request,
                limits.tungstenite_config(),
                agent_tools::PATH,
                agent_tools::SUBPROTOCOL,
                move |mut socket| async move {
                    let Some(proof) =
                        harw_session_ws::agent_proof::receive_runtime_proof(&mut socket).await
                    else {
                        return;
                    };
                    let Ok(port) = agents.admit(&node, key, &proof) else {
                        return;
                    };
                    let port = Arc::new(port);
                    serve_admitted_scoped_connection_until(
                        socket,
                        Ports::agent_only(port.session_port(), port.clone()),
                        limits,
                        Arc::new(LocalToolAdmission(port.clone())),
                        |method| {
                            matches!(
                                method,
                                METHOD_SESSION_HELLO
                                    | agent_tools::LIST
                                    | agent_tools::CALL
                                    | agent_tools::CANCEL
                            )
                        },
                    )
                    .await;
                    port.retire();
                },
            )
            .ok()
        })();
        ready(Ok(admitted.unwrap_or_else(|| {
            let mut denied = Response::new(Empty::new());
            *denied.status_mut() = StatusCode::FORBIDDEN;
            denied
        })))
    }
}

async fn dial(
    gateway: &TestNode,
    peer: &TestNode,
    server: &NodeTransportServer,
    fixture: &LocalFixture,
    with_proof: bool,
) -> TestResult<Result<IntakeWs, u16>> {
    let (client_io, server_io) = tokio::io::duplex(128 * 1024);
    let server = server.clone();
    let fixture = fixture.clone();
    tokio::spawn(async move {
        let _ = server
            .serve_upgradable_io(server_io, fixture, Duration::from_secs(5))
            .await;
    });
    let mut trust = PinnedPeers::new();
    trust.pin_identity(&gateway.identity)?;
    let connection = NodeTransportClient::connect_over(
        client_io,
        &peer.local,
        &gateway.id,
        &trust,
        &ClientOptions::default(),
    )
    .await?;
    let (request, key) =
        upgrade::client_request_for("localhost", agent_tools::PATH, agent_tools::SUBPROTOCOL)?;
    match connection.upgrade(request.map(|_| empty_body())).await {
        Ok(upgraded) => {
            upgrade::verify_client_response_for(
                &upgraded.response,
                &key,
                agent_tools::SUBPROTOCOL,
            )?;
            let mut socket =
                WebSocketStream::from_raw_socket(upgraded.io, Role::Client, None).await;
            let proof = if with_proof { PROOF } else { [0; 32] };
            assert!(harw_session_ws::agent_proof::send_runtime_proof(&mut socket, &proof).await);
            Ok(Ok(socket))
        }
        Err(UpgradeError::NotSwitched(status)) => Ok(Err(status)),
        Err(error) => Err(error.into()),
    }
}

async fn rpc(
    ws: &mut IntakeWs,
    id: &str,
    method: &str,
    params: Value,
) -> TestResult<ResponseEnvelope> {
    let request = RequestEnvelope {
        jsonrpc: "2.0".into(),
        id: id.into(),
        method: method.into(),
        params,
        protocol: ProtocolVersion::default(),
    };
    ws.send(Message::text(serde_json::to_string(&request)?))
        .await?;
    let message = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await?
        .ok_or("agent socket closed")??;
    let Message::Text(text) = message else {
        return Err("expected a JSON-RPC response".into());
    };
    let WireMessage::Response(response) = serde_json::from_str(text.as_str())? else {
        return Err("expected a response".into());
    };
    assert_eq!(response.id, id);
    Ok(response)
}

#[tokio::test]
async fn enrolled_runtime_proves_node_key_and_reaches_only_bound_readonly_methods() -> TestResult {
    let dir = tempfile::tempdir()?;
    let export = dir.path().join("agent-tool-exports/acme/docs");
    std::fs::create_dir_all(&export)?;
    std::fs::write(export.join("readme.txt"), "mounted through R18")?;
    let gateway = test_node("internal-gateway", 32)?;
    let agent = test_node("scoped-agent", 33)?;
    let human = test_node("private-phone", 34)?;
    let wrong_key = test_node("scoped-agent", 35)?;
    let tenant = TenantId::try_from_str("acme")?;
    let workspace = WorkspaceId::try_from_str("docs")?;
    let host = Arc::new(SessionHost::open_with_tools(
        HostConfig::new(dir.path().join("host")),
        Arc::new(IdleDriver),
        Arc::new(MemoryTranscripts::new()),
        Arc::new(MemoryApprovals::new()),
        read_only::compose(
            dir.path(),
            &gateway.id,
            [(tenant.clone(), workspace.clone())],
        )?,
    )?);
    DeviceRegistry::new(dir.path()).enroll(&record(
        "private-phone",
        "device-1",
        PermissionTier::Operator,
    ))?;
    let identity = RegistryIdentityMapper::new(dir.path())
        .map(&peer("private-phone"), ConnectionId::next())
        .await?;
    let owner = host.connect(identity)?;
    harw_protocol::SessionPort::hello(
        &owner,
        harw_protocol::session_wire::HelloParams {
            client_label: "fixture owner".into(),
            wire_minor: 2,
            features: Vec::new(),
            requested_caps: None,
        },
    )
    .await?;
    let session = harw_protocol::SessionPort::create(
        &owner,
        CreateParams {
            workspace: Some("docs".into()),
            ..CreateParams::default()
        },
    )
    .await?
    .session_id;
    let runtime = RuntimeBinding::StandaloneSession {
        instance: RuntimeInstanceId::new(),
    };
    let expected_runtime = runtime.clone();
    let expected_session = session.clone();
    let fixture = LocalFixture {
        agents: Arc::new(RemoteAgents::issue(
            host.clone(),
            gateway.id.clone(),
            ContentDigest::of(&gateway.identity.public_key),
            ContentDigest::of(b"owner policy"),
            Arc::new(|| true),
            Arc::new(move |attempt, session| {
                attempt == &expected_runtime && session == &expected_session
            }),
            vec![AgentEnrollment {
                caller: agent.id.clone(),
                caller_key: ContentDigest::of(&agent.identity.public_key),
                runtime,
                runtime_proof: ContentDigest::of(&PROOF),
                tenant,
                session: session.clone(),
                workspace,
                tools: ToolGrant::from_names(["fs.list", "fs.read"]),
            }],
        )?),
    };
    let mut pins = PinnedPeers::new();
    pins.pin_identity(&agent.identity)?;
    pins.pin_identity(&human.identity)?;
    let server = NodeTransportServer::new(
        gateway.local.clone(),
        Arc::new(pins),
        ServerOptions::default(),
    )?;
    let mut wrong_proof = dial(&gateway, &agent, &server, &fixture, false)
        .await?
        .map_err(|status| format!("agent upgrade refused: {status}"))?;
    ends(&mut wrong_proof).await?;
    let mut enrolled_human = dial(&gateway, &human, &server, &fixture, true)
        .await?
        .map_err(|status| format!("human upgrade refused: {status}"))?;
    ends(&mut enrolled_human).await?;
    assert!(
        dial(&gateway, &wrong_key, &server, &fixture, true)
            .await
            .is_err()
    );
    assert!(node_key_fingerprint(&agent.identity.public_key).is_some());
    let mut ws = dial(&gateway, &agent, &server, &fixture, true)
        .await?
        .map_err(|status| format!("agent upgrade refused: {status}"))?;
    let hello = rpc(&mut ws, "h", METHOD_SESSION_HELLO, json!({"client_label":"fixture agent","wire_minor":2,"features":[agent_tools::FEATURE,"unknown"], "requested_caps": ClientCaps::ALL.with(ClientCaps::TOOL_CALL)})).await?;
    let hello: HelloAck = serde_json::from_value(hello.result.ok_or("missing hello ack")?)?;
    assert_eq!(hello.granted, ClientCaps::TOOL_CALL);
    assert_eq!(hello.features, [agent_tools::FEATURE]);
    for (index, denied) in [
        "session.create",
        "tool.call",
        "gateway.tools.grant",
        "approval.respond",
        "dod.snapshot",
        "cloud.files.list",
    ]
    .iter()
    .enumerate()
    {
        let refused = rpc(&mut ws, &format!("denied-{index}"), denied, Value::Null).await?;
        assert_eq!(
            refused.error.ok_or("unexpected privilege")?.code,
            error_codes::METHOD_NOT_FOUND
        );
    }
    let answer = rpc(&mut ws, "scope", agent_tools::LIST, Value::Null).await?;
    let scope: ScopedTools =
        serde_json::from_value(answer.result.ok_or("missing scoped catalog")?)?;
    let call = ToolCallParams {
        session_id: session,
        turn_id: TurnId::new(),
        call_id: ToolCallId::new(),
        tool_name: "fs.read".into(),
        arguments: json!({"path":"readme.txt"}),
        parent_call_id: None,
    };
    let request = BoundToolCall::new(&scope.scope, call.clone())?;
    let answer = rpc(
        &mut ws,
        "call",
        agent_tools::CALL,
        serde_json::to_value(&request)?,
    )
    .await?;
    let result: ToolCallResultFrame =
        serde_json::from_value(answer.result.ok_or("agent did not call its export")?)?;
    assert_eq!(result.call_id, call.call_id);
    assert_eq!(result.trust, ResultTrust::Untrusted);
    assert_eq!(
        result.result,
        ToolCallResult::success(json!({"text":"mounted through R18", "truncated": false}))
    );
    host.revoke_agent("agent:scoped-agent")?;
    let received = tokio::time::timeout(Duration::from_secs(5), ws.next()).await?;
    assert!(matches!(received, Some(Ok(Message::Close(Some(frame))))
        if u16::from(frame.code) == CloseReason::Revoked.code()));
    Ok(())
}
