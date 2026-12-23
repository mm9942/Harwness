//! Live Tor only. Run this ignored test alone because initial dispatch also
//! updates the process-wide Chat locator. All keys and stores are disposable.

use std::os::unix::fs::PermissionsExt as _;

use aws_lc_rs::signature::{KeyPair as _, ML_DSA_65_SIGNING, PqdsaKeyPair};
use data_encoding::HEXLOWER;
use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_node_transport::{ClientOptions, TranscriptWrappedSigner, TranscriptWrappedVerifier};
use harw_onion::{OnionClient, OnionClientConfig, OnionPublisherStatus};
use harw_protocol::session_wire::{AttachParams, CreateParams, ToolCallParams, ToolListParams};
use harw_protocol::{
    HostedState, ResultTrust, SessionPort, ToolCallResult, ToolPlacement, ToolPort,
};
use harw_session_host::record::HostedSessionRecord;
use harw_session_remote::{
    AgentToolTarget, ConnectCancellation, ConnectFailure, ConnectOptions, ConnectStage,
    OnionConnectBudgets, RemotePort, connect_agent_tools,
};
use harw_types::{DeviceId, PermissionTier, ToolCallId, TurnId};
use tokio::io::AsyncReadExt as _;

use super::super::tests::{NoopDriver, SeedSigner, fixture_key, pinned};
use super::super::{RemoteServeConfig, start_remote_composed};
use super::*;
use crate::session_listener::{self, InitialOnionDispatch};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const READ_FILE: &str = "fixture.txt";
const READ_TEXT: &str = "R1 disposable workspace content";

fn ephemeral_node(name: &str) -> TestResult<LocalNode> {
    let mut seed = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut seed[..]).map_err(|_| "test node entropy unavailable")?;
    let key =
        PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed[..]).map_err(|_| "test node key")?;
    let identity = NodeIdentity {
        node_id: NodeId::try_from_str(name)?,
        public_key: key.public_key().as_ref().to_vec(),
        key_ref: format!("test-only/{name}"),
    };
    Ok(LocalNode::new(
        identity,
        Arc::new(TranscriptWrappedSigner::new(SeedSigner(key))),
    ))
}

// Assemble the post-AuthHub configuration with temporary signers. Private
// files, the host record and both policy digests are real.
fn configure(
    root: &Path,
    phone: &LocalNode,
    listener: &LocalNode,
    agent: &LocalNode,
    startup: InitialOnionDispatch,
) -> TestResult<RemoteServeConfig> {
    let gateway = root.join("gateway");
    let workspace_root = gateway.join("docs");
    private_dir(&gateway)?;
    private_dir(&workspace_root)?;
    fixture_key(&workspace_root.join(READ_FILE), READ_TEXT.as_bytes())?;
    let mut config = RemoteServeConfig::new(root, root, &gateway);
    let remote = config.remote_dir();
    let host = remote.join("host");
    private_dir(&remote)?;
    private_dir(&host)?;
    let tenant = TenantId::try_from_str("fixture")?;
    let session = SessionId::try_from_str("fixture-session")?;
    let workspace = WorkspaceId::try_from_str("docs")?;
    let pins = format!(
        "{}|{}\n",
        phone.node_id(),
        HEXLOWER.encode(&phone.identity.public_key)
    );
    fixture_key(&remote.join(session_listener::PEERS_FILE), pins.as_bytes())?;
    config.peer_pins_digest = Some(*blake3::hash(pins.as_bytes()).as_bytes());
    DeviceRegistry::new(&remote).enroll(&DeviceRecord {
        node_id: phone.node_id().clone(),
        device: DeviceId::try_from_str("phone")?,
        tenant: tenant.clone(),
        tier: PermissionTier::Operator,
        revoked: false,
        label: "phone".into(),
        approve_optin: false,
    })?;
    let now = jiff::Timestamp::now();
    RecordStore::new(&host).save(&HostedSessionRecord {
        session_id: session.clone(),
        tenant: Some(tenant.clone()),
        owner_principal: "device:phone".into(),
        fresh_human_origin: false,
        creator_execution: None,
        manual_cloud_work_receipt: None,
        exact_rewrites: Vec::new(),
        workspace: Some(workspace.as_str().into()),
        title: None,
        created_at: now,
        updated_at: now,
        state: HostedState::Idle,
        host_epoch: 1,
        generation: 1,
        owner_agent: None,
        tool_agents: Vec::new(),
        agent: None,
    })?;
    let local_fingerprint =
        node_key_fingerprint(&listener.identity.public_key).ok_or("bad listener key")?;
    let text = format!(
        r#"service_nickname = "harw-workspace"
listener_node = "{}"
listener_fingerprint_hex = "{}"
agent_node = "{}"
agent_public_key_hex = "{}"
agent_id = "fixture-agent"
tenant = "{}"
session = "{}"
workspace = "{}"
workspace_root = {}
tools = ["fs.read"]
"#,
        listener.node_id(),
        HEXLOWER.encode(&local_fingerprint),
        agent.node_id(),
        HEXLOWER.encode(&agent.identity.public_key),
        tenant.as_str(),
        session.as_str(),
        workspace.as_str(),
        serde_json::to_string(&workspace_root)?,
    );
    fixture_key(&remote.join(POLICY), text.as_bytes())?;
    let policy: AgentToolPolicy = toml::from_str(&read_private_policy(&remote)?)?;
    config.agent_tools = Some(ConfiguredAgentTools {
        startup,
        policy: Arc::new(PublishedPolicy::new(&remote, &text)),
        publication: Publication::select(
            policy.service_nickname.as_deref(),
            Some(root.join(session_listener::ONION_DIR)),
        )?,
        scope: ReadOnlyWorkspaceToolScope {
            agent_id: policy.agent_id,
            node: policy.agent_node,
            key_fingerprint: node_key_fingerprint(&agent.identity.public_key)
                .ok_or("bad agent key")?,
            tenant: policy.tenant,
            session: policy.session,
            workspace: policy.workspace,
            grant_ceiling: ToolGrant::from_names(&policy.tools),
        },
        workspace_root: policy.workspace_root,
        local: listener.clone(),
        local_fingerprint,
        agent: agent.identity.clone(),
    });
    Ok(config)
}

// Wait only for Tor reachability. Never replay a handshake, hello or tool request.
async fn wait_for_publication<T, F>(
    phase: &'static str,
    mut connect: impl FnMut() -> F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, ConnectFailure>>,
{
    tokio::time::timeout(Duration::from_secs(170), async {
        loop {
            match connect().await {
                Ok(value) => return Ok(value),
                Err(error)
                    if matches!(
                        error.stage(),
                        ConnectStage::TorBootstrap | ConnectStage::Dial
                    ) && error.is_retryable() =>
                {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Err(error) => return Err(format!("{phase} failed ({error})")),
            }
        }
    })
    .await
    .map_err(|_| format!("{phase} timed out"))?
}

// An accepted Tor stream dropped by a closed handler can report END(MISC)
// instead of EOF. The pinned Arti error is erased inside std::io::Error.
// Fail closed on any other cause, even another ErrorKind::Other.
fn dropped_by_handler(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::Other
        && error
            .get_ref()
            .is_some_and(|cause| format!("{cause:?}") == "EndReceived(EndReason(MISC))")
}

// Only inspect an already established, untouched stream. A dial failure
// never proves closure. An admitted idle peer has a 30s handshake deadline.
async fn expect_closed(
    phase: &'static str,
    mut stream: harw_onion::OnionStream,
) -> Result<(), String> {
    let mut byte = [0u8; 1];
    match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut byte)).await {
        Ok(Ok(0)) => Ok(()),
        Ok(Err(error)) if dropped_by_handler(&error) => Ok(()),
        Ok(Ok(_)) => Err(format!("{phase} received data before release")),
        Ok(Err(error)) => Err(format!("{phase} read failed ({error:?})")),
        Err(_) => Err(format!("{phase} remained open before release")),
    }
}

async fn exercise(root: &Path) -> TestResult {
    let chat = ephemeral_node("fixture-chat")?;
    let phone = ephemeral_node("fixture-phone")?;
    let listener = ephemeral_node("fixture-workspace")?;
    let agent = ephemeral_node("fixture-agent")?;
    let (release, gate) = InitialOnionDispatch::closed();
    let config = configure(root, &phone, &listener, &agent, gate.clone())?;
    let workspace_config = config.agent_tools.as_ref().ok_or("missing scope")?;
    let session_id = workspace_config.scope.session.clone();
    let mut ingress = start_remote_composed(
        &config,
        None,
        Arc::new(NoopDriver),
        None,
        chat.clone(),
        Arc::new(TranscriptWrappedVerifier::new(pinned(&phone.identity)?)),
        None,
    )
    .await?;
    let result: TestResult = async {
        let mut workspace_status = ingress
            .guards
            .iter()
            .find_map(|guard| {
                guard
                    .downcast_ref::<AgentToolsPublication>()?
                    .initial_status()
            })
            .ok_or("workspace publisher missing")?;
        let OnionPublisherStatus::Published(work) = workspace_status.borrow().clone() else {
            return Err("workspace publisher not ready".into());
        };
        assert!(work.is_live());
        assert_eq!(work.plane(), OnionPlane::Internal);
        assert_eq!(work.service_id().as_str(), workspace::NICKNAME);
        let work_dir = config.remote_dir().join(WORKSPACE_PUBLICATION);
        assert!(workspace::expected_locator(&work_dir)?.as_ref() == Some(work.locator()));
        // Publication itself must already have written the bound backup.
        assert!(!workspace::backup_now(&work_dir)?);
        assert!(!config.remote_dir().join(LEGACY_PUBLICATION).exists());

        // The first service alone must not release the real shared gate.
        assert!(
            ingress
                .release_additional_publishers(release.clone())
                .is_err()
        );
        assert!(!gate.is_open());
        let chat_dir = root.join(session_listener::ONION_DIR);
        let supervisor = session_listener::start_static_chat_for_workspace_test(
            &chat_dir,
            ingress.intake(),
            gate.clone(),
        )
        .await?;
        let chat_status = supervisor.status();
        ingress.attach_onion(supervisor);
        let OnionPublisherStatus::Published(human) = chat_status.borrow().clone() else {
            return Err("Chat publisher not ready".into());
        };
        assert!(human.is_live());
        assert_eq!(human.plane(), OnionPlane::Client);
        assert!(onion_identity::client::recorded(&chat_dir)?.as_ref() == Some(human.locator()));
        assert!(human.locator().host() != work.locator().host());
        assert!(session_listener::onion_locator().is_none());

        let client = Arc::new(OnionClient::launch(&OnionClientConfig::new(
            root.join("outbound/state"),
            root.join("outbound/cache"),
        ))?);
        tokio::try_join!(
            async {
                let io = wait_for_publication("pre-release Chat dial", || async {
                    client
                        .dial_with_retry(human.locator(), Duration::from_secs(25))
                        .await
                        .map_err(ConnectFailure::from_onion)
                })
                .await?;
                expect_closed("Chat", io).await
            },
            async {
                let io = wait_for_publication("pre-release workspace dial", || async {
                    client
                        .dial_agent_tools_retaining_client(
                            work.locator(),
                            Duration::from_secs(25),
                            Duration::from_secs(25),
                        )
                        .await
                        .map_err(ConnectFailure::from_onion)
                })
                .await?;
                expect_closed("workspace", io).await
            },
        )?;
        assert!(!gate.is_open());
        ingress.release_additional_publishers(release)?;
        assert!(gate.is_open());
        assert!(session_listener::onion_locator() == Some(human.locator().to_string()));

        // Both applications must now admit their own independently pinned peers.
        let mut options = ConnectOptions::new("isolated workspace fixture");
        options.limits.hello_timeout = Duration::from_secs(45);
        let verifier = TranscriptWrappedVerifier::new(pinned(&chat.identity)?);
        let transport = ClientOptions::default();
        let cancellation = ConnectCancellation::new();
        let target = AgentToolTarget::new(
            work.locator().clone(),
            listener.node_id().clone(),
            listener.identity.public_key.clone(),
            session_id.clone(),
        )?;
        let (chat_connection, tools) = tokio::try_join!(
            async {
                let io = wait_for_publication("released Chat dial", || async {
                    client
                        .dial_with_retry(human.locator(), Duration::from_secs(25))
                        .await
                        .map_err(ConnectFailure::from_onion)
                })
                .await?;
                harw_session_remote::conn::connect_node_over(
                    io,
                    chat.node_id(),
                    &phone,
                    &verifier,
                    options,
                    &transport,
                )
                .await
                .map_err(|error| format!("Chat node authentication or hello failed ({error})"))
            },
            wait_for_publication("released workspace connection", || {
                connect_agent_tools(
                    &target,
                    &agent,
                    &client,
                    OnionConnectBudgets::default(),
                    &cancellation,
                )
            }),
        )?;
        assert_eq!(chat_connection.authenticated_node(), Some(chat.node_id()));
        let chat_port = RemotePort::new(chat_connection);
        let selected = chat_port.create(CreateParams::default()).await?.session_id;
        assert_ne!(selected, session_id);
        let (attached, chat_frames) = chat_port
            .attach(AttachParams {
                session_id: selected.clone(),
                from: None,
                profile: Default::default(),
                tail_items: 1,
            })
            .await?;
        assert_eq!(attached.session.session_id, selected);
        assert_eq!(attached.session.attached, 1);
        assert_eq!(attached.session.state, HostedState::Idle);
        assert!(!attached.granted.tool_call);

        assert_eq!(tools.session(), &session_id);
        let available = tools
            .list_tools(ToolListParams {
                session_id: session_id.clone(),
            })
            .await
            .map_err(|error| format!("workspace tool list failed ({})", error.code()))?;
        let [descriptor] = available.tools.as_slice() else {
            return Err("expected exactly one workspace grant".into());
        };
        assert_eq!(descriptor.name, "fs.read");
        let call_id = ToolCallId::try_from_str("fixture-read")?;
        let reply = tools
            .call_tool(ToolCallParams {
                session_id,
                turn_id: TurnId::try_from_str("fixture-turn")?,
                call_id: call_id.clone(),
                tool_name: "fs.read".into(),
                // Byte mode returns the file without line numbers.
                arguments: serde_json::json!({"path": READ_FILE, "offset": 0}),
                parent_call_id: None,
            })
            .await
            .map_err(|error| format!("workspace read failed ({})", error.code()))?;
        assert_eq!(reply.call_id, call_id);
        assert_eq!(reply.trust, ResultTrust::Untrusted);
        assert_eq!(reply.placement, descriptor.placement);
        assert!(matches!(reply.placement, ToolPlacement::Gateway { .. }));
        assert!(matches!(
            reply.result,
            ToolCallResult::Success { value } if value.as_str() == Some(READ_TEXT)
        ));
        assert!(chat_port.list().await?.contains(&attached.session));
        assert!(tools.is_live() && work.is_live() && human.is_live());

        // Rechecking this same pair for an initial commit must fail once
        // the workspace policy has been withdrawn, even before its next tick.
        let policy = read_private_policy(&config.remote_dir())?;
        let path = config.remote_dir().join(POLICY);
        tokio::fs::remove_file(&path).await?;
        let (attempt, unopened) = InitialOnionDispatch::closed();
        assert!(ingress.release_additional_publishers(attempt).is_err());
        assert!(!unopened.wait().await);
        // Restoring the identical fixture must not reauthorize this publication.
        fixture_key(&path, policy.as_bytes())?;
        assert!(read_private_policy(&config.remote_dir())? == policy);
        assert!(!workspace_config.policy.current());
        // Even a captured Published snapshot must lose the ability to open
        // a gate once this exact launch stops. Chat remains live throughout.
        let stopped =
            workspace_status.wait_for(|status| matches!(status, OnionPublisherStatus::Stopped));
        drop(tokio::time::timeout(Duration::from_secs(60), stopped).await??);
        assert!(human.is_live() && !work.is_live());
        drop(tools);
        assert!(chat_port.list().await?.contains(&attached.session));
        chat_port.detach(selected).await?;
        drop(chat_frames);
        let (attempt, unopened) = InitialOnionDispatch::closed();
        assert!(
            session_listener::release_onion_group(
                &attempt,
                &OnionPublisherStatus::Published(human),
                &OnionPublisherStatus::Published(work),
                None,
            )
            .is_err()
        );
        assert!(!unopened.is_open());
        Ok(())
    }
    .await;
    ingress.shutdown().await;
    result
}

#[test]
#[ignore = "requires live Tor and the Linux read-only workspace sandbox"]
fn live_workspace_backup_and_static_chat_share_initial_dispatch() -> TestResult {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| -> TestResult {
            let temp = tempfile::tempdir()?;
            std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
            let root = temp.path().canonicalize()?;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()?;
            assert!(
                session_listener::onion_locator().is_none(),
                "run this test alone"
            );
            struct ClearLocator;
            impl Drop for ClearLocator {
                fn drop(&mut self) {
                    session_listener::project_onion_locator(None);
                }
            }
            let _clear = ClearLocator;
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(1800), exercise(&root)).await?
            })
        })?
        .join()
        .map_err(|_| "workspace live test panicked")?
}
