//! Admission, commit order and visibility with a scripted request list.
//! Synthetic ids and temp dirs only.

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use harw_protocol::channel::ClientChannel;
use harw_protocol::device_access::{
    Ask, Choice, DecidedBy, Decision, End, Enrollment, FEATURE, Kind, Page, RequestId, State,
    Subject, Term,
};
use harw_protocol::owner_placement::OwnerPlacementLookupId;
use harw_protocol::session_wire::{
    GatewayListenerInfo, HelloParams, ListenerKind, SESSION_WIRE_MINOR,
};
use harw_protocol::{PortFuture, SessionPort};
use harw_types::{
    ApprovalActor, AuthStrength, ContentDigest, DeviceId, IngressSurface, NodeId, Principal,
    SessionId, TenantId, TrustZone,
};

use super::*;
use crate::approvals::MemoryApprovals;
use crate::driver::{
    CancelSignal, DriverFuture, EventSink, ExecutionAdmission, Setting, TurnDriver, TurnInput,
    TurnOutcome,
};
use crate::host::{
    CurrentOwnerPlacement, DirectOwnerPlacementAuthority, HostConfig, ManagedOwnerStatusPublication,
};
use crate::identity::test_identity::{scoped, uia};
use crate::replay::MemoryTranscripts;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// No test here creates a session or runs a turn.
struct QuietDriver;

impl TurnDriver for QuietDriver {
    fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn run_turn(
        &self,
        _: TurnInput,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async { Ok(TurnOutcome::Completed) })
    }

    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async { Ok(TurnOutcome::Completed) })
    }

    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

struct Fixture {
    _state: tempfile::TempDir,
    host: SessionHost,
    tenant: TenantId,
}

fn fixture() -> TestResult<Fixture> {
    let state = tempfile::tempdir()?;
    let host = SessionHost::open(
        HostConfig::new(state.path().to_path_buf()),
        Arc::new(QuietDriver),
        Arc::new(MemoryTranscripts::new()),
        Arc::new(MemoryApprovals::new()),
    )?;
    Ok(Fixture {
        _state: state,
        host,
        tenant: TenantId::try_from_str("tenant-a")?,
    })
}

impl Fixture {
    /// A freshly authenticated remote device with its own connection id.
    fn device(&self, name: &str, tier: PermissionTier) -> TestResult<ClientIdentity> {
        let mut identity = scoped(1, tier, &self.tenant);
        let id = format!("device:{name}");
        identity.principal = Principal::trusted_ingress(
            PrincipalKind::Human,
            id.clone(),
            IngressSurface::Gateway,
            tier,
        );
        identity.actor = ApprovalActor::Operator { id };
        identity.device = Some(DeviceId::try_from_str(name)?);
        identity.authenticated_node = Some(NodeId::try_from_str(format!("node-{name}"))?);
        identity.authenticated_key_fingerprint = Some([7; 32]);
        identity.zone = TrustZone::Remote;
        identity.strength = AuthStrength::MutualTls;
        Ok(identity)
    }

    /// Connect and complete hello. Also returns whether the feature was granted.
    async fn hello(
        &self,
        identity: ClientIdentity,
        requested_caps: Option<ClientCaps>,
    ) -> TestResult<(HostConnection, bool)> {
        let connection = self.host.connect(identity)?;
        let ack = connection
            .hello(HelloParams {
                client_label: "device access test".into(),
                wire_minor: SESSION_WIRE_MINOR,
                features: vec![FEATURE.into()],
                requested_caps,
            })
            .await?;
        let granted = ack.features.iter().any(|name| name == FEATURE);
        Ok((connection, granted))
    }

    async fn connect(&self, name: &str, tier: PermissionTier) -> TestResult<HostConnection> {
        let (connection, granted) = self.hello(self.device(name, tier)?, None).await?;
        assert!(granted, "the fixture must negotiate the feature");
        Ok(connection)
    }

    fn install(
        &self,
        answer: impl Fn(&Caller, Command, Commit<'_>, &Counts) -> Result<Reply, HostError>
        + Send
        + Sync
        + 'static,
    ) -> TestResult<Arc<Scripted>> {
        let provider = Arc::new(Scripted {
            counts: Counts::default(),
            answer: Box::new(answer),
        });
        self.host
            .install_device_access(Arc::clone(&provider) as Arc<dyn DeviceAccessProvider>)?;
        Ok(provider)
    }
}

#[derive(Default)]
struct Counts {
    calls: AtomicUsize,
    writes: AtomicUsize,
}

impl Counts {
    /// A list write that succeeds and is counted.
    fn write(&self, commit: Commit<'_>) -> Result<(), HostError> {
        commit(&mut || {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

type Answer =
    dyn Fn(&Caller, Command, Commit<'_>, &Counts) -> Result<Reply, HostError> + Send + Sync;

struct Scripted {
    counts: Counts,
    answer: Box<Answer>,
}

impl Scripted {
    fn calls(&self) -> usize {
        self.counts.calls.load(Ordering::SeqCst)
    }

    fn writes(&self) -> usize {
        self.counts.writes.load(Ordering::SeqCst)
    }
}

impl DeviceAccessProvider for Scripted {
    fn call(
        &self,
        caller: &Caller,
        command: Command,
        commit: Commit<'_>,
    ) -> Result<Reply, HostError> {
        self.counts.calls.fetch_add(1, Ordering::SeqCst);
        (self.answer)(caller, command, commit, &self.counts)
    }
}

fn request_id() -> Result<RequestId, HostError> {
    RequestId::parse(&"a".repeat(32)).map_err(|_| HostError::NotFound)
}

fn row_of(identity: &ClientIdentity) -> Result<Row, HostError> {
    Ok(Row {
        id: request_id()?,
        revision: NonZeroU64::MIN,
        kind: Kind::Role,
        state: State::Open,
        subject: Subject {
            device: identity.device.clone().ok_or(HostError::NotFound)?,
            node: identity
                .authenticated_node
                .clone()
                .ok_or(HostError::NotFound)?,
            label: "Phone".into(),
            key_code: format!("blake3:{}", "0f".repeat(8)),
        },
        current_role: Some(identity.principal.tier()),
        requested_role: Some(PermissionTier::Maintainer),
        assistant: None,
        current_end: None,
        proposed: Term::UntilRevoked,
        needs_membership: false,
        created_unix: 1_000,
        closes_unix: 2_000,
        decision: None,
    })
}

fn row_reply(row: Row) -> Reply {
    Reply::Row { row, profile: None }
}

fn page_reply(caller: &Caller, rows: Vec<Row>) -> Reply {
    Reply::Page(Page {
        revision: 1,
        owner: caller.owner,
        defaults: Vec::new(),
        own_role: caller.identity.principal.tier(),
        own_role_end: End::UntilRevoked,
        own_assistants: Vec::new(),
        rows,
        more: None,
    })
}

fn list() -> Command {
    Command::List {
        after: None,
        limit: 5,
    }
}

fn get() -> TestResult<Command> {
    Ok(Command::Get { id: request_id()? })
}

fn ask() -> Command {
    Command::Ask(Ask::Role {
        role: PermissionTier::Maintainer,
    })
}

fn decide() -> TestResult<Command> {
    Ok(Command::Decide {
        id: request_id()?,
        revision: NonZeroU64::MIN,
        choice: Choice::Refuse,
        review: ContentDigest::of(b"review"),
    })
}

fn owner_commands() -> TestResult<Vec<Command>> {
    Ok(vec![
        Command::Propose(Enrollment {
            label: "New phone".into(),
            node: NodeId::try_from_str("node-new")?,
            public_key_hex: "c3".repeat(1952),
        }),
        Command::Review {
            id: request_id()?,
            revision: NonZeroU64::MIN,
            choice: Choice::Refuse,
        },
        decide()?,
        Command::SetDefault {
            role: PermissionTier::Observer,
            term: Term::UntilRevoked,
            revision: 1,
        },
    ])
}

fn host_error() -> PortError {
    PortError::Transport("host error".into())
}

#[tokio::test]
async fn the_feature_needs_a_provider_and_an_authenticated_device() -> TestResult {
    let fx = fixture()?;
    let operator = PermissionTier::Operator;
    let (hidden, granted) = fx.hello(fx.device("phone", operator)?, None).await?;
    assert!(!granted);
    assert!(matches!(
        hidden.device_access(list()).await,
        Err(PortError::Denied(_))
    ));

    let provider = fx.install(|caller, _, _, _| Ok(page_reply(caller, Vec::new())))?;
    // Installing later does not extend an existing negotiation.
    assert!(matches!(
        hidden.device_access(list()).await,
        Err(PortError::Denied(_))
    ));
    let connection = fx.connect("phone", operator).await?;
    assert!(connection.device_access(list()).await.is_ok());
    assert_eq!(provider.calls(), 1);

    let (_, granted) = fx
        .hello(fx.device("phone", operator)?, Some(ClientCaps::NONE))
        .await?;
    assert!(!granted, "observe is required");
    for key in [None, Some([0; 32])] {
        let mut identity = fx.device("phone", operator)?;
        identity.authenticated_key_fingerprint = key;
        let (_, granted) = fx.hello(identity, None).await?;
        assert!(!granted, "an authenticated key is required");
    }
    let mut unnamed = fx.device("phone", operator)?;
    unnamed.device = None;
    assert!(!fx.hello(unnamed, None).await?.1);
    let mut unpinned = fx.device("phone", operator)?;
    unpinned.authenticated_node = None;
    assert!(!fx.hello(unpinned, None).await?.1);

    let mut agent = fx.host.connect(fx.device("phone", operator)?)?;
    assert!(agent.device_access_available(ClientCaps::OBSERVE));
    agent.identity.agent = uia(1, &[]).agent;
    assert!(!agent.device_access_available(ClientCaps::OBSERVE));

    let visit = fx.host.connect_client_domain(
        fx.device("phone", operator)?,
        ClientChannel::SessionQuery,
        Arc::new(|write| write()),
    )?;
    assert!(!visit.device_access_available(ClientCaps::OBSERVE));
    Ok(())
}

struct ManagedPlacement;

impl DirectOwnerPlacementAuthority for ManagedPlacement {
    fn lookup(&self, _: OwnerPlacementLookupId) -> PortFuture<'_, CurrentOwnerPlacement> {
        Box::pin(async { Err(PortError::Denied("unused fixture".into())) })
    }

    fn supports_managed_status(&self) -> bool {
        true
    }
}

struct CurrentPublication;

impl ManagedOwnerStatusPublication for CurrentPublication {
    fn is_current(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn a_managed_status_connection_never_gets_the_feature() -> TestResult {
    let fx = fixture()?;
    fx.install(|caller, _, _, _| Ok(page_reply(caller, Vec::new())))?;
    let pin = Arc::new(fx.host.pin_owner_process("node-owner", "instance-a")?);
    fx.host
        .install_direct_owner_placement_authority(Arc::new(ManagedPlacement))?;
    let lease = fx.host.register_listener_scoped(GatewayListenerInfo {
        name: "managed".into(),
        kind: ListenerKind::Node,
        address: "synthetic".into(),
        enabled: true,
    })?;
    let (_task, task_closed) = tokio::sync::watch::channel(false);
    let (_listener, listener_closed) = tokio::sync::watch::channel(false);
    let bytes = |byte: u8| vec![byte; 32];
    let stamp = serde_json::from_value(serde_json::json!({
        "client": {"scope": bytes(1), "locator_generation": 2, "commit": bytes(3)},
        "observer_scope": bytes(4),
        "observer_checkpoint": bytes(5),
    }))?;
    let mut connection = fx
        .host
        .connect(fx.device("phone", PermissionTier::Owner)?)?;
    assert!(connection.device_access_available(ClientCaps::ALL));
    connection.bind_managed_owner_status(
        pin,
        task_closed,
        listener_closed,
        lease.admission(),
        stamp,
        Arc::new(CurrentPublication),
    )?;
    assert!(!connection.device_access_available(ClientCaps::ALL));
    Ok(())
}

#[tokio::test]
async fn a_second_provider_is_refused() -> TestResult {
    let fx = fixture()?;
    fx.install(|_, _, _, _| Err(HostError::NotFound))?;
    let second = fx.host.install_device_access(Arc::new(Scripted {
        counts: Counts::default(),
        answer: Box::new(|_, _, _, _| Err(HostError::NotFound)),
    }));
    assert_eq!(
        second,
        Err(HostError::Protocol(
            "device access already installed".into()
        ))
    );
    Ok(())
}

#[tokio::test]
async fn only_an_owner_with_approve_may_decide() -> TestResult {
    let fx = fixture()?;
    let provider = fx.install(|caller, _, _, _| {
        let row = row_of(&caller.identity)?;
        Ok(page_reply(caller, vec![row]))
    })?;
    let operator = fx.connect("phone", PermissionTier::Operator).await?;
    let maintainer = fx.connect("laptop", PermissionTier::Maintainer).await?;
    let (read_only, granted) = fx
        .hello(
            fx.device("owner", PermissionTier::Owner)?,
            Some(ClientCaps::OBSERVE),
        )
        .await?;
    assert!(granted);
    for connection in [&operator, &maintainer, &read_only] {
        for command in owner_commands()? {
            assert!(matches!(
                connection.device_access(command).await,
                Err(PortError::Denied(_))
            ));
        }
    }
    assert_eq!(provider.calls(), 0);

    for connection in [&operator, &read_only] {
        let Reply::Page(page) = connection.device_access(list()).await? else {
            return Err("expected a page".into());
        };
        assert!(!page.owner);
    }
    let owner = fx.connect("owner", PermissionTier::Owner).await?;
    let Reply::Page(page) = owner.device_access(list()).await? else {
        return Err("expected a page".into());
    };
    assert!(page.owner);
    Ok(())
}

#[tokio::test]
async fn an_invalid_command_never_reaches_the_provider() -> TestResult {
    let fx = fixture()?;
    let provider = fx.install(|_, _, _, _| Err(HostError::NotFound))?;
    let phone = fx.connect("phone", PermissionTier::Operator).await?;
    for command in [
        Command::List {
            after: None,
            limit: 0,
        },
        Command::Ask(Ask::Role {
            role: PermissionTier::Owner,
        }),
    ] {
        assert!(matches!(
            phone.device_access(command).await,
            Err(PortError::Protocol(_))
        ));
    }
    assert_eq!(provider.calls(), 0);
    Ok(())
}

#[tokio::test]
async fn a_device_never_receives_the_request_of_another() -> TestResult {
    let fx = fixture()?;
    let foreign = fx.device("other", PermissionTier::Operator)?;
    let provider = fx.install(move |caller, command, commit, counts| {
        let row = row_of(&foreign)?;
        match command {
            Command::List { .. } => Ok(page_reply(caller, vec![row])),
            Command::Get { .. } => Ok(row_reply(row)),
            _ => {
                counts.write(commit)?;
                Ok(row_reply(row))
            }
        }
    })?;
    let phone = fx.connect("phone", PermissionTier::Operator).await?;
    assert_eq!(phone.device_access(list()).await.err(), Some(host_error()));
    assert_eq!(
        phone.device_access(get()?).await.err(),
        Some(PortError::NotFound)
    );
    let owner = fx.connect("owner", PermissionTier::Owner).await?;
    assert!(owner.device_access(list()).await.is_ok());
    assert!(owner.device_access(get()?).await.is_ok());
    assert_eq!(provider.writes(), 0);
    // Even an owner asks only for itself, and the write already happened.
    for connection in [&phone, &owner] {
        assert_eq!(
            connection.device_access(ask()).await.err(),
            Some(unknown_outcome())
        );
    }
    assert_eq!(provider.writes(), 2);
    Ok(())
}

#[tokio::test]
async fn owner_details_in_a_reply_to_another_device_are_withheld() -> TestResult {
    let fx = fixture()?;
    fx.install(|caller, command, _, _| {
        let row = row_of(&caller.identity)?;
        if matches!(command, Command::Get { .. }) {
            return Ok(Reply::Row {
                row,
                profile: Some("synthetic profile".into()),
            });
        }
        let claimed = Caller {
            identity: caller.identity.clone(),
            owner: true,
        };
        Ok(page_reply(&claimed, vec![row]))
    })?;
    let phone = fx.connect("phone", PermissionTier::Operator).await?;
    for command in [list(), get()?] {
        assert_eq!(phone.device_access(command).await.err(), Some(host_error()));
    }
    Ok(())
}

#[tokio::test]
async fn an_owner_decision_writes_once() -> TestResult {
    let fx = fixture()?;
    let subject = fx.device("other", PermissionTier::Observer)?;
    let provider = fx.install(move |caller, _, commit, counts| {
        counts.write(commit)?;
        let mut row = row_of(&subject)?;
        row.state = State::Refused;
        row.decision = Some(Decision {
            choice: Choice::Refuse,
            by: DecidedBy::Device(caller.identity.device.clone().ok_or(HostError::NotFound)?),
            at_unix: 1_500,
            end: None,
            failure: None,
        });
        Ok(row_reply(row))
    })?;
    let owner = fx.connect("owner", PermissionTier::Owner).await?;
    assert!(owner.device_access(decide()?).await.is_ok());
    assert_eq!((provider.calls(), provider.writes()), (1, 1));
    Ok(())
}

#[tokio::test]
async fn revocation_before_the_commit_writes_nothing() -> TestResult {
    let fx = fixture()?;
    let host = fx.host.clone();
    let device = DeviceId::try_from_str("owner")?;
    let provider = fx.install(move |caller, _, commit, counts| {
        host.revoke_device(&device);
        counts.write(commit)?;
        Ok(row_reply(row_of(&caller.identity)?))
    })?;
    let owner = fx.connect("owner", PermissionTier::Owner).await?;
    assert_eq!(
        owner.device_access(decide()?).await.err(),
        Some(PortError::Revoked)
    );
    assert_eq!((provider.calls(), provider.writes()), (1, 0));
    Ok(())
}

#[tokio::test]
async fn lost_approve_before_the_commit_writes_nothing() -> TestResult {
    let fx = fixture()?;
    let host = fx.host.clone();
    let provider = fx.install(move |caller, _, commit, counts| {
        if let Ok(mut connections) = host.inner.connections.lock()
            && let Some(entry) = connections.get_mut(&caller.identity.connection)
        {
            entry.granted = Some(ClientCaps::OBSERVE);
        }
        counts.write(commit)?;
        Ok(row_reply(row_of(&caller.identity)?))
    })?;
    let owner = fx.connect("owner", PermissionTier::Owner).await?;
    assert!(matches!(
        owner.device_access(decide()?).await,
        Err(PortError::Denied(_))
    ));
    assert_eq!((provider.calls(), provider.writes()), (1, 0));
    Ok(())
}

#[tokio::test]
async fn draining_before_the_commit_writes_nothing() -> TestResult {
    let fx = fixture()?;
    let host = fx.host.clone();
    let provider = fx.install(move |caller, _, commit, counts| {
        host.drain(1_000);
        counts.write(commit)?;
        Ok(row_reply(row_of(&caller.identity)?))
    })?;
    let phone = fx.connect("phone", PermissionTier::Operator).await?;
    assert_eq!(
        phone.device_access(ask()).await.err(),
        Some(PortError::Busy("gateway is draining".into()))
    );
    assert_eq!((provider.calls(), provider.writes()), (1, 0));
    Ok(())
}

#[tokio::test]
async fn a_retired_listener_writes_nothing() -> TestResult {
    let fx = fixture()?;
    let live = Arc::new(AtomicBool::new(true));
    let retire = Arc::clone(&live);
    let provider = fx.install(move |caller, _, commit, counts| {
        retire.store(false, Ordering::SeqCst);
        counts.write(commit)?;
        Ok(row_reply(row_of(&caller.identity)?))
    })?;
    let mut phone = fx.connect("phone", PermissionTier::Operator).await?;
    phone.bind_transport_admission(Arc::new(move || live.load(Ordering::SeqCst)));
    assert_eq!(
        phone.device_access(ask()).await.err(),
        Some(PortError::Busy("listener is draining".into()))
    );
    assert_eq!((provider.calls(), provider.writes()), (1, 0));
    Ok(())
}

#[tokio::test]
async fn a_read_cannot_commit() -> TestResult {
    let fx = fixture()?;
    let provider = fx.install(|caller, _, commit, counts| {
        counts.write(commit)?;
        Ok(page_reply(caller, Vec::new()))
    })?;
    let phone = fx.connect("phone", PermissionTier::Operator).await?;
    assert!(matches!(
        phone.device_access(list()).await,
        Err(PortError::Denied(_))
    ));
    assert_eq!((provider.calls(), provider.writes()), (1, 0));
    Ok(())
}

#[tokio::test]
async fn a_storage_failure_is_unknown_only_after_a_write() -> TestResult {
    let storage = || HostError::Storage("synthetic".into());

    let before = fixture()?;
    before.install(move |_, _, _, _| Err(storage()))?;
    let phone = before.connect("phone", PermissionTier::Operator).await?;
    assert_eq!(phone.device_access(ask()).await.err(), Some(host_error()));

    let after = fixture()?;
    let provider = after.install(move |_, _, commit, counts| {
        counts.write(commit)?;
        Err(storage())
    })?;
    let phone = after.connect("phone", PermissionTier::Operator).await?;
    assert_eq!(
        phone.device_access(ask()).await.err(),
        Some(unknown_outcome())
    );
    assert_eq!((provider.calls(), provider.writes()), (1, 1));

    // The write itself failed at a point where the file may have changed.
    let during = fixture()?;
    during.install(move |_, _, commit, _| {
        commit(&mut || Err(storage()))?;
        Err(HostError::NotFound)
    })?;
    let phone = during.connect("phone", PermissionTier::Operator).await?;
    assert_eq!(
        phone.device_access(ask()).await.err(),
        Some(unknown_outcome())
    );
    Ok(())
}

/// Blocks provider calls until the test releases them, for a bounded time.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    fn wait(&self) {
        if let Ok(open) = self.open.lock() {
            let _ = self
                .changed
                .wait_timeout_while(open, Duration::from_secs(10), |open| !*open);
        }
    }

    fn release(&self) {
        if let Ok(mut open) = self.open.lock() {
            *open = true;
        }
        self.changed.notify_all();
    }
}

#[tokio::test]
async fn a_fifth_concurrent_call_is_busy() -> TestResult {
    let fx = fixture()?;
    let gate = Arc::new(Gate::default());
    let entered = Arc::new(Semaphore::new(0));
    let (held, running) = (Arc::clone(&gate), Arc::clone(&entered));
    let provider = fx.install(move |caller, _, _, _| {
        running.add_permits(1);
        held.wait();
        Ok(page_reply(caller, Vec::new()))
    })?;
    let phone = Arc::new(fx.connect("phone", PermissionTier::Operator).await?);
    let calls: Vec<_> = (0..WORKERS)
        .map(|_| {
            let phone = Arc::clone(&phone);
            tokio::spawn(async move { phone.device_access(list()).await })
        })
        .collect();
    let all = tokio::time::timeout(Duration::from_secs(5), entered.acquire_many(4)).await??;
    assert_eq!(
        phone.device_access(list()).await.err(),
        Some(PortError::Busy("device access is busy".into()))
    );
    drop(all);
    gate.release();
    for call in calls {
        assert!(call.await?.is_ok());
    }
    assert_eq!(provider.calls(), WORKERS);
    assert!(phone.device_access(list()).await.is_ok());
    Ok(())
}
