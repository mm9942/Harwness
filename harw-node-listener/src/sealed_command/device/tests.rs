use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use harw_cloud_files::FileEnd;
use harw_protocol::cloud_files_v2::{HostRefusal, RunCommand, RunMode};
use harw_protocol::operator_command::{CommandSpec, CommandState, CommandStatus, Receipt, Refusal};
use harw_protocol::session_wire::{GatewayListenerInfo, ListenerKind};
use harw_session_host::approvals::MemoryApprovals;
use harw_session_host::driver::{
    CancelSignal, DriverFuture, EventSink, Setting, TurnDriver, TurnInput, TurnOutcome,
};
use harw_session_host::replay::MemoryTranscripts;
use harw_session_host::{HostConfig, HostError, caps_for_tier};
use harw_session_ws::WsLimits;
use harw_terminal::operator_command::{
    OperatorCommandAccess, OperatorCommandIdentity, OperatorCommandService,
};
use harw_types::{
    ApprovalActor, AuthStrength, DeviceId, IngressSurface, NodeId, PermissionTier, Principal,
    PrincipalKind, SessionId, TenantId, TrustZone,
};

use super::*;
use crate::{IdentityMapper, ListenerError, MapFuture, NODE_LISTENER};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const KEY: [u8; 32] = [7; 32];

struct NoTurns;

impl TurnDriver for NoTurns {
    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        no_turn()
    }
    fn run_turn(
        &self,
        _: TurnInput,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        no_turn()
    }
    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        no_turn()
    }
    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        no_turn()
    }
    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

fn no_turn<T: 'static>() -> DriverFuture<'static, T> {
    Box::pin(async { Err(HostError::Revoked) })
}

/// Answers every peer with the same enrolment.
struct Enrolment {
    /// `None`: no such device.
    identity: Option<ClientIdentity>,
    /// Whether the answer belongs to the asked connection.
    same_connection: bool,
    current: AtomicBool,
}

impl Enrolment {
    fn of(identity: Option<ClientIdentity>) -> Arc<Self> {
        Arc::new(Self {
            identity,
            same_connection: true,
            current: AtomicBool::new(true),
        })
    }
}

impl IdentityMapper for Enrolment {
    fn map(&self, _: &AuthenticatedPeer, connection: ConnectionId) -> MapFuture<'_> {
        Box::pin(async move {
            let mut identity = self.identity.clone().ok_or(ListenerError::UnknownPeer)?;
            if self.same_connection {
                identity.connection = connection;
            }
            Ok(identity)
        })
    }

    fn operator_command_identity_current(&self, _: &ClientIdentity) -> bool {
        self.current.load(Ordering::SeqCst)
    }
}

fn principal(kind: PrincipalKind, tier: PermissionTier) -> Principal {
    Principal::trusted_ingress(kind, "device:phone", IngressSurface::Gateway, tier)
}

fn identity(tier: PermissionTier) -> TestResult<ClientIdentity> {
    Ok(ClientIdentity {
        principal: principal(PrincipalKind::Human, tier),
        tenant: Some(TenantId::try_from_str("tenant")?),
        caps: caps_for_tier(tier),
        device: Some(DeviceId::try_from_str("phone")?),
        authenticated_node: Some(NodeId::try_from_str("phone-node")?),
        authenticated_key_fingerprint: Some(KEY),
        actor: ApprovalActor::Operator { id: "phone".into() },
        label: "phone".into(),
        zone: TrustZone::Remote,
        strength: AuthStrength::MutualTls,
        // Never one of `ConnectionId::next`.
        connection: ConnectionId(u64::MAX),
        agent: None,
    })
}

fn sender() -> TestResult<HostPeer> {
    Ok(HostPeer {
        tenant: "tenant".into(),
        device: "phone".into(),
        end: FileEnd {
            node: NodeId::try_from_str("phone-node")?,
            fingerprint: KEY,
        },
    })
}

struct Gateway {
    handler: Arc<UpgradeHandler>,
    _dir: tempfile::TempDir,
}

fn gateway(mapper: Arc<Enrolment>) -> TestResult<Gateway> {
    let dir = tempfile::tempdir()?;
    let host = Arc::new(SessionHost::open(
        HostConfig::new(dir.path().to_owned()),
        Arc::new(NoTurns),
        Arc::new(MemoryTranscripts::new()),
        Arc::new(MemoryApprovals::new()),
    )?);
    Ok(Gateway {
        handler: Arc::new(UpgradeHandler::new(host, mapper, WsLimits::default())),
        _dir: dir,
    })
}

fn visit(
    host: &Arc<SessionHost>,
    identity: ClientIdentity,
) -> (DeviceVisit, watch::Receiver<bool>) {
    let (open, closed) = watch::channel(false);
    let visit = DeviceVisit {
        host: Arc::clone(host),
        identity,
        _open: open,
        _fence: Arc::default(),
    };
    (visit, closed)
}

#[tokio::test]
async fn only_the_exact_sender_is_the_caller() -> TestResult {
    let enrolled = gateway(Enrolment::of(Some(identity(PermissionTier::Operator)?)))?;
    let found = device(&enrolled.handler, false, &sender()?).await;
    let (_, found) = found.ok_or("the enrolled device is expected")?;
    assert_eq!(found.authenticated_key_fingerprint, Some(KEY));
    assert_ne!(found.connection, ConnectionId(u64::MAX));

    let mut other_node = sender()?;
    other_node.end.node = NodeId::try_from_str("other-node")?;
    let changes: [(&str, HostPeer); 5] = [
        (
            "tenant",
            HostPeer {
                tenant: "other".into(),
                ..sender()?
            },
        ),
        (
            "device",
            HostPeer {
                device: "other".into(),
                ..sender()?
            },
        ),
        ("node", other_node),
        ("other key", with_key([8; 32])?),
        ("zero key", with_key([0; 32])?),
    ];
    for (name, sender) in changes {
        let found = device(&enrolled.handler, false, &sender).await;
        assert!(found.is_none(), "{name}");
    }
    Ok(())
}

fn with_key(fingerprint: [u8; 32]) -> TestResult<HostPeer> {
    let mut sender = sender()?;
    sender.end.fingerprint = fingerprint;
    Ok(sender)
}

#[tokio::test]
async fn another_enrolment_is_refused() -> TestResult {
    let nobody = gateway(Enrolment::of(None))?;
    assert!(
        device(&nobody.handler, false, &sender()?).await.is_none(),
        "unknown device"
    );

    let changes: [(&str, fn(&mut ClientIdentity)); 5] = [
        ("unpinned key", |identity| {
            identity.authenticated_key_fingerprint = None;
        }),
        ("local", |identity| identity.zone = TrustZone::Local),
        ("model", |identity| {
            identity.principal = principal(PrincipalKind::Model, PermissionTier::Owner);
        }),
        ("tenant", |identity| identity.tenant = None),
        ("device", |identity| identity.device = None),
    ];
    for (name, change) in changes {
        let mut identity = identity(PermissionTier::Operator)?;
        change(&mut identity);
        let gateway = gateway(Enrolment::of(Some(identity)))?;
        let found = device(&gateway.handler, false, &sender()?).await;
        assert!(found.is_none(), "{name}");
    }

    let zero = ClientIdentity {
        authenticated_key_fingerprint: Some([0; 32]),
        ..identity(PermissionTier::Operator)?
    };
    let zero = gateway(Enrolment::of(Some(zero)))?;
    let found = device(&zero.handler, false, &with_key([0; 32])?).await;
    assert!(found.is_none(), "zero key on both sides");

    let foreign = gateway(Arc::new(Enrolment {
        identity: Some(identity(PermissionTier::Operator)?),
        same_connection: false,
        current: AtomicBool::new(true),
    }))?;
    let found = device(&foreign.handler, false, &sender()?).await;
    assert!(found.is_none(), "connection");
    Ok(())
}

#[tokio::test]
async fn an_owner_host_needs_the_owner_role() -> TestResult {
    for (tier, expected) in [
        (PermissionTier::Operator, false),
        (PermissionTier::Owner, true),
    ] {
        let gateway = gateway(Enrolment::of(Some(identity(tier)?)))?;
        let found = device(&gateway.handler, true, &sender()?).await;
        assert_eq!(found.is_some(), expected);
    }
    Ok(())
}

#[tokio::test]
async fn a_revoked_device_loses_new_and_present_visits() -> TestResult {
    let gateway = gateway(Enrolment::of(Some(identity(PermissionTier::Operator)?)))?;
    let handler = &gateway.handler;
    let found = device(handler, false, &sender()?).await;
    let (_, identity) = found.ok_or("the enrolled device is expected")?;
    let (visit, _closed) = visit(&handler.host, identity);
    assert!(visit.is_current());

    handler
        .host
        .revoke_device(&DeviceId::try_from_str("phone")?);
    assert!(!visit.is_current());
    assert!(device(handler, false, &sender()?).await.is_none());
    Ok(())
}

#[tokio::test]
async fn a_visit_stays_open_as_long_as_somebody_holds_its_check() -> TestResult {
    let gateway = gateway(Enrolment::of(None))?;
    let (visit, closed) = visit(&gateway.handler.host, identity(PermissionTier::Operator)?);
    let connected = move || visit.is_current();
    assert!(connected());
    assert!(closed.has_changed().is_ok());
    drop(connected);
    assert!(closed.has_changed().is_err());
    Ok(())
}

#[tokio::test]
async fn without_commands_or_gateway_there_is_no_port() -> TestResult {
    let gateway = gateway(Enrolment::of(Some(identity(PermissionTier::Owner)?)))?;
    let lease = listener(&gateway.handler.host)?;
    let admission = Arc::new(OnceLock::new());
    assert!(admission.set(lease.admission()).is_ok());
    let commands = DeviceCommands {
        handler: Arc::downgrade(&gateway.handler),
        admission,
    };
    assert!(commands.port(&sender()?).await.is_none());
    drop(gateway);
    assert!(commands.handler.upgrade().is_none());
    assert!(commands.port(&sender()?).await.is_none());
    Ok(())
}

fn listener(host: &SessionHost) -> TestResult<harw_session_host::listeners::ListenerLease> {
    Ok(host.register_listener_scoped(GatewayListenerInfo {
        name: NODE_LISTENER.to_owned(),
        kind: ListenerKind::Node,
        address: "accepted-stream".into(),
        enabled: true,
    })?)
}

// --- With the real service of the disposable C1 fixture -------------------

const PROFILE: &str = "fleet-printf";
const FOLDER: &str = "fixture-cwd";
const TEXT: &str = "harw-fleet-fixture";
const FIXTURE_KEY: [u8; 32] = [82; 32];

fn argv(text: &str) -> Vec<String> {
    vec!["/usr/bin/printf".into(), text.into()]
}

/// A request of the fixture profile with a digest that fits its content.
fn request(node: &NodeId, number: u32, text: &str) -> TestResult<(CommandSpec, Receipt)> {
    let spec = CommandSpec {
        node: node.clone(),
        profile: PROFILE.into(),
        cwd: FOLDER.into(),
        argv: argv(text),
    };
    let digest = spec.digest().map_err(|error| format!("{error:?}"))?;
    let receipt = Receipt {
        request_id: format!("{number:032x}"),
        digest,
    };
    Ok((spec, receipt))
}

fn start(
    port: &Arc<dyn HostCommandPort>,
    receipt: &Receipt,
    text: &str,
) -> Result<CommandStatus, HostRefusal> {
    let command = RunCommand::Argv { argv: argv(text) };
    port.start(receipt, PROFILE, FOLDER, &command)
        .map(|output| output.status)
}

async fn finished(lookup: &OperatorCommandAccess, receipt: &Receipt) -> TestResult<CommandStatus> {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let status = lookup
            .status(receipt)
            .map_err(|error| format!("fixture receipt: {error:?}"))?;
        if status.state.is_final() {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err("the fixture command did not end".into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
#[ignore = "requires the disposable C1 fixture of the operator command tests"]
async fn both_routes_share_one_journal_and_one_right() -> TestResult {
    let path =
        std::env::var_os("HARW_C1_FLEET_FIXTURE_CONFIG").ok_or("fixture config is required")?;
    let service = OperatorCommandService::from_file(std::path::Path::new(&path))?;
    let node = service.node().clone();
    let tenant = TenantId::try_from_str("fleet-tenant")?;
    let phone = DeviceId::try_from_str("fleet-device")?;
    let phone_node = NodeId::try_from_str("fleet-device-node")?;
    let ingress = || {
        let identity = OperatorCommandIdentity {
            tenant: tenant.clone(),
            device: phone.clone(),
            peer_node: phone_node.clone(),
            key_fingerprint: FIXTURE_KEY,
            node: node.clone(),
        };
        service
            .admit(identity, Arc::new(|| true))
            .map_err(|error| format!("fixture admission: {error:?}"))
    };
    let mapper = Enrolment::of(Some(ClientIdentity {
        tenant: Some(tenant.clone()),
        device: Some(phone.clone()),
        authenticated_node: Some(phone_node.clone()),
        authenticated_key_fingerprint: Some(FIXTURE_KEY),
        ..identity(PermissionTier::Operator)?
    }));
    let gateway = gateway(Arc::clone(&mapper))?;
    assert!(gateway.handler.commands.set(Arc::clone(&service)).is_ok());
    let sender = HostPeer {
        tenant: tenant.as_str().into(),
        device: phone.as_str().into(),
        end: FileEnd {
            node: phone_node.clone(),
            fingerprint: FIXTURE_KEY,
        },
    };
    let commands = DeviceCommands {
        handler: Arc::downgrade(&gateway.handler),
        admission: Arc::new(OnceLock::new()),
    };
    assert!(commands.port(&sender).await.is_none(), "not activated");
    let lease = listener(&gateway.handler.host)?;
    assert!(commands.admission.set(lease.admission()).is_ok());
    let port = commands.port(&sender).await.ok_or("port expected")?;
    let lookup = ingress()?;

    let rows = port.profiles().map_err(|error| format!("{error:?}"))?;
    assert!(rows.iter().any(|row| row.id == PROFILE));
    assert!(
        rows.iter()
            .all(|row| matches!(row.mode, RunMode::Argv { .. }))
    );

    // Started on the ingress, so the port only reports its end.
    let (spec, first) = request(&node, 0xd101, TEXT)?;
    let submission = ingress()?
        .submit(spec, first.clone())
        .map_err(|error| format!("fixture start: {error:?}"))?;
    assert!(submission.run.is_some());
    let ended = finished(&lookup, &first).await?;
    assert_eq!(ended.state, CommandState::Exited);
    assert_eq!(start(&port, &first, TEXT), Ok(ended));
    // The same id for another content.
    let (_, other) = request(&node, 0xd101, "other")?;
    assert_eq!(start(&port, &other, "other"), Err(HostRefusal::Conflict));

    // Started on the port, so the ingress starts nothing.
    let (spec, second) = request(&node, 0xd102, TEXT)?;
    let started = start(&port, &second, TEXT).map_err(|error| format!("{error:?}"))?;
    assert_eq!(started.receipt, second);
    let replay = ingress()?
        .submit(spec, second.clone())
        .map_err(|error| format!("fixture replay: {error:?}"))?;
    assert!(replay.run.is_none());
    // The command outlives the port of its message.
    drop(port);
    let ended = finished(&lookup, &second).await?;
    assert_eq!(ended.state, CommandState::Exited);
    assert_eq!(ended.stdout_bytes, TEXT.len() as u64);

    let port = commands.port(&sender).await.ok_or("port expected")?;
    let (_, withdrawn) = request(&node, 0xd103, TEXT)?;
    let line = RunCommand::Shell { line: "id".into() };
    let refused = port.start(&withdrawn, PROFILE, FOLDER, &line);
    assert_eq!(refused.err(), Some(HostRefusal::NotShared));
    mapper.current.store(false, Ordering::SeqCst);
    assert_eq!(start(&port, &withdrawn, TEXT), Err(HostRefusal::NotShared));
    assert_eq!(lookup.status(&withdrawn), Err(Refusal::NotFound));
    mapper.current.store(true, Ordering::SeqCst);

    // The right ends with the listener of this gateway.
    drop(lease);
    let (_, late) = request(&node, 0xd104, TEXT)?;
    assert!(start(&port, &late, TEXT).is_err());
    assert_eq!(lookup.status(&late), Err(Refusal::NotFound));
    Ok(())
}
