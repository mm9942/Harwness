//! Host integration tests against the W00 test matrix (§9): identity,
//! tenancy, approvals, arbitration, replay, restart and revocation.

mod client_domains;
mod dod_overview;
mod dod_wake;
mod legacy_approvals;
mod personal_uia_discovery;
mod personal_uia_restart;
mod plan_status;
mod work_audit;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use harw_protocol::approvals::{APPROVAL_REPLAY_INCOMPLETE_NOTICE, ApprovalKind};
use harw_protocol::events::SessionEvent;
use harw_protocol::items::{ContentPart, TurnItem, UserMessageItem};
use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachParams, CreateParams, HelloParams, InterruptParams, RespondResult,
    SubmitParams, SubmitResult,
};
use harw_protocol::{
    ApprovalRequest, ClientCaps, Cursor, FrameEnvelope, FrameSource, HostedState, PortError,
    SessionFrame, SessionPort, StreamProfile, TurnEvent,
};
use harw_session_store::{RecordKind, TranscriptRecord};
use harw_types::{
    ApprovalId, DeviceId, ItemId, PermissionTier, ReviewDecision, RiskLevel, SessionId, TenantId,
    ThreadId, ThreadRef, TurnId, WorkId,
};
use tokio::sync::Notify;

use super::{HostConfig, HostConnection, SessionHost};
use crate::approvals::MemoryApprovals;
use crate::driver::{
    CancelSignal, DriverEvent, DriverFuture, EventSink, FailureCause, Setting, TurnDriver,
    TurnInput, TurnOutcome,
};
use crate::error::HostError;
use crate::identity::ClientIdentity;
use crate::identity::test_identity::{local, scoped};
use crate::replay::MemoryTranscripts;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Scripted runtime: every turn appends one durable user item, streams one
/// delta and completes; optionally waits on a gate or parks on an approval.
struct FakeDriver {
    transcripts: Arc<MemoryTranscripts>,
    approvals: Arc<MemoryApprovals>,
    durable_approvals: Option<(Arc<crate::DurableApprovals>, harw_types::ApprovalActor)>,
    turns: AtomicUsize,
    gate: Option<Arc<Notify>>,
    create_gate: Option<Arc<Notify>>,
    discarded: AtomicUsize,
    park: bool,
    expire_immediately: bool,
    approval_resumes: AtomicUsize,
    approval_resume_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    settings: std::sync::Mutex<Vec<Setting>>,
    admissions: std::sync::Mutex<Vec<crate::driver::ExecutionAdmission>>,
    /// Results returned (in order) instead of running a normal turn.
    failures: std::sync::Mutex<std::collections::VecDeque<Result<TurnOutcome, HostError>>>,
    /// Sink of the most recent turn, kept to emit live events between legs.
    last_sink: std::sync::Mutex<Option<Arc<dyn EventSink>>>,
}

impl FakeDriver {
    fn new(transcripts: Arc<MemoryTranscripts>, approvals: Arc<MemoryApprovals>) -> Self {
        Self {
            transcripts,
            approvals,
            durable_approvals: None,
            turns: AtomicUsize::new(0),
            gate: None,
            create_gate: None,
            discarded: AtomicUsize::new(0),
            park: false,
            expire_immediately: false,
            approval_resumes: AtomicUsize::new(0),
            approval_resume_gate: None,
            settings: std::sync::Mutex::new(Vec::new()),
            admissions: std::sync::Mutex::new(Vec::new()),
            failures: std::sync::Mutex::new(std::collections::VecDeque::new()),
            last_sink: std::sync::Mutex::new(None),
        }
    }

    fn sink(&self) -> Option<Arc<dyn EventSink>> {
        self.last_sink.lock().ok().and_then(|sink| sink.clone())
    }

    fn script_failure(&self, result: Result<TurnOutcome, HostError>) {
        if let Ok(mut failures) = self.failures.lock() {
            failures.push_back(result);
        }
    }

    fn append_item(&self, session: &SessionId, text: &str) {
        self.append_user_files(session, text, Vec::new(), String::new());
    }

    fn append_user_files(
        &self,
        session: &SessionId,
        text: &str,
        files: Vec<harw_protocol::session_wire::SessionFileRef>,
        file_context: String,
    ) {
        let head = self.transcripts.head(session).unwrap_or(0);
        let item = TurnItem::UserMessage(UserMessageItem {
            files,
            file_context,
            id: ItemId::new(),
            content: vec![ContentPart::Text { text: text.into() }],
        });
        let payload = serde_json::to_value(item).unwrap_or(serde_json::Value::Null);
        self.transcripts.append(TranscriptRecord::new(
            session.clone(),
            ThreadRef::from_str("root"),
            head,
            jiff::Timestamp::now(),
            RecordKind::Item,
            payload,
        ));
    }
}

use crate::replay::TranscriptSource as _;

impl TurnDriver for FakeDriver {
    fn prepare_execution(
        &self,
        _: &SessionId,
        admission: crate::driver::ExecutionAdmission,
    ) -> DriverFuture<'_, ()> {
        let result = self
            .admissions
            .lock()
            .map(|mut admissions| admissions.push(admission))
            .map_err(|_| HostError::Driver("admission capture poisoned".into()));
        Box::pin(async move { result })
    }

    fn discard_unpublished_session(&self, _: &SessionId) -> Result<(), HostError> {
        self.discarded.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Box::pin(async move {
            if let Some(gate) = &self.create_gate {
                gate.notified().await;
            }
            Ok(())
        })
    }

    fn run_turn(
        &self,
        input: TurnInput,
        mut cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async move {
            if let Ok(mut last) = self.last_sink.lock() {
                *last = Some(Arc::clone(&sink));
            }
            self.turns.fetch_add(1, Ordering::SeqCst);
            let scripted = self.failures.lock().ok().and_then(|mut f| f.pop_front());
            if let Some(result) = scripted {
                return result;
            }
            let turn_id = TurnId::new();
            sink.emit(DriverEvent::Turn(TurnEvent::TurnStarted {
                turn_id: turn_id.clone(),
                thread_id: ThreadId::new(),
            }));
            self.append_user_files(
                &input.session_id,
                &input.text,
                input.files,
                input.file_context,
            );
            sink.emit(DriverEvent::DurableAdvanced);
            sink.emit(DriverEvent::Turn(TurnEvent::AssistantDelta {
                turn_id: turn_id.clone(),
                text: format!("echo {}", input.text),
            }));
            if let Some(gate) = &self.gate {
                tokio::select! {
                    () = gate.notified() => {}
                    _ = cancel.changed() => return Ok(TurnOutcome::Interrupted),
                }
            }
            if self.park {
                let now = jiff::Timestamp::now();
                let kind =
                    if self.durable_approvals.is_some() && input.text == "structured question" {
                        ApprovalKind::DynamicTool {
                            turn_id,
                            tool_name: "ask_user".into(),
                            arguments: serde_json::json!({"questions": [{
                                "question": "Which report?",
                                "options": [{"label": "Daily"}, {"label": "Weekly"}]
                            }]}),
                        }
                    } else {
                        ApprovalKind::Exec {
                            turn_id,
                            command: vec!["true".into()],
                            cwd: "/".into(),
                            reasoning: None,
                        }
                    };
                let request = ApprovalRequest {
                    id: ApprovalId::new(),
                    work_id: WorkId::new(),
                    kind,
                    summary: "run true".into(),
                    risk: RiskLevel::Low,
                    requested_at: now,
                    timeout_at: if self.expire_immediately {
                        now
                    } else {
                        ApprovalRequest::default_timeout_at(now)
                    },
                    decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
                };
                if let Some((approvals, actor)) = &self.durable_approvals {
                    approvals.issue(&input.session_id, &request, actor, None)?;
                } else {
                    self.approvals.issue(&input.session_id, request.clone())?;
                }
                sink.emit(DriverEvent::ApprovalRequested(request));
                return Ok(TurnOutcome::AwaitingApproval);
            }
            sink.emit(DriverEvent::Turn(TurnEvent::TurnAborted { turn_id }));
            Ok(TurnOutcome::Completed)
        })
    }

    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        self.approval_resumes.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if let Some((started, release)) = &self.approval_resume_gate {
                started.notify_one();
                release.notified().await;
            }
            Ok(TurnOutcome::Completed)
        })
    }

    fn apply_setting(&self, _: &SessionId, setting: Setting) -> DriverFuture<'_, ()> {
        if let Ok(mut settings) = self.settings.lock() {
            settings.push(setting);
        }
        Box::pin(async { Ok(()) })
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        Some("fake-model".into())
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    host: SessionHost,
    driver: Arc<FakeDriver>,
}

fn fixture_with(configure: impl FnOnce(&mut FakeDriver)) -> TestResult<Fixture> {
    let dir = tempfile::tempdir()?;
    let transcripts = Arc::new(MemoryTranscripts::new());
    let approvals = Arc::new(MemoryApprovals::new());
    let mut driver = FakeDriver::new(Arc::clone(&transcripts), Arc::clone(&approvals));
    configure(&mut driver);
    let driver = Arc::new(driver);
    let host = SessionHost::open(
        HostConfig::new(dir.path().to_path_buf()),
        Arc::clone(&driver) as Arc<dyn TurnDriver>,
        transcripts,
        approvals,
    )?;
    Ok(Fixture {
        _dir: dir,
        host,
        driver,
    })
}

fn fixture() -> TestResult<Fixture> {
    fixture_with(|_| {})
}

async fn hello(connection: &HostConnection) -> TestResult<ClientCaps> {
    let ack = connection
        .hello(HelloParams {
            client_label: "test".into(),
            wire_minor: 1,
            features: vec!["compact".into(), "bogus".into()],
            requested_caps: None,
        })
        .await?;
    assert_eq!(ack.features, vec!["compact".to_owned()]);
    Ok(ack.granted)
}

async fn connect(host: &SessionHost, identity: ClientIdentity) -> TestResult<HostConnection> {
    let connection = host.connect(identity)?;
    hello(&connection).await?;
    Ok(connection)
}

fn submit(session: &SessionId, text: &str, msg: &str, head: Cursor) -> SubmitParams {
    SubmitParams {
        files: Vec::new(),
        session_id: session.clone(),
        text: text.into(),
        expect_head: head,
        client_msg_id: msg.into(),
        force: false,
        images: Vec::new(),
        rewind_before: None,
    }
}

fn attach(session: &SessionId, from: Option<Cursor>) -> AttachParams {
    AttachParams {
        session_id: session.clone(),
        from,
        profile: StreamProfile::Full,
        tail_items: 200,
    }
}

async fn next_frame(source: &mut Box<dyn FrameSource>) -> TestResult<FrameEnvelope> {
    let frame = tokio::time::timeout(Duration::from_secs(5), source.next())
        .await??
        .ok_or("stream ended")?;
    Ok(frame)
}

/// Read frames until `pick` matches (bounded).
async fn wait_for(
    source: &mut Box<dyn FrameSource>,
    pick: impl Fn(&SessionFrame) -> bool,
) -> TestResult<FrameEnvelope> {
    for _ in 0..64 {
        let frame = next_frame(source).await?;
        if pick(&frame.frame) {
            return Ok(frame);
        }
    }
    Err("frame not seen".into())
}

async fn wait_idle(connection: &HostConnection, session: &SessionId) -> TestResult {
    for _ in 0..200 {
        let list = connection.list().await?;
        if list
            .iter()
            .any(|s| &s.session_id == session && s.state == HostedState::Idle)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Err("session never became idle".into())
}

#[tokio::test]
async fn fleet_hosted_turn_uses_the_actual_owner_pump_once() -> TestResult {
    use std::num::NonZeroU64;
    use std::path::PathBuf;

    use harw_protocol::PortFuture;
    use harw_protocol::fleet_turn::{
        FEATURE, FleetTurnReceipt, FleetTurnReceiptRef, FleetTurnRequest, FleetTurnRoute,
        FleetWorkerPeer,
    };
    use harw_types::{AuthStrength, IngressSurface, NodeId, Principal, PrincipalKind, TrustZone};

    use crate::membership::{UserMembershipResolver, VerifiedUserMembership};
    use crate::{
        FleetTurnAdmission, FleetTurnAuthority, FleetTurnCompletion, FleetTurnCurrent,
        FleetTurnOwner,
    };

    struct Membership(VerifiedUserMembership);
    impl UserMembershipResolver for Membership {
        fn resolve_current(
            &self,
            identity: &ClientIdentity,
        ) -> Result<Option<VerifiedUserMembership>, HostError> {
            Ok(self.0.matches(identity).then(|| self.0.clone()))
        }
    }

    type Retained = (FleetTurnReceiptRef, FleetTurnReceipt);
    struct Authority(PathBuf);
    struct Completion(PathBuf, FleetTurnReceiptRef);
    fn read(path: &std::path::Path) -> Result<Option<Retained>, PortError> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| PortError::Transport(error.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(PortError::Transport(error.to_string())),
        }
    }
    fn save(path: &std::path::Path, value: &Retained) -> Result<(), PortError> {
        let bytes =
            serde_json::to_vec(value).map_err(|error| PortError::Transport(error.to_string()))?;
        std::fs::write(path, bytes).map_err(|error| PortError::Transport(error.to_string()))
    }
    impl FleetTurnAuthority for Authority {
        fn accept<'a>(
            &'a self,
            _: VerifiedUserMembership,
            request: &'a FleetTurnRequest,
            current: FleetTurnCurrent,
        ) -> PortFuture<'a, FleetTurnAdmission> {
            Box::pin(async move {
                let original = request
                    .receipt_ref()
                    .ok_or_else(|| PortError::Denied("input".into()))?;
                if !current() {
                    return Err(PortError::Revoked);
                }
                if let Some((accepted, receipt)) = read(&self.0)? {
                    return if accepted == original {
                        Ok(FleetTurnAdmission::Existing(receipt))
                    } else {
                        Err(PortError::Denied("operation input changed".into()))
                    };
                }
                save(
                    &self.0,
                    &(original.clone(), FleetTurnReceipt::OutcomeUnknown),
                )?;
                Ok(FleetTurnAdmission::Fresh(Box::new(Completion(
                    self.0.clone(),
                    original,
                ))))
            })
        }
        fn read_receipt<'a>(
            &'a self,
            _: VerifiedUserMembership,
            prior: &'a FleetTurnReceiptRef,
            current: FleetTurnCurrent,
        ) -> PortFuture<'a, Option<FleetTurnReceipt>> {
            Box::pin(async move {
                if !current() {
                    return Err(PortError::Revoked);
                }
                Ok(read(&self.0)?
                    .filter(|(stored, _)| stored == prior)
                    .map(|(_, receipt)| receipt))
            })
        }
    }
    impl FleetTurnCompletion for Completion {
        fn can_submit(&self) -> bool {
            true
        }
        fn record(self: Box<Self>, result: SubmitResult) -> PortFuture<'static, FleetTurnReceipt> {
            Box::pin(async move {
                let receipt = FleetTurnReceipt::Recorded(result);
                save(&self.0, &(self.1, receipt.clone()))?;
                Ok(receipt)
            })
        }
    }

    let fx = fixture()?;
    let tenant = TenantId::try_from_str("fleet-tenant")?;
    let origin = connect(&fx.host, scoped(41, PermissionTier::Operator, &tenant)).await?;
    let session = origin.create(CreateParams::default()).await?.session_id;
    let member = VerifiedUserMembership {
        user_id: "enrolled-fleet-client".into(),
        tenant: tenant.clone(),
        device: DeviceId::try_from_str("fleet-client")?,
        node: NodeId::try_from_str("fleet-client-node")?,
        key_fingerprint: [17; 32],
        issued_revision: 3,
    };
    fx.host
        .install_user_memberships(Arc::new(Membership(member.clone())))?;
    let one = NonZeroU64::MIN;
    let owner = FleetTurnOwner {
        fleet: "fleet".into(),
        tenant: tenant.as_str().into(),
        worker: FleetWorkerPeer {
            node: "owner".into(),
            fingerprint: [41; 32],
            onion: "control.onion:443".into(),
        },
        worker_epoch: one,
        instance: "owner-fixture".into(),
        onion: "session.onion:443".into(),
    };
    let receipt_file = fx._dir.path().join("fleet-turn-receipt.json");
    fx.host
        .install_fleet_turns(owner.clone(), Arc::new(Authority(receipt_file.clone())))?;
    assert_eq!(
        fx.host.fleet_turn_owner(tenant.as_str(), &session)?.0,
        owner
    );
    let hello = || HelloParams {
        client_label: "fleet client".into(),
        wire_minor: harw_protocol::session_wire::SESSION_WIRE_MINOR,
        features: vec![FEATURE.into()],
        requested_caps: None,
    };
    let mut identity = scoped(42, PermissionTier::Operator, &tenant);
    identity.principal = Principal::trusted_ingress(
        PrincipalKind::Human,
        "device:fleet-client",
        IngressSurface::Gateway,
        PermissionTier::Operator,
    );
    identity.zone = TrustZone::Remote;
    identity.strength = AuthStrength::MutualTls;
    identity.device = Some(member.device.clone());
    identity.authenticated_node = Some(member.node.clone());
    identity.authenticated_key_fingerprint = Some(member.key_fingerprint);
    let plain = fx.host.connect(identity.clone())?;
    assert!(
        !plain
            .hello(hello())
            .await?
            .features
            .iter()
            .any(|name| name == FEATURE)
    );
    drop(plain);
    let mut client = fx.host.connect(identity.clone())?;
    // Test only: inject the inlet decision normally derived from a sealed
    // Onion stream and TLS witness in harw-node-listener.
    client.fleet_turn_onion = Some(owner.onion.clone());
    client.bind_transport_admission(Arc::new(|| true));
    assert!(
        client
            .hello(hello())
            .await?
            .features
            .iter()
            .any(|name| name == FEATURE)
    );
    let (_, mut frames) = client.attach(attach(&session, None)).await?;
    let request = FleetTurnRequest {
        route: FleetTurnRoute {
            fleet: owner.fleet.clone(),
            tenant: owner.tenant.clone(),
            worker: owner.worker.clone(),
            worker_epoch: one,
            session: session.clone(),
            instance: owner.instance.clone(),
            owner_epoch: NonZeroU64::new(fx.host.epoch()).ok_or("host epoch")?,
            generation: one,
            onion: owner.onion.clone(),
        },
        id: "preserved-id".into(),
        text: "actual fleet workload".into(),
        expect_head: Cursor::start(0),
    };
    let mut wrong = request.clone();
    wrong.route.instance = "other-owner".into();
    assert!(matches!(
        client.submit_fleet_turn(wrong).await,
        Err(PortError::Denied(_))
    ));
    let accepted = client.submit_fleet_turn(request.clone()).await?;
    assert_eq!(
        accepted,
        FleetTurnReceipt::Recorded(SubmitResult::Accepted { position: 0 })
    );
    assert_eq!(client.submit_fleet_turn(request.clone()).await?, accepted);
    wait_for(&mut frames, |frame| matches!(
        frame, SessionFrame::Turn(TurnEvent::AssistantDelta { text, .. }) if text == "echo actual fleet workload"
    )).await?;
    wait_idle(&client, &session).await?;
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 1);
    let prior = request.receipt_ref().ok_or("preserved receipt reference")?;
    drop(frames);
    drop(client);
    drop(origin);
    drop(fx.host);
    let restarted = SessionHost::open(
        HostConfig::new(fx._dir.path().to_path_buf()),
        fx.driver.clone(),
        fx.driver.transcripts.clone(),
        fx.driver.approvals.clone(),
    )?;
    assert_ne!(restarted.epoch(), request.route.owner_epoch.get());
    restarted.install_user_memberships(Arc::new(Membership(member.clone())))?;
    restarted.install_fleet_turns(owner.clone(), Arc::new(Authority(receipt_file)))?;
    identity.connection = crate::ConnectionId::next();
    let mut reconnected = restarted.connect(identity)?;
    reconnected.fleet_turn_onion = Some(owner.onion);
    reconnected.bind_transport_admission(Arc::new(|| true));
    assert!(
        reconnected
            .hello(hello())
            .await?
            .features
            .iter()
            .any(|name| name == FEATURE)
    );
    assert!(matches!(
        reconnected.submit_fleet_turn(request).await,
        Err(PortError::Denied(_))
    ));
    assert_eq!(
        reconnected.fleet_turn_receipt(prior.clone()).await?,
        accepted
    );
    let mut changed = prior.clone();
    changed.digest[0] ^= 1;
    assert!(matches!(
        reconnected.fleet_turn_receipt(changed).await,
        Err(PortError::NotFound)
    ));
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 1);
    restarted.revoke_device(&member.device);
    assert!(matches!(
        reconnected.fleet_turn_receipt(prior).await,
        Err(PortError::Revoked)
    ));
    Ok(())
}

#[tokio::test]
async fn calls_before_hello_are_denied() -> TestResult {
    let fx = fixture()?;
    let connection = fx.host.connect(local(1, PermissionTier::Owner))?;
    assert!(matches!(connection.list().await, Err(PortError::Denied(_))));
    assert!(matches!(
        connection.create(CreateParams::default()).await,
        Err(PortError::Denied(_))
    ));
    hello(&connection).await?;
    assert!(connection.list().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn requested_caps_only_narrow() -> TestResult {
    // ID-04
    let fx = fixture()?;
    let observer = fx.host.connect(local(1, PermissionTier::Observer))?;
    let ack = observer
        .hello(HelloParams {
            client_label: "phone".into(),
            wire_minor: 9,
            features: vec![],
            requested_caps: Some(ClientCaps::ALL),
        })
        .await?;
    assert_eq!(ack.granted, ClientCaps::OBSERVE);
    assert_eq!(
        ack.wire_minor,
        harw_protocol::session_wire::SESSION_WIRE_MINOR
    );

    let owner = fx.host.connect(local(2, PermissionTier::Owner))?;
    let ack = owner
        .hello(HelloParams {
            client_label: "watch".into(),
            wire_minor: 1,
            features: vec![],
            requested_caps: Some(ClientCaps::OBSERVE),
        })
        .await?;
    assert_eq!(ack.granted, ClientCaps::OBSERVE);
    assert!(matches!(
        owner.create(CreateParams::default()).await,
        Err(PortError::Denied(_))
    ));
    Ok(())
}

#[tokio::test]
async fn background_results_feature_requires_offer_and_observe() -> TestResult {
    use harw_protocol::session_wire::features::BACKGROUND_RESULTS_V1;

    let fx = fixture()?;
    for (connection_id, offer, caps, expected) in [
        (1, false, ClientCaps::OBSERVE, false),
        (2, true, ClientCaps::NONE, false),
        (3, true, ClientCaps::OBSERVE, true),
    ] {
        let connection = fx
            .host
            .connect(local(connection_id, PermissionTier::Observer))?;
        let features = if offer {
            vec![BACKGROUND_RESULTS_V1.to_owned()]
        } else {
            Vec::new()
        };
        let ack = connection
            .hello(HelloParams {
                client_label: "background result reader".into(),
                wire_minor: harw_protocol::session_wire::SESSION_WIRE_MINOR,
                features,
                requested_caps: Some(caps),
            })
            .await?;
        assert_eq!(ack.granted, caps);
        assert_eq!(
            ack.features
                .iter()
                .any(|name| name == BACKGROUND_RESULTS_V1),
            expected,
        );
    }
    Ok(())
}

#[tokio::test]
async fn cross_tenant_list_attach_and_history_are_denied() -> TestResult {
    // ID-03
    let fx = fixture()?;
    let a = TenantId::try_from_str("tenant-a")?;
    let b = TenantId::try_from_str("tenant-b")?;
    let alice = connect(&fx.host, scoped(1, PermissionTier::Operator, &a)).await?;
    let bob = connect(&fx.host, scoped(2, PermissionTier::Operator, &b)).await?;
    let session = alice.create(CreateParams::default()).await?;
    assert_eq!(session.tenant.as_ref(), Some(&a));

    assert!(bob.list().await?.is_empty());
    assert!(matches!(
        bob.attach(attach(&session.session_id, None)).await,
        Err(PortError::NotFound)
    ));
    assert!(matches!(
        bob.submit(submit(&session.session_id, "hi", "m1", Cursor::default()))
            .await,
        Err(PortError::NotFound)
    ));
    assert_eq!(alice.list().await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn duplicate_client_msg_id_runs_one_model_call() -> TestResult {
    // SES-01
    let fx = fixture()?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let first = client
        .submit(submit(&session, "hello", "same", Cursor::default()))
        .await?;
    let second = client
        .submit(submit(&session, "hello", "same", Cursor::default()))
        .await?;
    assert!(matches!(first, SubmitResult::Accepted { .. }));
    assert!(matches!(second, SubmitResult::Accepted { .. }));
    wait_idle(&client, &session).await?;
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn stale_head_is_reported() -> TestResult {
    // SES-02
    let fx = fixture()?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    client
        .submit(submit(&session, "one", "m1", Cursor::default()))
        .await?;
    wait_idle(&client, &session).await?;
    let stale = client
        .submit(submit(&session, "two", "m2", Cursor::default()))
        .await?;
    assert!(matches!(stale, SubmitResult::Stale { head } if head.durable == 1));
    let forced = client
        .submit(SubmitParams {
            force: true,
            ..submit(&session, "two", "m3", Cursor::default())
        })
        .await?;
    assert!(matches!(forced, SubmitResult::Accepted { .. }));
    Ok(())
}

#[tokio::test]
async fn two_clients_share_one_writer_and_both_see_frames() -> TestResult {
    // SES-03 + multiplex semantics at the host level
    let gate = Arc::new(Notify::new());
    let gate_for_driver = Arc::clone(&gate);
    let fx = fixture_with(move |driver| driver.gate = Some(gate_for_driver))?;
    let laptop = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let phone = connect(&fx.host, local(2, PermissionTier::Operator)).await?;
    let session = laptop.create(CreateParams::default()).await?.session_id;
    let (_, mut laptop_frames) = laptop.attach(attach(&session, None)).await?;
    let (_, mut phone_frames) = phone.attach(attach(&session, None)).await?;

    let a = laptop
        .submit(submit(&session, "from laptop", "l1", Cursor::default()))
        .await?;
    let b = phone
        .submit(SubmitParams {
            force: true,
            ..submit(&session, "from phone", "p1", Cursor::default())
        })
        .await?;
    assert_eq!(a, SubmitResult::Accepted { position: 0 });
    assert_eq!(b, SubmitResult::Accepted { position: 1 });

    let is_delta = |frame: &SessionFrame| matches!(frame, SessionFrame::Turn(TurnEvent::AssistantDelta { text, .. }) if text == "echo from laptop");
    wait_for(&mut laptop_frames, is_delta).await?;
    wait_for(&mut phone_frames, is_delta).await?;
    assert_eq!(
        fx.driver.turns.load(Ordering::SeqCst),
        1,
        "second turn waits its turn"
    );
    gate.notify_one();
    gate.notify_one();
    wait_idle(&laptop, &session).await?;
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn detach_does_not_cancel_the_running_turn() -> TestResult {
    // SES-04
    let gate = Arc::new(Notify::new());
    let gate_for_driver = Arc::clone(&gate);
    let fx = fixture_with(move |driver| driver.gate = Some(gate_for_driver))?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let (_, frames) = client.attach(attach(&session, None)).await?;
    client
        .submit(submit(&session, "work", "w1", Cursor::default()))
        .await?;
    tokio::time::sleep(Duration::from_millis(20)).await;
    client.detach(session.clone()).await?;
    drop(frames);
    gate.notify_one();
    wait_idle(&client, &session).await?;
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn interrupt_cancels_the_running_turn() -> TestResult {
    let gate = Arc::new(Notify::new());
    let gate_for_driver = Arc::clone(&gate);
    let fx = fixture_with(move |driver| driver.gate = Some(gate_for_driver))?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    client
        .submit(submit(&session, "long", "x1", Cursor::default()))
        .await?;
    tokio::time::sleep(Duration::from_millis(20)).await;
    client
        .interrupt(InterruptParams {
            session_id: session.clone(),
            turn_id: None,
        })
        .await?;
    wait_idle(&client, &session).await?;
    Ok(())
}

#[tokio::test]
async fn approval_race_has_one_winner_and_actor_is_server_derived() -> TestResult {
    // APP-01 + ID-05
    let fx = fixture_with(|driver| driver.park = true)?;
    let first = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let second = connect(&fx.host, local(2, PermissionTier::Operator)).await?;
    let session = first.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = first.attach(attach(&session, None)).await?;
    first
        .submit(submit(&session, "rm", "a1", Cursor::default()))
        .await?;
    let requested = wait_for(&mut frames, |f| {
        matches!(f, SessionFrame::ApprovalRequested(_))
    })
    .await?;
    let SessionFrame::ApprovalRequested(request) = requested.frame else {
        return Err("expected approval".into());
    };
    let respond = |decision| ApprovalRespondParams {
        request_id: request.id.clone(),
        decision,
        reason: None,
    };
    let (a, b) = tokio::join!(
        first.respond(respond(ReviewDecision::Approved)),
        second.respond(respond(ReviewDecision::Rejected))
    );
    let results = [a?, b?];
    let winners = results
        .iter()
        .filter(|result| **result == RespondResult::Resolved)
        .count();
    assert_eq!(winners, 1);
    let loser = results
        .iter()
        .find(|result| **result != RespondResult::Resolved)
        .ok_or("no loser")?;
    assert!(
        matches!(loser, RespondResult::AlreadyResolved { by } if by.starts_with("operator:uid:"))
    );
    let resolved = wait_for(&mut frames, |f| {
        matches!(
            f,
            SessionFrame::ApprovalRequested(_) | SessionFrame::ApprovalResolved { .. }
        )
    })
    .await?;
    assert!(
        matches!(resolved.frame, SessionFrame::ApprovalResolved { request_id, by, .. }
            if request_id == request.id && by.starts_with("operator:uid:")),
        "expected one live approval request before its resolution"
    );
    wait_idle(&first, &session).await?;
    assert_eq!(fx.driver.approval_resumes.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn lost_approval_reply_keeps_one_durable_decision_and_the_other_chat_attached() -> TestResult
{
    let answer = serde_json::json!({
        "answers": [{"question": "Which report?", "selected": ["Weekly"]}]
    })
    .to_string();
    for (prompt, decision, reason) in [
        (
            "structured question",
            ReviewDecision::Approved,
            Some(answer.clone()),
        ),
        ("permission request", ReviewDecision::Rejected, None),
    ] {
        let root = tempfile::tempdir()?;
        let identity = local(1, PermissionTier::Operator);
        let transcripts = Arc::new(MemoryTranscripts::new());
        let backend = Arc::new(crate::DurableApprovals::open(root.path())?);
        let store = harw_session_store::ApprovalStore::new(root.path());
        let mut driver =
            FakeDriver::new(Arc::clone(&transcripts), Arc::new(MemoryApprovals::new()));
        driver.park = true;
        driver.durable_approvals = Some((Arc::clone(&backend), identity.actor.clone()));
        let driver = Arc::new(driver);
        let host = SessionHost::open(
            HostConfig::new(root.path().to_path_buf()),
            driver.clone(),
            transcripts,
            backend,
        )?;
        let phone = connect(&host, identity.clone()).await?;
        let session = phone.create(CreateParams::default()).await?.session_id;
        let sibling = phone.create(CreateParams::default()).await?.session_id;
        let (_, mut frames) = phone.attach(attach(&session, None)).await?;
        let (_, mut sibling_frames) = phone.attach(attach(&sibling, None)).await?;
        phone
            .submit(submit(&session, prompt, "decide-once", Cursor::default()))
            .await?;
        let request = wait_for(&mut frames, |frame| {
            matches!(frame, SessionFrame::ApprovalRequested(_))
        })
        .await?;
        let SessionFrame::ApprovalRequested(request) = request.frame else {
            return Err("expected parked request".into());
        };
        assert_eq!(
            request.kind.question_arguments().is_some(),
            reason.is_some()
        );
        let id = ItemId::try_from_str(request.id.as_str())?;
        assert!(store.resolution(&session, &id)?.is_none());
        let params = ApprovalRespondParams {
            request_id: request.id.clone(),
            decision,
            reason,
        };

        // The affected chat loses its notification path while the same
        // connection still owns the other chat. This host method commits
        // before returning its ready reply, which is deliberately dropped.
        phone.detach(session.clone()).await?;
        drop(frames);
        let unseen_reply = phone.respond(params.clone());
        let committed = store
            .resolution(&session, &id)?
            .ok_or("response did not commit")?;
        drop(unseen_reply);
        assert_eq!(committed.actor, identity.actor);
        assert_eq!(committed.decision, params.decision);
        assert_eq!(committed.comment, params.reason);
        wait_idle(&phone, &session).await?;

        let (_, mut reopened) = phone.attach(attach(&session, None)).await?;
        let replay = wait_for(&mut reopened, |frame| {
            matches!(
                frame,
                SessionFrame::ApprovalRequested(_) | SessionFrame::Presence { .. }
            )
        })
        .await?;
        assert!(matches!(replay.frame, SessionFrame::Presence { .. }));
        // An explicitly retried response only reports the prior decision.
        assert!(matches!(
            phone.respond(params).await?,
            RespondResult::AlreadyResolved { .. }
        ));
        assert_eq!(store.resolution(&session, &id)?, Some(committed));
        assert_eq!(driver.approval_resumes.load(Ordering::SeqCst), 1);

        // This is the original sibling frame source, retained the whole time.
        // It must deliver a new request and its resolution without reattaching.
        phone
            .submit(submit(
                &sibling,
                "other chat",
                "sibling-work",
                Cursor::default(),
            ))
            .await?;
        let request = wait_for(&mut sibling_frames, |frame| {
            matches!(frame, SessionFrame::ApprovalRequested(_))
        })
        .await?;
        assert_eq!(request.session_id, sibling);
        let SessionFrame::ApprovalRequested(request) = request.frame else {
            return Err("expected request on the original sibling attachment".into());
        };
        assert_eq!(
            phone
                .respond(ApprovalRespondParams {
                    request_id: request.id.clone(),
                    decision: ReviewDecision::Rejected,
                    reason: None,
                })
                .await?,
            RespondResult::Resolved
        );
        let resolved = wait_for(&mut sibling_frames, |frame| {
            matches!(frame, SessionFrame::ApprovalResolved { .. })
        })
        .await?;
        assert_eq!(resolved.session_id, sibling);
        assert!(
            matches!(resolved.frame, SessionFrame::ApprovalResolved { request_id, .. } if request_id == request.id)
        );
        wait_idle(&phone, &sibling).await?;
        assert_eq!(driver.approval_resumes.load(Ordering::SeqCst), 2);
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn restart_preserves_committed_approval_without_resuming_or_settling_a_retired_turn()
-> TestResult {
    for already_running in [false, true] {
        let root = tempfile::tempdir()?;
        let identity = local(1, PermissionTier::Operator);
        let transcripts = Arc::new(MemoryTranscripts::new());
        let backend = Arc::new(crate::DurableApprovals::open(root.path())?);
        let mut driver =
            FakeDriver::new(Arc::clone(&transcripts), Arc::new(MemoryApprovals::new()));
        driver.park = true;
        driver.durable_approvals = Some((Arc::clone(&backend), identity.actor.clone()));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        driver.approval_resume_gate = Some((Arc::clone(&started), Arc::clone(&release)));
        let driver = Arc::new(driver);
        let host = SessionHost::open(
            HostConfig::new(root.path().to_path_buf()),
            driver.clone(),
            transcripts.clone(),
            backend,
        )?;
        let phone = connect(&host, identity.clone()).await?;
        let session = phone.create(CreateParams::default()).await?.session_id;
        let (_, mut frames) = phone.attach(attach(&session, None)).await?;
        let prompt = if already_running {
            "permission request"
        } else {
            "structured question"
        };
        phone
            .submit(submit(
                &session,
                prompt,
                "before-restart",
                Cursor::default(),
            ))
            .await?;
        let frame = wait_for(&mut frames, |frame| {
            matches!(frame, SessionFrame::ApprovalRequested(_))
        })
        .await?;
        let SessionFrame::ApprovalRequested(request) = frame.frame else {
            return Err("missing parked approval".into());
        };
        let id = ItemId::try_from_str(request.id.as_str())?;
        let ledger = harw_session_store::ApprovalStore::new(root.path());
        ledger.mark_hosted_turn(&session, &id)?;
        let params = ApprovalRespondParams {
            request_id: request.id.clone(),
            decision: if already_running {
                ReviewDecision::Rejected
            } else {
                ReviewDecision::Approved
            },
            reason: (!already_running).then(|| {
                serde_json::json!({
                    "answers": [{"question": "Which report?", "selected": ["Weekly"]}]
                })
                .to_string()
            }),
        };

        // Take the same handoff as SessionPort::respond, keeping the task
        // handle so the test observes every write by the retiring host.
        let (result, slot) = phone.respond_sync(&params)?;
        assert_eq!(result, RespondResult::Resolved);
        let committed = ledger
            .resolution(&session, &id)?
            .ok_or("missing durable decision")?;
        assert_eq!(committed.actor, identity.actor);
        assert_eq!(committed.decision, params.decision);
        assert_eq!(committed.comment, params.reason);
        let task = super::resume_parked(
            Arc::clone(&host.inner),
            slot.ok_or("missing approval continuation")?,
            request.id,
        );
        // On this single-thread runtime the first case cannot poll the
        // spawned task before the synchronous restart. The other pauses
        // inside the driver and completes only after recovery.
        if already_running {
            tokio::time::timeout(Duration::from_secs(5), started.notified()).await?;
            // A paused driver must not hold the epoch across its await.
            host.inner
                .records
                .with_current_epoch(host.epoch(), || ())
                .ok_or("approval continuation blocked host recovery")?;
        }
        let fresh = Arc::new(FakeDriver::new(
            Arc::clone(&transcripts),
            Arc::new(MemoryApprovals::new()),
        ));
        let restarted = SessionHost::open(
            HostConfig::new(root.path().to_path_buf()),
            fresh.clone(),
            transcripts,
            Arc::new(crate::DurableApprovals::open(root.path())?),
        )?;
        assert!(restarted.epoch() > host.epoch());
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), task).await??;
        let expected_resumes = if already_running { 1 } else { 0 };
        assert_eq!(
            driver.approval_resumes.load(Ordering::SeqCst),
            expected_resumes
        );
        let recovered = restarted
            .inner
            .records
            .load(&session)?
            .ok_or("missing recovered session")?;
        assert_eq!(recovered.host_epoch, restarted.epoch());
        assert_eq!(recovered.state, HostedState::Interrupted);

        let peer = connect(&restarted, identity).await?;
        let (ack, mut replay) = peer.attach(attach(&session, None)).await?;
        assert_eq!(ack.session.state, HostedState::Interrupted);
        let frame = wait_for(&mut replay, |frame| {
            matches!(
                frame,
                SessionFrame::ApprovalRequested(_) | SessionFrame::Presence { .. }
            )
        })
        .await?;
        assert!(matches!(frame.frame, SessionFrame::Presence { .. }));
        assert!(matches!(
            peer.respond(params).await?,
            RespondResult::AlreadyResolved { .. }
        ));
        assert_eq!(ledger.resolution(&session, &id)?, Some(committed));
        assert_eq!(fresh.approval_resumes.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[tokio::test]
async fn expired_parked_approval_resumes_once_and_rejects_late_answers() -> TestResult {
    let fx = fixture_with(|driver| {
        driver.park = true;
        driver.expire_immediately = true;
    })?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = client.attach(attach(&session, None)).await?;
    client
        .submit(submit(
            &session,
            "approval",
            "expired-approval",
            Cursor::default(),
        ))
        .await?;
    let frame = wait_for(&mut frames, |frame| {
        matches!(frame, SessionFrame::ApprovalRequested(_))
    })
    .await?;
    let SessionFrame::ApprovalRequested(request) = frame.frame else {
        return Err("expected approval".into());
    };
    let late = ApprovalRespondParams {
        request_id: request.id.clone(),
        decision: ReviewDecision::Approved,
        reason: None,
    };
    let frame = wait_for(&mut frames, |frame| {
        matches!(frame, SessionFrame::ApprovalResolved { .. })
    })
    .await?;
    assert!(matches!(frame.frame, SessionFrame::ApprovalResolved {
        request_id, decision: ReviewDecision::Rejected, by,
    } if request_id == request.id && by == "approval timeout"));
    wait_idle(&client, &session).await?;
    assert_eq!(client.respond(late).await?, RespondResult::Expired);
    assert_eq!(fx.driver.approval_resumes.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn restart_expires_only_the_unresumable_hosted_turn_approval() -> TestResult {
    let fx = fixture_with(|driver| driver.park = true)?;
    let tenant = TenantId::try_from_str("approval-owner")?;
    let identity = scoped(1, PermissionTier::Operator, &tenant);
    let first = connect(&fx.host, identity.clone()).await?;
    let session = first.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = first.attach(attach(&session, None)).await?;
    first
        .submit(submit(
            &session,
            "wait",
            "before-restart",
            Cursor::default(),
        ))
        .await?;
    let frame = wait_for(&mut frames, |f| {
        matches!(f, SessionFrame::ApprovalRequested(_))
    })
    .await?;
    let SessionFrame::ApprovalRequested(orphan) = frame.frame else {
        return Err("expected a parked approval".into());
    };
    let mut external = orphan.clone();
    external.id = ApprovalId::new();
    external.work_id = WorkId::new();
    let question = serde_json::json!({"questions": [{
        "question": "Which report?",
        "options": [{"label": "Daily"}, {"label": "Weekly"}]
    }]});
    external.kind = ApprovalKind::DynamicTool {
        turn_id: external.kind.turn_id().clone(),
        tool_name: "ask_user".into(),
        arguments: question.clone(),
    };
    let mut legacy = orphan.clone();
    legacy.id = ApprovalId::new();
    legacy.work_id = WorkId::new();
    legacy.kind = external.kind.clone();
    let root = fx._dir.path();
    let durable = crate::DurableApprovals::open(root)?;
    durable.issue(&session, &orphan, &identity.actor, Some(tenant.clone()))?;
    durable.issue(&session, &external, &identity.actor, Some(tenant.clone()))?;
    let store = harw_session_store::ApprovalStore::new(root);
    store.mark_hosted_turn(&session, &ItemId::try_from_str(orphan.id.as_str())?)?;
    store.issue_with_payload(
        &harw_session_store::ApprovalRecord {
            request: ItemId::try_from_str(legacy.id.as_str())?,
            session: session.clone(),
            call_id: harw_types::ToolCallId::new(),
            actor: identity.actor.clone(),
            issued_at: legacy.requested_at,
            tenant: Some(tenant.clone()),
        },
        &serde_json::to_value(&legacy)?,
    )?;
    drop(frames);

    let restarted_driver = Arc::new(FakeDriver::new(
        Arc::clone(&fx.driver.transcripts),
        Arc::new(MemoryApprovals::new()),
    ));
    let second = SessionHost::open(
        HostConfig::new(root.to_path_buf()),
        Arc::clone(&restarted_driver) as Arc<dyn TurnDriver>,
        Arc::clone(&fx.driver.transcripts) as Arc<dyn crate::replay::TranscriptSource>,
        Arc::new(crate::DurableApprovals::open(root)?),
    )?;
    let (_, mut stale_frames) = first.attach(attach(&session, None)).await?;
    assert_approval_replay_temporarily_unavailable(stale_frames.as_mut()).await?;

    let client = connect(&second, identity).await?;
    let observer = connect(&second, scoped(2, PermissionTier::Observer, &tenant)).await?;
    let foreign_tenant = TenantId::try_from_str("other-tenant")?;
    let foreign = connect(
        &second,
        scoped(3, PermissionTier::Operator, &foreign_tenant),
    )
    .await?;
    assert!(matches!(
        foreign.attach(attach(&session, None)).await,
        Err(PortError::NotFound)
    ));
    let (ack, mut frames) = client.attach(attach(&session, None)).await?;
    assert_eq!(ack.session.state, HostedState::Interrupted);
    let mut replayed = Vec::new();
    loop {
        match next_frame(&mut frames).await?.frame {
            SessionFrame::ApprovalRequested(request) => replayed.push(request),
            SessionFrame::Presence { .. } => break,
            _ => {}
        }
    }
    assert_eq!(replayed.len(), 1);
    let replayed = replayed
        .first()
        .ok_or("durable question was not replayed")?;
    assert_eq!(replayed.id, external.id);
    assert_eq!(replayed.work_id, external.work_id);
    assert_eq!(replayed.timeout_at, external.timeout_at);
    assert_eq!(replayed.kind.question_arguments(), Some(&question));

    client.resume(session.clone()).await?;
    wait_idle(&client, &session).await?;
    let answer =
        serde_json::json!({"answers": [{"question": "Which report?", "selected": ["Weekly"]}]})
            .to_string();
    let approve = |request_id| ApprovalRespondParams {
        request_id,
        decision: ReviewDecision::Approved,
        reason: Some(answer.clone()),
    };
    // Even if a replaced listener still has a parked continuation in memory,
    // it can no longer resolve the request under the previous host epoch.
    assert!(matches!(
        first.respond(approve(orphan.id.clone())).await,
        Err(PortError::Revoked)
    ));
    assert_eq!(
        client.respond(approve(orphan.id)).await?,
        RespondResult::Expired
    );
    assert_eq!(
        client.respond(approve(legacy.id)).await?,
        RespondResult::Expired
    );
    assert!(matches!(
        observer.respond(approve(external.id.clone())).await,
        Err(PortError::Denied(_))
    ));
    assert!(matches!(
        foreign.respond(approve(external.id.clone())).await,
        Err(PortError::NotFound)
    ));
    let invalid = ApprovalRespondParams {
        reason: Some(serde_json::json!({"answers": [{"question": "Which report?", "selected": ["Unlisted"]}]}).to_string()),
        ..approve(external.id.clone())
    };
    assert!(matches!(
        client.respond(invalid).await,
        Err(PortError::Denied(_))
    ));
    let stored_id = ItemId::try_from_str(external.id.as_str())?;
    let (_, mut contended_frames) = second
        .inner
        .records
        .with_current_epoch(second.epoch(), || {
            assert!(matches!(
                client.respond_sync(&approve(external.id.clone())),
                Err(HostError::Busy(_))
            ));
            client.attach_sync(&attach(&session, None))
        })
        .ok_or("hold competing host epoch")??;
    assert_approval_replay_temporarily_unavailable(&mut contended_frames).await?;
    let (_, mut recovered_frames) = client.attach(attach(&session, None)).await?;
    let recovered = wait_for(&mut recovered_frames, |frame| {
        matches!(
            frame,
            SessionFrame::ApprovalRequested(_) | SessionFrame::Presence { .. }
        )
    })
    .await?;
    assert!(
        matches!(recovered.frame, SessionFrame::ApprovalRequested(request) if request.id == external.id)
    );
    assert!(store.resolution(&session, &stored_id)?.is_none());
    assert_eq!(
        client.respond(approve(external.id.clone())).await?,
        RespondResult::Resolved
    );
    assert!(matches!(
        client.respond(approve(external.id)).await?,
        RespondResult::AlreadyResolved { .. }
    ));
    let resolved = store
        .resolution(&session, &stored_id)?
        .ok_or("question answer was not persisted")?;
    assert_eq!(resolved.comment.as_deref(), Some(answer.as_str()));
    assert_eq!(fx.driver.approval_resumes.load(Ordering::SeqCst), 0);
    assert_eq!(restarted_driver.approval_resumes.load(Ordering::SeqCst), 0);
    Ok(())
}

async fn assert_approval_replay_temporarily_unavailable(
    frames: &mut dyn FrameSource,
) -> TestResult {
    let mut incomplete = false;
    for _ in 0..64 {
        let frame = tokio::time::timeout(Duration::from_secs(5), frames.next())
            .await??
            .ok_or("stream ended")?;
        match frame.frame {
            SessionFrame::ApprovalRequested(_) => {
                return Err("unavailable approval was replayed".into());
            }
            SessionFrame::Session(SessionEvent::SessionError {
                message,
                retryable: true,
                ..
            }) if message == APPROVAL_REPLAY_INCOMPLETE_NOTICE => incomplete = true,
            SessionFrame::Presence { .. } => {
                assert!(
                    incomplete,
                    "attachment must signal unavailable approval replay"
                );
                return Ok(());
            }
            _ => {}
        }
    }
    Err("attachment never became ready".into())
}

#[tokio::test]
async fn closed_parked_request_cannot_be_replayed_or_resolved() -> TestResult {
    let fx = fixture_with(|driver| driver.park = true)?;
    let operator = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = operator.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = operator.attach(attach(&session, None)).await?;
    operator
        .submit(submit(&session, "park", "close-parked", Cursor::default()))
        .await?;
    let parked = wait_for(&mut frames, |frame| {
        matches!(frame, SessionFrame::ApprovalRequested(_))
    })
    .await?;
    let SessionFrame::ApprovalRequested(request) = parked.frame else {
        return Err("expected parked request".into());
    };
    operator.close(session.clone()).await?;
    let cursor = Cursor {
        live: parked.cursor.live.saturating_sub(1),
        ..parked.cursor
    };
    let (ack, mut frames) = operator.attach(attach(&session, Some(cursor))).await?;
    assert_eq!(ack.session.state, HostedState::Closed);
    loop {
        match next_frame(&mut frames).await?.frame {
            SessionFrame::ApprovalRequested(_) => return Err("closed request was replayed".into()),
            SessionFrame::Presence { .. } => break,
            _ => {}
        }
    }
    assert_eq!(
        operator
            .respond(ApprovalRespondParams {
                request_id: request.id,
                decision: ReviewDecision::Approved,
                reason: None,
            })
            .await?,
        RespondResult::Expired
    );
    assert_eq!(fx.driver.approval_resumes.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn observer_cannot_approve_or_submit() -> TestResult {
    let fx = fixture_with(|driver| driver.park = true)?;
    let operator = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let observer = connect(&fx.host, local(2, PermissionTier::Observer)).await?;
    let session = operator.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = observer.attach(attach(&session, None)).await?;
    assert!(matches!(
        observer
            .submit(submit(&session, "x", "o1", Cursor::default()))
            .await,
        Err(PortError::Denied(_))
    ));
    operator
        .submit(submit(&session, "rm", "a1", Cursor::default()))
        .await?;
    let requested = wait_for(&mut frames, |f| {
        matches!(f, SessionFrame::ApprovalRequested(_))
    })
    .await?;
    let SessionFrame::ApprovalRequested(request) = requested.frame else {
        return Err("expected approval".into());
    };
    assert!(matches!(
        observer
            .respond(ApprovalRespondParams {
                request_id: request.id,
                decision: ReviewDecision::Approved,
                reason: None,
            })
            .await,
        Err(PortError::Denied(_))
    ));
    Ok(())
}

#[tokio::test]
async fn reattach_replays_the_exact_durable_suffix() -> TestResult {
    // RP-01
    let fx = fixture()?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let mut head = Cursor::default();
    for (index, text) in ["one", "two", "three"].iter().enumerate() {
        let result = client
            .submit(submit(&session, text, &format!("m{index}"), head))
            .await?;
        assert!(
            matches!(result, SubmitResult::Accepted { .. }),
            "{result:?}"
        );
        wait_idle(&client, &session).await?;
        head.durable += 1;
    }
    let from = Cursor {
        generation: 0,
        durable: 1,
        live: 0,
    };
    let (ack, mut frames) = client.attach(attach(&session, Some(from))).await?;
    assert_eq!(ack.head.durable, 3);
    assert_eq!(ack.replay_from.durable, 1);
    let mut durable = Vec::new();
    while durable.len() < 2 {
        let frame = next_frame(&mut frames).await?;
        if let SessionFrame::Turn(TurnEvent::ItemAdded { .. }) = frame.frame {
            durable.push(frame.cursor.durable);
        }
    }
    assert_eq!(durable, vec![2, 3]);
    Ok(())
}

#[tokio::test]
async fn reattach_after_a_terminal_event_does_not_restore_the_completed_turn() -> TestResult {
    for failed in [false, true] {
        let gate = Arc::new(Notify::new());
        let fx = fixture_with(|driver| driver.gate = Some(Arc::clone(&gate)))?;
        let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        let (ack, mut frames) = client.attach(attach(&session, None)).await?;
        let result = client
            .submit(submit(&session, "hello", "m1", ack.head))
            .await?;
        assert!(matches!(result, SubmitResult::Accepted { .. }));
        let delta = wait_for(&mut frames, |frame| {
            matches!(frame, SessionFrame::Turn(TurnEvent::AssistantDelta { .. }))
        })
        .await?;
        let SessionFrame::Turn(TurnEvent::AssistantDelta { turn_id, .. }) = delta.frame else {
            return Err("expected the current turn's delta".into());
        };

        // Emit the terminal event from the current driver while the gate keeps
        // run_turn from returning. Settlement cannot race these attachments.
        let terminal = if failed {
            TurnEvent::TurnFailed {
                turn_id: turn_id.clone(),
                reason: "deterministic failure".into(),
                retryable: false,
            }
        } else {
            TurnEvent::TurnCompleted {
                turn_id: turn_id.clone(),
                usage: None,
            }
        };
        let is_terminal = |frame: &SessionFrame| match frame {
            SessionFrame::Turn(TurnEvent::TurnCompleted { turn_id: id, .. }) => {
                !failed && id == &turn_id
            }
            SessionFrame::Turn(TurnEvent::TurnFailed { turn_id: id, .. }) => {
                failed && id == &turn_id
            }
            _ => false,
        };
        fx.driver
            .sink()
            .ok_or("current driver sink missing")?
            .emit(DriverEvent::Turn(terminal));
        let terminal_cursor = wait_for(&mut frames, &is_terminal).await?.cursor;
        assert!(
            client.list().await?.iter().any(|entry| {
                entry.session_id == session && entry.state == HostedState::Running
            })
        );

        for from in [
            None,
            Some(delta.cursor),
            Some(Cursor {
                live: terminal_cursor.live + 1,
                ..terminal_cursor
            }),
        ] {
            client.detach(session.clone()).await?;
            let (ack, mut frames) = client.attach(attach(&session, from)).await?;
            assert_eq!(ack.session.state, HostedState::Idle);
            let mut observed = None;
            let ready = wait_for(&mut frames, |frame| {
                matches!(
                    frame,
                    SessionFrame::Presence { .. } | SessionFrame::Snapshot { .. }
                ) || is_terminal(frame)
            })
            .await?;
            let ready = if is_terminal(&ready.frame) {
                observed = Some(ready.cursor);
                wait_for(&mut frames, |frame| {
                    matches!(
                        frame,
                        SessionFrame::Presence { .. } | SessionFrame::Snapshot { .. }
                    )
                })
                .await?
            } else {
                ready
            };
            assert!(
                matches!(ready.frame, SessionFrame::Presence { .. }),
                "{:?}",
                ready.frame
            );
            assert_eq!(
                observed,
                from.is_none_or(|cursor| cursor.live <= terminal_cursor.live)
                    .then_some(terminal_cursor)
            );
        }
        gate.notify_one();
        wait_idle(&client, &session).await?;
    }
    Ok(())
}

#[tokio::test]
async fn attach_replays_across_hidden_durable_pages_without_stalling() -> TestResult {
    let dir = tempfile::tempdir()?;
    let transcripts = Arc::new(MemoryTranscripts::new());
    let approvals = Arc::new(MemoryApprovals::new());
    let driver = Arc::new(FakeDriver::new(
        Arc::clone(&transcripts),
        Arc::clone(&approvals),
    ));
    let mut config = HostConfig::new(dir.path().to_path_buf());
    config.queue.max_frames = 4; // 2 transcript records per attach page
    let host = SessionHost::open(config, driver.clone(), transcripts.clone(), approvals)?;
    let phone = connect(&host, local(1, PermissionTier::Operator)).await?;
    let session = phone.create(CreateParams::default()).await?.session_id;
    driver.append_item(&session, "before");
    for sequence in 1..=4 {
        transcripts.append(TranscriptRecord::new(
            session.clone(),
            ThreadRef::from_str("root"),
            sequence,
            jiff::Timestamp::now(),
            RecordKind::Turn,
            serde_json::Value::Null,
        ));
    }
    driver.append_item(&session, "after");

    let mut projected = Cursor::default();
    let mut items = Vec::new();
    for (start, next) in [(0, 2), (2, 4), (4, 6)] {
        let (ack, mut frames) = phone
            .attach(AttachParams {
                profile: StreamProfile::CompactReasoning,
                ..attach(&session, Some(projected))
            })
            .await?;
        assert_eq!(ack.replay_from.durable, start);
        assert_eq!(ack.head.durable, 6);
        loop {
            let envelope = next_frame(&mut frames).await?;
            match envelope.frame {
                SessionFrame::Lagged { resume_from } => {
                    // Android conservatively takes the older of its last
                    // applied frame and the advertised re-attachment cursor.
                    projected = projected.min(resume_from);
                    assert_eq!(projected.durable, next, "page {start} stalled");
                    assert!(next < ack.head.durable, "caught-up page must not lag");
                    break;
                }
                SessionFrame::Presence { .. } => {
                    projected = envelope.cursor;
                    assert_eq!(next, ack.head.durable, "premature ready frame");
                    assert_eq!(projected.durable, next);
                    break;
                }
                SessionFrame::Turn(TurnEvent::ItemAdded { .. }) => {
                    projected = envelope.cursor;
                    items.push(projected.durable);
                }
                SessionFrame::Heartbeat => projected = envelope.cursor,
                other => return Err(format!("unexpected attach frame: {other:?}").into()),
            }
        }
    }
    assert_eq!(items, [1, 6], "no missing or duplicate visible items");
    Ok(())
}

#[tokio::test]
async fn old_generation_forces_resync() -> TestResult {
    // RP-02
    let fx = fixture()?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let from = Cursor {
        generation: 7,
        durable: 0,
        live: 0,
    };
    let (_, mut frames) = client.attach(attach(&session, Some(from))).await?;
    let first = next_frame(&mut frames).await?;
    assert!(matches!(first.frame, SessionFrame::Resync { .. }));
    Ok(())
}

#[tokio::test]
async fn restart_bumps_epoch_and_interrupts_running_sessions() -> TestResult {
    // RP-03
    let dir = tempfile::tempdir()?;
    let transcripts = Arc::new(MemoryTranscripts::new());
    let approvals = Arc::new(MemoryApprovals::new());
    let gate = Arc::new(Notify::new());
    let mut driver = FakeDriver::new(Arc::clone(&transcripts), Arc::clone(&approvals));
    driver.gate = Some(Arc::clone(&gate));
    let driver = Arc::new(driver);
    let first = SessionHost::open(
        HostConfig::new(dir.path().to_path_buf()),
        Arc::clone(&driver) as Arc<dyn TurnDriver>,
        Arc::clone(&transcripts) as Arc<dyn crate::replay::TranscriptSource>,
        Arc::clone(&approvals) as Arc<dyn crate::approvals::ApprovalBackend>,
    )?;
    let client = connect(&first, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    client
        .submit(submit(&session, "long", "r1", Cursor::default()))
        .await?;
    tokio::time::sleep(Duration::from_millis(20)).await;

    // A second host on the same state dir models the restart.
    let second = SessionHost::open(
        HostConfig::new(dir.path().to_path_buf()),
        driver as Arc<dyn TurnDriver>,
        transcripts,
        approvals,
    )?;
    assert_eq!(second.epoch(), first.epoch() + 1);
    let client = connect(&second, local(1, PermissionTier::Operator)).await?;
    let listed = client.list().await?;
    assert_eq!(
        listed.first().map(|s| s.state.clone()),
        Some(HostedState::Interrupted)
    );
    let denied = client
        .submit(submit(&session, "again", "r2", Cursor::default()))
        .await?;
    assert!(matches!(denied, SubmitResult::Denied { .. }));
    client.resume(session.clone()).await?;
    let (ack, _) = client.attach(attach(&session, None)).await?;
    assert_eq!(ack.host_epoch, second.epoch());
    assert_eq!(ack.head.durable, 1, "durable data survives the restart");
    gate.notify_waiters();
    Ok(())
}

#[tokio::test]
async fn revoked_device_stream_closes_and_calls_fail() -> TestResult {
    // REV-01 / REV-02 at the host level
    let fx = fixture()?;
    let device = DeviceId::try_from_str("phone-1")?;
    let tenant = TenantId::try_from_str("t")?;
    let mut identity = scoped(5, PermissionTier::Operator, &tenant);
    identity.device = Some(device.clone());
    let phone = connect(&fx.host, identity.clone()).await?;
    let session = phone.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = phone.attach(attach(&session, None)).await?;
    fx.host.revoke_device(&device);
    wait_for(&mut frames, |f| matches!(f, SessionFrame::Revoked)).await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(5), frames.next())
            .await??
            .is_none()
    );
    assert!(matches!(phone.list().await, Err(PortError::Revoked)));
    assert!(matches!(
        fx.host.connect(identity),
        Err(crate::HostError::Revoked)
    ));
    Ok(())
}

#[tokio::test]
async fn drain_tells_clients_to_come_back() -> TestResult {
    let fx = fixture()?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = client.attach(attach(&session, None)).await?;
    fx.host.drain(1500);
    wait_for(&mut frames, |f| {
        matches!(
            f,
            SessionFrame::HostDraining {
                retry_after_ms: 1500
            }
        )
    })
    .await?;
    assert!(fx.host.connect(local(2, PermissionTier::Operator)).is_err());
    Ok(())
}

/// R18 §7: while draining, new submissions are refused in band; the
/// W00 caps and tenant admission still come first.
#[tokio::test]
async fn drain_refuses_new_submissions() -> TestResult {
    let fx = fixture()?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    fx.host.drain(10);
    assert!(fx.host.is_draining());
    let result = client
        .submit(submit(&session, "hi", "m1", Cursor::default()))
        .await?;
    assert!(matches!(result, SubmitResult::Denied { .. }));
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 0);
    Ok(())
}

/// R18 §2.3: a minor-1 hello never carries an R18 cap, even when the
/// ceiling holds one; features of minor 2 are not negotiated at minor 1.
#[tokio::test]
async fn minor_one_hello_masks_r18_caps_and_features() -> TestResult {
    let fx = fixture()?;
    let mut identity = local(1, PermissionTier::Owner);
    identity.caps = identity.caps.with(crate::identity::gateway_caps_for_tier(
        PermissionTier::Owner,
    ));
    let old = fx.host.connect(identity.clone())?;
    let ack = old
        .hello(HelloParams {
            client_label: "old".into(),
            wire_minor: 1,
            features: vec!["gateway".into(), "compact".into()],
            requested_caps: None,
        })
        .await?;
    assert_eq!(ack.granted, ClientCaps::ALL);
    assert_eq!(ack.features, vec!["compact".to_owned()]);
    let new = fx.host.connect(ClientIdentity {
        connection: crate::identity::ConnectionId::next(),
        ..identity
    })?;
    let ack = new
        .hello(HelloParams {
            client_label: "new".into(),
            wire_minor: 2,
            features: vec!["gateway".into()],
            requested_caps: None,
        })
        .await?;
    assert!(ack.granted.gateway_read && ack.granted.gateway_admin);
    assert!(!ack.granted.tool_call);
    assert_eq!(ack.features, vec!["gateway".to_owned()]);
    Ok(())
}

#[tokio::test]
async fn presence_lists_attached_clients() -> TestResult {
    let fx = fixture()?;
    let laptop = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let phone = connect(&fx.host, local(2, PermissionTier::Observer)).await?;
    let session = laptop.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = laptop.attach(attach(&session, None)).await?;
    let (_, _phone_frames) = phone.attach(attach(&session, None)).await?;
    let presence = wait_for(
        &mut frames,
        |f| matches!(f, SessionFrame::Presence { attached } if attached.len() == 2),
    )
    .await?;
    let SessionFrame::Presence { attached } = presence.frame else {
        return Err("expected presence".into());
    };
    assert!(
        attached
            .iter()
            .any(|entry| entry.caps == ClientCaps::OBSERVE)
    );
    Ok(())
}

#[tokio::test]
async fn settings_need_control_and_apply_when_idle() -> TestResult {
    let fx = fixture()?;
    let operator = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let maintainer = connect(&fx.host, local(2, PermissionTier::Maintainer)).await?;
    let session = operator.create(CreateParams::default()).await?.session_id;
    let params = harw_protocol::session_wire::SetModelParams {
        session_id: session.clone(),
        model: "other".into(),
    };
    assert!(matches!(
        operator.set_model(params.clone()).await,
        Err(PortError::Denied(_))
    ));
    maintainer.set_model(params).await?;
    let applied = fx.driver.settings.lock().map_err(|_| "poisoned")?.clone();
    assert_eq!(applied, vec![Setting::Model("other".into())]);
    Ok(())
}

fn session_error_text(frame: &SessionFrame) -> Option<&str> {
    match frame {
        SessionFrame::Session(harw_protocol::SessionEvent::SessionError { message, .. }) => {
            Some(message.as_str())
        }
        _ => None,
    }
}

#[tokio::test]
async fn driver_error_is_visible_and_next_submit_works() -> TestResult {
    let fx = fixture()?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let (_ack, mut frames) = client.attach(attach(&session, None)).await?;

    let long = "x".repeat(2_000);
    fx.driver.script_failure(Err(HostError::Driver(format!(
        "boom\u{1b}[31m\n\tred {long}"
    ))));
    let first = client
        .submit(submit(&session, "one", "m1", Cursor::default()))
        .await?;
    assert!(matches!(first, SubmitResult::Accepted { .. }));
    let notice = wait_for(&mut frames, |f| session_error_text(f).is_some()).await?;
    let text = session_error_text(&notice.frame).ok_or("no notice")?;
    assert!(
        text.starts_with("turn failed (internal error): driver: boom"),
        "{text}"
    );
    assert!(!text.contains('\u{1b}') && !text.contains('\n'), "{text:?}");
    assert!(
        text.chars().count() < 400,
        "bounded: {}",
        text.chars().count()
    );
    wait_idle(&client, &session).await?;

    // The session is alive: the next submit runs a normal turn.
    let second = client
        .submit(submit(&session, "two", "m2", Cursor::default()))
        .await?;
    assert!(
        matches!(second, SubmitResult::Accepted { .. }),
        "{second:?}"
    );
    wait_for(&mut frames, |f| {
        matches!(f, SessionFrame::Turn(TurnEvent::AssistantDelta { text, .. }) if text == "echo two")
    })
    .await?;
    wait_idle(&client, &session).await?;
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn typed_failure_carries_its_cause_and_never_sets_failed_state() -> TestResult {
    let fx = fixture()?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let (_ack, mut frames) = client.attach(attach(&session, None)).await?;
    for (n, (cause, label)) in [
        (FailureCause::ProviderAuth, "provider authentication failed"),
        (FailureCause::Quota, "provider quota or budget exhausted"),
        (FailureCause::ContextLength, "context length exceeded"),
        (FailureCause::Refusal, "model refused"),
        (FailureCause::RequestFailed, "model request failed"),
    ]
    .into_iter()
    .enumerate()
    {
        fx.driver.script_failure(Ok(TurnOutcome::FailedWith {
            cause,
            reason: "provider said no".into(),
        }));
        let msg = format!("m{n}");
        client
            .submit(submit(&session, "x", &msg, Cursor::default()))
            .await?;
        let notice = wait_for(&mut frames, |f| session_error_text(f).is_some()).await?;
        let text = session_error_text(&notice.frame).ok_or("no notice")?;
        assert_eq!(text, format!("turn failed ({label}): provider said no"));
        wait_idle(&client, &session).await?;
        let listed = client.list().await?;
        assert!(listed.iter().all(|s| s.state != HostedState::Failed));
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_after_restart_explains_itself_and_resume_works() -> TestResult {
    let dir = tempfile::tempdir()?;
    let transcripts = Arc::new(MemoryTranscripts::new());
    let approvals = Arc::new(MemoryApprovals::new());
    let gate = Arc::new(Notify::new());
    let mut driver = FakeDriver::new(Arc::clone(&transcripts), Arc::clone(&approvals));
    driver.gate = Some(Arc::clone(&gate));
    let driver = Arc::new(driver);
    let first = SessionHost::open(
        HostConfig::new(dir.path().to_path_buf()),
        Arc::clone(&driver) as Arc<dyn TurnDriver>,
        Arc::clone(&transcripts) as Arc<dyn crate::replay::TranscriptSource>,
        Arc::clone(&approvals) as Arc<dyn crate::approvals::ApprovalBackend>,
    )?;
    let client = connect(&first, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    client
        .submit(submit(&session, "long", "r1", Cursor::default()))
        .await?;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let second = SessionHost::open(
        HostConfig::new(dir.path().to_path_buf()),
        Arc::clone(&driver) as Arc<dyn TurnDriver>,
        transcripts,
        approvals,
    )?;
    let client = connect(&second, local(1, PermissionTier::Operator)).await?;

    // Attaching explains the state.
    let (_ack, mut frames) = client.attach(attach(&session, None)).await?;
    let notice = wait_for(&mut frames, |f| session_error_text(f).is_some()).await?;
    let text = session_error_text(&notice.frame).ok_or("no notice")?;
    assert!(
        text.contains("interrupted") && text.contains("resume"),
        "{text}"
    );

    // Submitting is refused with a clear reason.
    let denied = client
        .submit(submit(&session, "again", "r2", Cursor::default()))
        .await?;
    let SubmitResult::Denied { reason } = denied else {
        return Err("submit must be denied while interrupted".into());
    };
    assert!(
        reason.contains("interrupted") && reason.contains("resume"),
        "{reason}"
    );

    // Resume returns the session to Idle; the next submit is accepted.
    client.resume(session.clone()).await?;
    wait_idle(&client, &session).await?;
    let mut accepted = client
        .submit(submit(&session, "again", "r3", Cursor::default()))
        .await?;
    if let SubmitResult::Stale { head } = accepted {
        accepted = client.submit(submit(&session, "again", "r3", head)).await?;
    }
    assert!(
        matches!(accepted, SubmitResult::Accepted { .. }),
        "{accepted:?}"
    );
    gate.notify_waiters();
    Ok(())
}

#[test]
fn sanitize_notice_strips_controls_and_bounds_length() {
    use crate::driver::sanitize_notice;
    assert_eq!(sanitize_notice("a\u{1b}[0m\n\t b", 50), "a [0m b");
    assert_eq!(sanitize_notice("   ", 50), "");
    let cut = sanitize_notice(&"é".repeat(10), 4);
    assert_eq!(cut, "éééé\u{2026}");
}

#[tokio::test]
async fn execution_admission_survives_detach_but_not_creator_revocation() -> TestResult {
    let fx = fixture()?;
    let creator = local(501, PermissionTier::Operator);
    let connection = connect(&fx.host, creator.clone()).await?;
    let summary = connection.create(CreateParams::default()).await?;
    let record = fx
        .host
        .inner
        .records
        .load(&summary.session_id)?
        .ok_or("missing record")?;
    let admitted = fx.driver.admissions.lock().map_err(|_| "poisoned")?;
    assert_eq!(admitted.len(), 1);
    assert_eq!(admitted[0].maximum_tier(), PermissionTier::Operator);
    assert_eq!(admitted[0].approval_actor(), &creator.actor);
    assert_eq!(
        admitted[0]
            .principal_with_ceiling(PermissionTier::Observer)
            .tier(),
        PermissionTier::Observer
    );
    drop(admitted);
    drop(connection);
    // Transport loss retains process-local authenticated authority.
    assert!(fx.host.inner.execution_admission(&record)?.is_some());
    fx.host.revoke_connection(creator.connection);
    assert!(matches!(
        fx.host.inner.execution_admission(&record),
        Err(HostError::Denied(_))
    ));
    Ok(())
}

#[tokio::test]
async fn durable_creator_ceiling_requires_reauthentication_after_restart() -> TestResult {
    let fx = fixture()?;
    let creator = local(502, PermissionTier::Operator);
    let connection = connect(&fx.host, creator.clone()).await?;
    let summary = connection.create(CreateParams::default()).await?;
    let record = fx
        .host
        .inner
        .records
        .load(&summary.session_id)?
        .ok_or("missing record")?;
    drop(connection);
    // Only durable metadata survives a new host process.
    let restarted = SessionHost::open(
        HostConfig::new(fx._dir.path().to_path_buf()),
        Arc::clone(&fx.driver) as Arc<dyn TurnDriver>,
        Arc::clone(&fx.driver.transcripts) as Arc<dyn crate::replay::TranscriptSource>,
        Arc::clone(&fx.driver.approvals) as Arc<dyn crate::approvals::ApprovalBackend>,
    )?;
    assert!(matches!(
        restarted.inner.execution_admission(&record),
        Err(HostError::Denied(_))
    ));
    let foreign = connect(&restarted, local(503, PermissionTier::Owner)).await?;
    assert!(restarted.inner.execution_admission(&record).is_err());
    let fresh_creator = connect(&restarted, local(502, PermissionTier::Owner)).await?;
    let admission = restarted
        .inner
        .execution_admission(&record)?
        .ok_or("missing admission")?;
    // Fresh authority may not exceed the persisted request.
    assert_eq!(admission.maximum_tier(), PermissionTier::Operator);
    drop((foreign, fresh_creator));
    Ok(())
}

#[tokio::test]
async fn freshly_authenticated_observer_creator_narrows_cached_operator_authority() -> TestResult {
    let fx = fixture()?;
    let operator = connect(&fx.host, local(504, PermissionTier::Operator)).await?;
    let summary = operator.create(CreateParams::default()).await?;
    let record = fx
        .host
        .inner
        .records
        .load(&summary.session_id)?
        .ok_or("missing record")?;
    drop(operator);
    let downgraded = connect(&fx.host, local(504, PermissionTier::Observer)).await?;
    let admission = fx
        .host
        .inner
        .execution_admission(&record)?
        .ok_or("missing admission")?;
    assert_eq!(admission.maximum_tier(), PermissionTier::Observer);
    drop(downgraded);
    // Dropping the narrower credential may not restore the old cached tier.
    let admission = fx
        .host
        .inner
        .execution_admission(&record)?
        .ok_or("missing admission")?;
    assert_eq!(admission.maximum_tier(), PermissionTier::Observer);
    Ok(())
}

#[tokio::test]
async fn failed_record_publication_discards_unpublished_creator_and_driver_state() -> TestResult {
    let fx = fixture()?;
    let connection = connect(&fx.host, local(505, PermissionTier::Operator)).await?;
    let record_root = fx.host.inner.records.root();
    let backup = fx._dir.path().join("record-backup");
    std::fs::rename(record_root, &backup)?;
    std::fs::write(record_root, b"block record directory")?;
    assert!(connection.create(CreateParams::default()).await.is_err());
    assert_eq!(fx.driver.discarded.load(Ordering::SeqCst), 1);
    assert!(
        fx.host
            .inner
            .execution_creators
            .lock()
            .map_err(|_| "poisoned")?
            .is_empty()
    );
    assert!(fx.host.inner.all_slots().is_empty());
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 0);
    std::fs::remove_file(record_root)?;
    std::fs::rename(backup, record_root)?;
    // Failure leaves no published session, and a new creation can proceed.
    assert!(connection.list().await?.is_empty());
    connection.create(CreateParams::default()).await?;
    Ok(())
}

#[tokio::test]
async fn dropping_create_future_rolls_back_unpublished_authority() -> TestResult {
    let fx = fixture_with(|driver| driver.create_gate = Some(Arc::new(Notify::new())))?;
    let connection = connect(&fx.host, local(506, PermissionTier::Operator)).await?;
    let mut creation = connection.create(CreateParams::default());
    std::future::poll_fn(|cx| {
        assert!(creation.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert!(
        !fx.host
            .inner
            .execution_creators
            .lock()
            .map_err(|_| "poisoned")?
            .is_empty()
    );
    drop(creation);
    assert_eq!(fx.driver.discarded.load(Ordering::SeqCst), 1);
    assert!(
        fx.host
            .inner
            .execution_creators
            .lock()
            .map_err(|_| "poisoned")?
            .is_empty()
    );
    assert!(connection.list().await?.is_empty());
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn policy_invalidation_expires_detached_device_facts_and_allows_fresh_narrower_auth()
-> TestResult {
    let fx = fixture()?;
    let device = DeviceId::try_from_str("policy-device")?;
    let mut identity = local(507, PermissionTier::Operator);
    identity.device = Some(device.clone());
    identity.authenticated_node = Some(harw_types::NodeId::try_from_str("policy-node")?);
    let creator = connect(&fx.host, identity.clone()).await?;
    let summary = creator.create(CreateParams::default()).await?;
    let record = fx
        .host
        .inner
        .records
        .load(&summary.session_id)?
        .ok_or("missing record")?;
    drop(creator);
    assert!(fx.host.authenticated_devices().contains(&device));
    assert!(
        fx.host
            .authenticated_identities()
            .iter()
            .any(|entry| entry.connection == identity.connection)
    );
    fx.host.invalidate_device_policy(&device);
    assert!(fx.host.inner.execution_admission(&record).is_err());
    assert!(fx.host.connect(identity.clone()).is_err());
    identity.connection = crate::identity::ConnectionId::next();
    identity.principal = harw_types::Principal::trusted_ingress(
        identity.principal.kind(),
        identity.principal.id(),
        identity.principal.surface(),
        PermissionTier::Observer,
    );
    identity.caps = crate::identity::caps_for_tier(PermissionTier::Observer);
    let fresh = connect(&fx.host, identity).await?;
    let admission = fx
        .host
        .inner
        .execution_admission(&record)?
        .ok_or("missing admission")?;
    assert_eq!(admission.maximum_tier(), PermissionTier::Observer);
    drop(fresh);
    Ok(())
}

#[tokio::test]
async fn hello_grants_compact_reasoning_and_job_frames() -> TestResult {
    let fx = fixture()?;
    let connection = fx.host.connect(local(1, PermissionTier::Operator))?;
    let ack = connection
        .hello(HelloParams {
            client_label: "phone".into(),
            wire_minor: 2,
            features: vec![
                "compact_reasoning".into(),
                "job_frames".into(),
                "child_frames".into(),
            ],
            requested_caps: None,
        })
        .await?;
    assert_eq!(
        ack.features,
        vec![
            "compact_reasoning".to_owned(),
            "job_frames".to_owned(),
            "child_frames".to_owned()
        ]
    );
    Ok(())
}

fn child_reasoning(session: &SessionId, text: &str) -> DriverEvent {
    DriverEvent::Child {
        agent: SessionId::new(),
        parent: Some(session.clone()),
        role: "explorer".into(),
        event: TurnEvent::ReasoningDelta {
            turn_id: TurnId::new(),
            text: text.into(),
        },
    }
}

fn job_event(work_id: &str) -> DriverEvent {
    DriverEvent::Job {
        work_id: work_id.into(),
        kind: "agent".into(),
        state: "completed".into(),
        summary: Some("explorer".into()),
    }
}

#[tokio::test]
async fn background_child_and_job_frames_reach_clients_after_the_turn() -> TestResult {
    let fx = fixture()?;
    let connection = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = connection.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = connection.attach(attach(&session, None)).await?;
    connection
        .submit(submit(&session, "hi", "m1", Cursor::default()))
        .await?;
    wait_idle(&connection, &session).await?;

    let sink = fx.driver.sink().ok_or("no sink captured")?;
    sink.emit(child_reasoning(&session, "thinking"));
    sink.emit(job_event("w-1"));

    wait_for(&mut frames, |frame| {
        matches!(frame, SessionFrame::Child { role, event: TurnEvent::ReasoningDelta { text, .. }, .. }
            if text == "thinking" && role == "explorer")
    })
    .await?;
    wait_for(&mut frames, |frame| {
        matches!(frame, SessionFrame::Job { work_id, state, .. }
            if work_id == "w-1" && state == "completed")
    })
    .await?;

    // The turn is over: the ring is gone, so a late joiner replaying from the
    // start of the generation must not see the after-turn frames again.
    let viewer = connect(&fx.host, local(2, PermissionTier::Operator)).await?;
    let (_, mut replayed) = viewer
        .attach(attach(&session, Some(Cursor::default())))
        .await?;
    assert_no_side_frames(&mut replayed).await?;
    Ok(())
}

/// Drain a freshly attached stream until it goes quiet; Child/Job frames are
/// not allowed to show up in it.
async fn assert_no_side_frames(source: &mut Box<dyn FrameSource>) -> TestResult {
    while let Ok(next) = tokio::time::timeout(Duration::from_millis(150), source.next()).await {
        let Some(envelope) = next? else { break };
        assert!(
            !matches!(
                envelope.frame,
                SessionFrame::Child { .. } | SessionFrame::Job { .. }
            ),
            "unexpected replayed frame: {:?}",
            envelope.frame
        );
    }
    Ok(())
}

#[tokio::test]
async fn child_frames_during_a_turn_are_ring_buffered_but_job_frames_are_not() -> TestResult {
    let gate = Arc::new(Notify::new());
    let gate_for_driver = Arc::clone(&gate);
    let fx = fixture_with(move |driver| driver.gate = Some(gate_for_driver))?;
    let owner = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = owner.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = owner.attach(attach(&session, None)).await?;
    owner
        .submit(submit(&session, "hold", "m1", Cursor::default()))
        .await?;
    // The scripted delta is the last frame before the driver parks on the gate.
    let delta = wait_for(&mut frames, |frame| {
        matches!(frame, SessionFrame::Turn(TurnEvent::AssistantDelta { .. }))
    })
    .await?;

    let sink = fx.driver.sink().ok_or("no sink captured")?;
    sink.emit(child_reasoning(&session, "during"));
    sink.emit(job_event("w-3"));
    wait_for(
        &mut frames,
        |frame| matches!(frame, SessionFrame::Job { work_id, .. } if work_id == "w-3"),
    )
    .await?;

    let viewer = connect(&fx.host, local(2, PermissionTier::Operator)).await?;
    let (_, mut replayed) = viewer.attach(attach(&session, Some(delta.cursor))).await?;
    let mut saw_child = false;
    for _ in 0..16 {
        let Ok(next) = tokio::time::timeout(Duration::from_millis(300), replayed.next()).await
        else {
            break;
        };
        let Some(envelope) = next? else { break };
        match envelope.frame {
            SessionFrame::Child {
                event: TurnEvent::ReasoningDelta { text, .. },
                ..
            } if text == "during" => saw_child = true,
            SessionFrame::Job { .. } => return Err("job frame was ring-buffered".into()),
            _ => {}
        }
    }
    assert!(saw_child, "child frame of an active turn must be replayed");

    gate.notify_one();
    wait_idle(&owner, &session).await?;
    Ok(())
}

#[tokio::test]
async fn compact_drops_child_reasoning_but_compact_reasoning_keeps_it() -> TestResult {
    let fx = fixture()?;
    let owner = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let viewer = connect(&fx.host, local(2, PermissionTier::Operator)).await?;
    let session = owner.create(CreateParams::default()).await?.session_id;
    owner
        .submit(submit(&session, "hi", "m1", Cursor::default()))
        .await?;
    wait_idle(&owner, &session).await?;

    let (_, mut compact) = owner
        .attach(AttachParams {
            profile: StreamProfile::Compact,
            ..attach(&session, None)
        })
        .await?;
    let (_, mut reasoning) = viewer
        .attach(AttachParams {
            profile: StreamProfile::CompactReasoning,
            ..attach(&session, None)
        })
        .await?;

    let sink = fx.driver.sink().ok_or("no sink captured")?;
    sink.emit(child_reasoning(&session, "r"));
    sink.emit(job_event("w-2"));

    wait_for(&mut reasoning, |frame| {
        matches!(frame, SessionFrame::Child { event: TurnEvent::ReasoningDelta { text, .. }, .. } if text == "r")
    })
    .await?;
    wait_for(
        &mut reasoning,
        |frame| matches!(frame, SessionFrame::Job { work_id, .. } if work_id == "w-2"),
    )
    .await?;

    let saw_reasoning = std::cell::Cell::new(false);
    wait_for(&mut compact, |frame| {
        if matches!(
            frame,
            SessionFrame::Child {
                event: TurnEvent::ReasoningDelta { .. },
                ..
            }
        ) {
            saw_reasoning.set(true);
        }
        matches!(frame, SessionFrame::Job { work_id, .. } if work_id == "w-2")
    })
    .await?;
    assert!(!saw_reasoning.get(), "compact must drop child reasoning");
    Ok(())
}

#[tokio::test]
async fn session_file_requires_steering_and_a_canonical_message_in_the_reader_session() -> TestResult
{
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use harw_protocol::session_wire::{
        FileBeginParams, FileChunkParams, FileFinishParams, FileReadParams, features,
    };
    use sha2::{Digest, Sha256};

    let fx = fixture()?;
    let tenant = TenantId::from_str("first");
    let other = TenantId::from_str("second");
    let connection = fx
        .host
        .connect(scoped(1, PermissionTier::Operator, &tenant))?;
    let hello_files = HelloParams {
        client_label: "files".into(),
        wire_minor: harw_protocol::session_wire::SESSION_WIRE_MINOR,
        requested_caps: None,
        features: vec![features::SESSION_FILES_V1.into()],
    };
    assert!(
        connection
            .hello(hello_files.clone())
            .await?
            .features
            .iter()
            .any(|f| f == features::SESSION_FILES_V1)
    );
    let session = connection.create(CreateParams::default()).await?.session_id;
    let different = connection.create(CreateParams::default()).await?.session_id;
    let old = connect(&fx.host, scoped(2, PermissionTier::Operator, &tenant)).await?;
    let observer = fx
        .host
        .connect(scoped(3, PermissionTier::Operator, &tenant))?;
    observer
        .hello(HelloParams {
            requested_caps: Some(ClientCaps::OBSERVE),
            ..hello_files.clone()
        })
        .await?;
    let foreign = fx
        .host
        .connect(scoped(4, PermissionTier::Operator, &other))?;
    foreign.hello(hello_files).await?;
    let bytes = b"TXT contents forwarded as file data";
    let begin = FileBeginParams {
        session_id: session.clone(),
        name: "note.txt".into(),
        mime: "text/plain".into(),
        sha256: super::session_files::digest_hex(&Sha256::digest(bytes)),
        size_bytes: bytes.len() as u64,
    };
    assert!(old.file_begin(begin.clone()).await.is_err());
    assert!(observer.file_begin(begin.clone()).await.is_err());
    assert!(foreign.file_begin(begin.clone()).await.is_err());
    let file = connection.file_begin(begin).await?;
    let mut prompt = submit(&session, "", "file-only", Cursor::default());
    prompt.files.push(file.file_id.clone());
    assert!(connection.submit(prompt.clone()).await.is_err());
    connection
        .file_chunk(FileChunkParams {
            session_id: session.clone(),
            file_id: file.file_id.clone(),
            offset: 0,
            data_b64: STANDARD.encode(bytes),
        })
        .await?;
    let reference = connection
        .file_finish(FileFinishParams {
            session_id: session.clone(),
            file_id: file.file_id,
        })
        .await?;
    assert!(
        connection
            .submit(SubmitParams {
                session_id: different.clone(),
                ..prompt.clone()
            })
            .await
            .is_err()
    );
    assert!(matches!(
        connection.submit(prompt).await?,
        SubmitResult::Accepted { .. }
    ));
    wait_idle(&connection, &session).await?;
    let records = fx.driver.transcripts.read_from(&session, 0, 10)?;
    let user: TurnItem = serde_json::from_value(
        records
            .first()
            .ok_or("missing file prompt")?
            .payload
            .clone(),
    )?;
    let TurnItem::UserMessage(user) = user else {
        return Err("wrong prompt type".into());
    };
    assert_eq!(user.files, vec![reference]);
    assert!(
        user.file_context
            .contains("TXT contents forwarded as file data")
    );
    let wanted = FileReadParams {
        session_id: session,
        item_id: user.id,
        attachment_index: 0,
        offset: 0,
    };
    assert_eq!(
        observer.file_read(wanted.clone()).await?.data_b64,
        STANDARD.encode(bytes)
    );
    assert!(old.file_read(wanted.clone()).await.is_err());
    assert!(foreign.file_read(wanted.clone()).await.is_err());
    assert!(
        observer
            .file_read(FileReadParams {
                session_id: different,
                ..wanted
            })
            .await
            .is_err()
    );
    Ok(())
}

fn dod_phone_identity() -> TestResult<ClientIdentity> {
    use harw_types::{AuthStrength, IngressSurface, NodeId, Principal, PrincipalKind, TrustZone};

    let mut identity = scoped(
        912,
        PermissionTier::Owner,
        &TenantId::try_from_str("tenant-a")?,
    );
    identity.principal = Principal::trusted_ingress(
        PrincipalKind::Human,
        "device:phone-a",
        IngressSurface::Gateway,
        PermissionTier::Owner,
    );
    identity.device = Some(DeviceId::try_from_str("phone-a")?);
    identity.authenticated_node = Some(NodeId::try_from_str("node-a")?);
    identity.authenticated_key_fingerprint = Some([0x12; 32]);
    identity.zone = TrustZone::Remote;
    identity.strength = AuthStrength::MutualTls;
    Ok(identity)
}

#[tokio::test]
async fn unix_application_window_is_tenant_bound_and_records_authentication_without_identifiers()
-> TestResult {
    use harw_protocol::dod::ApplicationEvent;
    let fx = fixture()?;
    let identity = dod_phone_identity()?;
    let device = identity.device.clone().ok_or("device")?;
    let local = Arc::new(crate::dod_read::LocalDodService::new(
        500,
        identity.tenant.clone(),
        Arc::new(|_, _| Err(PortError::Denied("unused".into()))),
        None,
    ));
    fx.host.bind_application_audit(&local);
    fx.host
        .application_audit(None)
        .record(ApplicationEvent::CommandAdmitted);
    let _admitted = fx.host.connect(identity.clone())?;
    fx.host.revoke_device(&device);
    fx.host.revoke_device(&device);
    assert!(matches!(fx.host.connect(identity), Err(HostError::Revoked)));
    let snapshot = local
        .application
        .snapshot(fx.host.epoch(), i64::MAX)
        .ok_or("window")?;
    assert_eq!(
        snapshot
            .rows
            .iter()
            .map(|row| row.event)
            .collect::<Vec<_>>(),
        [
            ApplicationEvent::DeviceAdmitted,
            ApplicationEvent::DeviceRevoked,
            ApplicationEvent::DeviceRefused,
        ]
    );
    let wire = serde_json::to_string(&snapshot)?;
    for private in ["phone-a", "tenant-a", "node-a", "uid:500"] {
        assert!(!wire.contains(private));
    }
    Ok(())
}

#[test]
fn service_links_are_local_to_a_single_mount_and_never_derive_from_request_ids() -> TestResult {
    use harw_protocol::{
        dod::{ApplicationActivity as Activity, ApplicationEvent as Event, Snapshot},
        terminal::TerminalHandle,
    };
    let identity = dod_phone_identity()?;
    let audit = crate::ApplicationAudit::new(identity.tenant.clone());
    let bound = audit.for_identity(&identity);
    assert!(bound.enabled());
    assert!(
        !crate::ApplicationAudit::new(None)
            .for_identity(&identity)
            .enabled()
    );
    let mut invalid = identity.clone();
    invalid.authenticated_key_fingerprint = None;
    assert!(!audit.for_identity(&invalid).enabled());
    bound.record(Event::DeviceAdmitted);
    bound.record(Event::TerminalOpenReplayed);
    let handle = TerminalHandle {
        id: "f0".repeat(16),
        epoch: 4,
    };
    let target = harw_types::ContentDigest::of(b"exact-launcher-target");
    bound.record_terminal(Event::TerminalOpened, &handle, Some(target));
    bound.record_terminal(
        Event::TerminalAttached,
        &TerminalHandle {
            epoch: 5,
            ..handle.clone()
        },
        Some(target),
    );
    let session = SessionId::new();
    let worker = bound.for_session(&session);
    worker.record(Event::ToolAdmitted);
    worker.record_work("work-a", None);
    let mut changed = identity.clone();
    changed.authenticated_key_fingerprint = Some([0x1a; 32]);
    audit.for_identity(&changed).record(Event::DeviceAdmitted);
    let old = audit.snapshot(88, i64::MAX).ok_or("legacy")?;
    assert!(old.rows.iter().all(|row| row.binding.is_none()));
    let empty = Snapshot::no_assignments();
    let window = audit
        .window(88, i64::MAX, Some((&empty, &[])))
        .ok_or("linked")?;
    let rows = window
        .rows
        .iter()
        .filter_map(|row| row.binding)
        .collect::<Vec<_>>();
    let [peer, replay, opened, attached, tool, work, rotated] = rows.as_slice() else {
        return Err("wrong number of observations".into());
    };
    assert_eq!(peer.peer, replay.peer);
    assert!(matches!(replay.activity, Activity::Peer));
    assert_ne!(peer.peer, rotated.peer);
    assert_eq!(peer.peer, work.peer);
    assert!(matches!((opened.activity,attached.activity),
        (Activity::Terminal{terminal:a,generation:4},Activity::Terminal{terminal:b,generation:5}) if a==b));
    assert!(matches!((tool.activity,work.activity),
        (Activity::Session{session:a},Activity::Work{session:b,..}) if a==b));
    assert!(rows.iter().all(|binding| binding.record.is_none()));
    let other = crate::ApplicationAudit::new(identity.tenant.clone());
    other.for_identity(&identity).record(Event::DeviceAdmitted);
    let new_peer = other
        .window(89, i64::MAX, Some((&empty, &[])))
        .and_then(|w| w.rows.first().and_then(|r| r.binding))
        .ok_or("new mount")?;
    assert_ne!(peer.peer, new_peer.peer);
    let wire = serde_json::to_string(&window)?;
    for value in [
        "phone-a",
        "tenant-a",
        "node-a",
        "work-a",
        handle.id.as_str(),
        session.as_str(),
        &target.to_string(),
    ] {
        assert!(!wire.contains(value));
    }
    Ok(())
}

fn dod_routing_receipt(digest: harw_types::ContentDigest) -> harw_protocol::dod::AnswerReceipt {
    use harw_protocol::dod;
    use harw_types::FindingId;

    dod::AnswerReceipt {
        request: dod::AnswerRequest {
            request_id: FindingId::new().to_string(),
            ticket: dod::QuestionTicket {
                owner_epoch: FindingId::new().to_string(),
                finding_id: FindingId::new().to_string(),
                record_digest: digest.to_string(),
                revision: 1,
            },
            answer: dod::TriageAnswer::AllowCurrent,
        },
        accepted_unix: 1,
        disposition: dod::AnswerDisposition::SkippedCurrentTriage,
    }
}

#[tokio::test]
async fn mounted_inbox_keeps_negotiated_scope_and_receipts_while_source_recovers() -> TestResult {
    use harw_protocol::{dod, session_wire::features};
    use harw_types::dod_audit::{DefenseAction, DefenseAudit, DefenseAuditRow, DefenseOutcome};
    use std::sync::atomic::AtomicBool;

    let fx = fixture()?;
    let source_current = Arc::new(AtomicBool::new(false));
    let grant_text = format!("tenant-a phone-a node-a {}", "12".repeat(32));
    let read = crate::dod_read::DodReadGrant::parse(&grant_text).ok_or("read grant")?;
    let answer = crate::dod_read::DodReadGrant::parse(&grant_text).ok_or("answer grant")?;
    let actor = answer.answer_actor();
    let digest = harw_types::ContentDigest::of(b"synthetic finding");
    let frozen = DefenseAuditRow {
        record_digest: digest,
        issued_unix: 1,
        action: DefenseAction::Freeze,
        outcome: DefenseOutcome::ObservedFrozen,
    };
    let failed = DefenseAuditRow {
        record_digest: digest,
        issued_unix: 2,
        action: DefenseAction::Thaw,
        outcome: DefenseOutcome::RecordedFailure,
    };
    let history = DefenseAudit::capture(2, true, vec![frozen, failed]);
    let receipt = dod_routing_receipt(digest);
    let epoch = receipt.request.ticket.owner_epoch.clone();
    let request_id = receipt.request.request_id.clone();
    let reader = {
        let history = history.clone();
        let source_current = Arc::clone(&source_current);
        let actor = actor.clone();
        Arc::new(
            move |request: dod::SnapshotRequest, options: crate::dod_read::DodReadOptions| {
                let current = source_current.load(Ordering::Acquire);
                let receipt = (request.receipt_request_id.as_ref()
                    == Some(&receipt.request.request_id)
                    && options.actor.as_ref() == Some(&actor))
                .then(|| receipt.clone());
                Ok(dod::Snapshot {
                    assignments: Vec::new(),
                    as_of_unix: 2,
                    source: dod::ExportSource::System,
                    installed: true,
                    warden: dod::WardenState::Unknown,
                    health: dod::ReadState::Missing,
                    health_schema_version: None,
                    health_written_unix: None,
                    health_stale: None,
                    sensors: Vec::new(),
                    sensors_truncated: false,
                    probes: None,
                    coverage: None,
                    expected_sensors: None,
                    findings_state: dod::ReadState::Missing,
                    findings_complete: false,
                    verified_empty: false,
                    findings_retained_total: None,
                    findings_retained_severity: None,
                    application: Some(dod::ApplicationWindow {
                        host_epoch: 7,
                        dropped: 0,
                        rows: Vec::new(),
                    }),
                    defense_audit: Some(history.clone()),
                    defense_audit_unreadable: false,
                    owner_status: Some(
                        if current {
                            "source current"
                        } else {
                            "source unavailable"
                        }
                        .into(),
                    ),
                    findings: Vec::new(),
                    verdicts: None,
                    feed_head: None,
                    feed: None,
                    inbox: request.include_inbox.then(|| dod::InboxPage {
                        owner_epoch: epoch.clone(),
                        source_current: current,
                        coverage_gap: false,
                        skipped_unattributed: 0,
                        open_incidents: None,
                        queued: 0,
                        in_flight: 0,
                        pending_total: 0,
                        as_of_unix: 2,
                        questions: Vec::new(),
                        recent_answers: Vec::new(),
                        journal: None,
                        question_next: None,
                        question_gap: false,
                        receipt,
                        answer_scope: None,
                        terminal_committed: None,
                        terminal: Vec::new(),
                    }),
                })
            },
        )
    };
    let answer_provider: crate::dod_read::DodAnswerProvider =
        Arc::new(|_, _, _| Err(PortError::Denied("verified source unavailable".into())));
    fx.host
        .install_dod_owner(read, reader, true, Some((answer, answer_provider)))?;
    let mut connection = fx.host.connect(dod_phone_identity()?)?;
    // The pinned Onion witness supplies this current-identity guard after admission.
    connection.dod_read_current = Some(Arc::new(|| true));
    let requested = [
        features::DOD_READ_V1,
        features::DOD_INBOX_V1,
        features::DOD_INBOX_PAGES_V1,
        features::DOD_ANSWER_V1,
    ];
    let hello = connection
        .hello(HelloParams {
            client_label: "dod-source-recovery".into(),
            wire_minor: dod::WIRE_MINOR,
            features: requested.iter().map(|name| (*name).to_owned()).collect(),
            requested_caps: None,
        })
        .await?;
    assert!(
        requested
            .iter()
            .all(|feature| hello.features.iter().any(|name| name == feature))
    );
    let query = dod::SnapshotRequest {
        include_inbox: true,
        receipt_request_id: Some(request_id.clone()),
        ..dod::SnapshotRequest::default()
    };
    let snapshot = connection.dod_snapshot(query).await?;
    assert!(
        snapshot.application.is_none(),
        "provider cannot inject service observations"
    );
    // A verified journal can coexist with a stale Inbox and unknown Warden service status.
    assert_eq!(
        snapshot.defense_audit_state(Duration::from_secs(30)),
        dod::DefenseAuditState::Verified
    );
    assert_eq!(snapshot.defense_audit.as_ref(), Some(&history));
    assert_eq!(snapshot.warden, dod::WardenState::Unknown);
    assert_eq!(snapshot.health, dod::ReadState::Missing);
    let stale = snapshot.inbox.ok_or("stale inbox")?;
    assert!(!stale.source_current);
    assert_eq!(stale.answer_scope.as_deref(), Some(actor.as_str()));
    assert_eq!(
        stale
            .receipt
            .as_ref()
            .map(|row| row.request.request_id.as_str()),
        Some(request_id.as_str())
    );
    source_current.store(true, Ordering::Release);
    let recovered = connection
        .dod_snapshot(dod::SnapshotRequest {
            include_inbox: true,
            ..dod::SnapshotRequest::default()
        })
        .await?
        .inbox
        .ok_or("recovered inbox")?;
    assert!(recovered.source_current);
    assert_eq!(recovered.answer_scope.as_deref(), Some(actor.as_str()));
    Ok(())
}

#[tokio::test]
async fn dod_receipt_lookup_rechecks_authority_and_never_resubmits_an_answer() -> TestResult {
    use crate::dod_read::{DodAnswerProvider, DodReadGrant, DodReceiptProvider};
    use harw_protocol::{dod, session_wire::features};
    use harw_types::FindingId;
    use std::sync::atomic::AtomicBool;

    let fx = fixture()?;
    let grant_text = format!("tenant-a phone-a node-a {}", "12".repeat(32));
    let grant = || DodReadGrant::parse(&grant_text).ok_or("missing test grant");
    let actor = grant()?.answer_actor();
    let receipt = dod_routing_receipt(harw_types::ContentDigest::of(b"saved routing answer"));
    let admitted = Arc::new(AtomicBool::new(true));
    let revoke_during_read = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let lookup: DodReceiptProvider = {
        let saved = receipt.clone();
        let admitted = Arc::clone(&admitted);
        let revoke = Arc::clone(&revoke_during_read);
        let reads = Arc::clone(&reads);
        Arc::new(move |caller, request, current| {
            reads.fetch_add(1, Ordering::SeqCst);
            assert_eq!(caller, actor.as_str());
            assert!(current());
            if revoke.load(Ordering::Acquire) {
                admitted.store(false, Ordering::Release);
            }
            // Model a legacy lookup by ID. The host must still compare the entire request.
            Ok((request.request_id == saved.request.request_id).then(|| saved.clone()))
        })
    };
    let answer: DodAnswerProvider = {
        let writes = Arc::clone(&writes);
        Arc::new(move |_, _, _| {
            writes.fetch_add(1, Ordering::SeqCst);
            Err(PortError::Denied("unexpected dispatch".into()))
        })
    };
    fx.host.install_dod_owner_with_receipts(
        grant()?,
        Arc::new(|_, _| Err(PortError::Busy("live snapshot unavailable".into()))),
        true,
        Some((grant()?, answer)),
        Some(lookup),
    )?;

    for (with_answer, with_lookup) in [(false, true), (true, false), (true, true)] {
        let mut connection = if with_answer {
            fx.host.connect_client_domain(
                dod_phone_identity()?,
                harw_protocol::channel::ClientChannel::DodAction,
                Arc::new(|write| write()),
            )?
        } else {
            fx.host.connect(dod_phone_identity()?)?
        };
        connection.bind_transport_admission(Arc::new(|| true));
        let current = Arc::clone(&admitted);
        connection.dod_read_current = Some(Arc::new(move || current.load(Ordering::Acquire)));
        let mut requested = vec![features::DOD_READ_V1.into(), features::DOD_INBOX_V1.into()];
        if with_answer {
            requested.push(features::DOD_ANSWER_V1.to_owned());
        }
        if with_lookup {
            requested.push(features::DOD_ANSWER_RECEIPT_V1.to_owned());
        }
        let hello = connection
            .hello(HelloParams {
                client_label: "dod-receipt".into(),
                wire_minor: dod::WIRE_MINOR,
                features: requested,
                requested_caps: Some(ClientCaps::OBSERVE),
            })
            .await?;
        assert_eq!(
            hello
                .features
                .iter()
                .any(|name| name == features::DOD_ANSWER_RECEIPT_V1),
            with_answer && with_lookup,
        );
        let request = receipt.request.clone();
        if !with_answer || !with_lookup {
            assert!(matches!(
                connection.dod_answer_receipt(request).await,
                Err(PortError::Denied(_))
            ));
            assert_eq!(reads.load(Ordering::SeqCst), 0);
            continue;
        }

        assert_eq!(
            connection.dod_answer_receipt(request.clone()).await?,
            Some(receipt.clone())
        );
        let mut missing = request.clone();
        missing.request_id = FindingId::new().to_string();
        assert_eq!(connection.dod_answer_receipt(missing).await?, None);
        let mut reopened = request.clone();
        reopened.ticket.revision += 1;
        assert!(matches!(
            connection.dod_answer_receipt(reopened).await,
            Err(PortError::Protocol(_))
        ));
        revoke_during_read.store(true, Ordering::Release);
        assert!(matches!(
            connection.dod_answer_receipt(request).await,
            Err(PortError::Revoked)
        ));
    }
    assert_eq!(reads.load(Ordering::SeqCst), 4);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn dod_decision_orders_revocation_without_discarding_committed_receipt() -> TestResult {
    use harw_protocol::{dod, session_wire::features};
    use harw_types::{
        AuthStrength, FindingId, IngressSurface, NodeId, Principal, PrincipalKind, TrustZone,
    };
    use std::sync::Mutex;

    for decision_first in [false, true] {
        let fx = fixture()?;
        let decision_dir = tempfile::tempdir()?;
        let decision = decision_dir.path().join("decision");
        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        let entered = Mutex::new(Some(entered));
        let (resume, resume_rx) = std::sync::mpsc::channel();
        let resume_rx = Mutex::new(resume_rx);
        let receipt = dod::AnswerReceipt {
            request: dod::AnswerRequest {
                request_id: FindingId::new().to_string(),
                ticket: dod::QuestionTicket {
                    owner_epoch: FindingId::new().to_string(),
                    finding_id: FindingId::new().to_string(),
                    record_digest: "ab".repeat(32),
                    revision: 1,
                },
                answer: dod::TriageAnswer::AllowCurrent,
            },
            accepted_unix: 1,
            disposition: dod::AnswerDisposition::SkippedCurrentTriage,
        };
        let answer: crate::dod_read::DodAnswerProvider = {
            let path = decision.clone();
            let receipt = receipt.clone();
            Arc::new(move |_, _, authority| {
                let decide = || {
                    authority.decide(&mut || {
                        harw_fsutil::write_atomic(
                            &path,
                            b"authorized",
                            harw_fsutil::AtomicWriteOptions::private(),
                        )
                        .map_err(|error| PortError::Busy(error.to_string()))
                    })
                };
                if decision_first {
                    decide()?;
                }
                let sender = entered.lock().unwrap().take().unwrap();
                let _ = sender.send(());
                resume_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|error| PortError::Busy(error.to_string()))?;
                if !decision_first {
                    decide()?;
                }
                Ok(receipt.clone())
            })
        };
        let grant = || {
            crate::dod_read::DodReadGrant::parse(&format!(
                "tenant-a phone-a node-a {}",
                "12".repeat(32)
            ))
            .ok_or("answer grant")
        };
        fx.host.install_dod_owner(
            grant()?,
            Arc::new(|_, _| Err(PortError::Denied("unused read fixture".into()))),
            true,
            Some((grant()?, answer)),
        )?;
        let device = DeviceId::try_from_str("phone-a")?;
        let mut identity = scoped(
            912,
            PermissionTier::Owner,
            &TenantId::try_from_str("tenant-a")?,
        );
        identity.principal = Principal::trusted_ingress(
            PrincipalKind::Human,
            "device:phone-a",
            IngressSurface::Gateway,
            PermissionTier::Owner,
        );
        identity.device = Some(device.clone());
        identity.authenticated_node = Some(NodeId::try_from_str("node-a")?);
        identity.authenticated_key_fingerprint = Some([0x12; 32]);
        identity.zone = TrustZone::Remote;
        identity.strength = AuthStrength::MutualTls;
        let mut connection = fx.host.connect_client_domain(
            identity,
            harw_protocol::channel::ClientChannel::DodAction,
            Arc::new(|write| write()),
        )?;
        connection.bind_transport_admission(Arc::new(|| true));
        connection.dod_read_current = Some(Arc::new(|| true));
        connection.dod_policy_gate = Some(Arc::new(|write| write()));
        connection.bind_dod_carrier(Arc::new(|write| write()));
        connection
            .hello(HelloParams {
                client_label: "dod-decision-revocation".into(),
                wire_minor: dod::WIRE_MINOR,
                features: [
                    features::DOD_READ_V1,
                    features::DOD_INBOX_V1,
                    features::DOD_INBOX_PAGES_V1,
                    features::DOD_ANSWER_V1,
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
                requested_caps: Some(ClientCaps::OBSERVE),
            })
            .await?;

        let mut answer = connection.dod_answer(receipt.request.clone());
        tokio::select! {
            entered = entered_rx => entered?,
            result = &mut answer => return Err(format!("answer completed before revocation: {result:?}").into()),
        }
        fx.host.revoke_device(&device);
        resume.send(())?;
        let result = answer.await;
        if decision_first {
            assert_eq!(std::fs::read(&decision)?, b"authorized");
            assert_eq!(result?, receipt);
        } else {
            assert!(matches!(result, Err(PortError::Revoked)));
            assert!(!decision.exists());
        }
    }
    Ok(())
}

#[tokio::test]
async fn live_catalog_epoch_preserves_ordinary_approval_replay_and_owner_fences() -> TestResult {
    use std::num::NonZeroU64;

    let fx = fixture_with(|driver| driver.park = true)?;
    let host = &fx.host;
    let client = connect(host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = client.attach(attach(&session, None)).await?;
    client
        .submit(submit(
            &session,
            "wait",
            "before-refresh",
            Cursor::default(),
        ))
        .await?;
    let frame = wait_for(&mut frames, |f| {
        matches!(f, SessionFrame::ApprovalRequested(_))
    })
    .await?;
    let SessionFrame::ApprovalRequested(pending) = frame.frame else {
        return Err("missing approval before reconciliation".into());
    };

    let epoch = NonZeroU64::new(host.epoch()).ok_or("missing epoch")?;
    let records = &host.inner.records;
    let mut replay = None;
    // A worker already holds a read fence. Reattach a normal chat during
    // reconciliation and ensure that an exclusive epoch writer cannot enter.
    records
        .with_stable_epoch(epoch.get(), || {
            host.with_live_catalog_epoch(epoch, || {
                assert!(host.inner.owner_epoch_effect.try_lock().is_err());
                assert!(records.with_current_epoch(epoch.get(), || ()).is_none());
                replay = Some(client.attach_sync(&attach(&session, None))?.1);
                Ok(())
            })
        })
        .flatten()
        .ok_or("shared catalog epoch unavailable")??;
    let mut replay: Box<dyn FrameSource> = Box::new(replay.ok_or("missing ordinary attachment")?);
    let frame = wait_for(&mut replay, |f| {
        matches!(
            f,
            SessionFrame::ApprovalRequested(_)
                | SessionFrame::Presence { .. }
                | SessionFrame::Session(SessionEvent::SessionError { .. })
        )
    })
    .await?;
    assert!(
        matches!(frame.frame, SessionFrame::ApprovalRequested(request) if request.id == pending.id)
    );

    records
        .with_current_epoch(epoch.get(), || {
            assert!(host.with_live_catalog_epoch(epoch, || Ok(())).is_none());
        })
        .ok_or("exclusive owner fence unavailable")?;
    host.drain(0);
    assert!(host.with_live_catalog_epoch(epoch, || Ok(())).is_none());

    let other = fixture()?;
    let retired = &other.host;
    let previous = NonZeroU64::new(retired.epoch()).ok_or("missing original epoch")?;
    retired.inner.records.next_epoch()?;
    assert!(
        retired
            .with_live_catalog_epoch(previous, || Ok(()))
            .is_none()
    );
    Ok(())
}

#[test]
fn human_effect_orders_host_drain_and_refuses_following_effects() -> TestResult {
    use std::sync::{TryLockError, mpsc};

    let fx = fixture()?;
    let identity = local(1000, PermissionTier::Owner);
    let host = &fx.host;
    let timeout = Duration::from_secs(2);
    std::thread::scope(|threads| {
        let (paused, pause_seen) = mpsc::channel();
        let (resume, decision_released) = mpsc::channel();
        let acting = identity.clone();
        let effect = threads.spawn(move || {
            host.with_current_human(&acting, || {
                paused.send(()).expect("effect reached its final gate");
                decision_released
                    .recv_timeout(timeout)
                    .expect("test released effect");
            })
        });
        pause_seen.recv_timeout(timeout).expect("effect paused");
        assert!(matches!(
            host.inner.human_decision.try_lock(),
            Err(TryLockError::WouldBlock)
        ));

        let (draining, drain_started) = mpsc::channel();
        let drain = threads.spawn(move || {
            draining
                .send(())
                .expect("drain thread reached its operation");
            host.drain(0);
        });
        drain_started.recv_timeout(timeout).expect("drain started");
        assert!(!host.is_draining());
        resume.send(()).expect("effect still paused");
        assert_eq!(effect.join().expect("effect thread"), Some(()));
        drain.join().expect("drain thread");
        assert!(host.is_draining());
        assert_eq!(host.with_current_human(&identity, || ()), None);
    });
    Ok(())
}

#[tokio::test]
async fn persistent_uia_requires_exact_current_client_and_owner_grant() -> TestResult {
    use crate::membership::{UserMembershipResolver, VerifiedUserMembership};
    use crate::{
        AssistantDeliveryScope, AssistantDeviceGrant, AssistantGrantAuthority,
        AssistantHistoryRequest, AssistantHistoryRole, AssistantPresentationProvider,
        AssistantSubmitStatus, AssistantTrust, AssistantTurnTarget,
        canonical_persistent_uia_user_message_id,
    };
    use harw_protocol::items::AssistantMessageItem;
    use harw_protocol::uia::{
        AssistantAvailability, AssistantCapability, AssistantInstanceId, AssistantInstanceRef,
        AssistantPresentationSnapshot, DefinitionRef,
    };
    use harw_types::{
        AuthStrength, ContentDigest, IngressSurface, NodeId, Principal, PrincipalKind, TrustZone,
    };
    use std::{
        num::NonZeroU64,
        sync::atomic::{AtomicBool, AtomicU64},
    };

    struct Membership(VerifiedUserMembership);

    impl UserMembershipResolver for Membership {
        fn resolve_current(
            &self,
            identity: &ClientIdentity,
        ) -> Result<Option<VerifiedUserMembership>, HostError> {
            Ok(self.0.matches(identity).then(|| self.0.clone()))
        }
    }

    struct Grants {
        instance: AssistantInstanceId,
        second: AssistantInstanceId,
        revision: AtomicU64,
        read_conversation: AtomicBool,
        send_conversation: AtomicBool,
        policy: std::sync::Mutex<()>,
        wrong_device: AtomicBool,
        wrong_epoch: AtomicBool,
        expired: AtomicBool,
    }

    impl AssistantGrantAuthority for Grants {
        fn current_grant(
            &self,
            instance: &AssistantInstanceRef,
            member: &VerifiedUserMembership,
        ) -> Result<Option<AssistantDeviceGrant>, HostError> {
            if instance.key.instance_id != self.instance && instance.key.instance_id != self.second
            {
                return Ok(None);
            }
            let Some(revision) = NonZeroU64::new(self.revision.load(Ordering::Acquire)) else {
                return Ok(None);
            };
            let mut instance = instance.clone();
            let mut member = member.clone();
            if self.wrong_device.load(Ordering::Acquire) {
                member.key_fingerprint = [111; 32];
            }
            if self.wrong_epoch.load(Ordering::Acquire) {
                instance.coordinator.epoch = NonZeroU64::MAX;
            }
            Ok(Some(AssistantDeviceGrant {
                settings_scope: None,
                lifecycle_scope: None,
                instance,
                member,
                revision,
                expires_at: if self.expired.load(Ordering::Acquire) {
                    jiff::Timestamp::UNIX_EPOCH
                } else {
                    jiff::Timestamp::MAX
                },
                capabilities: {
                    let mut capabilities = vec![AssistantCapability::Discover];
                    if self.read_conversation.load(Ordering::Acquire) {
                        capabilities.push(AssistantCapability::ReadConversation);
                    }
                    if self.send_conversation.load(Ordering::Acquire) {
                        capabilities.push(AssistantCapability::SendMessage);
                    }
                    capabilities
                },
            }))
        }

        fn with_current_send(
            &self,
            instance: &AssistantInstanceRef,
            member: &VerifiedUserMembership,
            revision: NonZeroU64,
            expires_at: jiff::Timestamp,
            commit: &mut dyn FnMut() -> Result<(), HostError>,
        ) -> Result<(), HostError> {
            let _guard = self.policy.lock().map_err(|_| HostError::Revoked)?;
            let grant = self
                .current_grant(instance, member)?
                .ok_or(HostError::Revoked)?;
            if grant.revision != revision
                || grant.expires_at != expires_at
                || !grant
                    .capabilities
                    .contains(&AssistantCapability::SendMessage)
                || !grant
                    .capabilities
                    .contains(&AssistantCapability::ReadConversation)
            {
                return Err(HostError::Revoked);
            }
            commit()
        }

        fn with_current_delivery(
            &self,
            instance: &AssistantInstanceRef,
            member: &VerifiedUserMembership,
            revision: NonZeroU64,
            expires_at: jiff::Timestamp,
            capability: AssistantCapability,
            deliver: &mut dyn FnMut() -> Result<(), HostError>,
        ) -> Result<(), HostError> {
            if capability == AssistantCapability::SendMessage {
                return self.with_current_send(instance, member, revision, expires_at, deliver);
            }
            let _guard = self.policy.try_lock().map_err(|_| HostError::Revoked)?;
            let grant = self
                .current_grant(instance, member)?
                .ok_or(HostError::Revoked)?;
            if grant.revision != revision
                || grant.expires_at != expires_at
                || !grant
                    .capabilities
                    .contains(&AssistantCapability::ReadConversation)
            {
                return Err(HostError::Revoked);
            }
            deliver()
        }
    }

    struct Presentation {
        grant: Arc<Grants>,
        calls: AtomicUsize,
        cross_tenant: AtomicBool,
        revoked_during_read: AtomicBool,
    }

    impl AssistantPresentationProvider for Presentation {
        fn read_presentation(
            &self,
            instance: &AssistantInstanceRef,
            viewer: &VerifiedUserMembership,
            include_unread: bool,
        ) -> Result<Option<AssistantPresentationSnapshot>, HostError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            assert_eq!(viewer.device.as_str(), "uia-client");
            assert_eq!(
                include_unread,
                self.grant.read_conversation.load(Ordering::Acquire)
            );
            let mut instance = instance.clone();
            if self.cross_tenant.load(Ordering::Acquire) {
                instance.key.scope.tenant = TenantId::from_str("uia-other-tenant");
            }
            if self.revoked_during_read.load(Ordering::Acquire) {
                self.grant.revision.store(0, Ordering::Release);
            }
            Ok(Some(AssistantPresentationSnapshot {
                instance,
                display_name: "Mia".into(),
                description: None,
                avatar: None,
                definition: DefinitionRef {
                    id: "uia-mia".into(),
                    revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"uia-mia"),
                },
                config_revision: NonZeroU64::MIN,
                availability: AssistantAvailability::Available,
                last_verified_unix: NonZeroU64::MIN,
                capabilities: vec![
                    AssistantCapability::Discover,
                    AssistantCapability::ReadConversation,
                    AssistantCapability::Configure,
                ],
                unread_count: Some(5),
            }))
        }
    }

    let fx = fixture()?;
    let tenant = TenantId::try_from_str("uia-owner-tenant")?;
    let member = VerifiedUserMembership {
        user_id: "uia-owner".into(),
        tenant: tenant.clone(),
        device: DeviceId::try_from_str("uia-client")?,
        node: NodeId::try_from_str("uia-peer")?,
        key_fingerprint: [17; 32],
        issued_revision: 3,
    };
    let instance = AssistantInstanceId::parse("uia-fixture")?;
    let read = AssistantCapability::ReadConversation;
    let grants = Arc::new(Grants {
        instance: instance.clone(),
        second: AssistantInstanceId::parse("uia-fixture-second")?,
        revision: AtomicU64::new(1),
        read_conversation: AtomicBool::new(true),
        send_conversation: AtomicBool::new(false),
        policy: std::sync::Mutex::new(()),
        wrong_device: AtomicBool::new(false),
        wrong_epoch: AtomicBool::new(false),
        expired: AtomicBool::new(false),
    });
    let trust = AssistantTrust {
        issuer: NodeId::try_from_str("uia-issuer")?,
        issuer_key_fingerprint: [23; 32],
        coordinator: NodeId::try_from_str("uia-coordinator")?,
        coordinator_key_fingerprint: [29; 32],
    };
    fx.host
        .install_user_memberships(Arc::new(Membership(member.clone())))?;
    fx.host
        .install_persistent_uia_admission(trust, grants.clone())?;
    let presentation = Arc::new(Presentation {
        grant: grants.clone(),
        calls: AtomicUsize::new(0),
        cross_tenant: AtomicBool::new(false),
        revoked_during_read: AtomicBool::new(false),
    });
    fx.host
        .install_persistent_uia_presentation(presentation.clone())?;
    assert!(!fx.host.persistent_uia_discovery_available());

    let mut identity = scoped(832, PermissionTier::Owner, &tenant);
    identity.principal = Principal::trusted_ingress(
        PrincipalKind::Human,
        "device:uia-client",
        IngressSurface::Gateway,
        PermissionTier::Owner,
    );
    identity.zone = TrustZone::Remote;
    identity.strength = AuthStrength::MutualTls;
    identity.device = Some(member.device.clone());
    identity.authenticated_node = Some(member.node);
    identity.authenticated_key_fingerprint = Some(member.key_fingerprint);
    let mut client = connect(&fx.host, identity.clone()).await?;
    assert!(
        client
            .admit_persistent_uia(instance.clone(), read)
            .await
            .is_err()
    );
    assert!(
        client
            .read_persistent_uia_presentation(instance.clone())
            .await
            .is_err()
    );
    assert_eq!(presentation.calls.load(Ordering::Acquire), 0);

    // Test only. The dedicated binder will derive this from the accepted
    // Client Onion publication and registered listener gate.
    let live = Arc::new(AtomicBool::new(true));
    let current = Arc::clone(&live);
    client.persistent_uia_client = Some(Arc::new(move || current.load(Ordering::Acquire)));
    client.bind_transport_admission(Arc::new(|| true));
    assert!(
        client
            .discover_persistent_uias(Default::default())
            .await
            .is_err()
    );
    let admitted = client.admit_persistent_uia(instance.clone(), read).await?;
    assert_eq!(admitted.grant_revision(), NonZeroU64::MIN);
    assert_eq!(admitted.instance().key.scope.tenant, tenant);
    assert_eq!(admitted.instance().key.scope.user_id, member.user_id);
    assert_eq!(admitted.instance().coordinator.epoch.get(), fx.host.epoch());
    assert!(client.revalidate_persistent_uia(&admitted).await.is_ok());
    assert!(
        client
            .admit_persistent_uia(instance.clone(), AssistantCapability::SendMessage)
            .await
            .is_err()
    );
    assert!(
        client
            .admit_persistent_uia(AssistantInstanceId::parse("uia-other")?, read)
            .await
            .is_err()
    );

    for fence in [&grants.wrong_device, &grants.wrong_epoch, &grants.expired] {
        fence.store(true, Ordering::Release);
        assert!(
            client
                .admit_persistent_uia(instance.clone(), read)
                .await
                .is_err()
        );
        assert!(client.revalidate_persistent_uia(&admitted).await.is_err());
        fence.store(false, Ordering::Release);
    }
    grants.revision.store(2, Ordering::Release);
    assert!(client.revalidate_persistent_uia(&admitted).await.is_err());
    assert!(
        client
            .admit_persistent_uia(instance.clone(), read)
            .await
            .is_ok()
    );

    identity.connection = crate::ConnectionId(833);
    let mut other = connect(&fx.host, identity).await?;
    other.bind_transport_admission(Arc::new(|| true));
    other.persistent_uia_client = Some(Arc::new(|| true));
    assert!(
        other
            .admit_persistent_uia(instance.clone(), read)
            .await
            .is_ok()
    );
    assert!(other.revalidate_persistent_uia(&admitted).await.is_err());

    let snapshot = client
        .read_persistent_uia_presentation(instance.clone())
        .await?;
    assert_eq!(snapshot.display_name, "Mia");
    assert_eq!(
        snapshot.capabilities,
        vec![AssistantCapability::Discover, read]
    );
    assert_eq!(snapshot.unread_count, Some(5));
    grants.read_conversation.store(false, Ordering::Release);
    let snapshot = client
        .read_persistent_uia_presentation(instance.clone())
        .await?;
    assert_eq!(snapshot.capabilities, vec![AssistantCapability::Discover]);
    assert_eq!(snapshot.unread_count, None);
    grants.read_conversation.store(true, Ordering::Release);

    presentation.cross_tenant.store(true, Ordering::Release);
    assert!(
        client
            .read_persistent_uia_presentation(instance.clone())
            .await
            .is_err()
    );
    presentation.cross_tenant.store(false, Ordering::Release);
    presentation
        .revoked_during_read
        .store(true, Ordering::Release);
    assert!(
        client
            .read_persistent_uia_presentation(instance.clone())
            .await
            .is_err()
    );
    grants.revision.store(2, Ordering::Release);

    use crate::uia_catalog::{PersonalUiaCatalog, PersonalUiaModelRoute, PersonalUiaRecord};
    use harw_types::{ModelId, ProviderId};
    use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};

    let catalog_dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let transcript_dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let second_dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let catalog = Arc::new(PersonalUiaCatalog::open(catalog_dir.path())?);
    let transcripts = Arc::new(harw_session_store::TranscriptStore::new(
        transcript_dir.path(),
    ));
    let second_transcripts = Arc::new(harw_session_store::TranscriptStore::new(second_dir.path()));
    assert!(!fx.host.persistent_uia_history_available());
    let route = PersonalUiaModelRoute {
        provider: ProviderId::try_from_str("approved-provider")?,
        model: ModelId::try_from_str("approved-model")?,
    };
    let mut record = PersonalUiaRecord {
        created_at: None,
        lifecycle: Default::default(),
        profile_policy: None,
        instance: admitted.instance().key.clone(),
        coordinator_node: admitted.instance().coordinator.node.clone(),
        coordinator_key: admitted.instance().coordinator.key_fingerprint,
        canonical_session: SessionId::new(),
        definition: snapshot.definition,
        config_revision: NonZeroU64::MIN,
        model_route: Some(route.clone()),
    };
    catalog.compare_and_set(None, &record)?;
    let mut second_ref = admitted.instance().clone();
    second_ref.key.instance_id = grants.second.clone();
    let second_route = PersonalUiaModelRoute {
        provider: ProviderId::try_from_str("second-provider")?,
        model: ModelId::try_from_str("second-model")?,
    };
    let second_record = PersonalUiaRecord {
        instance: second_ref.key.clone(),
        canonical_session: SessionId::new(),
        model_route: Some(second_route.clone()),
        ..record.clone()
    };
    catalog.compare_and_set(None, &second_record)?;
    assert!(
        fx.host
            .install_persistent_uia_writers(
                Arc::clone(&catalog),
                vec![
                    (admitted.instance().clone(), Arc::clone(&transcripts)),
                    (second_ref.clone(), Arc::clone(&transcripts)),
                ]
            )
            .is_err()
    );
    fx.host.install_persistent_uia_writers(
        Arc::clone(&catalog),
        vec![
            (admitted.instance().clone(), Arc::clone(&transcripts)),
            (second_ref.clone(), Arc::clone(&second_transcripts)),
        ],
    )?;
    assert!(fx.host.persistent_uia_history_available());
    let target = |expected_head| AssistantTurnTarget {
        instance: admitted.instance().clone(),
        canonical_session: record.canonical_session.clone(),
        definition: record.definition.clone(),
        config_revision: record.config_revision,
        model_route: route.clone(),
        expected_head,
    };

    grants.send_conversation.store(true, Ordering::Release);
    // Stand-in for the dedicated carrier's ordered gate. This is separate
    // from the ordinary transport liveness callback used for reads.
    let carrier = Arc::new(std::sync::Mutex::new(true));
    let carrier_live = Arc::clone(&carrier);
    let gate: crate::AssistantSendGate = Arc::new(move |commit| {
        let guard = carrier_live.try_lock().map_err(|_| HostError::Revoked)?;
        if *guard {
            commit()
        } else {
            Err(HostError::Revoked)
        }
    });
    client.persistent_uia_send = Some(Arc::clone(&gate));
    client.persistent_uia_delivery = Some(gate);
    let client = Arc::new(client);
    let send = AssistantCapability::SendMessage;
    let stale = Cursor {
        durable: 1,
        ..Cursor::default()
    };
    assert!(
        client
            .acquire_persistent_uia_writer(
                client.admit_persistent_uia(instance.clone(), send).await?,
                target(stale),
            )
            .is_err()
    );
    let mut wrong_route = target(Cursor::default());
    wrong_route.model_route.model = ModelId::try_from_str("unapproved-model")?;
    assert!(
        client
            .acquire_persistent_uia_writer(
                client.admit_persistent_uia(instance.clone(), send).await?,
                wrong_route,
            )
            .is_err()
    );
    let history = || AssistantHistoryRequest {
        instance_id: instance.clone(),
        config_revision: NonZeroU64::MIN,
        before: None,
        limit: std::num::NonZeroU16::MIN,
    };
    let empty = client
        .read_persistent_uia_history(history())
        .await?
        .submit_horizon();
    let expected = client.resolve_persistent_uia_submit_horizon(&empty).await?;
    assert_eq!(expected, Cursor::default());
    let original = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let horizon_live = Arc::clone(&original);
    let restricted = empty
        .clone()
        .restrict(move || horizon_live.load(Ordering::Acquire))
        .restrict(|| true);
    let retired = client.acquire_persistent_uia_writer_with_horizon(
        client.admit_persistent_uia(instance.clone(), send).await?,
        target(expected),
        &restricted,
    )?;
    retired.revalidate()?;
    original.store(false, Ordering::Release);
    assert!(matches!(retired.revalidate(), Err(HostError::Revoked)));
    assert!(matches!(
        retired.read_history(NonZeroU64::MIN),
        Err(HostError::Revoked)
    ));
    let late = TurnItem::UserMessage(UserMessageItem {
        id: ItemId::new(),
        content: vec![ContentPart::Text {
            text: "retired route".into(),
        }],
        files: Vec::new(),
        file_context: String::new(),
    });
    assert!(matches!(
        retired.append_turn(&late),
        Err(HostError::Revoked)
    ));
    drop(retired);
    assert!(matches!(
        client
            .resolve_persistent_uia_submit_horizon(&restricted)
            .await,
        Err(HostError::Revoked)
    ));
    let writer = client.acquire_persistent_uia_writer_with_horizon(
        client.admit_persistent_uia(instance.clone(), send).await?,
        target(expected),
        &empty,
    )?;
    let second_history = AssistantHistoryRequest {
        instance_id: second_ref.key.instance_id.clone(),
        ..history()
    };
    let second_horizon = client
        .read_persistent_uia_history(second_history)
        .await?
        .submit_horizon();
    let second_send = client
        .admit_persistent_uia(second_ref.key.instance_id.clone(), send)
        .await?;
    let second_target = || AssistantTurnTarget {
        instance: second_ref.clone(),
        canonical_session: second_record.canonical_session.clone(),
        definition: second_record.definition.clone(),
        config_revision: second_record.config_revision,
        model_route: second_route.clone(),
        expected_head: Cursor::default(),
    };
    assert!(
        client
            .acquire_persistent_uia_writer_with_horizon(
                second_send.clone(),
                second_target(),
                &empty,
            )
            .is_err()
    );
    let second_writer = client.acquire_persistent_uia_writer_with_horizon(
        second_send,
        second_target(),
        &second_horizon,
    )?;
    let private_second = TurnItem::UserMessage(UserMessageItem {
        id: ItemId::new(),
        content: vec![ContentPart::Text {
            text: "second private transcript".into(),
        }],
        files: Vec::new(),
        file_context: String::new(),
    });
    second_writer.append_turn(&private_second)?;
    assert!(
        harw_session_store::head(&second_transcripts, &second_record.canonical_session)?.len > 0
    );
    assert_eq!(
        harw_session_store::head(&transcripts, &second_record.canonical_session)?.len,
        0
    );
    // The sender and the synchronous gate both admit the reply. The store
    // must still reject an expired disclosure before changing this head.
    let late = TurnItem::AssistantMessage(AssistantMessageItem {
        id: ItemId::new(),
        content: vec![ContentPart::Text {
            text: "late reply".into(),
        }],
        phase: Some(harw_types::MessagePhase::FinalAnswer),
    });
    let mut attempted = false;
    let result =
        second_writer.append_disclosed_reply_until(&late, jiff::Timestamp::MIN, |publish| {
            attempted = true;
            publish()
        });
    assert!(attempted && result.is_err());
    assert_eq!(
        harw_session_store::head(&second_transcripts, &second_record.canonical_session)?
            .next_sequence,
        1
    );
    drop(second_writer);
    assert!(
        client
            .acquire_persistent_uia_writer(
                client.admit_persistent_uia(instance.clone(), send).await?,
                target(Cursor::default()),
            )
            .is_err()
    );
    assert!(writer.read_history(NonZeroU64::MIN)?.is_empty());
    let request_id = ItemId::try_from_str("receipt-reconnect-test")?;
    let user_id =
        canonical_persistent_uia_user_message_id(&record.instance, client.identity(), &request_id)?;
    assert_eq!(
        other
            .read_persistent_uia_submit_status(
                admitted.instance(),
                record.config_revision,
                &request_id
            )
            .await?,
        AssistantSubmitStatus::Unknown,
    );
    let input = TurnItem::UserMessage(UserMessageItem {
        id: user_id.clone(),
        content: vec![ContentPart::Text {
            text: "hello".into(),
        }],
        files: Vec::new(),
        file_context: String::new(),
    });
    let reply_id = ItemId::new();
    let reply = TurnItem::AssistantMessage(AssistantMessageItem {
        id: reply_id.clone(),
        content: vec![ContentPart::Text {
            text: "hello back".into(),
        }],
        phase: Some(harw_types::MessagePhase::FinalAnswer),
    });
    writer.append_turn(&input)?;
    assert_eq!(
        other
            .read_persistent_uia_submit_status(
                admitted.instance(),
                record.config_revision,
                &request_id
            )
            .await?,
        AssistantSubmitStatus::UserCommitted {
            user_message: user_id.clone()
        },
    );
    assert!(
        client
            .resolve_persistent_uia_submit_horizon(&empty)
            .await
            .is_err()
    );
    assert_eq!(
        writer
            .read_history(NonZeroU64::new(4096).ok_or("history budget")?)?
            .len(),
        1
    );
    let page = client.read_persistent_uia_history(history()).await?;
    assert!(page.instance == *admitted.instance());
    assert_eq!(page.config_revision, NonZeroU64::MIN);
    assert_eq!(page.messages.len(), 1);
    assert!(page.messages[0].role == AssistantHistoryRole::User);
    assert_eq!(page.messages[0].text, "hello");
    assert!(page.next.is_none());
    let proof = page.submit_horizon();
    assert_eq!(
        client.resolve_persistent_uia_submit_horizon(&proof).await?,
        stale
    );
    assert!(
        other
            .resolve_persistent_uia_submit_horizon(&proof)
            .await
            .is_err()
    );
    let history_delivery =
        client.persistent_uia_delivery_guard(proof.clone(), AssistantDeliveryScope::History)?;
    let confirmation = client
        .persistent_uia_delivery_guard(proof.clone(), AssistantDeliveryScope::TurnConfirmation)?;
    // One socket poll was admitted and returned Pending. No lock is kept
    // while waiting for the socket. Withdraw grant before the next poll.
    let mut transmitted = 0;
    history_delivery.release(&mut || {
        transmitted += 1;
        Ok(())
    })?;
    {
        let _policy = grants.policy.lock().map_err(|_| "test grants poisoned")?;
        grants.read_conversation.store(false, Ordering::Release);
    }
    assert!(matches!(
        history_delivery.release(&mut || {
            transmitted += 1;
            Ok(())
        }),
        Err(PortError::Revoked)
    ));
    assert_eq!(transmitted, 1);
    assert!(client.read_persistent_uia_history(history()).await.is_err());
    assert!(
        client
            .revalidate_persistent_uia_history(&page)
            .await
            .is_err()
    );
    grants.read_conversation.store(true, Ordering::Release);

    writer.append_turn(&reply)?;
    assert_eq!(
        other
            .read_persistent_uia_submit_status(
                admitted.instance(),
                record.config_revision,
                &request_id
            )
            .await?,
        AssistantSubmitStatus::UserCommitted {
            user_message: user_id.clone()
        },
    );
    // A detached cycle holds these read fences during exact local execution
    // admission. The genuine outgoing chat result can finish while both are
    // held. A maintainer still cannot advance or exclusively fence the epoch.
    let records = &fx.host.inner.records;
    let epoch = fx.host.epoch();
    records
        .with_stable_epoch(epoch, || {
            catalog.with_exact_records(&[&record], || {
                assert_eq!(records.durable_epoch()?.get(), epoch);
                assert_eq!(records.with_current_epoch(epoch, || ()), None);
                writer.complete_foreground_receipt(&user_id, &reply_id, ContentDigest::of(b"hello"))
            })
        })
        .ok_or("worker epoch fence unavailable")??;
    assert_eq!(
        other
            .read_persistent_uia_submit_status(
                admitted.instance(),
                record.config_revision,
                &request_id
            )
            .await?,
        AssistantSubmitStatus::Completed {
            user_message: user_id,
            assistant_message: reply_id
        },
    );
    assert_eq!(
        writer
            .read_history(NonZeroU64::new(4096).ok_or("history budget")?)?
            .len(),
        2
    );

    record.config_revision = NonZeroU64::MIN.checked_add(1).ok_or("catalog revision")?;
    catalog.compare_and_set(Some(NonZeroU64::MIN), &record)?;
    assert!(client.read_persistent_uia_history(history()).await.is_err());
    assert!(
        client
            .revalidate_persistent_uia_history(&page)
            .await
            .is_err()
    );
    assert!(
        client
            .resolve_persistent_uia_submit_horizon(&proof)
            .await
            .is_err()
    );
    assert!(matches!(
        confirmation.release(&mut || {
            transmitted += 1;
            Ok(())
        }),
        Err(PortError::Revoked)
    ));
    assert_eq!(transmitted, 1);
    assert!(writer.append_turn(&reply).is_err());
    drop(writer);
    let renewed = client.acquire_persistent_uia_writer(
        client.admit_persistent_uia(instance.clone(), send).await?,
        AssistantTurnTarget {
            instance: admitted.instance().clone(),
            canonical_session: record.canonical_session.clone(),
            definition: record.definition.clone(),
            config_revision: record.config_revision,
            model_route: route,
            expected_head: Cursor {
                durable: 3,
                ..Cursor::default()
            },
        },
    )?;
    {
        let mut current = carrier.lock().map_err(|_| "test carrier poisoned")?;
        *current = false;
    }
    assert!(matches!(
        renewed.append_turn(&reply),
        Err(HostError::Revoked)
    ));
    assert_eq!(
        harw_session_store::head(&transcripts, &record.canonical_session)?.next_sequence,
        3
    );

    live.store(false, Ordering::Release);
    assert!(
        client
            .admit_persistent_uia(instance.clone(), read)
            .await
            .is_err()
    );
    fx.host.revoke_device(&member.device);
    assert!(other.admit_persistent_uia(instance, read).await.is_err());
    Ok(())
}
