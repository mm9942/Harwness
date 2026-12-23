//! One disposable public Onion ingress with real root launchers.
//! The external controller owns the launchers, state paths and cgroups.
//! It supplies `HARW_FIXTURE_OWNER_HOST_DIR` and `HARW_FIXTURE_OWNER_HOST_TERMINAL_CGROUP`.
//! After reading `bootstrap.json`, it publishes the two gateway configs
//! and the matching `ready` nonce in the private fixture directory.

#![cfg(all(
    target_os = "linux",
    feature = "onion-terminal",
    feature = "onion-operator-command"
))]
#![recursion_limit = "256"]

use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
use harw_fsutil::{AtomicWriteOptions, OpenMode, open_nofollow, write_atomic};
use harw_node_listener::{
    DeviceRecord, DeviceRegistry, IdentityMapper, ListenerError, MapFuture, NodeListener,
    RegistryIdentityMapper,
};
use harw_node_transport::{
    AuthenticatedPeer, LocalNode, ML_DSA_65_SIGNATURE_LEN, NodeIdentity, NodeSigner,
    NodeTransportServer, PinnedPeers, ServerOptions, SignFuture, SignerError,
    TranscriptWrappedSigner, TranscriptWrappedVerifier, node_key_fingerprint,
};
use harw_onion::{OnionClientConfig, OnionServer, OnionServerConfig};
use harw_session_host::approvals::MemoryApprovals;
use harw_session_host::driver::{
    CancelSignal, DriverFuture, EventSink, Setting, TurnDriver, TurnInput, TurnOutcome,
};
use harw_session_host::replay::MemoryTranscripts;
use harw_session_host::{ClientIdentity, ConnectionId, HostConfig, HostError, SessionHost};
use harw_session_remote::operator_command::{self as command, Channel, CommandState};
use harw_session_remote::terminal::{
    OpenIntent, TerminalConnection, TerminalEvent, TerminalSize, TerminalSnapshot, TerminalState,
};
use harw_session_remote::{
    ConnectCancellation, ConnectFailure, ConnectFailureKind, ConnectStage, ConnectionProfile,
    OnionConnector,
};
use harw_session_ws::WsLimits;
use harw_terminal::{TerminalService, operator_command::OperatorCommandService};
use harw_types::{DeviceId, NodeId, PermissionTier, SessionId, TenantId};
use serde_json::json;
use tokio::time::{Instant, sleep, timeout, timeout_at};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const OWNER: &str = "fixture-owner";
const OTHER_OWNER: &str = "fixture-other-owner";
const DEVICE: &str = "fixture-owner-device";
const OTHER_DEVICE: &str = "fixture-other-owner-device";
const TENANT: &str = "fixture-owner-tenant";
const TARGET: &str = "fixture-owner-host";
const PROFILE: &str = "owner-root";
const FIXTURE_PREFIX: &str = "harw-owner-host-fixture-";
const TURN: Duration = Duration::from_secs(30);

struct Fixture {
    root: PathBuf,
    nonce: String,
    terminal_cgroup: PathBuf,
}

impl Fixture {
    fn from_env() -> TestResult<Self> {
        let path = |name| -> TestResult<PathBuf> {
            Ok(std::env::var_os(name)
                .ok_or_else(|| format!("missing {name}"))?
                .into())
        };
        let root = path("HARW_FIXTURE_OWNER_HOST_DIR")?;
        let terminal_cgroup = path("HARW_FIXTURE_OWNER_HOST_TERMINAL_CGROUP")?;
        let name = root
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or("invalid fixture path")?;
        let nonce = name
            .strip_prefix(FIXTURE_PREFIX)
            .ok_or("invalid fixture directory prefix")?;
        if nonce.len() != 32
            || !nonce
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || root != Path::new("/root").join(name)
            || root.canonicalize()? != root
            || rustix::process::getuid().as_raw() != 0
            || rustix::process::geteuid().as_raw() != 0
            || terminal_cgroup.canonicalize()? != terminal_cgroup
            || !terminal_cgroup.starts_with("/sys/fs/cgroup")
            || terminal_cgroup
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                != Some("terminal")
            || terminal_cgroup
                .parent()
                .and_then(Path::file_name)
                .and_then(std::ffi::OsStr::to_str)
                != Some(name)
        {
            return Err(
                "real root and a canonical disposable Owner host fixture are required".into(),
            );
        }
        let metadata = fs::symlink_metadata(&root)?;
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o777 != 0o700 {
            return Err("Owner host fixture root must be protected mode 0700".into());
        }
        Ok(Self {
            nonce: nonce.to_owned(),
            root,
            terminal_cgroup,
        })
    }

    async fn controllers_ready(&self, pin: [u8; 32]) -> TestResult {
        let output = self.root.join("bootstrap.json");
        if output.try_exists()? {
            return Err("fixture bootstrap must be fresh".into());
        }
        write_atomic(
            &output,
            &serde_json::to_vec(&json!({
                "version": 1, "nonce": self.nonce, "tenant": TENANT, "owner_device": DEVICE,
                "owner_node": OWNER, "key_fingerprint": pin, "target_node": TARGET,
            }))?,
            AtomicWriteOptions::private(),
        )?;
        timeout(TURN, async {
            loop {
                match open_nofollow(&self.root.join("ready"), OpenMode::read_only()) {
                    Ok(file) => {
                        let metadata = file.metadata()?;
                        let mut signal = String::new();
                        if !metadata.is_file()
                            || metadata.uid() != 0
                            || metadata.nlink() != 1
                            || metadata.mode() & 0o222 != 0
                            || metadata.len() > 33
                        {
                            return Err("fixture readiness must be immutable and root-owned".into());
                        }
                        file.take(34).read_to_string(&mut signal)?;
                        return if signal.trim_end() == self.nonce {
                            Ok(())
                        } else {
                            Err("controller replied with a different fixture nonce".into())
                        };
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        sleep(Duration::from_millis(50)).await;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        })
        .await?
    }

    fn terminal_populated(&self) -> TestResult<bool> {
        let events = fs::read_to_string(self.terminal_cgroup.join("cgroup.events"))?;
        match events.lines().find(|line| line.starts_with("populated ")) {
            Some("populated 1") => Ok(true),
            Some("populated 0") => Ok(false),
            _ => Err("fixture terminal cgroup lacks a kernel population result".into()),
        }
    }
}

struct FixtureSigner(PqdsaKeyPair);

impl NodeSigner for FixtureSigner {
    fn sign<'a>(&'a self, message: &'a [u8]) -> SignFuture<'a> {
        Box::pin(async move {
            let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
            let size = self
                .0
                .sign(message, &mut signature)
                .map_err(|_| SignerError::new("fixture signing failed"))?;
            signature.truncate(size);
            Ok(signature)
        })
    }
}

fn node(name: &str) -> TestResult<LocalNode> {
    let key =
        PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).map_err(|_| "fixture key generation failed")?;
    let identity = NodeIdentity {
        node_id: NodeId::try_from_str(name)?,
        public_key: key.public_key().as_ref().to_vec(),
        key_ref: format!("owner-host-fixture/{name}"),
    };
    Ok(LocalNode::new(
        identity,
        Arc::new(TranscriptWrappedSigner::new(FixtureSigner(key))),
    ))
}

struct FixtureEnrollment {
    registry: RegistryIdentityMapper,
    pins: HashMap<NodeId, [u8; 32]>,
    pins_path: PathBuf,
    pins_bytes: Vec<u8>,
}

impl FixtureEnrollment {
    fn pins_current(&self) -> bool {
        let Ok(file) = open_nofollow(&self.pins_path, OpenMode::read_only()) else {
            return false;
        };
        let mut bytes = Vec::new();
        file.take((self.pins_bytes.len() + 1) as u64)
            .read_to_end(&mut bytes)
            .is_ok()
            && bytes == self.pins_bytes
    }

    fn current(&self, identity: &ClientIdentity) -> bool {
        let Some(pin) = identity.authenticated_key_fingerprint else {
            return false;
        };
        identity
            .authenticated_node
            .as_ref()
            .and_then(|node| self.pins.get(node))
            == Some(&pin)
            && self.pins_current()
            && self.registry.enrolled_human_identity(identity)
    }
}

impl IdentityMapper for FixtureEnrollment {
    fn map(&self, peer: &AuthenticatedPeer, connection: ConnectionId) -> MapFuture<'_> {
        let mapped = self.registry.map(peer, connection);
        let pin = self.pins.get(&peer.node_id).copied();
        Box::pin(async move {
            let mut identity = mapped.await?;
            if pin.is_none() || !self.pins_current() {
                return Err(ListenerError::UnknownPeer);
            }
            identity.authenticated_key_fingerprint = pin;
            Ok(identity)
        })
    }

    fn terminal_identity_current(&self, identity: &ClientIdentity) -> bool {
        self.current(identity)
    }
    fn operator_command_identity_current(&self, identity: &ClientIdentity) -> bool {
        self.current(identity)
    }

    fn with_human_policy(
        &self,
        write: &mut dyn FnMut() -> Result<(), harw_protocol::PortError>,
    ) -> Result<(), harw_protocol::PortError> {
        let _policy = self.registry.try_lock_human_policy()?;
        write()
    }
}

// SessionHost is required by the authenticated listener. The fixture has no
// model or turn authority, so any attempt to use that lane fails closed.
struct NoTurns;

impl TurnDriver for NoTurns {
    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Box::pin(async { Err(HostError::NotImplemented("fixture session creation")) })
    }

    fn run_turn(
        &self,
        _: TurnInput,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async { Err(HostError::NotImplemented("fixture turns")) })
    }

    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async { Err(HostError::NotImplemented("fixture approvals")) })
    }

    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        Box::pin(async { Err(HostError::NotImplemented("fixture settings")) })
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

fn key_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn enroll(
    path: &Path,
    owner: &LocalNode,
    other: &LocalNode,
) -> TestResult<(FixtureEnrollment, PinnedPeers)> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    let registry = DeviceRegistry::new(path);
    let mut transport_pins = PinnedPeers::new();
    let mut pins = HashMap::new();
    let mut rows = Vec::new();
    for (node, device) in [(owner, DEVICE), (other, OTHER_DEVICE)] {
        registry.enroll(&DeviceRecord {
            node_id: node.node_id().clone(),
            device: DeviceId::try_from_str(device)?,
            tenant: TenantId::try_from_str(TENANT)?,
            tier: PermissionTier::Owner,
            revoked: false,
            label: device.into(),
            approve_optin: false,
        })?;
        transport_pins.pin_identity(&node.identity)?;
        pins.insert(
            node.node_id().clone(),
            node_key_fingerprint(&node.identity.public_key)
                .ok_or("invalid fixture enrollment pin")?,
        );
        rows.push(format!(
            "{}|{}\n",
            node.node_id(),
            key_hex(&node.identity.public_key)
        ));
    }
    let pins_path = path.join("node-peers.conf");
    let pins_bytes = rows.concat().into_bytes();
    write_atomic(&pins_path, &pins_bytes, AtomicWriteOptions::private())?;
    Ok((
        FixtureEnrollment {
            registry: RegistryIdentityMapper::new(path),
            pins,
            pins_path,
            pins_bytes,
        },
        transport_pins,
    ))
}

fn denied<T>(result: Result<T, ConnectFailure>) -> TestResult {
    match result {
        Err(error)
            if matches!(
                error.kind(),
                ConnectFailureKind::AuthorityDenied | ConnectFailureKind::AuthorityRevoked
            ) && matches!(
                error.stage(),
                ConnectStage::Upgrade
                    | ConnectStage::TerminalHello
                    | ConnectStage::OperatorCommandHello
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(format!("expected authenticated Owner refusal, got {error}").into()),
        Ok(_) => Err("an unauthorized fixture caller reached an Owner service".into()),
    }
}

async fn deny_routes(client: &OnionConnector, profile: &ConnectionProfile) -> TestResult {
    let cancel = ConnectCancellation::new();
    denied(Box::pin(client.connect_terminal(profile, &cancel)).await)?;
    denied(Box::pin(client.connect_operator_command(profile, &cancel)).await)
}

async fn run_command(client: &OnionConnector, profile: &ConnectionProfile) -> TestResult {
    let mut link =
        Box::pin(client.connect_operator_command(profile, &ConnectCancellation::new())).await?;
    assert_eq!(link.node().as_str(), TARGET);
    let [ready] = link.profiles() else {
        return Err("expected one ready Owner command profile".into());
    };
    assert_eq!(
        (
            ready.id.as_str(),
            ready.account.as_str(),
            ready.cwd.as_str()
        ),
        (PROFILE, "root", "/root")
    );
    assert_eq!(ready.argv, ["/usr/bin/id"]);
    let mut intent = command::Intent::new(
        link.node().clone(),
        PROFILE.into(),
        "/root".into(),
        ready.argv.clone(),
    )?;
    let mut status = link.submit(&mut intent).await?;
    let mut stdout = Vec::new();
    while link.is_streaming() {
        match link.next_event().await? {
            command::Event::Output(block) => {
                assert_eq!(block.channel, Channel::Stdout);
                assert_eq!(block.offset, stdout.len() as u64);
                stdout.extend(block.bytes);
                assert!(stdout.len() <= 4096);
            }
            command::Event::Finished(final_status) => status = final_status,
            _ => return Err("unexpected Owner command stream event".into()),
        }
    }
    assert_eq!(status.state, CommandState::Exited);
    assert_eq!(status.profile, PROFILE);
    assert_eq!(status.cwd, "/root");
    assert_eq!(status.exit_code, Some(0));
    assert_eq!(&status.receipt, intent.receipt());
    assert_eq!(status.stdout_bytes, stdout.len() as u64);
    assert_eq!(status.stderr_bytes, 0);
    assert!(!status.stdout_truncated && !status.stderr_truncated);
    assert!(
        std::str::from_utf8(&stdout)?
            .split_ascii_whitespace()
            .any(|field| field == "uid=0(root)")
    );
    Ok(())
}

async fn expect_terminal(
    link: &mut TerminalConnection,
    accept: impl Fn(TerminalEvent) -> Option<TerminalSnapshot>,
) -> TestResult<TerminalSnapshot> {
    timeout(TURN, async {
        loop {
            let event = link.next_event().await?;
            if matches!(
                event,
                TerminalEvent::Refused(_) | TerminalEvent::OutputGap { .. }
            ) {
                return Err(format!("terminal refused or lost fixture output: {event:?}").into());
            }
            if let Some(snapshot) = accept(event) {
                return Ok(snapshot);
            }
        }
    })
    .await?
}

async fn expect_output(
    link: &mut TerminalConnection,
    expected: &str,
    input_len: usize,
) -> TestResult<u64> {
    timeout(TURN, async {
        let mut output = Vec::new();
        let mut consumed = false;
        let mut end = 0;
        loop {
            match link.next_event().await? {
                TerminalEvent::Output(block) => {
                    end = block.offset + block.bytes.len() as u64;
                    output.extend(block.bytes);
                    assert!(output.len() <= 256 * 1024);
                }
                TerminalEvent::InputConsumed { bytes, .. } if bytes == input_len => consumed = true,
                TerminalEvent::InputConsumed { .. } => {
                    return Err("incomplete terminal fixture input".into());
                }
                event => return Err(format!("terminal fixture output stopped: {event:?}").into()),
            }
            if consumed
                && output
                    .windows(expected.len())
                    .any(|window| window == expected.as_bytes())
            {
                return Ok(end);
            }
        }
    })
    .await?
}

async fn run_terminal(
    fixture: &Fixture,
    client: &OnionConnector,
    profile: &ConnectionProfile,
) -> TestResult {
    assert!(
        !fixture.terminal_populated()?,
        "expected an empty dedicated fixture cgroup"
    );
    let cancel = ConnectCancellation::new();
    let mut link = Box::pin(client.connect_terminal(profile, &cancel)).await?;
    assert_eq!(link.authenticated_node().as_str(), TARGET);
    let [ready] = link.profiles() else {
        return Err("expected one ready Owner terminal profile".into());
    };
    assert_eq!(
        (ready.id.as_str(), ready.account.as_str()),
        (PROFILE, "root")
    );
    let mut intent = OpenIntent::new(
        PROFILE,
        TerminalSize {
            rows: 24,
            cols: 120,
        },
    )?;
    link.begin_open(&mut intent).await?;
    let opened = expect_terminal(&mut link, |event| match event {
        TerminalEvent::Opened(snapshot) => Some(snapshot),
        _ => None,
    })
    .await?;
    assert_eq!(opened.state, TerminalState::Attached);
    assert_eq!(opened.profile, PROFILE);
    assert!(intent.matches_receipt(&opened.open_request_id, &opened.profile));
    assert!(fixture.terminal_populated()?);

    let marker = fixture.root.join("terminal-written-marker");
    let path = marker.to_str().ok_or("fixture marker path is not UTF-8")?;
    let nonce = &fixture.nonce;
    let input = format!(
        "set -o noclobber; umask 077; test \"$(/usr/bin/id -u)\" = 0 && test \"$(/usr/bin/pwd -P)\" = /root && printf '%s%s' 'file-' '{nonce}' > '{path}' && printf '\\n%s%s\\n' 'opened-' '{nonce}'\n"
    );
    link.send_input(input.as_bytes()).await?;
    let output_offset = expect_output(&mut link, &format!("opened-{nonce}"), input.len()).await?;
    let file = open_nofollow(&marker, OpenMode::read_only())?;
    let metadata = file.metadata()?;
    assert!(
        metadata.is_file() && metadata.uid() == 0 && metadata.gid() == 0 && metadata.nlink() == 1
    );
    assert_eq!(metadata.mode() & 0o777, 0o600);
    let mut bytes = Vec::new();
    file.take(128).read_to_end(&mut bytes)?;
    assert_eq!(bytes, format!("file-{nonce}").as_bytes());

    link.begin_detach().await?;
    let detached = expect_terminal(&mut link, |event| match event {
        TerminalEvent::Detached(snapshot) => Some(snapshot),
        _ => None,
    })
    .await?;
    assert_eq!(detached.state, TerminalState::Detached);
    assert_eq!(detached.handle.id, opened.handle.id);
    drop(link);

    let mut reattached = Box::pin(client.connect_terminal(profile, &cancel)).await?;
    reattached
        .begin_attach(&detached.handle, output_offset)
        .await?;
    let resumed = expect_terminal(&mut reattached, |event| match event {
        TerminalEvent::Attached(snapshot) => Some(snapshot),
        _ => None,
    })
    .await?;
    assert_eq!(resumed.handle.id, detached.handle.id);
    assert!(resumed.handle.epoch > detached.handle.epoch);
    let read = format!("printf '\\n%s%s\\n' 'readback-' \"$(/usr/bin/cat '{path}')\"\n");
    reattached.send_input(read.as_bytes()).await?;
    let _ = expect_output(
        &mut reattached,
        &format!("readback-file-{nonce}"),
        read.len(),
    )
    .await?;
    fs::remove_file(marker)?;

    let registry = DeviceRegistry::new(&fixture.root.join("enrollment"));
    let device = DeviceId::try_from_str(DEVICE)?;
    let changed = registry.set_tier(&device, PermissionTier::Operator)?;
    assert_eq!(changed.before.tier, PermissionTier::Owner);
    assert_eq!(changed.after.tier, PermissionTier::Operator);
    deny_routes(client, profile).await?;
    timeout(TURN, async {
        while fixture.terminal_populated()? {
            sleep(Duration::from_millis(50)).await;
        }
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    assert_eq!(registry.mark_revoked(&device)?, 1);
    deny_routes(client, profile).await?;
    drop(reattached);
    Ok(())
}

#[ignore = "requires ROOT's disposable Owner launchers, cgroup and live public Tor controller"]
#[tokio::test(flavor = "multi_thread")]
async fn exact_owner_uses_real_root_terminal_and_commands_over_public_onion() -> TestResult {
    let fixture = Fixture::from_env()?;
    let target = node(TARGET)?;
    let owner = node(OWNER)?;
    let other = node(OTHER_OWNER)?;
    let (enrolled, transport_pins) = enroll(&fixture.root.join("enrollment"), &owner, &other)?;
    let pin = enrolled
        .pins
        .get(owner.node_id())
        .copied()
        .ok_or("missing fixture grant fingerprint")?;
    fixture.controllers_ready(pin).await?;

    let host_state = fixture.root.join("session-host");
    fs::DirBuilder::new().mode(0o700).create(&host_state)?;
    let host = Arc::new(SessionHost::open(
        HostConfig::new(host_state),
        Arc::new(NoTurns),
        Arc::new(MemoryTranscripts::new()),
        Arc::new(MemoryApprovals::new()),
    )?);
    let server = NodeTransportServer::new(
        target.clone(),
        Arc::new(TranscriptWrappedVerifier::new(transport_pins)),
        ServerOptions::default(),
    )?;
    let listener = NodeListener::new(server, host, Arc::new(enrolled), WsLimits::default())
        .with_terminal(TerminalService::from_file(
            &fixture.root.join("terminal-gateway.json"),
        )?)?
        .with_operator_commands(OperatorCommandService::from_file(
            &fixture.root.join("commands-gateway.json"),
        )?)?;
    let _activation = listener.activate_accepted()?;
    let intake = listener.intake();
    let server_config = OnionServerConfig::new(
        fixture.root.join("onion-state"),
        fixture.root.join("onion-cache"),
    );
    let locator = OnionServer::provision_identity(&server_config)?;
    let deadline = Instant::now() + Duration::from_secs(360);
    let publisher = timeout_at(
        deadline,
        OnionServer::launch_verified(
            server_config,
            |_| {},
            move |stream| {
                let intake = intake.clone();
                async move {
                    let _ = intake.serve_onion(stream, Duration::from_secs(8)).await;
                }
            },
        ),
    )
    .await??;

    let outcome = async {
        if !publisher.wait_reachable(deadline.saturating_duration_since(Instant::now())).await {
            return Err("the fixture Onion descriptor did not publish".into());
        }
        let profile = ConnectionProfile::from_json(&json!({
            "version": 1, "label": TARGET, "server_node_id": TARGET,
            "server_public_key_hex": key_hex(&target.identity.public_key), "onion": locator.to_string(),
        }).to_string())?;
        let mut target_pin = PinnedPeers::new();
        target_pin.pin_identity(&target.identity)?;
        let verifier = Arc::new(TranscriptWrappedVerifier::new(target_pin));
        let owner = OnionConnector::launch(owner, verifier.clone(), &OnionClientConfig::new(
            fixture.root.join("client-state"), fixture.root.join("client-cache")))?;
        let other = OnionConnector::with_client(other, verifier, owner.onion_client_owner());
        run_command(&owner, &profile).await?;
        deny_routes(&other, &profile).await?;
        run_terminal(&fixture, &owner, &profile).await?;
        Ok(())
    }.await;
    timeout(TURN, publisher.stop_and_join()).await?;
    outcome
}
