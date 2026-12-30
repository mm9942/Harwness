//! Host integration tests against the W00 test matrix (§9): identity,
//! tenancy, approvals, arbitration, replay, restart and revocation.

mod client_domains;
mod dod_overview;
mod dod_wake;
mod legacy_approvals;
mod local_job_operator;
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
    CancelSignal, CompactionEnd, DriverEvent, DriverFuture, EventSink, FailureCause,
    LastCompaction, LimitChange, SessionLimits, SessionLimitsPatch, SessionLimitsView, Setting,
    TurnDriver, TurnInput, TurnOutcome,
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
    /// Where the host puts prompt images; `None` = this host takes none.
    media: Option<harw_media::MediaStore>,
    /// Ends of `compact_session` in order; none left = not implemented.
    compactions: std::sync::Mutex<std::collections::VecDeque<Result<CompactionEnd, HostError>>>,
    compact_calls: AtomicUsize,
    /// A compaction reports its start here and waits for its release.
    compact_gate: Option<(Arc<Notify>, Arc<Notify>)>,
    compact_fault: Option<CompactFault>,
    /// Answer of `session_limits`; `None` = not implemented.
    limits_view: std::sync::Mutex<Option<Option<SessionLimitsView>>>,
    /// What the driver knows once a setting made it load the session.
    limits_when_loaded: std::sync::Mutex<Option<SessionLimitsView>>,
    /// Refuse every mode, as the real driver does with an unknown one.
    refuse_modes: bool,
}

/// How a scripted compaction misbehaves after its start.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CompactFault {
    Panic,
    IgnoresCancel,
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
            media: None,
            compactions: std::sync::Mutex::new(std::collections::VecDeque::new()),
            compact_calls: AtomicUsize::new(0),
            compact_gate: None,
            compact_fault: None,
            limits_view: std::sync::Mutex::new(None),
            limits_when_loaded: std::sync::Mutex::new(None),
            refuse_modes: false,
        }
    }

    fn script_compaction(&self, end: Result<CompactionEnd, HostError>) {
        if let Ok(mut compactions) = self.compactions.lock() {
            compactions.push_back(end);
        }
    }

    /// Every limits setting the driver got, in order.
    fn limits(&self) -> Vec<SessionLimits> {
        self.settings.lock().map_or_else(
            |_| Vec::new(),
            |settings| {
                settings
                    .iter()
                    .filter_map(|setting| match setting {
                        Setting::Limits(limits) => Some(*limits),
                        _ => None,
                    })
                    .collect()
            },
        )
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
        self.append_user_files(session, text, Vec::new(), Vec::new(), String::new());
    }

    fn append_user_files(
        &self,
        session: &SessionId,
        text: &str,
        images: Vec<harw_protocol::MediaRef>,
        files: Vec<harw_protocol::session_wire::SessionFileRef>,
        file_context: String,
    ) {
        let head = self.transcripts.head(session).unwrap_or(0);
        let mut content = vec![ContentPart::Text { text: text.into() }];
        content.extend(images.into_iter().map(|media| ContentPart::Media {
            media,
            detail: None,
        }));
        let item = TurnItem::UserMessage(UserMessageItem {
            files,
            file_context,
            id: ItemId::new(),
            content,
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
    fn archive_media_store(&self) -> Option<&harw_media::MediaStore> {
        self.media.as_ref()
    }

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
            // Like the runtime: the start arrives only as a session event.
            sink.emit(DriverEvent::Session(SessionEvent::TurnStarted {
                session_id: input.session_id.clone(),
                turn_id: turn_id.clone(),
            }));
            self.append_user_files(
                &input.session_id,
                &input.text,
                input.images,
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
                    _ = cancel.changed() => {
                        sink.emit(DriverEvent::Turn(TurnEvent::TurnAborted { turn_id }));
                        return Ok(TurnOutcome::Interrupted);
                    }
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
            sink.emit(DriverEvent::Turn(TurnEvent::TurnCompleted {
                turn_id,
                usage: None,
            }));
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
        if self.refuse_modes && matches!(setting, Setting::Mode(_)) {
            return Box::pin(async { Err(HostError::Protocol("unknown mode".into())) });
        }
        if let Ok(mut settings) = self.settings.lock() {
            settings.push(setting);
        }
        if let Ok(mut loaded) = self.limits_when_loaded.lock()
            && let Some(loaded) = loaded.take()
            && let Ok(mut view) = self.limits_view.lock()
        {
            *view = Some(Some(loaded));
        }
        Box::pin(async { Ok(()) })
    }

    fn compact_session(
        &self,
        session: &SessionId,
        mut cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, CompactionEnd> {
        let session = session.clone();
        Box::pin(async move {
            let end = self
                .compactions
                .lock()
                .ok()
                .and_then(|mut ends| ends.pop_front());
            let Some(end) = end else {
                return Err(HostError::NotImplemented("session compaction"));
            };
            self.compact_calls.fetch_add(1, Ordering::SeqCst);
            if let Some((entered, release)) = &self.compact_gate {
                entered.notify_one();
                match self.compact_fault {
                    Some(CompactFault::Panic) => panic!("scripted compaction panic"),
                    Some(CompactFault::IgnoresCancel) => std::future::pending::<()>().await,
                    None => tokio::select! {
                        () = release.notified() => {}
                        _ = cancel.changed() => return Ok(CompactionEnd::Cancelled),
                    },
                }
            }
            if let Ok(CompactionEnd::Applied {
                tokens_before,
                tokens_after,
                summarized,
            }) = end
            {
                self.append_item(&session, "summary");
                sink.emit(DriverEvent::DurableAdvanced);
                // Neither of the two may open a turn at the clients.
                sink.emit(DriverEvent::Turn(TurnEvent::TurnStarted {
                    turn_id: TurnId::new(),
                    thread_id: ThreadId::from_str(session.as_str()),
                }));
                sink.emit(DriverEvent::Turn(TurnEvent::CompactionApplied {
                    turn_id: Some(TurnId::new()),
                    reason: "manual".into(),
                    items_before: 24,
                    items_after: 3,
                    tokens_before: Some(tokens_before),
                    tokens_after: Some(tokens_after),
                    summarized,
                    elided_results: 0,
                }));
            }
            end
        })
    }

    fn session_limits(&self, _: &SessionId) -> Result<Option<SessionLimitsView>, HostError> {
        self.limits_view
            .lock()
            .ok()
            .and_then(|view| view.clone())
            .ok_or(HostError::NotImplemented("session limits"))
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
    fixture_configured(configure, |_| {})
}

fn fixture_configured(
    configure: impl FnOnce(&mut FakeDriver),
    limit: impl FnOnce(&mut HostConfig),
) -> TestResult<Fixture> {
    let dir = tempfile::tempdir()?;
    let transcripts = Arc::new(MemoryTranscripts::new());
    let approvals = Arc::new(MemoryApprovals::new());
    let mut driver = FakeDriver::new(Arc::clone(&transcripts), Arc::clone(&approvals));
    configure(&mut driver);
    let driver = Arc::new(driver);
    let mut config = HostConfig::new(dir.path().to_path_buf());
    limit(&mut config);
    let host = SessionHost::open(
        config,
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

/// Wait until the session is idle and settled: the list already shows `Idle`
/// once a turn is finished on the wire.
async fn wait_idle(connection: &HostConnection, session: &SessionId) -> TestResult {
    for _ in 0..200 {
        let list = connection.list().await?;
        let settled = connection
            .host
            .loaded_slot(session)
            .is_none_or(|slot| slot.lock().is_ok_and(|state| !state.arbiter.is_running()));
        if settled
            && list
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
            client
                .list()
                .await?
                .iter()
                .any(|entry| { entry.session_id == session && entry.state == HostedState::Idle })
        );
        {
            // Settlement still owns the real state.
            let slot = fx.host.inner.loaded_slot(&session).ok_or("slot missing")?;
            let state = slot.lock()?;
            assert_eq!(state.record.state, HostedState::Running);
            assert!(state.arbiter.is_running());
        }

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
        text.chars().count() < 800,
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

/// Only names the folder in which chats are bound to isolated projects.
struct RoutesOnly(std::path::PathBuf);

impl crate::index::ProfileIndex for RoutesOnly {
    fn sessions_root(&self) -> &std::path::Path {
        &self.0
    }
    fn projects(
        &self,
        _: &harw_protocol::session_wire::ProjectsParams,
    ) -> Result<crate::index::ProjectPage, HostError> {
        Ok(crate::index::ProjectPage {
            projects: Vec::new(),
            next_cursor: None,
        })
    }
    fn page(
        &self,
        _: &harw_protocol::session_wire::PageParams,
    ) -> Result<crate::index::ProfilePage, HostError> {
        Ok(crate::index::ProfilePage {
            rows: Vec::new(),
            next_cursor: None,
        })
    }
    fn row(&self, _: &SessionId) -> Result<Option<crate::index::ProfileRow>, HostError> {
        Ok(None)
    }
    fn newest(&self, _: usize) -> Result<Vec<crate::index::ProfileRow>, HostError> {
        Ok(Vec::new())
    }
    fn resolve_project(&self, _: &str) -> Result<Option<crate::index::ResolvedProject>, HostError> {
        Ok(None)
    }
    fn workdir(&self, _: &SessionId) -> Result<Option<std::path::PathBuf>, HostError> {
        Ok(None)
    }
}

#[tokio::test]
async fn owner_activity_shows_each_device_only_its_own_ordinary_chats() -> TestResult {
    use crate::index::{ProfileShare, ShareMode, ShareSettings};
    use crate::membership::VerifiedUserMembership;
    use harw_protocol::dod::{ApplicationEvent as Event, Snapshot};
    use harw_types::{IngressSurface, NodeId, Principal, PrincipalKind};

    fn member(user: &str, device: &str, node: &str, key: u8) -> TestResult<VerifiedUserMembership> {
        Ok(VerifiedUserMembership {
            user_id: user.into(),
            tenant: TenantId::try_from_str("tenant-a")?,
            device: DeviceId::try_from_str(device)?,
            node: NodeId::try_from_str(node)?,
            key_fingerprint: [key; 32],
            issued_revision: 1,
        })
    }

    /// Every device gets a connection id of its own.
    fn identity(member: &VerifiedUserMembership) -> TestResult<ClientIdentity> {
        let mut identity = dod_phone_identity()?;
        identity.principal = Principal::trusted_ingress(
            PrincipalKind::Human,
            format!("device:{}", member.device.as_str()),
            IngressSurface::Gateway,
            PermissionTier::Owner,
        );
        identity.tenant = Some(member.tenant.clone());
        identity.device = Some(member.device.clone());
        identity.authenticated_node = Some(member.node.clone());
        identity.authenticated_key_fingerprint = Some(member.key_fingerprint);
        Ok(identity)
    }

    let state = tempfile::tempdir()?;
    let profile = tempfile::tempdir()?;
    let tenant = TenantId::try_from_str("tenant-a")?;
    let transcripts = Arc::new(MemoryTranscripts::new());
    let approvals = Arc::new(MemoryApprovals::new());
    let driver = FakeDriver::new(Arc::clone(&transcripts), Arc::clone(&approvals));
    let host = SessionHost::open_with_profile(
        HostConfig::new(state.path().to_path_buf()),
        Arc::new(driver) as Arc<dyn TurnDriver>,
        transcripts,
        approvals,
        crate::tool_host::ToolHost::disabled(),
        ProfileShare {
            settings: ShareSettings {
                mode: ShareMode::Continue,
                tenant: tenant.clone(),
                legacy_rows: 10,
                listener_tier: PermissionTier::Owner,
            },
            index: Arc::new(RoutesOnly(profile.path().to_path_buf())),
        },
    )?;
    let local = Arc::new(
        crate::dod_read::LocalDodService::new(
            500,
            Some(tenant),
            Arc::new(|_, _| Err(PortError::Denied("unused".into()))),
            None,
        )
        .with_workload_observations(Arc::new(|_: &Snapshot| Vec::new())),
    );
    host.bind_application_audit(&local);

    let first = member("owner", "phone-a", "node-a", 0x12)?;
    let second = member("owner", "phone-b", "node-b", 0x13)?;
    let stranger = member("other-owner", "phone-c", "node-c", 0x14)?;
    let first_id = identity(&first)?;
    let second_id = identity(&second)?;
    let stranger_id = identity(&stranger)?;
    let first_phone = connect(&host, first_id.clone()).await?;
    let second_phone = connect(&host, second_id.clone()).await?;
    let stranger_phone = connect(&host, stranger_id.clone()).await?;
    let open = first_phone
        .create(CreateParams::default())
        .await?
        .session_id;
    let isolated = first_phone
        .create(CreateParams::default())
        .await?
        .session_id;
    let second_chat = second_phone
        .create(CreateParams::default())
        .await?
        .session_id;
    let stranger_chat = stranger_phone
        .create(CreateParams::default())
        .await?
        .session_id;

    let newest = || -> TestResult<u64> {
        let window = local
            .application
            .snapshot(host.epoch(), i64::MAX)
            .ok_or("window")?;
        Ok(window.rows.last().ok_or("row")?.sequence)
    };
    let audit = |identity: &ClientIdentity, session: &SessionId| {
        host.application_audit(identity.tenant.as_ref())
            .for_identity(identity)
            .for_session(session)
    };
    let refused = |identity: &ClientIdentity, session: &SessionId| -> TestResult<u64> {
        audit(identity, session).record(Event::ToolRefused);
        newest()
    };
    let work = |identity: &ClientIdentity, session: &SessionId| -> TestResult<u64> {
        audit(identity, session).record_work("work", None);
        newest()
    };
    let shown = vec![refused(&first_id, &open)?, work(&first_id, &open)?];
    let hidden = vec![refused(&first_id, &isolated)?, work(&first_id, &isolated)?];
    let seconds = vec![
        refused(&second_id, &second_chat)?,
        work(&second_id, &second_chat)?,
    ];
    let strangers = vec![refused(&stranger_id, &stranger_chat)?];
    // Acting in the chat of another device belongs into no window.
    refused(&second_id, &open)?;
    refused(&stranger_id, &open)?;

    let mut view = Snapshot::no_assignments();
    view.as_of_unix = i64::MAX;
    let read = |member: &VerifiedUserMembership| -> TestResult<Vec<u64>> {
        let window = host.owner_dod_activity(member, &view).ok_or("activity")?;
        Ok(window.rows.iter().map(|row| row.sequence).collect())
    };
    // The chat is visible until it belongs to an isolated project.
    assert_eq!(read(&first)?, [shown.clone(), hidden].concat());
    let part = harw_session_store::PartId::parse(&"2".repeat(64))?;
    harw_session_store::bind_session(profile.path(), &isolated, &part)?;

    // Every device of an owner gets a window of its own. The devices do not
    // see each other, not even with the same owner.
    assert_eq!(read(&first)?, shown);
    assert_eq!(read(&second)?, seconds);
    assert_eq!(read(&stranger)?, strangers);

    let window = host.owner_dod_activity(&first, &view).ok_or("activity")?;
    let wire = serde_json::to_string(&window)?;
    for value in [
        "phone-a",
        "phone-b",
        "tenant-a",
        "owner",
        open.as_str(),
        isolated.as_str(),
    ] {
        assert!(!wire.contains(value));
    }
    let mut foreign = first.clone();
    foreign.tenant = TenantId::try_from_str("tenant-b")?;
    assert!(host.owner_dod_activity(&foreign, &view).is_none());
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
                    assigned_details: Vec::new(),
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
                    dispatcher: None,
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
                    history: None,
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

/// An authenticated DoD read visit and the features its hello granted.
async fn dod_visit(
    host: &SessionHost,
    identity: ClientIdentity,
    current: bool,
    requested: &[&str],
) -> TestResult<(HostConnection, Vec<String>)> {
    let mut connection = host.connect(identity)?;
    if current {
        connection.dod_read_current = Some(Arc::new(|| true));
    }
    let hello = connection
        .hello(HelloParams {
            client_label: "dod-history".into(),
            wire_minor: harw_protocol::dod::WIRE_MINOR,
            features: requested.iter().map(|name| (*name).to_owned()).collect(),
            requested_caps: None,
        })
        .await?;
    Ok((connection, hello.features))
}

/// Parallel tests share the two process-wide read permits. Only `Busy` is
/// tried again.
async fn dod_read_when_free(
    connection: &HostConnection,
    request: &harw_protocol::dod::SnapshotRequest,
) -> Result<harw_protocol::dod::Snapshot, PortError> {
    for _ in 0..500 {
        match connection.dod_snapshot(request.clone()).await {
            Err(PortError::Busy(_)) => tokio::time::sleep(Duration::from_millis(10)).await,
            answer => return answer,
        }
    }
    Err(PortError::Busy("DoD read stayed busy".into()))
}

fn dod_json_bytes<T: serde::Serialize>(value: &T) -> TestResult<usize> {
    Ok(serde_json::to_vec(value)?.len())
}

#[tokio::test]
async fn dod_history_is_negotiated_separately_on_every_visit() -> TestResult {
    use harw_protocol::{channel::ClientChannel, dod, session_wire::features};

    let fx = fixture()?;
    let grant_text = format!("tenant-a phone-a node-a {}", "12".repeat(32));
    let grant = crate::dod_read::DodReadGrant::parse(&grant_text).ok_or("read grant")?;
    let page = dod::HistoryPage {
        rows: Vec::new(),
        next_before: None,
        cursor_lost: false,
        total: 0,
        oldest_unix: None,
        unreadable_lines: 0,
        complete: true,
    };
    let reads = Arc::new(AtomicUsize::new(0));
    let provider: crate::dod_read::DodReadProvider = {
        let reads = Arc::clone(&reads);
        let page = page.clone();
        Arc::new(move |request, _| {
            reads.fetch_add(1, Ordering::SeqCst);
            let mut snapshot = dod::Snapshot::no_assignments();
            snapshot.history = request.history.is_some().then(|| page.clone());
            Ok(snapshot)
        })
    };
    fx.host.install_dod_owner(grant, provider, false, None)?;
    let both = [features::DOD_READ_V1, features::DOD_HISTORY_V1];
    let ordinary = dod::SnapshotRequest::default();
    let origin = dod::SnapshotRequest {
        include_origin: true,
        ..dod::SnapshotRequest::default()
    };
    let history = dod::SnapshotRequest {
        history: Some(dod::HistoryRequest::default()),
        ..dod::SnapshotRequest::default()
    };
    let full = dod::SnapshotRequest {
        include_origin: true,
        ..history.clone()
    };
    let not_negotiated = PortError::Denied("DoD history not negotiated".into());

    // No inbox is mounted, and none is needed.
    let (visit, granted) = dod_visit(&fx.host, dod_phone_identity()?, true, &both).await?;
    assert_eq!(granted, both);
    assert_eq!(
        dod_read_when_free(&visit, &full).await?.history,
        Some(page.clone())
    );
    assert_eq!(dod_read_when_free(&visit, &ordinary).await?.history, None);
    let served = reads.load(Ordering::SeqCst);
    let assigned = dod::SnapshotRequest {
        include_origin: true,
        ..dod::SnapshotRequest::assigned()
    };
    assert!(matches!(
        visit.dod_snapshot(assigned).await,
        Err(PortError::Protocol(_))
    ));
    // A summary visit stays closed whatever else it negotiated.
    visit.dod_overview.negotiated.store(true, Ordering::Release);
    assert_eq!(
        visit.dod_snapshot(full.clone()).await.err(),
        Some(PortError::Denied("overview visit is summary only".into()))
    );
    assert_eq!(reads.load(Ordering::SeqCst), served);

    // A reconnect that does not ask again, or an older client.
    let (visit, granted) = dod_visit(
        &fx.host,
        dod_phone_identity()?,
        true,
        &[features::DOD_READ_V1],
    )
    .await?;
    assert_eq!(granted, [features::DOD_READ_V1]);
    assert_eq!(dod_read_when_free(&visit, &ordinary).await?.history, None);
    let served = reads.load(Ordering::SeqCst);
    for request in [&origin, &history, &full] {
        assert_eq!(
            visit.dod_snapshot(request.clone()).await.err(),
            Some(not_negotiated.clone())
        );
    }

    // The feature never stands in for the read right itself.
    let (visit, granted) = dod_visit(
        &fx.host,
        dod_phone_identity()?,
        true,
        &[features::DOD_HISTORY_V1],
    )
    .await?;
    assert!(granted.is_empty());
    assert!(matches!(
        visit.dod_snapshot(full.clone()).await,
        Err(PortError::Denied(_))
    ));

    let mut other_device = dod_phone_identity()?;
    other_device.device = Some(DeviceId::try_from_str("phone-b")?);
    let mut other_node = dod_phone_identity()?;
    other_node.authenticated_node = Some(harw_types::NodeId::try_from_str("node-b")?);
    let mut other_key = dod_phone_identity()?;
    other_key.authenticated_key_fingerprint = Some([0x13; 32]);
    for (identity, current) in [
        (dod_phone_identity()?, false),
        (other_device, true),
        (other_node, true),
        (other_key, true),
    ] {
        let (visit, granted) = dod_visit(&fx.host, identity, current, &both).await?;
        assert!(granted.is_empty());
        for request in [&ordinary, &full] {
            assert!(matches!(
                visit.dod_snapshot(request.clone()).await,
                Err(PortError::Denied(_))
            ));
        }
    }

    // The decision visit refuses the whole hello.
    let mut decision = fx.host.connect_client_domain(
        dod_phone_identity()?,
        ClientChannel::DodAction,
        Arc::new(|write| write()),
    )?;
    decision.bind_transport_admission(Arc::new(|| true));
    decision.dod_read_current = Some(Arc::new(|| true));
    let refused = decision
        .hello(HelloParams {
            client_label: "dod-history-decision".into(),
            wire_minor: dod::WIRE_MINOR,
            features: [
                features::DOD_READ_V1,
                features::DOD_INBOX_V1,
                features::DOD_ANSWER_V1,
                features::DOD_HISTORY_V1,
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            requested_caps: Some(ClientCaps::OBSERVE),
        })
        .await;
    assert_eq!(
        refused.err(),
        Some(PortError::Denied("unexpected client channel hello".into()))
    );
    assert_eq!(reads.load(Ordering::SeqCst), served);
    Ok(())
}

#[tokio::test]
async fn a_full_dod_snapshot_fits_one_session_message() -> TestResult {
    use harw_protocol::{dod, session_wire::features};

    const KIB: usize = 1024;
    // harw-session-ws: `DEFAULT_MAX_MESSAGE_BYTES`.
    const MAX_MESSAGE: usize = 1024 * KIB;
    // harw-runtime, dod_watch/origin.rs: `MAX_ORIGINS` and `MAX_SNAPSHOT`.
    const MAX_ORIGINS: usize = 96 * KIB;
    const MAX_SNAPSHOT: usize = 768 * KIB;
    // Budget of one history page in plan 29, security center.
    const MAX_HISTORY: usize = 128 * KIB;

    let origin = dod::FindingOrigin {
        facts: [
            dod::OriginKind::User,
            dod::OriginKind::Process,
            dod::OriginKind::Service,
            dod::OriginKind::Container,
            dod::OriginKind::Path,
        ]
        .into_iter()
        .map(|kind| dod::OriginFact {
            kind,
            value: Some("v".repeat(240)),
            certainty: dod::OriginCertainty::Observed,
            reason: None,
        })
        .collect(),
        first_seen_unix: Some(1),
        occurrences: Some(2),
    };
    let mut snapshot = dod::Snapshot::no_assignments();
    snapshot.as_of_unix = 1;
    snapshot.source = dod::ExportSource::System;
    snapshot.health = dod::ReadState::Readable;
    snapshot.health_written_unix = Some(1);
    snapshot.health_stale = Some(false);
    snapshot.findings_state = dod::ReadState::Readable;
    // A control character takes six bytes in JSON, the most of any byte.
    snapshot.sensors = (0..dod::MAX_SENSORS)
        .map(|index| dod::SensorRow {
            id: format!("sensor-{index}"),
            state: dod::SensorState::Degraded,
            last_ok_unix: Some(1),
            readings: 1,
            errors: 1,
            readings_reported: true,
            errors_reported: true,
            reason: Some("\u{1}".repeat(dod::MAX_LABEL_BYTES)),
            detail: None,
        })
        .collect();
    snapshot.findings = (0..dod::MAX_FINDINGS)
        .map(|index| dod::FindingRow {
            id: format!("finding-{index}"),
            rule: "listener-new".into(),
            severity: "high".into(),
            observed_unix: 1,
            summary: "\u{1}".repeat(dod::MAX_SUMMARY_BYTES),
            instance: None,
            sequence: None,
            scope_obfuscated: false,
            basis: None,
            sensor: None,
            record_digest: None,
            containment: None,
            attribution: None,
            origin: Some(origin.clone()),
        })
        .collect();
    let history = dod::HistoryPage {
        rows: (0..dod::MAX_HISTORY_ROWS)
            .map(|index| dod::IncidentEntry {
                id: format!("entry-{index}"),
                kind: dod::IncidentKind::Group,
                incident_id: Some(4),
                rule: Some("listener-new".into()),
                severity: Some("high".into()),
                summary: Some("s".repeat(dod::MAX_SUMMARY_BYTES)),
                first_unix: 1,
                last_unix: 1,
                reports: 16,
                findings: vec!["f".repeat(64); dod::MAX_ENTRY_FINDINGS],
                outcome: Some(dod::IncidentOutcome::Verdict),
                origin: Some(origin.clone()),
            })
            .collect(),
        next_before: Some(dod::HistoryCursor::try_from("e1.41".to_owned())?),
        cursor_lost: false,
        total: 512,
        oldest_unix: Some(1),
        unreadable_lines: 0,
        complete: true,
    };
    assert!(dod_json_bytes(&origin)? * dod::MAX_FINDINGS <= MAX_ORIGINS);
    assert!(dod_json_bytes(&history)? <= MAX_HISTORY);
    snapshot.history = Some(history);
    let provided = dod_json_bytes(&snapshot)?;
    assert!(
        (640 * KIB..=MAX_SNAPSHOT).contains(&provided),
        "snapshot of {provided} bytes"
    );

    let fx = fixture()?;
    let grant_text = format!("tenant-a phone-a node-a {}", "12".repeat(32));
    let grant = crate::dod_read::DodReadGrant::parse(&grant_text).ok_or("read grant")?;
    let provider: crate::dod_read::DodReadProvider = {
        let snapshot = snapshot.clone();
        Arc::new(move |_, _| Ok(snapshot.clone()))
    };
    fx.host.install_dod_owner(grant, provider, false, None)?;
    let (visit, _) = dod_visit(
        &fx.host,
        dod_phone_identity()?,
        true,
        &[features::DOD_READ_V1, features::DOD_HISTORY_V1],
    )
    .await?;
    let request = dod::SnapshotRequest {
        include_origin: true,
        history: Some(dod::HistoryRequest::default()),
        ..dod::SnapshotRequest::default()
    };
    let answer = dod_read_when_free(&visit, &request).await?;
    assert!(answer == snapshot, "the host changed the snapshot");

    let message = dod_json_bytes(&harw_protocol::ResponseEnvelope {
        jsonrpc: "2.0".into(),
        id: "1".into(),
        result: Some(serde_json::to_value(&answer)?),
        error: None,
    })?;
    assert!(message <= MAX_MESSAGE, "message of {message} bytes");
    // A snapshot that uses its whole budget fits as well.
    assert!(MAX_SNAPSHOT + (message - provided) <= MAX_MESSAGE);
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

/// Images of a message: uploaded before or inline, resolved before queueing.
mod prompt_images {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use harw_protocol::session_wire::{
        FileBeginParams, FileChunkParams, FileFinishParams, SESSION_WIRE_MINOR, SubmitImage,
        features,
    };
    use harw_types::ContentDigest;
    use sha2::{Digest as _, Sha256};

    use super::personal_uia_discovery::{member, phone_identity};
    use super::*;
    use crate::host::session_files::digest_hex;

    const ALL: [&str; 3] = [
        features::IMAGES,
        features::SESSION_FILES_V1,
        features::STAGED_IMAGES_V1,
    ];

    struct Images {
        fx: Fixture,
        media: tempfile::TempDir,
    }

    impl Images {
        fn new(limit: impl FnOnce(&mut HostConfig)) -> TestResult<Self> {
            let media = tempfile::tempdir()?;
            let store = harw_media::MediaStore::open(media.path().join("media"))?;
            let fx = fixture_configured(|driver| driver.media = Some(store), limit)?;
            Ok(Self { fx, media })
        }

        /// Nothing was put into the media store.
        fn stored_nothing(&self) -> TestResult<bool> {
            Ok(std::fs::read_dir(self.media.path().join("media"))?
                .next()
                .is_none())
        }

        /// No turn ran and none is waiting.
        fn queued_nothing(&self, session: &SessionId) -> TestResult<bool> {
            let slot = self.fx.host.inner.slot(session)?;
            let depth = slot.lock()?.arbiter.depth();
            Ok(depth == 0 && self.fx.driver.turns.load(Ordering::SeqCst) == 0)
        }

        fn set_state(&self, session: &SessionId, state: HostedState) -> TestResult {
            let slot = self.fx.host.inner.slot(session)?;
            slot.lock()?.set_state(state);
            Ok(())
        }
    }

    fn png(seed: u8, filler: usize) -> Vec<u8> {
        fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&u32::try_from(data.len()).unwrap_or(0).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0; 4]); // the media store does not check the CRC
        }
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut out, b"IHDR", &[0, 0, 0, 4, 0, 0, 0, 4, 8, 2, 0, 0, 0]);
        chunk(&mut out, b"IDAT", &vec![seed; filler]);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    async fn greet(connection: &HostConnection, wanted: &[&str]) -> TestResult<Vec<String>> {
        Ok(connection
            .hello(HelloParams {
                client_label: "pictures".into(),
                wire_minor: SESSION_WIRE_MINOR,
                features: wanted.iter().map(|name| (*name).to_owned()).collect(),
                requested_caps: None,
            })
            .await?
            .features)
    }

    async fn open(
        host: &SessionHost,
        identity: ClientIdentity,
        wanted: &[&str],
    ) -> TestResult<HostConnection> {
        let connection = host.connect(identity)?;
        greet(&connection, wanted).await?;
        Ok(connection)
    }

    fn begin(session: &SessionId, bytes: &[u8]) -> FileBeginParams {
        FileBeginParams {
            session_id: session.clone(),
            name: "picture.png".into(),
            mime: "image/png".into(),
            size_bytes: bytes.len() as u64,
            sha256: digest_hex(&Sha256::digest(bytes)),
        }
    }

    async fn upload(
        client: &HostConnection,
        session: &SessionId,
        bytes: &[u8],
    ) -> TestResult<String> {
        let file_id = client.file_begin(begin(session, bytes)).await?.file_id;
        client
            .file_chunk(FileChunkParams {
                session_id: session.clone(),
                file_id: file_id.clone(),
                offset: 0,
                data_b64: STANDARD.encode(bytes),
            })
            .await?;
        let file = client
            .file_finish(FileFinishParams {
                session_id: session.clone(),
                file_id,
            })
            .await?;
        Ok(file.file_id)
    }

    fn message(session: &SessionId, id: &str, images: Vec<SubmitImage>) -> SubmitParams {
        SubmitParams {
            images,
            ..submit(session, "look", id, Cursor::default())
        }
    }

    async fn refusal(client: &HostConnection, params: SubmitParams) -> TestResult<String> {
        match client.submit(params).await? {
            SubmitResult::Denied { reason } => Ok(reason),
            other => Err(format!("expected a refusal, got {other:?}").into()),
        }
    }

    #[test]
    fn limits_come_from_the_environment_only_when_usable() {
        use crate::host::configured_limit;
        assert_eq!(configured_limit("LIMIT", None, 7), 7);
        assert_eq!(configured_limit("LIMIT", Some("42"), 7), 42);
        assert_eq!(configured_limit("LIMIT", Some(" 42\n"), 7), 42);
        for unusable in ["", "0", "-1", "4G", "1.5", "\u{fffd}"] {
            assert_eq!(configured_limit("LIMIT", Some(unusable), 7), 7);
        }
    }

    #[tokio::test]
    async fn twelve_uploaded_images_arrive_in_order_in_one_message() -> TestResult {
        let images = Images::new(|_| {})?;
        let client = open(&images.fx.host, local(1, PermissionTier::Operator), &ALL).await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        let mut staged = Vec::new();
        let mut expected = Vec::new();
        for seed in 0..12 {
            let bytes = png(seed, 179_943);
            assert_eq!(bytes.len(), 180_000);
            let id = upload(&client, &session, &bytes).await?;
            staged.push(SubmitImage::staged("image/png", id));
            expected.push(ContentDigest::of(&bytes));
        }
        // A retry after a lost answer is recognised and never runs again.
        let params = message(&session, "m1", staged);
        for _ in 0..2 {
            assert!(matches!(
                client.submit(params.clone()).await?,
                SubmitResult::Accepted { .. }
            ));
        }
        wait_idle(&client, &session).await?;
        assert_eq!(images.fx.driver.turns.load(Ordering::SeqCst), 1);

        let records = images.fx.driver.transcripts.read_from(&session, 0, 10)?;
        assert_eq!(records.len(), 1);
        let item = records.first().ok_or("missing prompt")?.payload.clone();
        let TurnItem::UserMessage(user) = serde_json::from_value(item)? else {
            return Err("wrong prompt type".into());
        };
        let arrived: Vec<ContentDigest> = user
            .content
            .iter()
            .filter_map(|part| match part {
                ContentPart::Media { media, .. } => Some(*media.digest()),
                _ => None,
            })
            .collect();
        assert_eq!(arrived, expected);
        Ok(())
    }

    #[tokio::test]
    async fn uploaded_images_need_files_images_a_store_and_a_person() -> TestResult {
        let images = Images::new(|_| {})?;
        let host = &images.fx.host;
        let person = || local(1, PermissionTier::Operator);
        let granted =
            |names: &[String]| names.iter().any(|name| name == features::STAGED_IMAGES_V1);
        assert!(granted(&greet(&host.connect(person())?, &ALL).await?));
        for incomplete in [
            [features::IMAGES, features::STAGED_IMAGES_V1],
            [features::SESSION_FILES_V1, features::STAGED_IMAGES_V1],
        ] {
            assert!(!granted(
                &greet(&host.connect(person())?, &incomplete).await?
            ));
        }
        let mut agent = host.connect(person())?;
        agent.identity.agent = crate::identity::test_identity::uia(1, &[]).agent;
        assert!(!granted(&greet(&agent, &ALL).await?));

        let without_store = fixture()?;
        let connection = without_store.host.connect(person())?;
        assert!(!granted(&greet(&connection, &ALL).await?));
        Ok(())
    }

    #[tokio::test]
    async fn images_that_cannot_be_used_are_refused_before_queueing() -> TestResult {
        use std::io::Write as _;

        let images = Images::new(|_| {})?;
        let host = &images.fx.host;
        let owner = member("device", "owner", "tenant", 11)?;
        let peer = member("peer", "owner", "tenant", 12)?;
        let client = open(host, phone_identity(&owner, 1), &ALL).await?;
        let other_device = open(host, phone_identity(&peer, 1), &ALL).await?;
        let plain = open(
            host,
            phone_identity(&owner, 1),
            &[features::IMAGES, features::SESSION_FILES_V1],
        )
        .await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        let other_session = client.create(CreateParams::default()).await?.session_id;

        let picture = png(1, 64);
        let good = upload(&client, &session, &picture).await?;
        let unfinished = client.file_begin(begin(&session, &png(2, 64))).await?;
        let corrupt = upload(&client, &session, &png(3, 64)).await?;
        let path = client
            .files_root(Some(&owner.tenant))
            .join(format!("{corrupt}.data"));
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .write_all(b"X")?;

        let staged = |id: &str| SubmitImage::staged("image/png", id);
        let inline = || SubmitImage::inline("image/png", STANDARD.encode(&picture));
        let mut both = inline();
        both.file_id = Some(good.clone());
        for (sender, target, attached, expected) in [
            (
                &client,
                &other_session,
                vec![staged(&good)],
                "image 1 of 1: the upload was not found",
            ),
            (
                &other_device,
                &session,
                vec![staged(&good)],
                "image 1 of 1: the upload was not found",
            ),
            (
                &client,
                &session,
                vec![staged(&good), staged(&unfinished.file_id)],
                "image 2 of 2: the upload is not finished",
            ),
            (
                &client,
                &session,
                vec![SubmitImage::staged("image/jpeg", good.as_str())],
                "image 1 of 1: the type does not match the upload",
            ),
            (
                &client,
                &session,
                vec![staged(&good), staged(&corrupt)],
                "image 2 of 2: the upload does not match its checksum",
            ),
            (
                &client,
                &session,
                vec![staged(&good), inline()],
                "a message carries either inline or uploaded images, not both",
            ),
            (
                &client,
                &session,
                vec![both],
                "image 1 of 1: an image is either inline or uploaded, not both",
            ),
            (
                &client,
                &session,
                vec![staged("")],
                "image 1 of 1: empty image",
            ),
            (
                &client,
                &session,
                vec![SubmitImage::inline("image/svg+xml", "YQ==")],
                "image 1 of 1: unsupported image type",
            ),
            (
                &client,
                &session,
                vec![inline(), SubmitImage::inline("image/png", "?")],
                "image 2 of 2: image is not valid base64",
            ),
            (
                &client,
                &session,
                vec![SubmitImage::inline("image/png", "YQ==")],
                "image 1 of 1: not a PNG, JPEG, GIF or WebP image",
            ),
            (
                &plain,
                &session,
                vec![staged(&good)],
                "uploaded images were not negotiated on this connection",
            ),
        ] {
            let reason = refusal(sender, message(target, "m", attached)).await?;
            assert_eq!(reason, expected);
            assert!(images.queued_nothing(target)?);
        }

        // A refusal keeps the uploads; the corrected message goes through.
        let accepted = client
            .submit(message(&session, "m", vec![staged(&good)]))
            .await?;
        assert!(matches!(accepted, SubmitResult::Accepted { .. }));
        Ok(())
    }

    #[tokio::test]
    async fn only_an_accepted_message_shortens_the_life_of_its_uploads() -> TestResult {
        let media = tempfile::tempdir()?;
        let store = harw_media::MediaStore::open(media.path().join("media"))?;
        let gate = Arc::new(Notify::new());
        let fx = fixture_configured(
            |driver| {
                driver.media = Some(store);
                driver.gate = Some(Arc::clone(&gate));
            },
            |config| config.arbiter.queue_cap = 1,
        )?;
        let client = open(&fx.host, local(1, PermissionTier::Operator), &ALL).await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        let id = upload(&client, &session, &png(1, 64)).await?;
        let root = client.files_root(None);
        let hour = Duration::from_secs(60 * 60);
        // Both files count, because the quota goes by the newer one.
        let aged = || -> TestResult<bool> {
            for name in [format!("{id}.json"), format!("{id}.data")] {
                let changed = std::fs::metadata(root.join(name))?.modified()?;
                if changed.elapsed().unwrap_or_default() < hour {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        let picture = |msg: &str, head: Cursor| SubmitParams {
            expect_head: head,
            ..message(
                &session,
                msg,
                vec![SubmitImage::staged("image/png", id.as_str())],
            )
        };
        let started = async |turns: usize| -> TestResult {
            for _ in 0..200 {
                if fx.driver.turns.load(Ordering::SeqCst) == turns {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err("the turn never started".into())
        };

        client
            .submit(submit(&session, "one", "m1", Cursor::default()))
            .await?;
        started(1).await?;
        gate.notify_one();
        wait_idle(&client, &session).await?;
        let SubmitResult::Stale { head } = client.submit(picture("m2", Cursor::default())).await?
        else {
            return Err("an outdated head was not reported".into());
        };

        // One turn waits at the gate and one more fills the queue.
        for msg in ["m3", "m4"] {
            let params = SubmitParams {
                force: true,
                ..submit(&session, "more", msg, head)
            };
            assert!(matches!(
                client.submit(params).await?,
                SubmitResult::Accepted { .. }
            ));
            started(2).await?;
        }
        let full = SubmitParams {
            force: true,
            ..picture("m5", head)
        };
        assert!(matches!(
            client.submit(full.clone()).await?,
            SubmitResult::QueueFull
        ));
        // Time for a background job that must not exist.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!aged()?);

        // The same upload goes through once there is room.
        gate.notify_one();
        started(3).await?;
        gate.notify_one();
        wait_idle(&client, &session).await?;
        assert!(matches!(
            client.submit(full).await?,
            SubmitResult::Accepted { .. }
        ));
        for _ in 0..200 {
            if aged()? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Err("the used upload kept its normal lifetime".into())
    }

    #[tokio::test]
    async fn exceeded_limits_name_their_setting() -> TestResult {
        let operator = || local(1, PermissionTier::Operator);
        let images = Images::new(|config| config.max_prompt_image_bytes = 1024 * 1024)?;
        let client = open(&images.fx.host, operator(), &ALL).await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        let picture = png(1, 179_943);
        let id = upload(&client, &session, &picture).await?;
        for attached in [
            vec![SubmitImage::staged("image/png", id); 6],
            vec![SubmitImage::inline("image/png", STANDARD.encode(&picture)); 5],
        ] {
            assert_eq!(
                refusal(&client, message(&session, "m", attached)).await?,
                "images total 2 MiB; this host allows 1 MiB per message \
                 (HARW_PROMPT_IMAGE_MAX_BYTES)"
            );
        }
        assert!(images.stored_nothing()? && images.queued_nothing(&session)?);

        let images = Images::new(|config| config.session_file_quota_count = 1)?;
        let client = open(&images.fx.host, operator(), &ALL).await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        client.file_begin(begin(&session, &png(1, 1))).await?;
        let refused = client.file_begin(begin(&session, &png(2, 1))).await;
        assert!(
            matches!(&refused, Err(PortError::Denied(reason)) if reason.contains("2 files")
                && reason.contains("allows 1 files (HARW_SESSION_FILE_QUOTA_COUNT)")),
            "{refused:?}"
        );

        let images = Images::new(|config| config.session_file_quota_bytes = 100)?;
        let client = open(&images.fx.host, operator(), &ALL).await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        let refused = client.file_begin(begin(&session, &png(1, 44))).await;
        assert!(
            matches!(&refused, Err(PortError::Denied(reason)) if reason.contains("101 bytes")
                && reason.contains("allows 100 bytes (HARW_SESSION_FILE_QUOTA_BYTES)")),
            "{refused:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_and_closed_sessions_say_what_helps_and_store_nothing() -> TestResult {
        let images = Images::new(|_| {})?;
        let client = open(&images.fx.host, local(1, PermissionTier::Operator), &ALL).await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        let picture = png(1, 64);
        let id = upload(&client, &session, &picture).await?;
        for (state, submit_text, upload_text) in [
            (HostedState::Interrupted, "session.resume", "session.resume"),
            (
                HostedState::Closed,
                "session closed",
                "session is not accepting uploads",
            ),
        ] {
            images.set_state(&session, state)?;
            for image in [
                SubmitImage::staged("image/png", id.as_str()),
                SubmitImage::inline("image/png", STANDARD.encode(&picture)),
            ] {
                let reason = refusal(&client, message(&session, "m", vec![image])).await?;
                assert!(reason.contains(submit_text), "{reason}");
            }
            let refused = client.file_begin(begin(&session, &picture)).await;
            assert!(
                matches!(&refused, Err(PortError::Denied(reason)) if reason.contains(upload_text)),
                "{refused:?}"
            );
        }
        assert!(images.stored_nothing()? && images.queued_nothing(&session)?);
        Ok(())
    }
}

/// The live turn from its start to its one terminal event, with a driver that
/// emits only what the runtime emits: the start is a session event, and the
/// host has to open, announce and end the turn itself.
mod live_turns {
    use harw_protocol::items::AssistantMessageItem;
    use harw_types::TokenUsage;
    use tokio::sync::mpsc;

    use super::*;
    use crate::driver::ExecutionAdmission;
    use crate::host::{TURN_FINISHED_DENIED, TURN_NOT_ACTIVE_DENIED};

    type Outcome = Result<TurnOutcome, HostError>;

    /// Hands its sink to the test and waits for the scripted outcome.
    struct LiveDriver {
        turns: AtomicUsize,
        sink: std::sync::Mutex<Option<Arc<dyn EventSink>>>,
        /// The turn the test started; a cancelled leg reports it as aborted.
        started: std::sync::Mutex<Option<TurnId>>,
        outcomes: tokio::sync::Mutex<mpsc::UnboundedReceiver<Outcome>>,
    }

    impl TurnDriver for LiveDriver {
        fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn run_turn(
            &self,
            input: TurnInput,
            mut cancel: CancelSignal,
            sink: Arc<dyn EventSink>,
        ) -> DriverFuture<'_, TurnOutcome> {
            Box::pin(async move {
                if let Ok(mut started) = self.started.lock() {
                    *started = None;
                }
                if let Ok(mut last) = self.sink.lock() {
                    *last = Some(Arc::clone(&sink));
                }
                self.turns.fetch_add(1, Ordering::SeqCst);
                let mut outcomes = self.outcomes.lock().await;
                tokio::select! {
                    outcome = outcomes.recv() => outcome.unwrap_or(Ok(TurnOutcome::Interrupted)),
                    _ = cancel.changed() => {
                        let started = self.started.lock().ok().and_then(|turn| turn.clone());
                        if let Some(turn_id) = started {
                            sink.emit(DriverEvent::Turn(TurnEvent::TurnAborted {
                                turn_id: turn_id.clone(),
                            }));
                            sink.emit(DriverEvent::Session(SessionEvent::TurnCompleted {
                                session_id: input.session_id,
                                turn_id,
                                usage: TokenUsage::default(),
                            }));
                        }
                        Ok(TurnOutcome::Interrupted)
                    }
                }
            })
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

    struct Live {
        _dir: tempfile::TempDir,
        host: SessionHost,
        driver: Arc<LiveDriver>,
        transcripts: Arc<MemoryTranscripts>,
        outcomes: mpsc::UnboundedSender<Outcome>,
        client: HostConnection,
        session: SessionId,
    }

    impl Live {
        async fn open() -> TestResult<Self> {
            let dir = tempfile::tempdir()?;
            let transcripts = Arc::new(MemoryTranscripts::new());
            let (outcomes, receiver) = mpsc::unbounded_channel();
            let driver = Arc::new(LiveDriver {
                turns: AtomicUsize::new(0),
                sink: std::sync::Mutex::new(None),
                started: std::sync::Mutex::new(None),
                outcomes: tokio::sync::Mutex::new(receiver),
            });
            let host = SessionHost::open(
                HostConfig::new(dir.path().to_path_buf()),
                Arc::clone(&driver) as Arc<dyn TurnDriver>,
                Arc::clone(&transcripts) as Arc<dyn crate::replay::TranscriptSource>,
                Arc::new(MemoryApprovals::new()),
            )?;
            let client = connect(&host, local(1, PermissionTier::Operator)).await?;
            let session = client.create(CreateParams::default()).await?.session_id;
            Ok(Self {
                _dir: dir,
                host,
                driver,
                transcripts,
                outcomes,
                client,
                session,
            })
        }

        async fn send(&self, msg: &str) -> TestResult {
            let result = self
                .client
                .submit(submit(&self.session, "work", msg, Cursor::default()))
                .await?;
            assert!(
                matches!(result, SubmitResult::Accepted { .. }),
                "{result:?}"
            );
            Ok(())
        }

        /// Wait until the driver runs its `nth` turn and stored the sink.
        async fn entered(&self, nth: usize) -> TestResult {
            for _ in 0..200 {
                if self.driver.turns.load(Ordering::SeqCst) == nth {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(format!("turn {nth} never reached the driver").into())
        }

        fn emit(&self, event: DriverEvent) -> TestResult {
            let sink = self.driver.sink.lock().map_err(|_| "poisoned")?.clone();
            sink.ok_or("no sink captured")?.emit(event);
            Ok(())
        }

        /// The only start the runtime emits.
        fn start(&self, turn_id: &TurnId) -> TestResult {
            *self.driver.started.lock().map_err(|_| "poisoned")? = Some(turn_id.clone());
            self.emit(DriverEvent::Session(SessionEvent::TurnStarted {
                session_id: self.session.clone(),
                turn_id: turn_id.clone(),
            }))
        }

        fn delta(&self, turn_id: &TurnId, text: &str) -> TestResult {
            self.emit(DriverEvent::Turn(TurnEvent::AssistantDelta {
                turn_id: turn_id.clone(),
                text: text.into(),
            }))
        }

        fn complete(&self, turn_id: &TurnId) -> TestResult {
            self.emit(DriverEvent::Turn(TurnEvent::TurnCompleted {
                turn_id: turn_id.clone(),
                usage: None,
            }))
        }

        /// Store an assistant message, then announce the same item.
        fn store_answer(&self, turn_id: &TurnId, text: &str) -> TestResult<ItemId> {
            let id = ItemId::new();
            let item = TurnItem::AssistantMessage(AssistantMessageItem {
                id: id.clone(),
                content: vec![ContentPart::Text { text: text.into() }],
                phase: None,
            });
            self.transcripts.append(TranscriptRecord::new(
                self.session.clone(),
                ThreadRef::from_str("root"),
                self.transcripts.head(&self.session)?,
                jiff::Timestamp::now(),
                RecordKind::Item,
                serde_json::to_value(&item)?,
            ));
            self.emit(DriverEvent::DurableAdvanced)?;
            self.emit(DriverEvent::Turn(TurnEvent::ItemAdded {
                turn_id: turn_id.clone(),
                item,
            }))?;
            Ok(id)
        }

        fn finish(&self, outcome: Outcome) -> TestResult {
            self.outcomes
                .send(outcome)
                .map_err(|_| "driver is gone".into())
        }

        async fn stop(&self, turn_id: &TurnId) -> Result<(), PortError> {
            stop(&self.client, &self.session, turn_id).await
        }

        async fn listed(&self) -> TestResult<HostedState> {
            let list = self.client.list().await?;
            let entry = list
                .into_iter()
                .find(|entry| entry.session_id == self.session)
                .ok_or("session not listed")?;
            Ok(entry.state)
        }

        fn active_turn(&self) -> TestResult<Option<TurnId>> {
            let slot = self
                .host
                .inner
                .loaded_slot(&self.session)
                .ok_or("slot missing")?;
            let state = slot.lock()?;
            Ok(state.ring.active_turn().cloned())
        }
    }

    async fn stop(
        client: &HostConnection,
        session: &SessionId,
        turn_id: &TurnId,
    ) -> Result<(), PortError> {
        client
            .interrupt(InterruptParams {
                session_id: session.clone(),
                turn_id: Some(turn_id.clone()),
            })
            .await
    }

    fn denial(result: Result<(), PortError>) -> TestResult<String> {
        match result {
            Err(PortError::Denied(reason)) => Ok(reason),
            other => Err(format!("expected a denial, got {other:?}").into()),
        }
    }

    /// Frames until the stream is quiet.
    async fn drain(source: &mut Box<dyn FrameSource>) -> TestResult<Vec<SessionFrame>> {
        let mut frames = Vec::new();
        while let Ok(next) = tokio::time::timeout(Duration::from_millis(50), source.next()).await {
            match next? {
                Some(envelope) => frames.push(envelope.frame),
                None => break,
            }
        }
        Ok(frames)
    }

    /// Every announced start, in order.
    fn starts(frames: &[SessionFrame]) -> Vec<&TurnId> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                SessionFrame::Turn(TurnEvent::TurnStarted { turn_id, .. }) => Some(turn_id),
                _ => None,
            })
            .collect()
    }

    /// Every terminal turn event, in order.
    fn ends(frames: &[SessionFrame]) -> Vec<(&'static str, &TurnId)> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                SessionFrame::Turn(TurnEvent::TurnCompleted { turn_id, .. }) => {
                    Some(("completed", turn_id))
                }
                SessionFrame::Turn(TurnEvent::TurnFailed { turn_id, .. }) => {
                    Some(("failed", turn_id))
                }
                SessionFrame::Turn(TurnEvent::TurnAborted { turn_id }) => {
                    Some(("aborted", turn_id))
                }
                _ => None,
            })
            .collect()
    }

    fn has_snapshot(frames: &[SessionFrame]) -> bool {
        frames
            .iter()
            .any(|frame| matches!(frame, SessionFrame::Snapshot { .. }))
    }

    #[derive(Clone, Copy, Debug)]
    enum Stage {
        BeforeText,
        DuringText,
        BetweenRounds,
    }

    #[tokio::test]
    async fn a_session_start_opens_the_turn_and_an_exact_stop_ends_it_once() -> TestResult {
        for stage in [Stage::BeforeText, Stage::DuringText, Stage::BetweenRounds] {
            let live = Live::open().await?;
            let (_, mut frames) = live.client.attach(attach(&live.session, None)).await?;
            live.send("m1").await?;
            live.entered(1).await?;
            let turn = TurnId::new();
            live.start(&turn)?;
            match stage {
                Stage::BeforeText => {}
                Stage::DuringText => live.delta(&turn, "partial")?,
                Stage::BetweenRounds => {
                    live.delta(&turn, "round one")?;
                    live.store_answer(&turn, "round one")?;
                }
            }
            live.stop(&turn).await?;
            wait_idle(&live.client, &live.session).await?;
            let seen = drain(&mut frames).await?;
            assert_eq!(starts(&seen), [&turn], "{stage:?}");
            assert_eq!(ends(&seen), [("aborted", &turn)], "{stage:?}");
            assert!(
                seen.iter().any(|frame| matches!(
                    frame,
                    SessionFrame::Session(SessionEvent::TurnStarted { turn_id, .. })
                        if turn_id == &turn
                )),
                "{stage:?}: the session frame is still forwarded"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn settlement_ends_a_turn_the_driver_left_open() -> TestResult {
        for (outcome, end) in [
            (TurnOutcome::Interrupted, "aborted"),
            (TurnOutcome::Completed, "completed"),
        ] {
            let live = Live::open().await?;
            let (_, mut frames) = live.client.attach(attach(&live.session, None)).await?;
            live.send("m1").await?;
            live.entered(1).await?;
            let turn = TurnId::new();
            live.start(&turn)?;
            // A background-only turn reports nothing but its session events.
            live.emit(DriverEvent::Session(SessionEvent::TurnCompleted {
                session_id: live.session.clone(),
                turn_id: turn.clone(),
                usage: TokenUsage::default(),
            }))?;
            live.finish(Ok(outcome))?;
            wait_idle(&live.client, &live.session).await?;
            let seen = drain(&mut frames).await?;
            assert_eq!(ends(&seen), [(end, &turn)]);
            assert!(!seen.iter().any(|frame| matches!(
                frame,
                SessionFrame::Turn(TurnEvent::TurnCompleted { usage: Some(_), .. })
            )));
            assert!(live.active_turn()?.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_exact_stop_names_why_it_is_refused() -> TestResult {
        let live = Live::open().await?;
        live.send("m1").await?;
        live.entered(1).await?;
        let turn = TurnId::new();
        let unknown = TurnId::new();
        assert_eq!(
            denial(live.stop(&turn).await)?,
            TURN_NOT_ACTIVE_DENIED,
            "nothing has started yet"
        );
        live.start(&turn)?;
        assert_eq!(denial(live.stop(&unknown).await)?, TURN_NOT_ACTIVE_DENIED);

        live.complete(&turn)?;
        assert_eq!(denial(live.stop(&turn).await)?, TURN_FINISHED_DENIED);
        assert_eq!(denial(live.stop(&unknown).await)?, TURN_NOT_ACTIVE_DENIED);

        live.finish(Ok(TurnOutcome::Completed))?;
        wait_idle(&live.client, &live.session).await?;
        assert_eq!(denial(live.stop(&turn).await)?, TURN_FINISHED_DENIED);
        assert_eq!(denial(live.stop(&unknown).await)?, TURN_NOT_ACTIVE_DENIED);
        Ok(())
    }

    #[tokio::test]
    async fn text_may_overtake_the_start_and_a_late_start_is_ignored() -> TestResult {
        let live = Live::open().await?;
        let (_, mut frames) = live.client.attach(attach(&live.session, None)).await?;
        live.send("m1").await?;
        live.entered(1).await?;
        let turn = TurnId::new();
        live.delta(&turn, "early")?;
        live.start(&turn)?;
        let seen = drain(&mut frames).await?;
        assert_eq!(starts(&seen), [&turn]);
        let mut events = seen.iter().filter_map(|frame| match frame {
            SessionFrame::Turn(event) => Some(event),
            _ => None,
        });
        assert!(matches!(events.next(), Some(TurnEvent::TurnStarted { .. })));
        assert!(matches!(
            events.next(),
            Some(TurnEvent::AssistantDelta { .. })
        ));

        // At the end of a leg even the terminal event can overtake the start.
        live.complete(&turn)?;
        live.start(&turn)?;
        assert_eq!(live.listed().await?, HostedState::Idle);
        let seen = drain(&mut frames).await?;
        assert!(starts(&seen).is_empty(), "{seen:?}");
        let (ack, mut frames) = live.client.attach(attach(&live.session, None)).await?;
        assert_eq!(ack.session.state, HostedState::Idle);
        assert!(!has_snapshot(&drain(&mut frames).await?));

        live.finish(Ok(TurnOutcome::Completed))?;
        wait_idle(&live.client, &live.session).await?;
        live.start(&turn)?;
        assert!(live.active_turn()?.is_none());
        let seen = drain(&mut frames).await?;
        assert!(
            starts(&seen).is_empty() && ends(&seen).is_empty(),
            "{seen:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_drivers_own_turn_start_stays_the_only_one() -> TestResult {
        let live = Live::open().await?;
        let (_, mut frames) = live.client.attach(attach(&live.session, None)).await?;
        live.send("m1").await?;
        live.entered(1).await?;
        let turn = TurnId::new();
        for _ in 0..2 {
            live.emit(DriverEvent::Turn(TurnEvent::TurnStarted {
                turn_id: turn.clone(),
                thread_id: ThreadId::new(),
            }))?;
        }
        live.start(&turn)?;
        live.complete(&turn)?;
        live.finish(Ok(TurnOutcome::Completed))?;
        wait_idle(&live.client, &live.session).await?;
        let seen = drain(&mut frames).await?;
        assert_eq!(starts(&seen), [&turn]);
        assert_eq!(ends(&seen), [("completed", &turn)]);
        Ok(())
    }

    #[tokio::test]
    async fn stray_events_between_legs_open_nothing_and_a_new_turn_takes_over() -> TestResult {
        let live = Live::open().await?;
        live.send("m1").await?;
        live.entered(1).await?;
        let old = TurnId::new();
        live.start(&old)?;
        live.complete(&old)?;
        live.finish(Ok(TurnOutcome::Completed))?;
        wait_idle(&live.client, &live.session).await?;

        live.delta(&old, "stray")?;
        assert!(live.active_turn()?.is_none());
        live.emit(child_reasoning(&live.session, "background"))?;
        assert!(live.active_turn()?.is_none());
        live.emit(DriverEvent::Turn(TurnEvent::ChildProgress {
            turn_id: TurnId::new(),
            child: SessionId::new(),
            tool_calls: 1,
            tokens: 1,
        }))?;
        assert!(live.active_turn()?.is_none());

        live.send("m2").await?;
        live.entered(2).await?;
        let next = TurnId::new();
        live.start(&next)?;
        assert_eq!(live.active_turn()?, Some(next.clone()));
        live.stop(&next).await?;
        wait_idle(&live.client, &live.session).await?;
        Ok(())
    }

    #[tokio::test]
    async fn attach_during_a_reply_gets_the_text_so_far() -> TestResult {
        let live = Live::open().await?;
        live.send("m1").await?;
        live.entered(1).await?;
        let turn = TurnId::new();
        live.start(&turn)?;
        live.delta(&turn, "Hel")?;
        live.delta(&turn, "lo")?;
        let (ack, mut frames) = live.client.attach(attach(&live.session, None)).await?;
        assert_eq!(ack.session.state, HostedState::Running);
        let snapshot = wait_for(&mut frames, |frame| {
            matches!(frame, SessionFrame::Snapshot { .. })
        })
        .await?;
        assert!(matches!(
            snapshot.frame,
            SessionFrame::Snapshot { turn_id, assistant_text, .. }
                if turn_id == turn && assistant_text == "Hello"
        ));
        live.finish(Ok(TurnOutcome::Completed))?;
        wait_idle(&live.client, &live.session).await
    }

    #[tokio::test]
    async fn a_message_sent_before_settlement_runs_exactly_once() -> TestResult {
        let live = Live::open().await?;
        live.send("m1").await?;
        live.entered(1).await?;
        let first = TurnId::new();
        live.start(&first)?;
        assert_eq!(live.listed().await?, HostedState::Running);
        live.complete(&first)?;
        assert_eq!(live.listed().await?, HostedState::Idle);
        let (ack, _frames) = live.client.attach(attach(&live.session, None)).await?;
        assert_eq!(ack.session.state, HostedState::Idle);

        live.send("m2").await?;
        let queued = HostedState::Queued { depth: 1 };
        assert_eq!(live.listed().await?, queued);
        let (ack, _frames) = live.client.attach(attach(&live.session, None)).await?;
        assert_eq!(ack.session.state, queued);
        assert_eq!(live.driver.turns.load(Ordering::SeqCst), 1);

        live.finish(Ok(TurnOutcome::Completed))?;
        live.entered(2).await?;
        let second = TurnId::new();
        live.start(&second)?;
        live.complete(&second)?;
        live.finish(Ok(TurnOutcome::Completed))?;
        wait_idle(&live.client, &live.session).await?;
        assert_eq!(live.driver.turns.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_reattach_after_settlement_learns_a_missed_end_once() -> TestResult {
        for failed in [false, true] {
            let live = Live::open().await?;
            let (_, mut frames) = live.client.attach(attach(&live.session, None)).await?;
            live.send("m1").await?;
            live.entered(1).await?;
            let turn = TurnId::new();
            live.start(&turn)?;
            live.delta(&turn, "text")?;
            let before = wait_for(&mut frames, |frame| {
                matches!(frame, SessionFrame::Turn(TurnEvent::AssistantDelta { .. }))
            })
            .await?
            .cursor;
            let end = if failed {
                live.emit(DriverEvent::Turn(TurnEvent::TurnFailed {
                    turn_id: turn.clone(),
                    reason: "no answer".into(),
                    retryable: true,
                }))?;
                "failed"
            } else {
                live.complete(&turn)?;
                "completed"
            };
            let is_end = |frame: &SessionFrame| !ends(std::slice::from_ref(frame)).is_empty();
            let terminal = wait_for(&mut frames, is_end).await?.cursor;
            // The turn's final record is only counted at settlement.
            live.transcripts.append(TranscriptRecord::new(
                live.session.clone(),
                ThreadRef::from_str("root"),
                live.transcripts.head(&live.session)?,
                jiff::Timestamp::now(),
                RecordKind::Turn,
                serde_json::Value::Null,
            ));
            live.finish(if failed {
                Ok(TurnOutcome::Failed("no answer".into()))
            } else {
                Ok(TurnOutcome::Completed)
            })?;
            wait_idle(&live.client, &live.session).await?;
            let head = live.transcripts.head(&live.session)?;
            assert!(head > terminal.durable);

            // Missed: the connection was lost before or right at the end.
            for from in [before, terminal] {
                let resume = attach(&live.session, Some(from));
                let (_, mut frames) = live.client.attach(resume).await?;
                let replayed = wait_for(&mut frames, is_end).await?;
                assert_eq!(ends(std::slice::from_ref(&replayed.frame)), [(end, &turn)]);
                assert_eq!(
                    replayed.cursor,
                    Cursor {
                        durable: head,
                        ..terminal
                    }
                );
                assert!(ends(&drain(&mut frames).await?).is_empty());
            }
            // Already past it, also with the cursor of the settled heartbeat.
            for from in [
                None,
                Some(Cursor {
                    live: terminal.live + 1,
                    ..terminal
                }),
                Some(Cursor {
                    durable: head,
                    live: 0,
                    ..terminal
                }),
            ] {
                let (_, mut frames) = live.client.attach(attach(&live.session, from)).await?;
                let seen = drain(&mut frames).await?;
                assert!(ends(&seen).is_empty(), "{from:?}: {seen:?}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_missed_end_arrives_before_the_frames_of_the_next_turn() -> TestResult {
        let live = Live::open().await?;
        let (_, mut frames) = live.client.attach(attach(&live.session, None)).await?;
        live.send("m1").await?;
        live.entered(1).await?;
        let first = TurnId::new();
        live.start(&first)?;
        live.delta(&first, "one")?;
        let before = wait_for(&mut frames, |frame| {
            matches!(frame, SessionFrame::Turn(TurnEvent::AssistantDelta { .. }))
        })
        .await?
        .cursor;
        live.finish(Ok(TurnOutcome::Completed))?;
        wait_idle(&live.client, &live.session).await?;
        live.send("m2").await?;
        live.entered(2).await?;
        let second = TurnId::new();
        live.start(&second)?;
        live.delta(&second, "two")?;

        let resume = attach(&live.session, Some(before));
        let (_, mut frames) = live.client.attach(resume).await?;
        let seen = drain(&mut frames).await?;
        assert_eq!(ends(&seen), [("completed", &first)]);
        let end = seen
            .iter()
            .position(|frame| matches!(frame, SessionFrame::Turn(TurnEvent::TurnCompleted { .. })))
            .ok_or("no end")?;
        let next = seen
            .iter()
            .position(|frame| {
                matches!(frame, SessionFrame::Snapshot { turn_id, .. } if turn_id == &second)
            })
            .ok_or("no snapshot of the running turn")?;
        assert!(end < next, "{seen:?}");
        live.finish(Ok(TurnOutcome::Completed))?;
        wait_idle(&live.client, &live.session).await
    }

    #[tokio::test]
    async fn a_failed_turn_reports_its_error_and_then_ends_once() -> TestResult {
        for outcome in [
            Ok(TurnOutcome::FailedWith {
                cause: FailureCause::RequestFailed,
                reason: "no\u{1b}[31m\n answer".into(),
            }),
            Err(HostError::Driver("no\u{1b}[31m\n answer".into())),
        ] {
            let live = Live::open().await?;
            let (_, mut frames) = live.client.attach(attach(&live.session, None)).await?;
            live.send("m1").await?;
            live.entered(1).await?;
            let turn = TurnId::new();
            live.start(&turn)?;
            live.finish(outcome)?;
            wait_idle(&live.client, &live.session).await?;
            let seen = drain(&mut frames).await?;
            assert_eq!(ends(&seen), [("failed", &turn)]);
            let error = seen
                .iter()
                .position(|frame| session_error_text(frame).is_some())
                .ok_or("no session error")?;
            let end = seen
                .iter()
                .position(|frame| {
                    matches!(
                        frame,
                        SessionFrame::Turn(TurnEvent::TurnFailed { reason, retryable: true, .. })
                            if reason.contains("answer")
                                && !reason.contains("turn failed")
                                && !reason.chars().any(char::is_control)
                    )
                })
                .ok_or("no retryable, sanitized turn failure")?;
            assert!(error < end, "a client re-attaches on the terminal event");
        }

        // The driver's own terminal event is not repeated.
        let live = Live::open().await?;
        let (_, mut frames) = live.client.attach(attach(&live.session, None)).await?;
        live.send("m1").await?;
        live.entered(1).await?;
        let turn = TurnId::new();
        live.start(&turn)?;
        live.emit(DriverEvent::Turn(TurnEvent::TurnFailed {
            turn_id: turn.clone(),
            reason: "provider said no".into(),
            retryable: false,
        }))?;
        live.finish(Ok(TurnOutcome::Failed("provider said no".into())))?;
        wait_idle(&live.client, &live.session).await?;
        assert_eq!(ends(&drain(&mut frames).await?), [("failed", &turn)]);

        // A turn that never started has nothing to end.
        live.send("m2").await?;
        live.entered(2).await?;
        live.finish(Err(HostError::Driver("no runtime".into())))?;
        wait_idle(&live.client, &live.session).await?;
        let seen = drain(&mut frames).await?;
        assert!(
            starts(&seen).is_empty() && ends(&seen).is_empty(),
            "{seen:?}"
        );
        assert_eq!(
            seen.iter()
                .filter(|frame| session_error_text(frame).is_some())
                .count(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_history_rewrite_leaves_the_turn_open_and_stoppable() -> TestResult {
        let live = Live::open().await?;
        let (_, mut frames) = live.client.attach(attach(&live.session, None)).await?;
        live.send("m1").await?;
        live.entered(1).await?;
        // Before the start there is nothing to reopen.
        live.emit(DriverEvent::HistoryReplaced)?;
        let seen = drain(&mut frames).await?;
        assert!(
            seen.iter()
                .any(|frame| matches!(frame, SessionFrame::Resync { .. }))
        );
        assert!(starts(&seen).is_empty(), "{seen:?}");
        let turn = TurnId::new();
        live.start(&turn)?;
        live.delta(&turn, "text")?;
        assert_eq!(starts(&drain(&mut frames).await?), [&turn]);

        live.emit(DriverEvent::HistoryReplaced)?;
        let resync = next_frame(&mut frames).await?;
        let SessionFrame::Resync { head, .. } = resync.frame else {
            return Err(format!("expected a resync, got {:?}", resync.frame).into());
        };
        let reopened = next_frame(&mut frames).await?;
        assert!(matches!(
            reopened.frame,
            SessionFrame::Turn(TurnEvent::TurnStarted { turn_id, .. }) if turn_id == turn
        ));

        let (_, mut frames) = live
            .client
            .attach(attach(&live.session, Some(head)))
            .await?;
        assert_eq!(starts(&drain(&mut frames).await?), [&turn]);
        live.stop(&turn).await?;
        wait_idle(&live.client, &live.session).await?;
        assert_eq!(ends(&drain(&mut frames).await?), [("aborted", &turn)]);
        Ok(())
    }

    #[tokio::test]
    async fn attach_in_a_later_round_shows_each_text_once() -> TestResult {
        let live = Live::open().await?;
        live.send("m1").await?;
        live.entered(1).await?;
        let turn = TurnId::new();
        live.start(&turn)?;
        live.delta(&turn, "one")?;
        let stored = live.store_answer(&turn, "one")?;
        live.delta(&turn, "two")?;

        let (_, mut frames) = live.client.attach(attach(&live.session, None)).await?;
        let seen = drain(&mut frames).await?;
        let items: Vec<&ItemId> = seen
            .iter()
            .filter_map(|frame| match frame {
                SessionFrame::Turn(TurnEvent::ItemAdded {
                    item: TurnItem::AssistantMessage(message),
                    ..
                }) => Some(&message.id),
                _ => None,
            })
            .collect();
        assert_eq!(items, [&stored]);
        let texts: Vec<&str> = seen
            .iter()
            .filter_map(|frame| match frame {
                SessionFrame::Snapshot { assistant_text, .. } => Some(assistant_text.as_str()),
                SessionFrame::Turn(TurnEvent::AssistantDelta { text, .. }) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["two"]);
        live.finish(Ok(TurnOutcome::Completed))?;
        wait_idle(&live.client, &live.session).await
    }

    #[tokio::test]
    async fn an_approval_pause_is_not_the_end_of_the_turn() -> TestResult {
        let fx = fixture_with(|driver| driver.park = true)?;
        let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        let (_, mut frames) = client.attach(attach(&session, None)).await?;
        client
            .submit(submit(&session, "park", "m1", Cursor::default()))
            .await?;
        let mut seen = Vec::new();
        let request = loop {
            match next_frame(&mut frames).await?.frame {
                SessionFrame::ApprovalRequested(request) => break request,
                frame => seen.push(frame),
            }
        };
        seen.extend(drain(&mut frames).await?);
        let turn = request.kind.turn_id().clone();
        assert_eq!(starts(&seen), [&turn]);
        assert!(ends(&seen).is_empty(), "{seen:?}");
        assert_eq!(
            denial(stop(&client, &session, &turn).await)?,
            "The displayed turn cannot currently be interrupted"
        );

        let answer = client
            .respond(ApprovalRespondParams {
                request_id: request.id,
                decision: ReviewDecision::Approved,
                reason: None,
            })
            .await?;
        assert_eq!(answer, RespondResult::Resolved);
        wait_idle(&client, &session).await?;
        let seen = drain(&mut frames).await?;
        assert!(starts(&seen).is_empty(), "{seen:?}");
        assert_eq!(ends(&seen), [("completed", &turn)]);
        Ok(())
    }
}

/// Stop of a Cloud Assistant reply over the host connection, and the hello
/// observer. The store covers its own stop and save races.
mod cloud_stop {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Mutex, mpsc};

    use harw_protocol::onion_rollover::ROTATION_FEATURE;
    use harw_protocol::session_wire::{
        ARCHIVE_CHECKPOINT_WIRE_MINOR, CloudAssistantCancelV1, CloudAssistantSharedCommandV1,
        CloudAssistantSharedSnapshotV1, CloudAssistantSnapshot, CloudAssistantSubmit,
        CloudAssistantTurn, SESSION_WIRE_MINOR, features,
    };
    use tokio::task::JoinHandle;

    use super::personal_uia_discovery::{member, phone_identity};
    use super::*;
    use crate::cloud_assistant::{CloudAssistant, CloudAssistantModel};
    use crate::membership::{UserMembershipResolver, VerifiedUserMembership};

    const ALL: [&str; 3] = [
        features::CLOUD_ASSISTANT_V1,
        features::CLOUD_ASSISTANT_SHARED_V1,
        features::CLOUD_ASSISTANT_CANCEL_V1,
    ];

    /// Holds the first membership lookup after it was armed.
    struct Gate {
        armed: AtomicBool,
        entered: Notify,
        opened: Mutex<mpsc::Receiver<()>>,
    }

    struct Roster {
        members: Vec<VerifiedUserMembership>,
        gate: Arc<Gate>,
    }

    impl UserMembershipResolver for Roster {
        fn resolve_current(
            &self,
            identity: &ClientIdentity,
        ) -> Result<Option<VerifiedUserMembership>, HostError> {
            if self.gate.armed.swap(false, Ordering::SeqCst) {
                self.gate.entered.notify_one();
                self.gate
                    .opened
                    .lock()
                    .map_err(|_| HostError::Storage("test gate poisoned".into()))?
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|_| HostError::Storage("test gate never opened".into()))?;
            }
            Ok(self
                .members
                .iter()
                .find(|row| row.matches(identity))
                .cloned())
        }
    }

    /// Starts every answer and holds it until released.
    struct Model {
        started: Notify,
        release: Notify,
        /// Arm the gate with the answer, so the following save is held.
        hold_saving: AtomicBool,
        gate: Arc<Gate>,
    }

    impl CloudAssistantModel for Model {
        fn answer<'a>(
            &'a self,
            _: &'a [CloudAssistantTurn],
            _: &'a str,
        ) -> DriverFuture<'a, String> {
            Box::pin(async move {
                self.started.notify_one();
                self.release.notified().await;
                if self.hold_saving.load(Ordering::SeqCst) {
                    self.gate.armed.store(true, Ordering::SeqCst);
                }
                Ok("Held answer".into())
            })
        }
    }

    /// One user with two devices on a host with a Cloud Assistant.
    struct Rooms {
        fx: Fixture,
        _dir: tempfile::TempDir,
        model: Arc<Model>,
        gate: Arc<Gate>,
        open_gate: mpsc::Sender<()>,
        phone_a: VerifiedUserMembership,
        phone_b: VerifiedUserMembership,
    }

    impl Rooms {
        fn new() -> TestResult<Self> {
            let dir = tempfile::tempdir()?;
            let root = dir.path().join("rooms");
            std::fs::create_dir(&root)?;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
            let key = dir.path().join("credential");
            std::fs::write(&key, [8; 32])?;
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))?;

            let (open_gate, opened) = mpsc::channel();
            let gate = Arc::new(Gate {
                armed: AtomicBool::new(false),
                entered: Notify::new(),
                opened: Mutex::new(opened),
            });
            let model = Arc::new(Model {
                started: Notify::new(),
                release: Notify::new(),
                hold_saving: AtomicBool::new(false),
                gate: Arc::clone(&gate),
            });
            let erased: Arc<dyn CloudAssistantModel> = model.clone();
            let store = CloudAssistant::open(root, &key, "profile".into(), erased)?;
            let phone_a = member("phone-a", "user-1", "tenant-1", 11)?;
            let phone_b = member("phone-b", "user-1", "tenant-1", 12)?;
            let fx = fixture()?;
            fx.host.install_cloud_assistant(Arc::new(store))?;
            fx.host.install_user_memberships(Arc::new(Roster {
                members: vec![phone_a.clone(), phone_b.clone()],
                gate: Arc::clone(&gate),
            }))?;
            Ok(Self {
                fx,
                _dir: dir,
                model,
                gate,
                open_gate,
                phone_a,
                phone_b,
            })
        }

        /// A new connection of this device with every feature acknowledged.
        async fn phone(&self, device: &VerifiedUserMembership) -> TestResult<Arc<HostConnection>> {
            let client = self.fx.host.connect(phone_identity(device, 1))?;
            assert_eq!(greet(&client, SESSION_WIRE_MINOR, &ALL).await?, ALL);
            Ok(Arc::new(client))
        }
    }

    async fn greet(
        client: &HostConnection,
        wire_minor: u32,
        wanted: &[&str],
    ) -> TestResult<Vec<String>> {
        Ok(client
            .hello(HelloParams {
                client_label: "stop".into(),
                wire_minor,
                features: wanted.iter().map(|name| (*name).to_owned()).collect(),
                requested_caps: None,
            })
            .await?
            .features)
    }

    async fn stop(client: &HostConnection, id: &str, shared: bool) -> Result<bool, PortError> {
        client
            .cloud_assistant_cancel(CloudAssistantCancelV1 {
                client_message_id: id.into(),
                shared,
            })
            .await
    }

    fn send(
        client: &Arc<HostConnection>,
        id: &str,
    ) -> JoinHandle<Result<CloudAssistantSnapshot, PortError>> {
        let client = Arc::clone(client);
        let params = CloudAssistantSubmit {
            client_message_id: id.into(),
            text: "Private message".into(),
        };
        tokio::spawn(async move { client.cloud_assistant_submit(params).await })
    }

    fn send_shared(
        client: &Arc<HostConnection>,
        id: &str,
    ) -> JoinHandle<Result<CloudAssistantSharedSnapshotV1, PortError>> {
        let client = Arc::clone(client);
        let command = CloudAssistantSharedCommandV1::Submit {
            client_message_id: id.into(),
            text: "Private message".into(),
        };
        tokio::spawn(async move { client.cloud_assistant_shared(command).await })
    }

    async fn reached(event: &Notify) -> TestResult {
        tokio::time::timeout(Duration::from_secs(5), event.notified()).await?;
        Ok(())
    }

    /// Let a wrongly stopped task finish before asking whether it still runs.
    async fn still_runs<T>(task: &JoinHandle<T>) -> bool {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        !task.is_finished()
    }

    fn was_stopped<T>(result: &Result<T, PortError>) -> bool {
        matches!(result, Err(PortError::Denied(text)) if text == "Cloud Assistant reply stopped")
    }

    #[tokio::test]
    async fn stop_is_acknowledged_only_with_the_cloud_assistant() -> TestResult {
        let rooms = Rooms::new()?;
        let without_store = fixture()?;
        let cancel = features::CLOUD_ASSISTANT_CANCEL_V1;
        let both = [features::CLOUD_ASSISTANT_V1, cancel];
        let phone = || phone_identity(&rooms.phone_a, 1);

        let client = rooms.fx.host.connect(phone())?;
        assert_eq!(greet(&client, SESSION_WIRE_MINOR, &both).await?, both);
        assert_eq!(stop(&client, "message-one", false).await, Ok(false));
        // The shared room needs its own feature.
        assert!(matches!(
            stop(&client, "message-one", true).await,
            Err(PortError::Denied(_))
        ));

        let old_wire = ARCHIVE_CHECKPOINT_WIRE_MINOR - 1;
        let refused = [
            (&rooms.fx.host, phone(), SESSION_WIRE_MINOR, &both[1..]),
            (&rooms.fx.host, phone(), old_wire, &both[..]),
            (&without_store.host, phone(), SESSION_WIRE_MINOR, &both[..]),
            (
                &rooms.fx.host,
                local(1, PermissionTier::Operator),
                SESSION_WIRE_MINOR,
                &both[..],
            ),
        ];
        for (host, identity, wire_minor, wanted) in refused {
            let client = host.connect(identity)?;
            assert!(greet(&client, wire_minor, wanted).await?.is_empty());
            for shared in [false, true] {
                assert!(matches!(
                    stop(&client, "message-one", shared).await,
                    Err(PortError::Denied(_))
                ));
            }
        }

        // An older client does not ask for it and gets its unchanged answer.
        let older = rooms.fx.host.connect(phone())?;
        assert_eq!(
            greet(&older, SESSION_WIRE_MINOR, &both[..1]).await?,
            both[..1]
        );
        assert!(matches!(
            stop(&older, "message-one", false).await,
            Err(PortError::Denied(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn device_room_stops_only_the_exact_message_of_its_connection() -> TestResult {
        let rooms = Rooms::new()?;
        let client = rooms.phone(&rooms.phone_a).await?;
        let reconnected = rooms.phone(&rooms.phone_a).await?;
        let other_device = rooms.phone(&rooms.phone_b).await?;
        client.cloud_assistant_provision().await?;
        let running = send(&client, "message-one");
        reached(&rooms.model.started).await?;

        assert_eq!(stop(&client, "message-two", false).await, Ok(false));
        assert_eq!(stop(&other_device, "message-one", false).await, Ok(false));
        assert_eq!(stop(&reconnected, "message-one", false).await, Ok(false));
        assert_eq!(stop(&client, "message-one", true).await, Ok(false));
        assert!(matches!(
            stop(&client, "with space", false).await,
            Err(PortError::Protocol(_))
        ));
        assert!(still_runs(&running).await);

        assert_eq!(stop(&client, "message-one", false).await, Ok(true));
        assert!(was_stopped(&running.await?));
        assert!(client.cloud_assistant_status().await?.turns.is_empty());
        assert_eq!(stop(&client, "message-one", false).await, Ok(false));
        Ok(())
    }

    #[tokio::test]
    async fn shared_room_stops_only_the_exact_message_of_its_device() -> TestResult {
        let rooms = Rooms::new()?;
        let client = rooms.phone(&rooms.phone_a).await?;
        let other_device = rooms.phone(&rooms.phone_b).await?;
        client
            .cloud_assistant_shared(CloudAssistantSharedCommandV1::Provision)
            .await?;
        let running = send_shared(&client, "message-one");
        reached(&rooms.model.started).await?;

        assert_eq!(stop(&client, "message-one", false).await, Ok(false));
        assert_eq!(stop(&other_device, "message-one", true).await, Ok(false));
        assert_eq!(stop(&client, "message-two", true).await, Ok(false));
        assert!(still_runs(&running).await);

        assert_eq!(stop(&client, "message-one", true).await, Ok(true));
        assert!(was_stopped(&running.await?));
        let room = client
            .cloud_assistant_shared(CloudAssistantSharedCommandV1::Status)
            .await?;
        assert!(room.turns.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn stop_after_the_commit_has_begun_changes_nothing() -> TestResult {
        let rooms = Rooms::new()?;
        let client = rooms.phone(&rooms.phone_a).await?;
        client
            .cloud_assistant_shared(CloudAssistantSharedCommandV1::Provision)
            .await?;
        rooms.model.hold_saving.store(true, Ordering::SeqCst);
        rooms.model.release.notify_one();
        let saving = send_shared(&client, "message-one");
        reached(&rooms.gate.entered).await?;

        assert_eq!(stop(&client, "message-one", true).await, Ok(false));
        rooms.open_gate.send(())?;
        let turns = saving.await??.turns;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].client_message_id, "message-one");
        assert_eq!(stop(&client, "message-one", true).await, Ok(false));
        Ok(())
    }

    #[tokio::test]
    async fn revoked_device_cannot_stop() -> TestResult {
        let rooms = Rooms::new()?;
        let client = rooms.phone(&rooms.phone_a).await?;
        rooms.fx.host.revoke_device(&rooms.phone_a.device);
        for shared in [false, true] {
            assert_eq!(
                stop(&client, "message-one", shared).await,
                Err(PortError::Revoked)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn hello_observer_sees_one_successful_offer() -> TestResult {
        type Offers = Arc<Mutex<Vec<Vec<String>>>>;

        fn observe(client: &mut HostConnection) -> Offers {
            let offers = Offers::default();
            let seen = Arc::clone(&offers);
            client.bind_hello_observer(Arc::new(move |offered: &[String]| {
                if let Ok(mut seen) = seen.lock() {
                    seen.push(offered.to_vec());
                }
            }));
            offers
        }

        fn recorded(offers: &Offers) -> TestResult<Vec<Vec<String>>> {
            Ok(offers.lock().map_err(|_| "offers poisoned")?.clone())
        }

        let fx = fixture()?;
        let offer = ["compact", ROTATION_FEATURE];
        let mut client = fx.host.connect(local(1, PermissionTier::Operator))?;
        let offers = observe(&mut client);
        assert!(recorded(&offers)?.is_empty());
        let acknowledged = greet(&client, SESSION_WIRE_MINOR, &offer).await?;
        assert_eq!(acknowledged, ["compact"]);
        assert_eq!(recorded(&offers)?, [offer]);
        assert!(greet(&client, SESSION_WIRE_MINOR, &offer).await.is_err());
        assert_eq!(recorded(&offers)?, [offer]);

        let phone = member("phone-a", "user-1", "tenant-1", 11)?;
        let mut revoked = fx.host.connect(phone_identity(&phone, 1))?;
        let offers = observe(&mut revoked);
        fx.host.revoke_device(&phone.device);
        assert!(greet(&revoked, SESSION_WIRE_MINOR, &offer).await.is_err());
        assert!(recorded(&offers)?.is_empty());
        Ok(())
    }
}

const APPLIED: CompactionEnd = CompactionEnd::Applied {
    tokens_before: 80_000,
    tokens_after: 12_000,
    summarized: true,
};

/// A driver whose compactions announce their start and wait for a release.
fn gated_compactions(
    ends: impl IntoIterator<Item = Result<CompactionEnd, HostError>>,
    fault: Option<CompactFault>,
) -> TestResult<(Fixture, Arc<Notify>, Arc<Notify>)> {
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let fx = fixture_with(|driver| {
        driver.compact_gate = Some((Arc::clone(&entered), Arc::clone(&release)));
        driver.compact_fault = fault;
    })?;
    for end in ends {
        fx.driver.script_compaction(end);
    }
    Ok((fx, entered, release))
}

/// The runner, the cancel channel and the lease are free again.
async fn wait_free(host: &SessionHost, session: &SessionId) -> TestResult {
    let slot = host.inner.loaded_slot(session).ok_or("slot missing")?;
    for _ in 0..200 {
        {
            let state = slot.lock()?;
            if !state.arbiter.is_running() {
                assert!(state.cancel.is_none() && state.lease.is_none());
                assert!(!state.arbiter.is_maintaining());
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Err("the session stayed busy".into())
}

/// The next message still gets a normal turn.
async fn assert_usable(fx: &Fixture, client: &HostConnection, session: &SessionId) -> TestResult {
    let turns = fx.driver.turns.load(Ordering::SeqCst);
    let head = fx.host.inner.transcripts.head(session)?;
    let cursor = Cursor {
        durable: head,
        ..Cursor::default()
    };
    let mut params = submit(session, "after", "after-1", cursor);
    params.force = true;
    let result = client.submit(params).await?;
    assert!(
        matches!(result, SubmitResult::Accepted { position: 0 }),
        "{result:?}"
    );
    wait_idle(client, session).await?;
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), turns + 1);
    Ok(())
}

async fn listed_state(client: &HostConnection, session: &SessionId) -> TestResult<HostedState> {
    Ok(client
        .list()
        .await?
        .into_iter()
        .find(|entry| &entry.session_id == session)
        .ok_or("session not listed")?
        .state)
}

#[tokio::test]
async fn a_compaction_is_no_turn_and_holds_messages_back() -> TestResult {
    let (fx, entered, release) = gated_compactions([Ok(APPLIED)], None)?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let (_ack, mut frames) = client.attach(attach(&session, None)).await?;

    let started = client.compact_action(&session, "c1")?;
    assert!(started.ok);
    entered.notified().await;
    assert_eq!(listed_state(&client, &session).await?, HostedState::Running);
    // A restart finds the session idle: nothing was lost with it.
    let record = fx.host.inner.records.load(&session)?.ok_or("no record")?;
    assert_eq!(record.state, HostedState::Idle);

    // The same request again starts nothing; another one is refused.
    assert!(client.compact_action(&session, "c1")?.ok);
    let second = client.compact_action(&session, "c2")?;
    assert!(!second.ok && second.text.contains("bereits"), "{second:?}");

    // Its history is about to change: no fork of the displayed state.
    let slot = fx.host.inner.loaded_slot(&session).ok_or("no slot")?;
    let shown = slot.lock()?.head_cursor();
    assert!(matches!(
        client.check_displayed_fork_source(&slot, shown),
        Err(HostError::Busy(_))
    ));

    for _ in 0..2 {
        let queued = client
            .submit(submit(&session, "waits", "m1", Cursor::default()))
            .await?;
        assert_eq!(queued, SubmitResult::Accepted { position: 1 });
    }
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 0);
    release.notify_one();

    let mut turns_started = 0;
    loop {
        match next_frame(&mut frames).await?.frame {
            SessionFrame::Turn(TurnEvent::CompactionApplied { turn_id, .. }) => {
                assert_eq!(turn_id, None);
                assert_eq!(turns_started, 0);
                break;
            }
            SessionFrame::Turn(TurnEvent::TurnStarted { .. }) => turns_started += 1,
            _ => {}
        }
    }
    wait_for(&mut frames, |frame| {
        matches!(frame, SessionFrame::Turn(TurnEvent::AssistantDelta { text, .. }) if text == "echo waits")
    })
    .await?;
    wait_idle(&client, &session).await?;
    wait_free(&fx.host, &session).await?;
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 1);
    assert_eq!(fx.driver.compact_calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn every_end_of_a_compaction_is_told_and_frees_the_session() -> TestResult {
    let boom = "boom\u{1b}[31m\n".to_owned() + &"x".repeat(2_000);
    for (end, expected) in [
        (Some(Ok(CompactionEnd::Nothing)), "Nichts zu verdichten"),
        (
            Some(Ok(CompactionEnd::Cancelled)),
            "Verdichtung abgebrochen",
        ),
        (
            Some(Err(HostError::Driver(boom))),
            "Verdichtung fehlgeschlagen: ",
        ),
        (None, "Dieser Server kann den Verlauf nicht verdichten"),
    ] {
        let fx = fixture()?;
        if let Some(end) = end {
            fx.driver.script_compaction(end);
        }
        let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        let (_ack, mut frames) = client.attach(attach(&session, None)).await?;
        assert!(client.compact_action(&session, "c1")?.ok);
        let notice = wait_for(&mut frames, |frame| session_error_text(frame).is_some()).await?;
        let text = session_error_text(&notice.frame).ok_or("no notice")?;
        assert!(text.starts_with(expected), "{text}");
        assert!(!text.contains('\u{1b}') && text.chars().count() < 800);
        wait_free(&fx.host, &session).await?;
        assert_usable(&fx, &client, &session).await?;
    }
    Ok(())
}

#[tokio::test]
async fn stop_and_a_panic_end_a_compaction() -> TestResult {
    for fault in [None, Some(CompactFault::Panic)] {
        let (fx, entered, _release) = gated_compactions([Ok(APPLIED)], fault)?;
        let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        client.compact_action(&session, "c1")?;
        entered.notified().await;
        client
            .interrupt(InterruptParams {
                session_id: session.clone(),
                turn_id: None,
            })
            .await?;
        wait_free(&fx.host, &session).await?;
        assert_eq!(listed_state(&client, &session).await?, HostedState::Idle);
        assert_usable(&fx, &client, &session).await?;
    }
    Ok(())
}

#[tokio::test]
async fn close_and_drain_end_a_compaction() -> TestResult {
    for drain in [false, true] {
        let (fx, entered, _release) = gated_compactions([Ok(APPLIED)], None)?;
        let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
        let session = client.create(CreateParams::default()).await?.session_id;
        client.compact_action(&session, "c1")?;
        entered.notified().await;
        if drain {
            fx.host.drain(100);
        } else {
            client.close(session.clone()).await?;
        }
        wait_free(&fx.host, &session).await?;
        let record = fx.host.inner.records.load(&session)?.ok_or("no record")?;
        let expected = if drain {
            HostedState::Idle
        } else {
            HostedState::Closed
        };
        assert_eq!(record.state, expected);
        let again = client.compact_action(&session, "c2");
        assert!(!matches!(again, Ok(result) if result.ok));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_compaction_that_never_ends_is_cut_off() -> TestResult {
    let (fx, entered, _release) =
        gated_compactions([Ok(APPLIED)], Some(CompactFault::IgnoresCancel))?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    client.compact_action(&session, "c1")?;
    entered.notified().await;
    tokio::time::sleep(Duration::from_secs(590)).await;
    let slot = fx.host.inner.loaded_slot(&session).ok_or("no slot")?;
    assert!(slot.lock()?.arbiter.is_maintaining());
    tokio::time::sleep(Duration::from_secs(60)).await;
    wait_free(&fx.host, &session).await?;
    // Its core may be half changed: the driver has to load it again.
    assert_eq!(slot.lock()?.driver_head, None);
    assert_usable(&fx, &client, &session).await
}

#[tokio::test]
async fn a_compaction_needs_an_idle_open_session() -> TestResult {
    // A turn runs, then a message waits behind it.
    let gate = Arc::new(Notify::new());
    let fx = fixture_with(|driver| driver.gate = Some(Arc::clone(&gate)))?;
    fx.driver.script_compaction(Ok(APPLIED));
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    client
        .submit(submit(&session, "one", "m1", Cursor::default()))
        .await?;
    let refused = client.compact_action(&session, "c1")?;
    assert!(!refused.ok, "{refused:?}");
    gate.notify_one();
    wait_idle(&client, &session).await?;

    let slot = fx.host.inner.loaded_slot(&session).ok_or("no slot")?;
    for state in [HostedState::Interrupted, HostedState::WaitingForApproval] {
        slot.lock()?.set_state(state);
        assert!(!client.compact_action(&session, "c1")?.ok);
    }
    slot.lock()?.set_state(HostedState::Idle);

    let observer = connect(&fx.host, local(2, PermissionTier::Observer)).await?;
    assert!(matches!(
        observer.compact_action(&session, "c1"),
        Err(HostError::Denied(_))
    ));

    client.close(session.clone()).await?;
    assert!(!client.compact_action(&session, "c1")?.ok);
    assert_eq!(fx.driver.compact_calls.load(Ordering::SeqCst), 0);

    // Parked on an approval.
    let fx = fixture_with(|driver| driver.park = true)?;
    fx.driver.script_compaction(Ok(APPLIED));
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let (_ack, mut frames) = client.attach(attach(&session, None)).await?;
    client
        .submit(submit(&session, "ask", "m1", Cursor::default()))
        .await?;
    wait_for(&mut frames, |frame| {
        matches!(frame, SessionFrame::ApprovalRequested(_))
    })
    .await?;
    let refused = client.compact_action(&session, "c1")?;
    assert!(refused.text.contains("Freigabe"), "{refused:?}");
    assert_eq!(fx.driver.compact_calls.load(Ordering::SeqCst), 0);
    Ok(())
}

/// What a loaded session reports: eight rounds and ten minutes at most.
fn capped_view() -> SessionLimitsView {
    SessionLimitsView {
        window_tokens: Some(200_000),
        threshold_tokens: Some(140_000),
        default_threshold_tokens: Some(140_000),
        reserve_tokens: Some(16_000),
        ceiling_rounds: Some(8),
        ceiling_minutes: Some(10),
        used_rounds: Some(3),
        last_compaction: Some(LastCompaction {
            tokens_before: 80_000,
            tokens_after: 12_000,
            summarized: true,
        }),
        delegation: Some(true),
        ..SessionLimitsView::default()
    }
}

fn rounds(value: u32) -> SessionLimitsPatch {
    SessionLimitsPatch {
        turn_rounds: LimitChange::Set(value),
        ..SessionLimitsPatch::default()
    }
}

#[tokio::test]
async fn limits_are_stored_capped_and_handed_in_before_each_turn() -> TestResult {
    let fx = fixture()?;
    // Not loaded yet: the first change loads the session to learn its ceilings.
    *fx.driver.limits_view.lock().map_err(|_| "poisoned")? = Some(None);
    *fx.driver
        .limits_when_loaded
        .lock()
        .map_err(|_| "poisoned")? = Some(capped_view());
    let owner = connect(&fx.host, local(1, PermissionTier::Maintainer)).await?;
    let operator = connect(&fx.host, local(2, PermissionTier::Operator)).await?;
    let session = owner.create(CreateParams::default()).await?.session_id;
    let records = &fx.host.inner.records;

    let shown = operator.budget_show(&session)?;
    let data = shown.data.ok_or("no data")?;
    assert!(shown.ok);
    assert_eq!(data["v"], 1);
    assert!(data["window_tokens"].is_null() && data["ceilings"]["turn_rounds"].is_null());
    assert!(fx.driver.limits().is_empty(), "showing loads nothing");

    assert!(matches!(
        operator.budget_set(&session, &rounds(5)).await,
        Err(HostError::Denied(_))
    ));
    let high = owner.budget_set(&session, &rounds(9)).await?;
    assert!(!high.ok && high.text.contains('8'), "{high:?}");
    assert_eq!(records.load_limits(&session)?, None);
    wait_free(&fx.host, &session).await?;

    let set = owner.budget_set(&session, &rounds(5)).await?;
    let expected = SessionLimits {
        turn_rounds: Some(5),
        ..SessionLimits::default()
    };
    assert!(set.ok, "{set:?}");
    let data = set.data.ok_or("no data")?;
    assert_eq!(data["limits"]["turn_rounds"], 5);
    assert!(data["limits"]["turn_tokens"].is_null());
    assert_eq!(data["ceilings"]["turn_rounds"], 8);
    assert!(data["ceilings"]["turn_tokens"].is_null());
    assert_eq!(data["used"]["turn_rounds"], 3);
    assert!(data["used"]["agents_tokens"].is_null());
    assert_eq!(data["last_compaction"]["tokens_after"], 12_000);
    assert_eq!(data["compacting"], false);
    assert_eq!(data["running"], false);
    assert_eq!(records.load_limits(&session)?, Some(expected));
    assert_eq!(fx.driver.limits().last(), Some(&expected));

    // Every turn gets them again, for a driver that forgot them.
    let before = fx.driver.limits().len();
    assert_usable(&fx, &owner, &session).await?;
    assert_eq!(fx.driver.limits().len(), before + 1);
    assert_eq!(fx.driver.limits().last(), Some(&expected));

    // The other limits stay when one changes.
    let percent = SessionLimitsPatch {
        compact_percent: LimitChange::Set(40),
        ..SessionLimitsPatch::default()
    };
    assert!(owner.budget_set(&session, &percent).await?.ok);
    let both = SessionLimits {
        compact_percent: Some(40),
        ..expected
    };
    assert_eq!(records.load_limits(&session)?, Some(both));

    assert!(matches!(
        operator.budget_reset(&session).await,
        Err(HostError::Denied(_))
    ));
    assert!(owner.budget_reset(&session).await?.ok);
    assert_eq!(records.load_limits(&session)?, None);
    assert_eq!(fx.driver.limits().last(), Some(&SessionLimits::default()));
    Ok(())
}

#[tokio::test]
async fn limits_survive_a_host_restart() -> TestResult {
    let fx = fixture()?;
    *fx.driver.limits_view.lock().map_err(|_| "poisoned")? = Some(Some(capped_view()));
    let owner = connect(&fx.host, local(1, PermissionTier::Maintainer)).await?;
    let session = owner.create(CreateParams::default()).await?.session_id;
    assert!(owner.budget_set(&session, &rounds(5)).await?.ok);
    drop(owner);

    let transcripts = Arc::new(MemoryTranscripts::new());
    let approvals = Arc::new(MemoryApprovals::new());
    let driver = Arc::new(FakeDriver::new(
        Arc::clone(&transcripts),
        Arc::clone(&approvals),
    ));
    let host = SessionHost::open(
        HostConfig::new(fx._dir.path().to_path_buf()),
        Arc::clone(&driver) as Arc<dyn TurnDriver>,
        transcripts,
        approvals,
    )?;
    let owner = connect(&host, local(1, PermissionTier::Maintainer)).await?;
    owner
        .submit(submit(&session, "again", "m1", Cursor::default()))
        .await?;
    wait_idle(&owner, &session).await?;
    let limits = driver.limits();
    assert_eq!(limits.len(), 1);
    assert_eq!(limits[0].turn_rounds, Some(5));
    Ok(())
}

#[tokio::test]
async fn a_session_without_limits_gets_no_setting() -> TestResult {
    let fx = fixture()?;
    let client = connect(&fx.host, local(1, PermissionTier::Operator)).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    assert_usable(&fx, &client, &session).await?;
    assert!(
        fx.driver
            .settings
            .lock()
            .map_err(|_| "poisoned")?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn damaged_limits_are_told_and_only_a_reset_repairs_them() -> TestResult {
    let fx = fixture()?;
    *fx.driver.limits_view.lock().map_err(|_| "poisoned")? = Some(Some(capped_view()));
    let owner = connect(&fx.host, local(1, PermissionTier::Maintainer)).await?;
    let session = owner.create(CreateParams::default()).await?.session_id;
    assert!(owner.budget_set(&session, &rounds(5)).await?.ok);
    let mut file = None;
    let mut open = vec![fx._dir.path().to_path_buf()];
    while let Some(dir) = open.pop() {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                open.push(path);
            } else if path.extension().is_some_and(|ext| ext == "limits") {
                file = Some(path);
            }
        }
    }
    std::fs::write(file.ok_or("no limits file")?, "geheim")?;

    let shown = owner.budget_show(&session)?;
    assert!(
        shown.ok && shown.text.contains("/budget reset"),
        "{shown:?}"
    );
    assert!(!shown.text.contains("geheim"));
    assert!(shown.data.ok_or("no data")?["limits"]["turn_rounds"].is_null());
    let refused = owner.budget_set(&session, &rounds(4)).await?;
    assert!(!refused.ok && refused.text.contains("/budget reset"));

    // The turn runs with the host's own limits and says so.
    let (_ack, mut frames) = owner.attach(attach(&session, None)).await?;
    assert_usable(&fx, &owner, &session).await?;
    let notice = wait_for(&mut frames, |frame| session_error_text(frame).is_some()).await?;
    assert!(session_error_text(&notice.frame).is_some_and(|text| text.contains("beschädigt")));
    assert_eq!(fx.driver.limits().last(), Some(&SessionLimits::default()));

    assert!(owner.budget_reset(&session).await?.ok);
    assert!(owner.budget_set(&session, &rounds(4)).await?.ok);
    Ok(())
}

#[tokio::test]
async fn limits_can_be_read_and_changed_during_a_turn() -> TestResult {
    let gate = Arc::new(Notify::new());
    let fx = fixture_with(|driver| driver.gate = Some(Arc::clone(&gate)))?;
    *fx.driver.limits_view.lock().map_err(|_| "poisoned")? = Some(Some(capped_view()));
    let owner = connect(&fx.host, local(1, PermissionTier::Maintainer)).await?;
    let session = owner.create(CreateParams::default()).await?.session_id;
    owner
        .submit(submit(&session, "one", "m1", Cursor::default()))
        .await?;
    for _ in 0..200 {
        if fx.driver.turns.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let shown = owner.budget_show(&session)?;
    assert_eq!(shown.data.ok_or("no data")?["running"], true);
    assert!(owner.budget_set(&session, &rounds(5)).await?.ok);
    assert!(fx.driver.limits().is_empty(), "not into the running turn");
    gate.notify_one();
    wait_idle(&owner, &session).await?;
    gate.notify_one();
    assert_usable(&fx, &owner, &session).await?;
    assert_eq!(
        fx.driver.limits().last().map(|limits| limits.turn_rounds),
        Some(Some(5))
    );
    Ok(())
}

#[tokio::test]
async fn a_reset_reaches_the_driver_behind_a_failing_setting() -> TestResult {
    let gate = Arc::new(Notify::new());
    let fx = fixture_with(|driver| {
        driver.gate = Some(Arc::clone(&gate));
        driver.refuse_modes = true;
    })?;
    *fx.driver.limits_view.lock().map_err(|_| "poisoned")? = Some(Some(capped_view()));
    let owner = connect(&fx.host, local(1, PermissionTier::Maintainer)).await?;
    let session = owner.create(CreateParams::default()).await?.session_id;
    assert!(owner.budget_set(&session, &rounds(1)).await?.ok);

    // The mode is only queued during the turn; nothing has refused it yet.
    owner
        .submit(submit(&session, "one", "m1", Cursor::default()))
        .await?;
    for _ in 0..200 {
        if fx.driver.turns.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    owner
        .set(session.clone(), Setting::Mode("foo".into()))
        .await?;
    gate.notify_one();
    wait_idle(&owner, &session).await?;

    // It is refused now, and the reset queued behind it is dropped.
    assert!(owner.budget_reset(&session).await?.ok);
    let last = fx.driver.limits().last().copied().ok_or("no limits")?;
    assert_eq!(last.turn_rounds, Some(1));

    gate.notify_one();
    assert_usable(&fx, &owner, &session).await?;
    assert_eq!(fx.driver.limits().last(), Some(&SessionLimits::default()));

    // New limits hold again after the reset.
    assert!(owner.budget_set(&session, &rounds(4)).await?.ok);
    gate.notify_one();
    let head = fx.host.inner.transcripts.head(&session)?;
    let cursor = Cursor {
        durable: head,
        ..Cursor::default()
    };
    let mut params = submit(&session, "two", "m2", cursor);
    params.force = true;
    owner.submit(params).await?;
    wait_idle(&owner, &session).await?;
    let last = fx.driver.limits().last().copied().ok_or("no limits")?;
    assert_eq!(last.turn_rounds, Some(4));
    Ok(())
}

#[tokio::test]
async fn a_driver_without_limits_refuses_a_change_but_shows_and_resets() -> TestResult {
    let fx = fixture()?;
    let owner = connect(&fx.host, local(1, PermissionTier::Maintainer)).await?;
    let session = owner.create(CreateParams::default()).await?.session_id;
    let refused = owner.budget_set(&session, &rounds(5)).await?;
    assert!(!refused.ok && refused.text.contains("unterstützt"));
    assert_eq!(fx.host.inner.records.load_limits(&session)?, None);
    let shown = owner.budget_show(&session)?;
    assert!(shown.ok && shown.text.contains("unbekannt"), "{shown:?}");
    assert!(owner.budget_reset(&session).await?.ok);
    Ok(())
}

#[tokio::test]
async fn app_job_visit_is_bound_to_the_exact_live_owner_transport() -> TestResult {
    use std::sync::atomic::AtomicBool;
    use crate::membership::{UserMembershipResolver, VerifiedUserMembership};
    use harw_types::{AuthStrength, IngressSurface, NodeId, Principal, PrincipalKind, TrustZone};

    struct Membership(VerifiedUserMembership);
    impl UserMembershipResolver for Membership {
        fn resolve_current(
            &self, identity: &ClientIdentity,
        ) -> Result<Option<VerifiedUserMembership>, HostError> {
            Ok(self.0.matches(identity).then(|| self.0.clone()))
        }
    }

    let fx = fixture()?;
    let member = VerifiedUserMembership {
        user_id: "owner".into(),
        tenant: TenantId::try_from_str("visit-tenant")?,
        device: DeviceId::try_from_str("visit-client")?,
        node: NodeId::try_from_str("visit-node")?,
        key_fingerprint: [5; 32],
        issued_revision: 4,
    };
    fx.host.install_user_memberships(Arc::new(Membership(member.clone())))?;
    let identity = |id| {
        let mut user = scoped(id, PermissionTier::Owner, &member.tenant);
        user.principal = Principal::trusted_ingress(
            PrincipalKind::Human, "device:visit-client", IngressSurface::Gateway,
            PermissionTier::Owner,
        );
        user.zone = TrustZone::Remote;
        user.strength = AuthStrength::MutualTls;
        user.device = Some(member.device.clone());
        user.authenticated_node = Some(member.node.clone());
        user.authenticated_key_fingerprint = Some(member.key_fingerprint);
        user
    };
    let mut first = connect(&fx.host, identity(41)).await?;
    let mut second = connect(&fx.host, identity(42)).await?;
    assert!(first.app_job_visit().await.is_err());
    let online = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&online);
    first.bind_transport_admission(Arc::new(move || flag.load(Ordering::Acquire)));
    second.bind_transport_admission(Arc::new(|| true));
    assert!(first.app_job_visit().await.is_err());
    let (_sender, closed) = tokio::sync::watch::channel(false);
    first.bind_app_job_carrier(closed);
    let (close, closed) = tokio::sync::watch::channel(false);
    second.bind_app_job_carrier(closed);
    let issued = first.app_job_visit().await?;
    let repeated = first.app_job_visit().await?;
    let parallel = second.app_job_visit().await?;
    assert!(issued.belongs_to(&fx.host) && issued.current());
    assert!(issued.same_connection(&repeated));
    assert!(!issued.same_connection(&parallel));
    assert!(issued.member() == parallel.member());
    online.store(false, Ordering::Release);
    assert!(!issued.current());
    online.store(true, Ordering::Release);
    assert!(!repeated.current() && first.app_job_visit().await.is_err());
    first.bind_transport_admission(Arc::new(|| true));
    assert!(first.app_job_visit().await.is_err());
    let (socket, closed) = tokio::sync::watch::channel(false);
    first.bind_app_job_carrier(closed);
    let rebound = first.app_job_visit().await?;
    assert!(rebound.current() && !issued.same_connection(&rebound));
    drop(socket);
    assert!(!rebound.current() && first.app_job_visit().await.is_err());
    assert!(parallel.current());
    close.send_replace(true);
    assert!(!parallel.current());
    let (_live, closed) = tokio::sync::watch::channel(false);
    first.bind_app_job_carrier(closed);
    let last = first.app_job_visit().await?;
    drop(first);
    assert!(!last.current());
    let (_active, closed) = tokio::sync::watch::channel(false);
    second.bind_app_job_carrier(closed);
    let revoked = second.app_job_visit().await?;
    fx.host.revoke_connection(identity(42).connection);
    assert!(!revoked.current());
    Ok(())
}

#[tokio::test]
async fn only_the_original_attached_turn_can_approve_the_exact_patch_once() -> TestResult {
    use harw_session_store::approval::HostedJobReview;
    use harw_types::{ContentDigest, IngressSurface, Principal, PrincipalKind, SystemClock,
        ToolCallId, WorkspaceId};
    let root = tempfile::tempdir()?;
    let tenant = TenantId::from_str("project");
    let transcripts = Arc::new(MemoryTranscripts::new());
    let backend = Arc::new(crate::DurableApprovals::open(root.path())?);
    let mut driver = FakeDriver::new(Arc::clone(&transcripts), Arc::new(MemoryApprovals::new()));
    let gate = Arc::new(Notify::new());
    driver.gate = Some(Arc::clone(&gate));
    let host = SessionHost::open(HostConfig::new(root.path().to_path_buf()),
        Arc::new(driver), transcripts, backend.clone())?;
    let caller = connect(&host, scoped(7, PermissionTier::Operator, &tenant)).await?;
    let other = connect(&host, scoped(7, PermissionTier::Operator, &tenant)).await?;
    let session = caller.create(CreateParams::default()).await?.session_id;
    assert!(caller.patch_issuer(&session).is_err());
    let (_, mut frames) = caller.attach(attach(&session, None)).await?;
    caller.submit(submit(&session, "review", "review-patch", Cursor::default())).await?;
    wait_for(&mut frames, |f| matches!(f, SessionFrame::Turn(TurnEvent::AssistantDelta { .. }))).await?;
    let issuer = caller.patch_issuer(&session)?;
    let call = ToolCallId::new();
    let request = ItemId::new();
    let work = WorkId::new();
    let scope = harw_job_core::JobScope::new(tenant, WorkspaceId::from_str("workspace"),
        issuer.actor().clone());
    let model = Principal::trusted_ingress(PrincipalKind::Model, "writer",
        IngressSurface::Child, PermissionTier::Observer);
    let before = ContentDigest::of(b"before");
    let after = ContentDigest::of(b"after");
    let receipt = ContentDigest::of(b"receipt");
    let now = jiff::Timestamp::now();
    let wire = ApprovalRequest {
        id: ApprovalId::try_from_str(request.as_str())?, work_id: work.clone(),
        kind: ApprovalKind::DynamicTool {
            turn_id: issuer.turn().clone(), tool_name: "coding.publish-reviewed.v1".into(),
            arguments: serde_json::json!({
                "scope": scope, "session": session, "call": call, "actor": model,
                "reviewer": issuer.reviewer(), "actor_role":"review_requester",
                "invocation_role":"staging_worker", "job":work, "publication_epoch":3,
                "receipt":receipt, "effect":after, "worker":before, "worker_id":"worker-1",
                "role":"rust-implementer", "invocation":"session-2", "source_epoch":1,
                "source_task":before, "source_launch":after, "scope_digest":receipt,
                "grant_revision":1, "policy":receipt,
                "staging":"temporary sibling, preserve attributes, replace once",
                "path":"src/lib.rs", "before":before, "after":after, "replacement":"after",
            }),
        },
        requested_at: now, timeout_at: ApprovalRequest::default_timeout_at(now),
        summary: format!("Replace src/lib.rs once for {}. Before {before}. After {after}. Review {receipt}.", work.as_str()),
        risk: RiskLevel::High, decisions: vec![ReviewDecision::ApprovedOnce, ReviewDecision::Rejected],
    };
    let payload = serde_json::to_value(&wire)?;
    let review = HostedJobReview { session: &session, call: &call, request: &request, scope: &scope,
        actor: &model, reviewer: issuer.actor(), reviewer_principal: issuer.reviewer(), payload: &payload };
    for key in ["source_task", "source_launch", "grant_revision", "worker_id", "invocation",
        "publication_epoch", "scope_digest", "replacement", "actor_role", "policy"] {
        let mut changed = wire.clone();
        let ApprovalKind::DynamicTool { arguments, .. } = &mut changed.kind else {
            return Err("wrong wire".into())
        };
        arguments[key] = serde_json::Value::Null;
        let altered = serde_json::to_value(&changed)?;
        assert!(issuer.issue_patch(&changed, &HostedJobReview { payload: &altered, ..review }).is_err());
    }
    issuer.issue_patch(&wire, &review)?;
    assert!(!issuer.approved_patch(&review));
    assert!(issuer.clone().issue_patch(&wire, &review).is_err());
    let shown = wait_for(&mut frames, |f| matches!(f, SessionFrame::ApprovalRequested(_))).await?;
    let SessionFrame::ApprovalRequested(displayed) = shown.frame else { return Err("no patch".into()) };
    assert_eq!(serde_json::to_value(displayed)?, payload);
    assert!(crate::approvals::ApprovalBackend::pending(backend.as_ref(), &session)?.is_empty());
    let (_, _other_frames) = other.attach(attach(&session, None)).await?;
    let answer = ApprovalRespondParams { request_id: wire.id.clone(),
        decision: ReviewDecision::ApprovedOnce, reason: None };
    assert!(other.respond(answer.clone()).await.is_err());
    assert!(caller.respond(ApprovalRespondParams { decision: ReviewDecision::Approved,
        ..answer.clone() }).await.is_err());
    assert_eq!(caller.respond(answer.clone()).await?, RespondResult::Resolved);
    assert!(issuer.approved_patch(&review));
    assert!(matches!(caller.respond(answer).await?, RespondResult::AlreadyResolved { .. }));
    let store = harw_session_store::ApprovalStore::new(root.path());
    let digest = store.verify_hosted_job(&review, &SystemClock)?;
    store.spend_hosted_patch(&review, digest, &SystemClock)?;
    assert!(store.spend_hosted_patch(&review, digest, &SystemClock).is_err());
    let (_, _replacement) = caller.attach(attach(&session, None)).await?;
    assert!(!issuer.approved_patch(&review));
    gate.notify_one();
    wait_idle(&caller, &session).await?;
    Ok(())
}
