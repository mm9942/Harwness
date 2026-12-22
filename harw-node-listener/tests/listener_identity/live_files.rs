//! Opt-in product-path test. Run under an unprivileged Linux account whose
//! passwd home is writable. HARW_FILES_TEST_ADMIN identifies the locally built
//! harw-cloud-files executable. All policy, Tor keys, ML-DSA pins and exported
//! bytes belong to temporary fixtures removed when the test exits.

use super::*;
use aws_lc_rs::{
    digest,
    rand::{SecureRandom, SystemRandom},
};
use futures_util::future::join_all;
use harw_node_transport::node_key_fingerprint;
use harw_onion::{
    AcceptLimits, OnionClient, OnionClientConfig, OnionServer, OnionServerConfig, OnionStream,
};
use harw_protocol::{
    AgentRole, ClientCaps, PortError, SessionPort,
    channel::ClientChannel,
    cloud_files::*,
    cloud_files_v2::{
        CLOUD_FILES_V2_FEATURE, Expected, FileOrigin, FrameBody, HostRefusal, HostReply,
        HostRequest, MAX_PART_BYTES, part_count,
    },
    session_wire::{SESSION_WIRE_MINOR, features},
};
use harw_sealed_files::{
    keys::{Arrival, FileEnd, FileKeys, FileRoute},
    part::{ContentKey, PartBinding, PartSeal},
    visit::{ClientStep, ClientVisit},
};
use harw_session_host::{AgentPrincipal, ToolGrant};
use harw_session_remote::{
    ConnectCancellation, ConnectOptions, ConnectionProfile, NodeEndpoint, OnionConnectBudgets,
    OnionConnector, RemotePort, RoutePolicy, connect_node, connect_node_files_channel_over,
    connect_node_onion_over,
};
use harw_types::ContentDigest;
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

const NETWORK: Duration = Duration::from_secs(300);
const SESSION: Duration = Duration::from_secs(90);
/// Start of the name under which the host writes a file before it publishes it.
const STAGED: &str = ".harw-new-";

/// Runs once, at the first enrolment check while a staged file exists. That is
/// the middle of a commit, without any timing.
type Hook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;
/// Changes the identity of every new connection.
type Alter = Arc<Mutex<Option<fn(&mut ClientIdentity)>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn has_staged_file(folder: &Path) -> bool {
    fs::read_dir(folder).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with(STAGED))
    })
}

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
    folder: PathBuf,
    during_commit: Hook,
    alter: Alter,
}

impl EnrolledPhone {
    fn run_hook(&self) {
        let hook = {
            let mut hook = lock(&self.during_commit);
            if hook.is_some() && has_staged_file(&self.folder) {
                hook.take()
            } else {
                None
            }
        };
        // Without the lock: the hook may lead to another check.
        if let Some(hook) = hook {
            hook();
        }
    }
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
        self.run_hook();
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
            let alter = *lock(&self.alter);
            if let Some(alter) = alter {
                alter(&mut identity);
            }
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
    during_commit: Hook,
    alter: Alter,
}

/// One running host of a [`Source`].
struct Served {
    host: Arc<SessionHost>,
    onion: OnionServer,
    address: std::net::SocketAddr,
    stop: tokio::sync::oneshot::Sender<()>,
    /// Whether sealed files could be started.
    sealed: bool,
}

impl Served {
    /// Ends this host and waits until it has let go of its Cloud Files store.
    async fn end(self, policy: &Path) -> TestResult {
        let Self {
            host, onion, stop, ..
        } = self;
        let _ = stop.send(());
        drop(onion);
        drop(host);
        tokio::time::timeout(SESSION, async {
            // The lock of a successful check ends with the check.
            while !fs::File::open(policy).is_ok_and(|store| store.try_lock().is_ok()) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await?;
        Ok(())
    }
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
            during_commit: Hook::default(),
            alter: Alter::default(),
        };
        fs::write(source.folder.path().join("fixture.bin"), &source.data)?;
        source.admin(&["init"])?;
        Ok(source)
    }

    fn policy(&self) -> PathBuf {
        self.root.path().join("policy")
    }

    fn during_commit(&self, hook: impl FnOnce() + Send + 'static) {
        *lock(&self.during_commit) = Some(Box::new(hook));
    }

    fn admin(&self, args: &[&str]) -> TestResult {
        self.admin_output(args).map(drop)
    }

    fn admin_output(&self, args: &[&str]) -> TestResult<String> {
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
        Ok(String::from_utf8(result.stdout)?)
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
        let tier = if self.owner_root {
            PermissionTier::Owner
        } else {
            PermissionTier::Observer
        };
        let served = self
            .serve_run(self.root.path(), tier, (phone, fingerprint), limits, false)
            .await?;
        Ok((served.onion, served.address, served.stop))
    }

    /// One host with its own state in `run`. All hosts of this source share its
    /// policy, its file keys and its device registry.
    async fn serve_run(
        &self,
        run: &Path,
        tier: PermissionTier,
        (phone, fingerprint): (&TestNode, [u8; 32]),
        limits: AcceptLimits,
        sealed: bool,
    ) -> TestResult<Served> {
        let host = open_host(run)?;
        if self.owner_root {
            host.install_owner_root_files(&self.policy(), self.node.id.as_str())?;
        } else {
            host.install_cloud_files(&self.policy(), self.node.id.as_str())?;
        }
        let sealed = sealed && {
            let key = node_key_fingerprint(&self.node.identity.public_key).ok_or("fingerprint")?;
            host.start_sealed_files(&self.policy(), self.node.id.clone(), key)
                .is_ok()
        };
        let mut pins = PinnedPeers::new();
        pins.pin_identity(&phone.identity)?;
        // A second record of the same device would make it ambiguous.
        let registry = DeviceRegistry::new(self.root.path());
        if registry.records()?.is_empty() {
            registry.enroll(&record(phone.id.as_str(), "phone", tier))?;
        }
        let server = NodeTransportServer::new(
            self.node.local.clone(),
            Arc::new(pins),
            ServerOptions::default(),
        )?;
        let mapper = EnrolledPhone {
            registry: RegistryIdentityMapper::new(self.root.path()),
            fingerprint,
            folder: self.folder.path().to_owned(),
            during_commit: Arc::clone(&self.during_commit),
            alter: Arc::clone(&self.alter),
        };
        let listener = NodeListener::new(
            server,
            Arc::clone(&host),
            Arc::new(mapper),
            WsLimits::default(),
        );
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
        let mut config = OnionServerConfig::new(run.join("tor-state"), run.join("tor-cache"));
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
        Ok(Served {
            host,
            onion,
            address,
            stop,
            sealed,
        })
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

/// A source, its phone and the Tor client of the phone.
struct Live {
    source: Source,
    phone: TestNode,
    key: [u8; 32],
    tor: OnionClient,
    _state: tempfile::TempDir,
}

impl Live {
    fn new(label: &str, byte: u8) -> TestResult<Self> {
        let admin = PathBuf::from(
            std::env::var_os("HARW_FILES_TEST_ADMIN").ok_or("missing fixture binary")?,
        );
        let home = PathBuf::from(std::env::var_os("HOME").ok_or("missing home")?);
        let phone = new_node(&format!("{label}-phone"))?;
        let state = tempfile::tempdir()?;
        Ok(Self {
            key: node_key_fingerprint(&phone.identity.public_key).ok_or("phone key")?,
            source: Source::new(label, byte, &admin, &home)?,
            phone,
            tor: OnionClient::launch(&OnionClientConfig::new(
                state.path().join("state"),
                state.path().join("cache"),
            ))?,
            _state: state,
        })
    }

    async fn serve(&self, run: &Path, tier: PermissionTier) -> TestResult<Served> {
        let phone = (&self.phone, self.key);
        self.source
            .serve_run(run, tier, phone, AcceptLimits::default(), true)
            .await
    }

    /// The Files channel as a current client opens it. The client adds the
    /// offer of version 2 to a visit for nothing but files by itself.
    async fn connect(&self, served: &Served) -> TestResult<RemotePort> {
        let stream = self
            .tor
            .dial_files(served.onion.locator(), NETWORK, SESSION)
            .await?;
        let mut pins = PinnedPeers::new();
        pins.pin_identity(&self.source.node.identity)?;
        let remote = connect_node_files_channel_over(
            stream,
            &self.source.node.id,
            &self.phone.local,
            &pins,
            options(),
            &ClientOptions {
                handshake_timeout: SESSION,
                ..ClientOptions::default()
            },
        )
        .await?;
        Ok(RemotePort::new(remote))
    }

    async fn open(&self, served: &Served) -> TestResult<SealedPhone> {
        assert!(served.sealed);
        let port = self.connect(served).await?;
        assert_eq!(offers(&port), (true, true));
        SealedPhone::open(port, &self.source.node, &self.phone).await
    }

    fn grant(&self) -> String {
        let digits: String = self.key.iter().map(|b| format!("{b:02x}")).collect();
        format!("phone={digits}")
    }

    /// Shares the folder for reading and returns its export ID.
    async fn share(&self, phone: &SealedPhone) -> TestResult<String> {
        self.source.admin(&[
            "share-folder",
            "--path",
            self.source.folder.path().to_str().ok_or("path")?,
            "--label",
            "Shared",
            "--tenant",
            "acme",
            "--recipient",
            &self.grant(),
            "--confirm",
        ])?;
        let HostReply::Exports { exports } = phone.request(HostRequest::Exports).await?? else {
            return Err("exports expected".into());
        };
        match exports.as_slice() {
            [export] => Ok(export.id.clone()),
            _ => Err("one export expected".into()),
        }
    }

    /// The right to write comes from the local command, not from a role.
    async fn share_writable(&self, phone: &SealedPhone) -> TestResult<String> {
        let export = self.share(phone).await?;
        self.source.admin(&[
            "allow-write",
            "--export",
            &export,
            "--tenant",
            "acme",
            "--recipient",
            &self.grant(),
            "--confirm",
        ])?;
        Ok(export)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.source.folder.path().join(name)
    }

    fn registry(&self) -> DeviceRegistry {
        DeviceRegistry::new(self.source.root.path())
    }
}

/// Whether the host offers version 1 and version 2.
fn offers(port: &RemotePort) -> (bool, bool) {
    offered(port.connection().hello_ack())
}

fn offered(ack: &HelloAck) -> (bool, bool) {
    let has = |name: &str| ack.features.iter().any(|feature| feature == name);
    (has(features::CLOUD_FILES_V1), has(CLOUD_FILES_V2_FEATURE))
}

/// Says hello without the client library, which never offers version 2 where it
/// does not belong. Here the host has to decide.
async fn raw_hello(
    io: OnionStream,
    live: &Live,
    channel: ClientChannel,
    asked: &[&str],
    requested_caps: Option<ClientCaps>,
) -> TestResult<(HelloAck, IntakeWs)> {
    let mut pins = PinnedPeers::new();
    pins.pin_identity(&live.source.node.identity)?;
    let transport = ClientOptions {
        handshake_timeout: SESSION,
        ..ClientOptions::default()
    };
    let client = NodeTransportClient::connect_over(
        io,
        &live.phone.local,
        &live.source.node.id,
        &pins,
        &transport,
    )
    .await?;
    let (path, subprotocol) = channel.session_wire_route().ok_or("route expected")?;
    let (request, _) = upgrade::client_request_for("localhost", path, subprotocol)?;
    let upgraded = client.upgrade(request.map(|_| empty_body())).await?;
    let mut socket = WebSocketStream::from_raw_socket(upgraded.io, Role::Client, None).await;
    let hello = RequestEnvelope {
        jsonrpc: "2.0".into(),
        id: "hello".into(),
        method: METHOD_SESSION_HELLO.into(),
        params: serde_json::to_value(HelloParams {
            client_label: "raw".into(),
            wire_minor: SESSION_WIRE_MINOR,
            features: asked.iter().map(|name| (*name).to_owned()).collect(),
            requested_caps,
        })?,
        protocol: ProtocolVersion::default(),
    };
    socket
        .send(Message::text(serde_json::to_string(&hello)?))
        .await?;
    loop {
        let message = tokio::time::timeout(SESSION, socket.next())
            .await?
            .ok_or("closed")??;
        match message {
            Message::Text(text) => {
                let WireMessage::Response(reply) = serde_json::from_str(text.as_str())? else {
                    return Err("hello answer expected".into());
                };
                let ack = serde_json::from_value(reply.result.ok_or("hello refused")?)?;
                return Ok((ack, socket));
            }
            Message::Ping(_) | Message::Pong(_) => {}
            _ => return Err("hello answer expected".into()),
        }
    }
}

/// Whether the host ends the connection instead of answering a sealed frame.
async fn refuses_frames(mut socket: IntakeWs) -> TestResult<bool> {
    let frame = FrameBody::Refused.into_frame()?;
    let message = harw_session_ws::file_chunk::encode_sealed("frame", &frame)
        .map_err(|_| "frame expected")?;
    socket.send(message).await?;
    loop {
        match tokio::time::timeout(SESSION, socket.next()).await? {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Ok(true),
            Some(Ok(_)) => return Ok(false),
        }
    }
}

/// The phone with an open sealed visit. Several requests may run at once.
struct SealedPhone {
    port: RemotePort,
    visit: Mutex<ClientVisit>,
}

/// One frame and its answer. The inner error is what the host or the connection
/// said outside the seal.
async fn exchange(port: &RemotePort, body: FrameBody) -> TestResult<Result<FrameBody, PortError>> {
    let frame = body.into_frame()?;
    match tokio::time::timeout(SESSION, port.cloud_files_frame(frame)).await? {
        Ok(answer) => Ok(Ok(FrameBody::from_frame(&answer)?)),
        Err(error) => Ok(Err(error)),
    }
}

fn file_end(node: &TestNode) -> TestResult<FileEnd> {
    Ok(FileEnd {
        node: node.id.clone(),
        fingerprint: node_key_fingerprint(&node.identity.public_key).ok_or("fingerprint")?,
    })
}

impl SealedPhone {
    async fn open(port: RemotePort, source: &TestNode, phone: &TestNode) -> TestResult<Self> {
        let host = file_end(source)?;
        let route = FileRoute {
            host: host.clone(),
            client: file_end(phone)?,
            tenant: Some("acme".into()),
        };
        let now_ms = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
        let keys = Arc::new(FileKeys::generate()?);
        let (mut visit, hello) = ClientVisit::start(keys, route, None, now_ms)?;
        let FrameBody::Context(context) = exchange(&port, FrameBody::Hello(hello)).await?? else {
            return Err("context expected".into());
        };
        let arrival = Arrival::Direct {
            node: &host.node,
            fingerprint: &host.fingerprint,
        };
        let ClientStep::Open(open) = visit.answer(&context, arrival)? else {
            return Err("envelope expected".into());
        };
        let FrameBody::Record(opened) = exchange(&port, FrameBody::Open(open)).await?? else {
            return Err("open visit expected".into());
        };
        visit.opened(&opened)?;
        Ok(Self {
            port,
            visit: Mutex::new(visit),
        })
    }

    async fn request(&self, request: HostRequest) -> TestResult<Result<HostReply, PortError>> {
        let clear = request.encode()?;
        // The lock ends with this statement, before anything waits.
        let (number, record) = lock(&self.visit).seal_record(&clear)?;
        let answer = match exchange(&self.port, FrameBody::Record(record)).await? {
            Ok(FrameBody::Record(answer)) => answer,
            Ok(_) => return Err("sealed answer expected".into()),
            Err(error) => return Ok(Err(error)),
        };
        let clear = lock(&self.visit).open_record(number, &answer)?;
        Ok(Ok(HostReply::decode(&clear)?))
    }
}

/// One upload as its client knows it, in parts of the largest size.
struct Upload {
    id: &'static str,
    target: FileOrigin,
    data: Vec<u8>,
    key: ContentKey,
    binding: PartBinding,
}

impl Upload {
    fn new(id: &'static str, export: &str, name: &str, size: usize) -> TestResult<Self> {
        Ok(Self {
            id,
            target: FileOrigin {
                export: export.into(),
                path: name.into(),
            },
            data: (0..size).map(|index| (index % 251) as u8).collect(),
            key: ContentKey::generate()?,
            binding: PartBinding::from_bytes(*ContentDigest::of(id.as_bytes()).as_bytes()),
        })
    }

    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn begin(&self) -> TestResult<HostRequest> {
        Ok(HostRequest::BeginUpload {
            transfer_id: self.id.into(),
            binding: *self.binding.as_bytes(),
            size: self.size(),
            part_size: MAX_PART_BYTES,
            parts: part_count(self.size(), MAX_PART_BYTES).ok_or("part count")?,
            target: self.target.clone(),
            expected: Expected::Absent,
            change_id: format!("{}-change", self.id),
            key: self.key.to_transfer_key(),
        })
    }

    fn part(&self, index: u32) -> TestResult<HostRequest> {
        let clear = self
            .data
            .chunks(MAX_PART_BYTES as usize)
            .nth(index as usize)
            .ok_or("part expected")?;
        let seal = PartSeal::new(&self.key, &self.binding, self.size(), MAX_PART_BYTES)?;
        Ok(HostRequest::PutPart {
            transfer_id: self.id.into(),
            index,
            bytes: seal.seal_part(index, clear)?,
        })
    }

    fn finish(&self) -> HostRequest {
        HostRequest::FinishUpload {
            transfer_id: self.id.into(),
            digest: *ContentDigest::of(&self.data).as_bytes(),
        }
    }

    /// Begins and returns the parts that the host does not have.
    async fn missing(&self, phone: &SealedPhone) -> TestResult<Vec<u32>> {
        match phone.request(self.begin()?).await?? {
            HostReply::Upload {
                missing,
                next: None,
            } => Ok(missing
                .into_iter()
                .flat_map(|range| range.first..range.first + range.count)
                .collect()),
            other => Err(format!("missing parts expected, not {other:?}").into()),
        }
    }

    async fn put(&self, phone: &SealedPhone, index: u32) -> TestResult<HostReply> {
        Ok(phone.request(self.part(index)?).await??)
    }

    /// Begins and sends every part that the host does not have.
    async fn send(&self, phone: &SealedPhone) -> TestResult {
        for index in self.missing(phone).await? {
            let stored = self.put(phone, index).await?;
            assert_eq!(stored, HostReply::PartStored { index });
        }
        Ok(())
    }
}

/// Waits for the row of a refused upload in the audit of the host.
async fn upload_denied(source: &Source) -> TestResult {
    let deadline = tokio::time::Instant::now() + SESSION;
    loop {
        let denied = source.admin_output(&["audit"])?.lines().any(|row| {
            let words: Vec<_> = row.split(' ').collect();
            words.get(1) == Some(&"upload") && words.get(5) == Some(&"deny")
        });
        if denied {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("no refused upload in the audit".into());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[ignore = "requires real Tor and the unprivileged temporary publisher fixture"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sealed_files_are_offered_only_on_a_bare_files_visit() -> TestResult {
    const BOTH: [&str; 2] = [features::CLOUD_FILES_V1, CLOUD_FILES_V2_FEATURE];
    let live = Live::new("sealed-source", 3)?;
    let run = tempfile::tempdir()?;
    let served = live.serve(run.path(), PermissionTier::Observer).await?;
    assert!(served.sealed);
    assert_eq!(offers(&live.connect(&served).await?), (true, true));

    // An older client, on its own route and on the Files channel.
    let old = connect_files(&live.tor, &served.onion, &live.source.node, &live.phone).await?;
    assert_eq!(offers(&old), (true, false));
    assert!(matches!(
        old.cloud_files(FilesCommand::ListExports).await?,
        FilesReply::Exports { exports } if exports.is_empty()
    ));
    drop(old);
    let with_history = [BOTH[0], BOTH[1], features::HISTORY];
    for asked in [&with_history[..1], &with_history[..]] {
        let stream = live
            .tor
            .dial_files(served.onion.locator(), NETWORK, SESSION)
            .await?;
        let caps = Some(ClientCaps::NONE);
        let (ack, _) =
            raw_hello(stream.into_io(), &live, ClientChannel::Files, asked, caps).await?;
        assert_eq!(offered(&ack), (true, false));
    }

    // An ordinary chat gets neither the offer nor an answer to a frame.
    let stream = live
        .tor
        .dial_with_bootstrap_budget(served.onion.locator(), NETWORK, SESSION)
        .await?;
    let (ack, socket) = raw_hello(stream, &live, ClientChannel::Session, &BOTH, None).await?;
    assert_eq!(offered(&ack), (true, false));
    assert!(refuses_frames(socket).await?);

    // Neither a local identity nor an agent is an enrolled remote device.
    let alters: [fn(&mut ClientIdentity); 2] = [
        |identity| identity.zone = TrustZone::Local,
        |identity| {
            identity.agent = Some(AgentPrincipal {
                id: "agent-1".into(),
                role: AgentRole::UserInterface,
                parent: None,
                tools: ToolGrant::none(),
            });
        },
    ];
    for alter in alters {
        *lock(&live.source.alter) = Some(alter);
        if let Ok(port) = live.connect(&served).await {
            assert_eq!(offers(&port), (false, false));
        }
    }
    // So the network was not the reason.
    *lock(&live.source.alter) = None;
    assert_eq!(offers(&live.connect(&served).await?), (true, true));

    // Only one host may serve a store with version 2.
    let second_run = tempfile::tempdir()?;
    let second = live
        .serve(second_run.path(), PermissionTier::Observer)
        .await?;
    assert!(!second.sealed);
    assert_eq!(offers(&live.connect(&second).await?), (true, false));

    // Unusable file keys leave version 1 and are never replaced.
    let damaged = Live::new("damaged-source", 5)?;
    let keys = damaged.source.policy().join("file-keys.v1");
    fs::write(&keys, b"damaged")?;
    fs::set_permissions(&keys, fs::Permissions::from_mode(0o600))?;
    let damaged_run = tempfile::tempdir()?;
    let served = damaged
        .serve(damaged_run.path(), PermissionTier::Observer)
        .await?;
    assert!(!served.sealed);
    assert_eq!(offers(&damaged.connect(&served).await?), (true, false));
    assert_eq!(fs::read(&keys)?, b"damaged");
    Ok(())
}

#[ignore = "requires real Tor and the unprivileged temporary publisher fixture"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_removed_during_a_commit_publishes_nothing() -> TestResult {
    let live = Live::new("commit-source", 7)?;
    let run = tempfile::tempdir()?;
    let served = live.serve(run.path(), PermissionTier::Observer).await?;
    let phone = live.open(&served).await?;
    let export = live.share_writable(&phone).await?;
    // Large enough to be finished in the background.
    let upload = Upload::new("large", &export, "large.bin", 4 * 1024 * 1024 + 5)?;
    upload.send(&phone).await?;

    let removed = Arc::new(AtomicBool::new(false));
    let (registry, done) = (live.registry(), Arc::clone(&removed));
    live.source.during_commit(move || {
        let changed = registry.mark_revoked(&DeviceId::from_str("phone"));
        done.store(matches!(changed, Ok(1)), Ordering::SeqCst);
    });
    let answer = phone.request(upload.finish()).await?;
    assert!(
        matches!(answer, Ok(HostReply::Pending { .. }) | Err(_)),
        "{answer:?}"
    );
    upload_denied(&live.source).await?;
    assert!(removed.load(Ordering::SeqCst));
    assert!(!live.path("large.bin").exists());
    assert!(!has_staged_file(live.source.folder.path()));
    assert!(matches!(
        phone.request(HostRequest::Exports).await?,
        Err(PortError::Revoked)
    ));
    Ok(())
}

#[ignore = "requires real Tor and the unprivileged temporary publisher fixture"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_removed_during_parallel_parts_gets_nothing_more() -> TestResult {
    const PART: u32 = 64 * 1024;
    let live = Live::new("parallel-source", 11)?;
    fs::write(live.path("parts.bin"), vec![11; 16 * PART as usize])?;
    let run = tempfile::tempdir()?;
    let served = live.serve(run.path(), PermissionTier::Observer).await?;
    let phone = live.open(&served).await?;
    let origin = FileOrigin {
        export: live.share(&phone).await?,
        path: "parts.bin".into(),
    };
    let stat = HostRequest::Stat {
        origin: origin.clone(),
    };
    let HostReply::Stat { entry } = phone.request(stat).await?? else {
        return Err("entry expected".into());
    };
    let begin = HostRequest::BeginDownload {
        transfer_id: "parts".into(),
        origin,
        revision: entry.revision,
        part_size: PART,
        key: ContentKey::generate()?.to_transfer_key(),
    };
    assert!(matches!(
        phone.request(begin).await??,
        HostReply::DownloadReady { manifest } if manifest.parts == 16
    ));

    let part = |index| {
        phone.request(HostRequest::Part {
            transfer_id: "parts".into(),
            index,
        })
    };
    let registry = live.registry();
    let removal =
        tokio::task::spawn_blocking(move || registry.mark_revoked(&DeviceId::from_str("phone")));
    let (answers, removed) = tokio::join!(join_all((0..8).map(part)), removal);
    assert_eq!(removed??, 1);
    for answer in answers {
        assert!(matches!(answer?, Ok(HostReply::Part { .. }) | Err(_)));
    }
    for answer in join_all((8..16).map(part)).await {
        assert!(matches!(answer?, Err(PortError::Revoked)));
    }
    Ok(())
}

#[ignore = "requires real Tor and the unprivileged temporary publisher fixture"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_demoted_owner_writes_again_only_after_promotion() -> TestResult {
    let live = Live::new("role-source", 13)?;
    let run = tempfile::tempdir()?;
    let served = live.serve(run.path(), PermissionTier::Owner).await?;
    let phone = live.open(&served).await?;
    let export = live.share(&phone).await?;
    let allow = HostRequest::AllowWriting {
        export: export.clone(),
    };
    assert_eq!(phone.request(allow).await??, HostReply::WritingAllowed);
    let upload = Upload::new("role", &export, "role.bin", MAX_PART_BYTES as usize + 5)?;
    assert_eq!(upload.missing(&phone).await?, [0, 1]);
    assert_eq!(
        upload.put(&phone, 0).await?,
        HostReply::PartStored { index: 0 }
    );

    let device = DeviceId::try_from_str("phone")?;
    live.registry()
        .set_tier(&device, PermissionTier::Operator)?;
    assert_eq!(
        upload.put(&phone, 1).await?,
        HostReply::from(HostRefusal::NotWritable)
    );
    // No new confirmation: it rests on the role.
    live.registry().set_tier(&device, PermissionTier::Owner)?;
    assert_eq!(
        upload.put(&phone, 1).await?,
        HostReply::PartStored { index: 1 }
    );
    assert!(matches!(
        phone.request(upload.finish()).await??,
        HostReply::Changed { .. }
    ));
    assert_eq!(fs::read(live.path("role.bin"))?, upload.data);
    Ok(())
}

#[ignore = "requires real Tor and the unprivileged temporary publisher fixture"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_continues_uploads_and_repeats_no_commit() -> TestResult {
    let live = Live::new("restart-source", 17)?;
    let run = tempfile::tempdir()?;
    let served = live.serve(run.path(), PermissionTier::Observer).await?;
    let phone = live.open(&served).await?;
    let export = live.share_writable(&phone).await?;
    let open = Upload::new("open", &export, "open.bin", 2 * MAX_PART_BYTES as usize + 5)?;
    assert_eq!(open.missing(&phone).await?, [0, 1, 2]);
    assert_eq!(
        open.put(&phone, 0).await?,
        HostReply::PartStored { index: 0 }
    );
    let stored = Upload::new("stored", &export, "stored.bin", 1000)?;
    stored.send(&phone).await?;

    // The host is told to end while it commits. The commit still happens, so
    // its answer must not say that it was refused.
    let host = Arc::clone(&served.host);
    live.source.during_commit(move || host.drain(1000));
    let answer = phone.request(stored.finish()).await?;
    assert!(
        matches!(answer, Err(PortError::Transport(_))),
        "{answer:?}"
    );
    assert!(served.host.is_draining());
    let path = live.path("stored.bin");
    assert_eq!(fs::read(&path)?, stored.data);
    let inode = fs::metadata(&path)?.ino();
    drop(phone);
    served.end(&live.source.policy()).await?;

    let run = tempfile::tempdir()?;
    let served = live.serve(run.path(), PermissionTier::Observer).await?;
    let phone = live.open(&served).await?;
    assert_eq!(open.missing(&phone).await?, [1, 2]);
    open.send(&phone).await?;
    assert!(matches!(
        phone.request(open.finish()).await??,
        HostReply::Changed { .. }
    ));
    assert_eq!(fs::read(live.path("open.bin"))?, open.data);
    assert!(matches!(
        phone.request(stored.begin()?).await??,
        HostReply::Changed { .. }
    ));
    assert_eq!(fs::metadata(&path)?.ino(), inode);
    assert_eq!(fs::read(&path)?, stored.data);
    Ok(())
}
