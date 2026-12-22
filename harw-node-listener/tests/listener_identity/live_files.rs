//! Opt-in product-path test. Run under an unprivileged Linux account whose
//! passwd home is writable. HARW_FILES_TEST_ADMIN identifies the locally built
//! harw-cloud-files executable. All policy, Tor keys, ML-DSA pins and exported
//! bytes belong to temporary fixtures removed when the test exits.

use super::*;
use aws_lc_rs::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use harw_onion::{AcceptLimits, OnionClient, OnionClientConfig, OnionServer, OnionServerConfig};
use harw_protocol::{ClientCaps, SessionPort, cloud_files::*, session_wire::features};
use harw_session_remote::{
    ConnectCancellation, ConnectOptions, ConnectionProfile, NodeEndpoint, OnionConnectBudgets,
    OnionConnector, RemotePort, RoutePolicy, connect_node, connect_node_onion_over,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const NETWORK: Duration = Duration::from_secs(300);
const SESSION: Duration = Duration::from_secs(90);

fn new_node(label: &str) -> TestResult<TestNode> {
    let mut seed = [0; 32];
    SystemRandom::new()
        .fill(&mut seed)
        .map_err(|_| "could not generate fixture key")?;
    node_from_seed(label, &seed)
}

struct EnrolledPhone {
    registry: RegistryIdentityMapper,
    fingerprint: [u8; 32],
}

impl IdentityMapper for EnrolledPhone {
    fn client_domain_identity_current(&self, id: &harw_session_host::ClientIdentity) -> bool {
        id.authenticated_key_fingerprint == Some(self.fingerprint)
            && self.registry.enrolled_human_identity(id)
    }

    fn with_human_policy(
        &self,
        write: &mut dyn FnMut() -> Result<(), harw_protocol::PortError>,
    ) -> Result<(), harw_protocol::PortError> {
        let _policy = self.registry.try_lock_human_policy()?;
        write()
    }

    fn files_current(&self, id: &harw_session_host::ClientIdentity) -> bool {
        self.registry.enrolled_for_files(id)
            && id.authenticated_key_fingerprint == Some(self.fingerprint)
    }

    fn files_owner_current(&self, id: &harw_session_host::ClientIdentity) -> bool {
        self.files_current(id) && self.registry.enrolled_owner_for_files(id)
    }

    fn map(&self, peer: &AuthenticatedPeer, id: ConnectionId) -> harw_node_listener::MapFuture<'_> {
        let mapped = self.registry.map(peer, id);
        Box::pin(async move {
            let mut identity = mapped.await?;
            identity.authenticated_key_fingerprint = Some(self.fingerprint);
            Ok(identity)
        })
    }
}

struct Source {
    root: tempfile::TempDir,
    folder: tempfile::TempDir,
    node: TestNode,
    data: Vec<u8>,
    admin: PathBuf,
    owner_root: bool,
}

impl Source {
    fn new(label: &str, byte: u8, admin: &Path, home: &Path) -> TestResult<Self> {
        Self::new_with_mode(label, byte, admin, home, false)
    }

    fn new_with_mode(
        label: &str,
        byte: u8,
        admin: &Path,
        home: &Path,
        owner_root: bool,
    ) -> TestResult<Self> {
        let source = Self {
            root: tempfile::tempdir()?,
            folder: tempfile::Builder::new()
                .prefix("harw-files-fixture-")
                .tempdir_in(home)?,
            node: new_node(label)?,
            data: vec![byte; MAX_CHUNK_BYTES + 17],
            admin: admin.to_owned(),
            owner_root,
        };
        fs::write(source.folder.path().join("fixture.bin"), &source.data)?;
        source.admin(&["init"])?;
        Ok(source)
    }

    fn policy(&self) -> PathBuf {
        self.root.path().join("policy")
    }

    fn admin(&self, args: &[&str]) -> TestResult {
        let mut command = Command::new(&self.admin);
        if self.owner_root {
            command.arg("--owner-root");
        }
        let result = command
            .arg("--state-dir")
            .arg(self.policy())
            .arg("--source")
            .arg(self.node.id.as_str())
            .args(args)
            .output()?;
        if !result.status.success() {
            return Err(format!(
                "fixture admin {}: {}",
                args[0],
                String::from_utf8_lossy(&result.stderr)
            )
            .into());
        }
        Ok(())
    }

    async fn serve(
        &self,
        phone: &TestNode,
        fingerprint: [u8; 32],
    ) -> TestResult<(
        OnionServer,
        std::net::SocketAddr,
        tokio::sync::oneshot::Sender<()>,
    )> {
        self.serve_with_limits(phone, fingerprint, AcceptLimits::default())
            .await
    }

    async fn serve_with_limits(
        &self,
        phone: &TestNode,
        fingerprint: [u8; 32],
        limits: AcceptLimits,
    ) -> TestResult<(
        OnionServer,
        std::net::SocketAddr,
        tokio::sync::oneshot::Sender<()>,
    )> {
        let dir = self.root.path();
        let host = open_host(dir)?;
        if self.owner_root {
            host.install_owner_root_files(&self.policy(), self.node.id.as_str())?;
        } else {
            host.install_cloud_files(&self.policy(), self.node.id.as_str())?;
        }
        let mut pins = PinnedPeers::new();
        pins.pin_identity(&phone.identity)?;
        DeviceRegistry::new(dir).enroll(&record(
            phone.id.as_str(),
            "phone",
            if self.owner_root {
                PermissionTier::Owner
            } else {
                PermissionTier::Observer
            },
        ))?;
        let server = NodeTransportServer::new(
            self.node.local.clone(),
            Arc::new(pins),
            ServerOptions::default(),
        )?;
        let mapper = EnrolledPhone {
            registry: RegistryIdentityMapper::new(dir),
            fingerprint,
        };
        let listener = NodeListener::new(server, host, Arc::new(mapper), WsLimits::default());
        let intake = listener.intake();
        let tcp = TcpListener::bind("127.0.0.1:0").await?;
        let address = tcp.local_addr()?;
        let (stop, end) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            listener
                .serve(tcp, async {
                    let _ = end.await;
                })
                .await
        });
        let mut config = OnionServerConfig::new(dir.join("tor-state"), dir.join("tor-cache"));
        config.limits = limits;
        let onion = OnionServer::launch_verified(
            config,
            |_| {},
            move |stream| {
                let intake = intake.clone();
                async move {
                    let _ = intake.serve_onion(stream, SESSION).await;
                }
            },
        )
        .await?;
        if !onion.wait_reachable(NETWORK).await {
            return Err("test Onion service unpublished".into());
        }
        Ok((onion, address, stop))
    }
}

fn options() -> ConnectOptions {
    let mut options = ConnectOptions::new("fixture");
    options.requested_caps = Some(ClientCaps::NONE);
    options.features = vec![features::CLOUD_FILES_V1.into()];
    options.limits.hello_timeout = SESSION;
    options
}

async fn connect_files(
    client: &OnionClient,
    onion: &OnionServer,
    source: &TestNode,
    phone: &TestNode,
) -> TestResult<RemotePort> {
    let stream = client.dial_files(onion.locator(), NETWORK, SESSION).await?;
    let mut pins = PinnedPeers::new();
    pins.pin_identity(&source.identity)?;
    let transport = ClientOptions {
        handshake_timeout: SESSION,
        ..ClientOptions::default()
    };
    let remote = connect_node_onion_over(
        stream,
        &source.id,
        &phone.local,
        &pins,
        options(),
        &transport,
    )
    .await?;
    assert_eq!(remote.hello_ack().granted, ClientCaps::NONE);
    assert!(
        remote
            .hello_ack()
            .features
            .iter()
            .any(|f| f == features::CLOUD_FILES_V1)
    );
    Ok(RemotePort::new(remote))
}

async fn direct_source_denial(
    addr: std::net::SocketAddr,
    phone: &TestNode,
    source: &TestNode,
    pins: &PinnedPeers,
) -> TestResult {
    let client = NodeTransportClient::connect(addr, &phone.local, &source.id, pins).await?;
    let (mut request, _) = upgrade::client_request("localhost")?;
    request
        .headers_mut()
        .insert("x-harw-onion", http::HeaderValue::from_static("true"));
    let channel = client.upgrade(request.map(|_| empty_body())).await?;
    let mut socket = WebSocketStream::from_raw_socket(channel.io, Role::Client, None).await;
    for (method, params) in [
        (
            METHOD_SESSION_HELLO,
            serde_json::json!({
                "client_label": "onion", "wire_minor": harw_protocol::session_wire::SESSION_WIRE_MINOR,
                "features": [features::CLOUD_FILES_V1]
            }),
        ),
        (
            harw_protocol::methods::METHOD_CLOUD_FILES,
            serde_json::to_value(FilesCommand::ListExports)?,
        ),
        (
            harw_protocol::methods::METHOD_CLOUD_FILE_CHUNK,
            serde_json::to_value(ChunkRequest {
                ticket: "fixture".into(),
                offset: 0,
            })?,
        ),
    ] {
        let env = RequestEnvelope {
            jsonrpc: "2.0".into(),
            id: "direct".into(),
            method: method.into(),
            params,
            protocol: ProtocolVersion::default(),
        };
        socket
            .send(Message::text(serde_json::to_string(&env)?))
            .await?;
        let msg = tokio::time::timeout(SESSION, socket.next())
            .await?
            .ok_or("closed")??;
        let Message::Text(text) = msg else {
            return Err("unexpected data on direct route".into());
        };
        let WireMessage::Response(reply) = serde_json::from_str(text.as_str())? else {
            return Err("expected direct response".into());
        };
        if method == METHOD_SESSION_HELLO {
            let ack: HelloAck =
                serde_json::from_value(reply.result.ok_or("direct hello refused")?)?;
            assert!(!ack.features.iter().any(|f| f == features::CLOUD_FILES_V1));
        } else {
            assert!(reply.error.is_some() && reply.result.is_none());
        }
    }
    Ok(())
}

async fn open_fixture(port: &RemotePort, export: &str) -> TestResult<(String, u64)> {
    let FilesReply::Directory {
        entries,
        next_cursor: None,
    } = port
        .cloud_files(FilesCommand::ListDirectory {
            export_id: export.into(),
            directory: None,
            hidden: false,
            cursor: None,
        })
        .await?
    else {
        return Err("directory unavailable".into());
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "fixture.bin");
    let FilesReply::Opened { ticket, size } = port
        .cloud_files(FilesCommand::OpenFile {
            export_id: export.into(),
            entry: entries[0].id.clone(),
            expected_revision: entries[0].revision.clone(),
        })
        .await?
    else {
        return Err("open unavailable".into());
    };
    Ok((ticket, size))
}

async fn download(port: &RemotePort, source: &Source) -> TestResult<String> {
    let FilesReply::Exports { exports } = port.cloud_files(FilesCommand::ListExports).await? else {
        return Err("catalog unavailable".into());
    };
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].label, "Shared");
    let (ticket, size) = open_fixture(port, &exports[0].id).await?;
    assert_eq!(size, source.data.len() as u64);
    let mut received = Vec::new();
    loop {
        let offset = received.len() as u64;
        let part = tokio::time::timeout(
            SESSION,
            port.cloud_file_chunk(ChunkRequest {
                ticket: ticket.clone(),
                offset,
            }),
        )
        .await??;
        assert_eq!(part.offset, offset);
        assert!(part.bytes.len() <= MAX_CHUNK_BYTES);
        received.extend_from_slice(&part.bytes);
        assert!(received.len() as u64 <= size);
        if let Some(final_sha256) = part.final_sha256 {
            assert_eq!(
                &final_sha256,
                digest::digest(&digest::SHA256, &received).as_ref()
            );
            break;
        }
        assert!(!part.bytes.is_empty());
    }
    assert_eq!(received, source.data);
    Ok(exports[0].id.clone())
}

#[ignore = "requires real Tor rendezvous, local Linux admin binary and an unprivileged account"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_onion_cloud_files() -> TestResult {
    let admin = PathBuf::from(
        std::env::var_os("HARW_FILES_TEST_ADMIN").ok_or("set HARW_FILES_TEST_ADMIN")?,
    );
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("missing $HOME")?);
    let phone = new_node("fixture-phone")?;
    let key = harw_node_transport::node_key_fingerprint(&phone.identity.public_key)
        .ok_or("invalid phone key")?;
    let grant = format!(
        "phone={}",
        key.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    let a = Source::new("fixture-a", 17, &admin, &home)?;
    let b = Source::new("fixture-b", 29, &admin, &home)?;
    let dir = tempfile::tempdir()?;
    let tor = Arc::new(OnionClient::launch(&OnionClientConfig::new(
        dir.path().join("state"),
        dir.path().join("cache"),
    ))?);
    let ((onion_a, direct, _stop_a), (onion_b, _, _stop_b)) =
        tokio::try_join!(a.serve(&phone, key), b.serve(&phone, key))?;
    // Even the correct Onion address cannot substitute a different source key.
    let mut stale_pin = a.node.identity.clone();
    stale_pin.public_key.clone_from(&b.node.identity.public_key);
    let mut stale = PinnedPeers::new();
    stale.pin_identity(&stale_pin)?;
    let stream = tor.dial_files(onion_a.locator(), NETWORK, SESSION).await?;
    assert!(
        connect_node_onion_over(
            stream,
            &a.node.id,
            &phone.local,
            &stale,
            options(),
            &ClientOptions {
                handshake_timeout: SESSION,
                ..ClientOptions::default()
            },
        )
        .await
        .is_err()
    );

    let public_profile = |source: &Source, onion: &OnionServer| {
        let identity = &source.node.identity;
        let json = serde_json::json!({
            "version": 1,
            "label": identity.node_id.as_str(),
            "server_node_id": identity.node_id.as_str(),
            "server_public_key_hex": identity.public_key.iter()
                .map(|byte| format!("{byte:02x}")).collect::<String>(),
            "onion": onion.locator().to_string(),
        });
        ConnectionProfile::from_json(&json.to_string())
    };
    let profile_a = public_profile(&a, &onion_a)?;
    let profile_b = public_profile(&b, &onion_b)?;
    let mut trusted = PinnedPeers::new();
    trusted.pin_identity(&a.node.identity)?;
    trusted.pin_identity(&b.node.identity)?;
    let runtime = Arc::downgrade(&tor);
    let connector = OnionConnector::with_client(phone.local.clone(), Arc::new(trusted), tor)
        .with_budgets(OnionConnectBudgets {
            bootstrap: NETWORK,
            dial: SESSION,
            node_handshake: SESSION,
        });
    let cancel = ConnectCancellation::new();
    let mut session_options = ConnectOptions::new("public Onion connector session");
    session_options.limits.hello_timeout = SESSION;
    let (port_a, port_b, session) = tokio::try_join!(
        connector.connect_files(&profile_a, options(), &cancel),
        connector.connect_files(&profile_b, options(), &cancel),
        connector.connect(&profile_a, RoutePolicy::OnionOnly, session_options, &cancel),
    )?;
    assert_eq!(port_a.authenticated_node(), Some(&a.node.id));
    assert_eq!(port_b.authenticated_node(), Some(&b.node.id));
    for connection in [&port_a, &port_b] {
        assert_eq!(connection.hello_ack().granted, ClientCaps::NONE);
        assert!(
            connection
                .hello_ack()
                .features
                .iter()
                .any(|f| f == features::CLOUD_FILES_V1)
        );
    }
    drop(connector);
    assert!(
        runtime.upgrade().is_some(),
        "open websocket must own the Arti runtime"
    );
    let session = RemotePort::new(session);
    session.list().await?;
    let (port_a, port_b) = (RemotePort::new(port_a), RemotePort::new(port_b));
    for (port, source) in [(&port_a, &a), (&port_b, &b)] {
        assert!(
            matches!(port.cloud_files(FilesCommand::ListExports).await?, FilesReply::Exports{ exports } if exports.is_empty())
        );
        source.admin(&[
            "share-folder",
            "--path",
            source.folder.path().to_str().ok_or("path")?,
            "--label",
            "Shared",
            "--tenant",
            "acme",
            "--recipient",
            &grant,
            "--confirm",
        ])?;
    }
    let mut pins = PinnedPeers::new();
    pins.pin_identity(&a.node.identity)?;
    direct_source_denial(direct, &phone, &a.node, &pins).await?;
    let plain = RemotePort::new(
        connect_node(
            NodeEndpoint {
                addr: direct,
                expected_node: a.node.id.clone(),
            },
            &phone.local,
            &pins,
            options(),
        )
        .await?,
    );
    assert!(plain.cloud_files(FilesCommand::ListExports).await.is_err());

    let (id_a, id_b) = tokio::try_join!(download(&port_a, &a), download(&port_b, &b))?;
    assert_ne!(id_a, id_b);
    assert!(matches!(
        port_b
            .cloud_files(FilesCommand::ListDirectory {
                export_id: id_a.clone(),
                directory: None,
                hidden: false,
                cursor: None,
            })
            .await?,
        FilesReply::Failed { .. }
    ));
    let (ticket, _) = open_fixture(&port_a, &id_a).await?;
    let first = port_a
        .cloud_file_chunk(ChunkRequest {
            ticket: ticket.clone(),
            offset: 0,
        })
        .await?;
    assert!(first.final_sha256.is_none());
    a.admin(&["revoke-device", "--tenant", "acme", "--device", "phone"])?;
    assert!(
        port_a
            .cloud_file_chunk(ChunkRequest {
                ticket,
                offset: first.bytes.len() as u64
            })
            .await
            .is_err()
    );
    assert!(
        matches!(port_a.cloud_files(FilesCommand::ListExports).await?, FilesReply::Exports{ exports } if exports.is_empty())
    );
    assert_eq!(download(&port_b, &b).await?, id_b);
    let (ticket, _) = open_fixture(&port_b, &id_b).await?;
    let first = port_b
        .cloud_file_chunk(ChunkRequest {
            ticket: ticket.clone(),
            offset: 0,
        })
        .await?;
    DeviceRegistry::new(b.root.path()).mark_revoked(&DeviceId::from_str("phone"))?;
    assert!(matches!(
        port_b
            .cloud_file_chunk(ChunkRequest {
                ticket,
                offset: first.bytes.len() as u64,
            })
            .await,
        Err(harw_protocol::PortError::Revoked)
    ));
    Ok(())
}

#[ignore = "requires real Tor and an explicit root-owned temporary fixture"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_owner_root_cloud_files() -> TestResult {
    let admin =
        PathBuf::from(std::env::var_os("HARW_FILES_TEST_ADMIN").ok_or("missing test admin")?);
    let phone = new_node("owner-fixture-phone")?;
    let key = harw_node_transport::node_key_fingerprint(&phone.identity.public_key)
        .ok_or("invalid key")?;
    let source =
        Source::new_with_mode("owner-fixture-source", 71, &admin, Path::new("/root"), true)?;
    let grant = format!(
        "phone={}",
        key.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    source.admin(&[
        "share-folder",
        "--path",
        source.folder.path().to_str().ok_or("folder")?,
        "--label",
        "Shared",
        "--tenant",
        "acme",
        "--recipient",
        &grant,
        "--confirm",
    ])?;
    let (onion, _, _stop) = source.serve(&phone, key).await?;
    let tor_state = tempfile::tempdir()?;
    let client = OnionClient::launch(&OnionClientConfig::new(
        tor_state.path().join("state"),
        tor_state.path().join("cache"),
    ))?;
    let port = connect_files(&client, &onion, &source.node, &phone).await?;
    let export = download(&port, &source).await?;
    let (ticket, _) = open_fixture(&port, &export).await?;
    let first = port
        .cloud_file_chunk(ChunkRequest {
            ticket: ticket.clone(),
            offset: 0,
        })
        .await?;
    DeviceRegistry::new(source.root.path())
        .set_tier(&DeviceId::try_from_str("phone")?, PermissionTier::Operator)?;
    assert!(matches!(
        port.cloud_file_chunk(ChunkRequest {
            ticket,
            offset: first.bytes.len() as u64
        })
        .await,
        Err(harw_protocol::PortError::Revoked)
    ));
    let stream = client.dial_files(onion.locator(), NETWORK, SESSION).await?;
    let mut pins = PinnedPeers::new();
    pins.pin_identity(&source.node.identity)?;
    let remote = connect_node_onion_over(
        stream,
        &source.node.id,
        &phone.local,
        &pins,
        options(),
        &ClientOptions {
            handshake_timeout: SESSION,
            ..ClientOptions::default()
        },
    )
    .await?;
    assert!(
        !remote
            .hello_ack()
            .features
            .iter()
            .any(|f| f == features::CLOUD_FILES_V1)
    );
    assert!(
        RemotePort::new(remote)
            .cloud_files(FilesCommand::ListExports)
            .await
            .is_err()
    );
    Ok(())
}

async fn connect_chat(
    tor: &OnionClient,
    onion: &OnionServer,
    source: &Source,
    phone: &TestNode,
) -> TestResult<RemotePort> {
    let stream = tor
        .dial_with_bootstrap_budget(onion.locator(), NETWORK, SESSION)
        .await?;
    let mut pins = PinnedPeers::new();
    pins.pin_identity(&source.node.identity)?;
    let mut chat_options = ConnectOptions::new("active chat");
    chat_options.limits.hello_timeout = SESSION;
    Ok(RemotePort::new(
        harw_session_remote::conn::connect_node_over(
            stream,
            &source.node.id,
            &phone.local,
            &pins,
            chat_options,
            &ClientOptions {
                handshake_timeout: SESSION,
                ..ClientOptions::default()
            },
        )
        .await?,
    ))
}

/// The Android chat and file browser reuse one Arti client and signer, and
/// operate independent Session websockets against the same Onion locator.
#[ignore = "requires real Tor and the unprivileged temporary publisher fixture"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_chat_survives_second_files_stream_after_circuit_idle() -> TestResult {
    let admin =
        PathBuf::from(std::env::var_os("HARW_FILES_TEST_ADMIN").ok_or("missing fixture binary")?);
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("missing home")?);
    let phone = new_node("concurrent-phone")?;
    let key =
        harw_node_transport::node_key_fingerprint(&phone.identity.public_key).ok_or("bad pin")?;
    let source = Source::new("concurrent-source", 1, &admin, &home)?;
    let tor = OnionClient::launch(&OnionClientConfig::new(
        source.root.path().join("client-state"),
        source.root.path().join("client-cache"),
    ))?;
    let idle = Duration::from_secs(2);
    let (onion, _, _stop) = source
        .serve_with_limits(
            &phone,
            key,
            AcceptLimits {
                circuit_idle: idle,
                max_streams_per_circuit: 2,
                max_streams: 3,
                ..AcceptLimits::default()
            },
        )
        .await?;
    let chat = connect_chat(&tor, &onion, &source, &phone).await?;
    chat.list().await?;
    tokio::time::sleep(idle * 2).await;
    // A second session-purpose stream on the original circuit is the path
    // used by existing clients. A third BEGIN exceeds this fixture's quota.
    let held = connect_chat(&tor, &onion, &source, &phone).await?;
    assert!(tor.dial(onion.locator(), SESSION).await.is_err());
    chat.list().await?;
    let files = connect_files(&tor, &onion, &source.node, &phone).await;
    let chat_after_open = tokio::time::timeout(SESSION, chat.list()).await?;
    let files = files
        .map_err(|error| format!("file dial: {error}; original chat RPC: {chat_after_open:?}"))?;
    chat_after_open?;
    let (catalog, _) = tokio::try_join!(files.cloud_files(FilesCommand::ListExports), chat.list())?;
    assert!(matches!(catalog, FilesReply::Exports {exports} if exports.is_empty()));
    // Chat and the held stream occupy the session circuit. Files reached
    // the same source on its own circuit and filled the last global slot.
    assert!(
        tor.dial_files(onion.locator(), NETWORK, SESSION)
            .await
            .is_err()
    );
    chat.list().await?;
    drop(held);
    drop(files);
    tokio::time::sleep(idle * 2).await;
    chat.list().await?;
    Ok(())
}
