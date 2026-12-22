use super::*;
use harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN;

#[test]
fn identity_round_trip_exports_only_public_fields() -> Result<(), MobileError> {
    let material = generate_identity("Phone".into())?;
    assert_eq!(material.private_key.len(), 32);
    let core = MobileCore::new(material.private_key, "Phone".into())?;
    assert_eq!(core.enrollment(), material.enrollment);
    let json = core.export_enrollment_json()?;
    assert_eq!(parse_device_enrollment(&json)?, material.enrollment);
    assert_eq!(
        material.enrollment.public_key_hex.len(),
        ML_DSA_65_PUBLIC_KEY_LEN * 2
    );
    let object: serde_json::Value = serde_json::from_str(&json).expect("valid enrollment JSON");
    assert_eq!(object.as_object().expect("JSON object").len(), 4);
    assert!(MobileCore::new(vec![0; 31], "Phone".into()).is_err());
    Ok(())
}

#[test]
fn profile_checks_version_endpoint_and_public_pin() -> Result<(), MobileError> {
    let enrollment = generate_identity("Host".into())?.enrollment;
    let mut profile = ServerProfile {
        version: 1,
        label: enrollment.label,
        endpoint: "[::1]:7410".into(),
        server_node_id: enrollment.node_id,
        server_public_key_hex: enrollment.public_key_hex,
        onion: None,
        admin_url: None,
        owner_status_hub: None,
    };
    assert_eq!(parse_server_profile(profile_json(&profile))?, profile);
    profile.server_public_key_hex.pop();
    assert!(matches!(
        parse_server_profile(profile_json(&profile)),
        Err(MobileError::InvalidProfile { .. })
    ));
    profile.server_public_key_hex.push('x');
    assert!(parse_server_profile(profile_json(&profile)).is_err());
    profile.server_public_key_hex.pop();
    profile.server_public_key_hex.push('0');
    for endpoint in ["https://127.0.0.1:7410", "0.0.0.0:7410", "127.0.0.1:0"] {
        profile.endpoint = endpoint.into();
        assert!(parse_server_profile(profile_json(&profile)).is_err());
    }
    profile.endpoint = "127.0.0.1:7410".into();
    profile.version = 0;
    assert!(parse_server_profile(profile_json(&profile)).is_err());
    Ok(())
}

fn profile_json(profile: &ServerProfile) -> String {
    serde_json::to_string(profile).expect("profile can be encoded")
}

#[test]
fn provider_handoff_rejects_missing_plan_scope_and_oversized_tokens() {
    let fixture = || ChatgptProviderCredential {
        client_id: "fixture-client".into(),
        access_token: "fixture-access".into(),
        refresh_token: "fixture-refresh".into(),
        id_token: "header.payload.signature".into(),
        scope: "openid offline_access chatgpt.tokens.use.direct resource.invoke".into(),
        expires_at: u64::try_from(jiff::Timestamp::now().as_second()).unwrap_or(0) + 60,
        earliest_refresh_at: None,
        subject: "fixture-subject".into(),
        email: None,
    };
    let mut no_plan_scope = fixture();
    no_plan_scope.scope = "openid offline_access resource.invoke".into();
    assert!(no_plan_scope.request_body().is_err());

    let mut oversized = fixture();
    oversized.refresh_token = "a".repeat(65_537);
    assert!(oversized.request_body().is_err());
    assert!(fixture().request_body().is_ok());
}

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use harw_node_listener::{
    DeviceRecord, DeviceRegistry, HostRevoker, NodeListener, RegistryIdentityMapper,
};
use harw_node_transport::{
    NodeTransportServer, PinnedPeers, ServerOptions, TranscriptWrappedVerifier,
};
use harw_protocol::items::{AssistantMessageItem, ContentPart, TurnItem, UserMessageItem};
use harw_protocol::{ApprovalKind, ApprovalRequest, SessionPort, TurnEvent};
use harw_session_host::approvals::{ApprovalBackend, MemoryApprovals};
use harw_session_host::driver::{
    CancelSignal, DriverEvent, DriverFuture, EventSink, ExecutionAdmission, Setting, TurnDriver,
    TurnInput, TurnOutcome,
};
use harw_session_host::replay::{MemoryTranscripts, TranscriptSource};
use harw_session_host::{HostConfig, HostError, SessionHost};
use harw_session_remote::{ConnectOptions, RemotePort};
use harw_session_store::{RecordKind, TranscriptRecord};
use harw_session_ws::WsLimits;
use harw_types::{
    ApprovalId, DeviceId, ItemId, NodeId, PermissionTier, ReviewDecision, RiskLevel, SessionId,
    TenantId, ThreadId, ThreadRef, TurnId, WorkId,
};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(8);

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Driver {
    calls: AtomicUsize,
    transcripts: Arc<MemoryTranscripts>,
    approvals: Arc<MemoryApprovals>,
    #[cfg(feature = "local-host")]
    media: prompt_images::Media,
}

impl Driver {
    fn persist(&self, session: &SessionId, item: &TurnItem) -> Result<(), HostError> {
        let sequence = self.transcripts.head(session)?;
        let payload =
            serde_json::to_value(item).map_err(|error| HostError::Storage(error.to_string()))?;
        self.transcripts.append(TranscriptRecord::new(
            session.clone(),
            ThreadRef::from_str("root"),
            sequence,
            jiff::Timestamp::now(),
            RecordKind::Item,
            payload,
        ));
        Ok(())
    }
}

impl TurnDriver for Driver {
    #[cfg(feature = "local-host")]
    fn archive_media_store(&self) -> Option<&harw_media::MediaStore> {
        self.media.store()
    }

    fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn run_turn(
        &self,
        input: TurnInput,
        _: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut content = vec![ContentPart::Text {
                text: input.text.clone(),
            }];
            content.extend(input.images.iter().cloned().map(|media| ContentPart::Media {
                media,
                detail: None,
            }));
            self.persist(
                &input.session_id,
                &TurnItem::UserMessage(UserMessageItem {
                    id: ItemId::new(),
                    content,
                    files: input.files.clone(),
                    file_context: input.file_context.clone(),
                }),
            )?;
            let turn_id = TurnId::new();
            sink.emit(DriverEvent::Turn(TurnEvent::TurnStarted {
                turn_id: turn_id.clone(),
                thread_id: ThreadId::new(),
            }));
            if matches!(input.text.as_str(), "request approval" | "ask question") {
                let requested_at = jiff::Timestamp::now();
                let question = input.text == "ask question";
                let request = ApprovalRequest {
                    id: ApprovalId::new(),
                    work_id: WorkId::new(),
                    kind: ApprovalKind::DynamicTool {
                        turn_id,
                        tool_name: if question { "ask_user" } else { "fixture" }.into(),
                        arguments: if question {
                            serde_json::json!({"questions": [{
                                "question": "Which report?",
                                "options": [{"label": "Daily"}, {"label": "Weekly"}]
                            }]})
                        } else {
                            serde_json::Value::Null
                        },
                    },
                    summary: "Approval fixture".into(),
                    risk: RiskLevel::Low,
                    requested_at,
                    timeout_at: ApprovalRequest::default_timeout_at(requested_at),
                    decisions: if question {
                        vec![ReviewDecision::Approved, ReviewDecision::Rejected]
                    } else {
                        vec![ReviewDecision::Rejected]
                    },
                };
                self.approvals.issue(&input.session_id, request.clone())?;
                sink.emit(DriverEvent::ApprovalRequested(request));
                return Ok(TurnOutcome::AwaitingApproval);
            }
            let text = format!("Reply to {}", input.text);
            sink.emit(DriverEvent::Turn(TurnEvent::AssistantDelta {
                turn_id: turn_id.clone(),
                text: text.clone(),
            }));
            let mut item = AssistantMessageItem {
                id: ItemId::new(),
                content: vec![ContentPart::Text { text }],
                phase: None,
            };
            self.persist(&input.session_id, &TurnItem::AssistantMessage(item.clone()))?;
            // The real driver uses distinct IDs for the stored item and the
            // streaming notification.
            item.id = ItemId::new();
            sink.emit(DriverEvent::Turn(TurnEvent::ItemAdded {
                turn_id: turn_id.clone(),
                item: TurnItem::AssistantMessage(item),
            }));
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
        Box::pin(async { Ok(TurnOutcome::Completed) })
    }

    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

struct HostFixture {
    core: Arc<MobileCore>,
    profile: ServerProfile,
    driver: Arc<Driver>,
    host: Arc<SessionHost>,
    revoker: HostRevoker,
    listener: JoinHandle<()>,
    dir: tempfile::TempDir,
    intake: harw_node_listener::StreamIntake,
    phone_key: Vec<u8>,
}

impl HostFixture {
    async fn start() -> TestResult<Self> {
        Self::start_with_approval(false).await
    }

    async fn start_with_approval(approve_optin: bool) -> TestResult<Self> {
        Self::start_with_mapper(approve_optin, |registry, _, _, _| Ok(Arc::new(registry))).await
    }

    async fn start_with_mapper(
        approve_optin: bool,
        mount: impl FnOnce(
            RegistryIdentityMapper,
            &SessionHost,
            &DeviceEnrollment,
            &DeviceEnrollment,
        ) -> TestResult<Arc<dyn harw_node_listener::IdentityMapper>>,
    ) -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let phone = generate_identity("Phone".into())?;
        let phone_key = phone.private_key.clone();
        let (server, local) = crate::identity::restore_identity(&[11; 32], "Server".into())?;
        let phone_id = NodeId::try_from_str(phone.enrollment.node_id.as_str())?;
        let mut pins = PinnedPeers::new();
        pins.pin(
            phone_id.clone(),
            hex::decode(&phone.enrollment.public_key_hex)?,
        )?;
        let server_transport = NodeTransportServer::new(
            local,
            Arc::new(TranscriptWrappedVerifier::new(pins)),
            ServerOptions::default(),
        )?;
        DeviceRegistry::new(dir.path()).enroll(&DeviceRecord {
            node_id: phone_id,
            device: DeviceId::try_from_str("phone-device")?,
            tenant: TenantId::try_from_str("test-tenant")?,
            tier: PermissionTier::Operator,
            revoked: false,
            label: "Phone".into(),
            approve_optin,
        })?;
        let driver = Arc::new(Driver {
            calls: AtomicUsize::new(0),
            transcripts: Arc::new(MemoryTranscripts::new()),
            approvals: Arc::new(MemoryApprovals::new()),
            #[cfg(feature = "local-host")]
            media: prompt_images::Media::open(dir.path())?,
        });
        let host = Arc::new(SessionHost::open(
            HostConfig::new(dir.path().join("host")),
            driver.clone(),
            driver.transcripts.clone(),
            driver.approvals.clone(),
        )?);
        let node_listener = NodeListener::new(
            server_transport,
            Arc::clone(&host),
            mount(
                RegistryIdentityMapper::new(dir.path()),
                &host,
                &phone.enrollment,
                &server,
            )?,
            WsLimits::default(),
        );
        let intake = node_listener.intake();
        let revoker = node_listener.revoker();
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let profile = ServerProfile {
            version: 1,
            label: server.label,
            endpoint: socket.local_addr()?.to_string(),
            server_node_id: server.node_id,
            server_public_key_hex: server.public_key_hex,
            onion: None,
            admin_url: None,
            owner_status_hub: None,
        };
        let listener = tokio::spawn(async move {
            let _ = node_listener.serve(socket, std::future::pending()).await;
        });
        let core = MobileCore::new(phone.private_key, "Phone".into())?;
        core.set_profile_route_preference(profile.clone(), RoutePreference::Direct)?;
        Ok(Self {
            core,
            profile,
            driver,
            host,
            revoker,
            listener,
            dir,
            intake,
            phone_key,
        })
    }
}

impl Drop for HostFixture {
    fn drop(&mut self) {
        self.core.disconnect();
        self.listener.abort();
    }
}

async fn wait_for(
    core: &MobileCore,
    id: &str,
    ready: impl Fn(&SessionSnapshot) -> bool,
) -> TestResult<SessionSnapshot> {
    wait_for_within(core, id, WAIT, ready).await
}

async fn wait_for_within(
    core: &MobileCore,
    id: &str,
    limit: Duration,
    ready: impl Fn(&SessionSnapshot) -> bool,
) -> TestResult<SessionSnapshot> {
    Ok(tokio::time::timeout(limit, async {
        loop {
            let snapshot = core.snapshot(id.to_owned())?;
            if ready(&snapshot) {
                return Ok::<_, MobileError>(snapshot);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_pin_never_establishes_a_session_connection() -> TestResult {
    let fixture = HostFixture::start().await?;
    let mut wrong = fixture.profile.clone();
    wrong.server_public_key_hex = generate_identity("Other server".into())?
        .enrollment
        .public_key_hex;
    fixture
        .core
        .set_profile_route_preference(wrong.clone(), RoutePreference::Direct)?;
    assert!(matches!(
        fixture.core.connect(wrong),
        Err(MobileError::Connect { .. })
    ));
    assert_eq!(fixture.core.status().phase, ConnectionPhase::Failed);
    assert!(matches!(
        fixture.core.list_sessions(),
        Err(MobileError::Disconnected)
    ));
    fixture
        .core
        .set_profile_route_preference(fixture.profile.clone(), RoutePreference::Direct)?;
    fixture.core.connect(fixture.profile.clone())?;
    assert!(fixture.core.list_sessions()?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_status_rejects_a_consent_profile_with_a_different_pin() -> TestResult {
    let fixture = HostFixture::start().await?;
    fixture.core.connect(fixture.profile.clone())?;
    let mut other_profile = fixture.profile.clone();
    other_profile.server_public_key_hex = generate_identity("Other server".into())?
        .enrollment
        .public_key_hex;
    assert!(matches!(
        fixture.core.chatgpt_provider_status(other_profile),
        Err(MobileError::InvalidProfile { .. })
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overview_and_project_actions_cannot_cross_a_reconnect_to_the_same_server() -> TestResult {
    let fixture = HostFixture::start().await?;
    let core = &fixture.core;
    core.connect(fixture.profile.clone())?;
    let original = core.status().overview_link.ok_or("first link")?;
    core.disconnect();
    assert!(core.status().overview_link.is_none());
    core.connect(fixture.profile.clone())?;
    let active = core.status().overview_link.ok_or("second link")?;
    assert_ne!(original, active);
    assert!(matches!(
        core.overview_agents_on_link(Some(original.clone())),
        Err(MobileError::Disconnected)
    ));
    assert!(matches!(
        core.create_session_on_link(None, Some(original)),
        Err(MobileError::Disconnected)
    ));
    assert!(core.list_sessions()?.is_empty());
    let created = core.create_session_on_link(None, Some(active))?;
    assert_eq!(
        core.list_sessions()?.first().map(|row| &row.session_id),
        Some(&created.session_id)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_sessions_resume_with_no_duplicate_submit_and_stale_cas() -> TestResult {
    let fixture = HostFixture::start().await?;
    let core = &fixture.core;
    core.connect(fixture.profile.clone())?;
    let first = core.create_session(Some("First".into()))?.session_id;
    let second = core.create_session(Some("Second".into()))?.session_id;
    core.open_session(first.clone())?;
    core.open_session(second.clone())?;
    let first_head = wait_for(core, &first, |view| view.can_submit)
        .await?
        .head
        .ok_or("first head")?;
    let second_head = wait_for(core, &second, |view| view.can_submit)
        .await?
        .head
        .ok_or("second head")?;
    let send = |id: &str, text: &str, head, key: &str| {
        core.submit(id.into(), text.into(), head, key.into())
    };
    assert_eq!(
        send(&first, "one", first_head, "first-draft")?.outcome,
        SubmitOutcome::Accepted
    );
    assert_eq!(
        send(&second, "two", second_head, "first-draft")?.outcome,
        SubmitOutcome::Accepted
    );
    let first_view = wait_for(core, &first, |view| {
        view.online
            && view
                .transcript
                .iter()
                .any(|entry| entry.text == "one" && !entry.id.starts_with("mobile-"))
    })
    .await?;
    let second_view = wait_for(core, &second, |view| {
        view.online
            && view
                .transcript
                .iter()
                .any(|entry| entry.text == "two" && !entry.id.starts_with("mobile-"))
    })
    .await?;
    assert!(
        first_view
            .transcript
            .iter()
            .all(|entry| entry.text != "Reply to two")
    );
    assert!(
        second_view
            .transcript
            .iter()
            .all(|entry| entry.text != "Reply to one")
    );
    assert_eq!(
        first_view
            .transcript
            .iter()
            .filter(|entry| entry.text == "Reply to one")
            .count(),
        1
    );
    assert_eq!(
        send(&first, "stale", first_head, "stale-draft")?.outcome,
        SubmitOutcome::Stale
    );
    core.disconnect();
    assert!(!core.snapshot(first.clone())?.online);
    assert!(matches!(
        send(&first, "offline", first_head, "offline-draft"),
        Err(MobileError::Disconnected)
    ));
    core.reconnect()?;
    let resumed = wait_for(core, &first, |view| view.online).await?;
    let mut relabeled = fixture.profile.clone();
    relabeled.label = "Same server, new label".into();
    core.connect(relabeled)?;
    assert_eq!(
        send(
            &first,
            "one",
            resumed.head.ok_or("resumed head")?,
            "first-draft"
        )?
        .outcome,
        SubmitOutcome::Accepted
    );
    assert_eq!(
        resumed
            .transcript
            .iter()
            .filter(|entry| entry.text == "Reply to one")
            .count(),
        1
    );
    wait_for(core, &second, |view| view.online).await?;
    assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_approval_is_visible_but_phone_without_grant_cannot_resolve_it() -> TestResult {
    let fixture = HostFixture::start().await?;
    let core = &fixture.core;
    core.connect(fixture.profile.clone())?;
    let id = core.create_session(None)?.session_id;
    core.open_session(id.clone())?;
    let head = wait_for(core, &id, |view| view.can_submit)
        .await?
        .head
        .ok_or("session head")?;
    assert_eq!(
        core.submit(
            id.clone(),
            "request approval".into(),
            head,
            "approval-draft".into()
        )?
        .outcome,
        SubmitOutcome::Accepted
    );
    let snapshot = wait_for(core, &id, |view| view.online && !view.approvals.is_empty()).await?;
    assert!(!snapshot.can_approve);
    assert!(matches!(
        core.decide(
            id.clone(),
            snapshot.approvals[0].id.clone(),
            ApprovalDecision::Rejected
        ),
        Err(MobileError::Denied { .. })
    ));
    assert_eq!(
        fixture
            .driver
            .approvals
            .pending(&SessionId::try_from_str(id)?)?
            .len(),
        1
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopening_waiting_chat_replays_request_without_reconnecting_other_chat() -> TestResult {
    let fixture = HostFixture::start_with_approval(true).await?;
    fixture.core.connect(fixture.profile.clone())?;
    exercise_waiting_chat_replay(&fixture, WAIT).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_replays_two_simultaneous_chat_requests_without_crossing_answers() -> TestResult {
    async fn pending(
        core: &MobileCore,
        prompt: &str,
    ) -> TestResult<(String, MobileApproval, String)> {
        let session = core.create_session(None)?.session_id;
        core.open_session(session.clone())?;
        let head = wait_for(core, &session, |view| view.can_submit)
            .await?
            .head
            .ok_or("missing writable session head")?;
        assert_eq!(
            core.submit(session.clone(), prompt.into(), head, "pending-draft".into())?
                .outcome,
            SubmitOutcome::Accepted,
        );
        let view = wait_for(core, &session, |view| {
            view.online && view.can_approve && view.approvals.len() == 1
        })
        .await?;
        let request = view.approvals.into_iter().next().ok_or("missing request")?;
        let visit = view.approval_visit.ok_or("missing request visit")?;
        Ok((session, request, visit))
    }

    let fixture = HostFixture::start_with_approval(true).await?;
    let core = &fixture.core;
    core.connect(fixture.profile.clone())?;
    let route = core.status().route;
    let (a, approval, old_a) = pending(core, "request approval").await?;
    let (b, question, old_b) = pending(core, "ask question").await?;
    assert!(!approval.is_question);
    assert!(question.is_question);
    assert_ne!(approval.id, question.id);
    let response = serde_json::json!({
        "answers": [{"question": "Which report?", "selected": ["Weekly"]}]
    })
    .to_string();

    let reject = |visit: String| {
        core.pin_approval_authorization_for_visit(
            a.clone(),
            approval.id.clone(),
            ApprovalDecision::Rejected,
            None,
            visit,
        )
    };
    let answer = |visit: String| {
        core.pin_approval_authorization_for_visit(
            b.clone(),
            question.id.clone(),
            ApprovalDecision::Approved,
            Some(response.clone()),
            visit,
        )
    };
    let stale_a = reject(old_a.clone())?;
    let stale_b = answer(old_b.clone())?;

    core.reconnect()?;
    let refresh_a = wait_for(core, &a, |view| {
        view.online
            && view.can_approve
            && view.approval_visit.as_deref() != Some(old_a.as_str())
            && view.approvals.len() == 1
    })
    .await?;
    let refresh_b = wait_for(core, &b, |view| {
        view.online
            && view.can_approve
            && view.approval_visit.as_deref() != Some(old_b.as_str())
            && view.approvals.len() == 1
    })
    .await?;
    assert_eq!(core.status().route, route);
    assert_eq!(refresh_a.approvals[0].id, approval.id);
    assert_eq!(refresh_b.approvals[0].id, question.id);
    assert_eq!(
        refresh_b.approvals[0].questions[0].question,
        "Which report?"
    );
    assert_eq!(
        refresh_b.approvals[0].questions[0].options[1].label,
        "Weekly"
    );
    let new_a = refresh_a.approval_visit.ok_or("approval replay visit")?;
    let new_b = refresh_b.approval_visit.ok_or("question replay visit")?;
    assert_ne!(new_a, new_b);

    assert!(core.respond_pinned_approval(stale_a).is_err());
    assert!(core.respond_pinned_approval(stale_b).is_err());
    assert!(reject(new_b.clone()).is_err());
    assert!(
        core.pin_approval_authorization_for_visit(
            a.clone(),
            question.id.clone(),
            ApprovalDecision::Approved,
            Some(response.clone()),
            new_a.clone(),
        )
        .is_err()
    );
    let a_id = SessionId::try_from_str(a.as_str())?;
    let b_id = SessionId::try_from_str(b.as_str())?;
    assert_eq!(fixture.driver.approvals.pending(&a_id)?.len(), 1);
    assert_eq!(fixture.driver.approvals.pending(&b_id)?.len(), 1);

    // Keep an independently reviewed B answer while A resolves. An A roster
    // refresh must neither consume B's request nor invalidate B's visit.
    let answer_b = answer(new_b.clone())?;
    assert_eq!(
        core.respond_pinned_approval(reject(new_a)?)?.outcome,
        ApprovalOutcome::Resolved
    );
    wait_for(core, &a, |view| view.online && view.approvals.is_empty()).await?;
    assert!(fixture.driver.approvals.pending(&a_id)?.is_empty());
    assert_eq!(fixture.driver.approvals.pending(&b_id)?.len(), 1);
    let still_b = core.snapshot(b.clone())?;
    assert_eq!(still_b.approval_visit.as_deref(), Some(new_b.as_str()));
    assert_eq!(still_b.approvals[0].id, question.id);

    assert_eq!(
        core.respond_pinned_approval(answer_b)?.outcome,
        ApprovalOutcome::Resolved
    );
    wait_for(core, &b, |view| view.online && view.approvals.is_empty()).await?;
    assert!(fixture.driver.approvals.pending(&b_id)?.is_empty());
    assert_eq!(core.status().phase, ConnectionPhase::Connected);
    assert_eq!(core.status().route, route);
    Ok(())
}

#[cfg(all(target_os = "linux", feature = "live-onion-approvals"))]
mod personal_uia_discovery;

#[cfg(feature = "live-onion-approvals")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live Tor and creates an ephemeral Onion test service"]
async fn live_onion_waiting_chat_replays_request_without_reconnecting_other_chat() -> TestResult {
    let fixture = HostFixture::start_with_approval(true).await?;
    with_live_onion(&fixture, async |_, timeout| {
        exercise_waiting_chat_replay(&fixture, timeout).await
    })
    .await
}

#[cfg(feature = "live-onion-approvals")]
async fn with_live_onion(
    fixture: &HostFixture,
    exercise: impl AsyncFnOnce(ServerProfile, Duration) -> TestResult,
) -> TestResult {
    use harw_onion::{OnionServer, OnionServerConfig};

    const NETWORK: Duration = Duration::from_secs(180);
    const ATTACHMENT: Duration = Duration::from_secs(30);

    tokio::time::timeout(WAIT, async {
        while fixture.host.listener_enabled("node") != Some(true) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let root = fixture.dir.path();
    let intake = fixture.intake.clone();
    let server = OnionServer::launch_verified(
        OnionServerConfig::new(root.join("service-state"), root.join("service-cache")),
        |_| {},
        move |stream| {
            let intake = intake.clone();
            async move {
                let _ = intake.serve_onion(stream, ATTACHMENT).await;
            }
        },
    )
    .await?;

    let result = async {
        if !server.wait_reachable(NETWORK).await {
            return Err("mobile fixture Onion service did not publish".into());
        }
        let core = &fixture.core;
        core.set_tor_directories(
            root.join("client-state").to_string_lossy().into_owned(),
            root.join("client-cache").to_string_lossy().into_owned(),
        )?;
        let mut profile = fixture.profile.clone();
        profile.endpoint.clear();
        profile.onion = Some(server.locator().to_string());
        core.set_profile_route_preference(profile.clone(), RoutePreference::Onion)?;
        core.connect(profile.clone())?;
        assert_eq!(core.status().route, Some(ConnectionRoute::Onion));
        exercise(profile, ATTACHMENT).await?;
        assert_eq!(core.status().route, Some(ConnectionRoute::Onion));
        Ok(())
    }
    .await;

    fixture.core.disconnect();
    server.stop_and_join().await;
    result
}

async fn exercise_waiting_chat_replay(fixture: &HostFixture, limit: Duration) -> TestResult {
    let core = &fixture.core;
    let other = core.create_session(None)?.session_id;
    core.open_session(other.clone())?;
    let mut other_visit = wait_for_within(core, &other, limit, |view| view.online)
        .await?
        .approval_visit
        .ok_or("other chat visit")?;

    let reply = serde_json::json!({
        "answers": [{"question": "Which report?", "selected": ["Daily"]}]
    })
    .to_string();
    for (prompt, decision, reply) in [
        ("request approval", ApprovalDecision::Rejected, None),
        ("ask question", ApprovalDecision::Approved, Some(reply)),
    ] {
        let id = core.create_session(None)?.session_id;
        core.open_session(id.clone())?;
        let head = wait_for_within(core, &id, limit, |view| view.can_submit)
            .await?
            .head
            .ok_or("session head")?;
        assert_eq!(
            core.submit(id.clone(), prompt.into(), head, "request-draft".into())?
                .outcome,
            SubmitOutcome::Accepted
        );
        let waiting =
            |view: &SessionSnapshot| view.online && view.can_approve && !view.approvals.is_empty();
        let first = wait_for_within(core, &id, limit, waiting).await?;
        let request = first.approvals.first().ok_or("pending request")?;
        assert_eq!(request.is_question, reply.is_some());
        let first_visit = first.approval_visit.ok_or("initial request visit")?;
        let stale = core.pin_approval_authorization_for_visit(
            id.clone(),
            request.id.clone(),
            decision,
            reply.clone(),
            first_visit.clone(),
        )?;

        core.detach_session(id.clone())?;
        core.open_session(id.clone())?;
        let replayed = wait_for_within(core, &id, limit, waiting).await?;
        assert_eq!(replayed.approvals.len(), 1);
        let replayed_request = &replayed.approvals[0];
        assert_eq!(replayed_request.id, request.id);
        assert_eq!(replayed_request.decisions, request.decisions);
        assert_eq!(replayed_request.is_question, request.is_question);
        if request.is_question {
            let question = replayed_request
                .questions
                .first()
                .ok_or("replayed question form")?;
            assert_eq!(question.question, "Which report?");
            assert_eq!(question.options[0].label, "Daily");
        }
        let new_visit = replayed.approval_visit.ok_or("replayed request visit")?;
        assert_ne!(first_visit, new_visit);
        assert!(core.respond_pinned_approval(stale).is_err());
        assert_eq!(
            fixture
                .driver
                .approvals
                .pending(&SessionId::try_from_str(id.as_str())?)?
                .len(),
            1
        );

        // Reopening the waiting chat must leave the sibling attachment intact.
        let sibling = core.snapshot(other.clone())?;
        assert!(sibling.can_submit);
        assert_eq!(
            sibling.approval_visit.as_deref(),
            Some(other_visit.as_str())
        );
        let other_head = sibling.head.ok_or("other chat head")?;
        let probe = format!("other chat during {prompt}");
        let expected = format!("Reply to {probe}");
        let probe_id = format!("other-{}", prompt.replace(' ', "-"));
        assert_eq!(
            core.submit(other.clone(), probe, other_head, probe_id)?
                .outcome,
            SubmitOutcome::Accepted
        );
        // Completing the sibling's own turn deliberately refreshes its
        // canonical tail and rotates its visit. Resolution in the first
        // chat must leave that new visit untouched.
        let other_view = wait_for_within(core, &other, limit, |view| {
            view.online
                && view
                    .head
                    .is_some_and(|head| head.durable > other_head.durable)
                && view.approval_visit.as_deref() != Some(other_visit.as_str())
                && view.transcript.iter().any(|entry| entry.text == expected)
        })
        .await?;
        other_visit = other_view.approval_visit.ok_or("refreshed sibling visit")?;
        assert_eq!(
            fixture
                .driver
                .approvals
                .pending(&SessionId::try_from_str(id.as_str())?)?
                .len(),
            1
        );

        let current = core.pin_approval_authorization_for_visit(
            id.clone(),
            request.id.clone(),
            decision,
            reply,
            new_visit,
        )?;
        assert_eq!(
            core.respond_pinned_approval(current)?.outcome,
            ApprovalOutcome::Resolved
        );
        wait_for_within(core, &id, limit, |view| {
            view.online && view.approvals.is_empty()
        })
        .await?;
        assert_eq!(core.status().phase, ConnectionPhase::Connected);
        let unaffected = core.snapshot(other.clone())?;
        assert!(unaffected.online);
        assert_eq!(
            unaffected.approval_visit.as_deref(),
            Some(other_visit.as_str())
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registry_denial_during_reconnect_preserves_identity_and_view() -> TestResult {
    let fixture = HostFixture::start().await?;
    let core = &fixture.core;
    core.connect(fixture.profile.clone())?;
    let enrollment = core.enrollment();
    let id = core.create_session(None)?.session_id;
    core.open_session(id.clone())?;
    wait_for(core, &id, |view| view.online).await?;

    let registry = DeviceRegistry::new(fixture.dir.path());
    let backup = fixture.dir.path().join("temporarily-unavailable-registry");
    std::fs::rename(registry.path(), &backup)?;
    assert!(matches!(
        core.reconnect(),
        Err(MobileError::Connect { detail }) if detail.contains("status 403")
    ));
    let status = core.status();
    assert_eq!(status.phase, ConnectionPhase::Failed);
    assert_eq!(
        status.endpoint.as_deref(),
        Some(fixture.profile.endpoint.as_str())
    );
    assert_eq!(core.enrollment(), enrollment);
    assert!(!core.snapshot(id.clone())?.online);

    std::fs::rename(backup, registry.path())?;
    core.reconnect()?;
    assert_eq!(core.enrollment(), enrollment);
    wait_for(core, &id, |view| view.online).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn policy_invalidation_clears_session_content_and_allows_explicit_reconnect() -> TestResult {
    let fixture = HostFixture::start().await?;
    let core = &fixture.core;
    core.connect(fixture.profile.clone())?;
    let id = core.create_session(None)?.session_id;
    core.open_session(id.clone())?;
    let head = wait_for(core, &id, |view| view.can_submit)
        .await?
        .head
        .ok_or("session head")?;
    let send = |head| {
        core.submit(
            id.clone(),
            "before invalidation".into(),
            head,
            "before-invalidation".into(),
        )
    };
    assert_eq!(send(head)?.outcome, SubmitOutcome::Accepted);
    wait_for(core, &id, |view| {
        view.online
            && view.transcript.iter().any(|entry| {
                entry.text == "before invalidation" && !entry.id.starts_with("mobile-")
            })
    })
    .await?;
    let enrollment = core.enrollment();
    // The host can close the attachment before the listener counts remaining sockets.
    fixture
        .revoker
        .invalidate_device_policy(&DeviceId::try_from_str("phone-device")?);
    let status = tokio::time::timeout(WAIT, async {
        loop {
            let status = core.status();
            if status.phase == ConnectionPhase::Revoked {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert_eq!(
        status.endpoint.as_deref(),
        Some(fixture.profile.endpoint.as_str())
    );
    assert!(!status.can_submit);
    assert!(core.snapshot(id.clone()).is_err());
    assert_eq!(core.enrollment(), enrollment);
    core.disconnect();
    assert_eq!(core.status().phase, ConnectionPhase::Revoked);
    assert!(matches!(core.list_sessions(), Err(MobileError::Revoked)));
    core.reconnect()?;
    core.open_session(id.clone())?;
    let head = wait_for(core, &id, |view| view.can_submit)
        .await?
        .head
        .ok_or("resumed session head")?;
    assert_eq!(send(head)?.outcome, SubmitOutcome::Accepted);
    assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn network_available_never_lifts_revocation() -> TestResult {
    let fixture = HostFixture::start().await?;
    let core = &fixture.core;
    core.connect(fixture.profile.clone())?;
    let id = core.create_session(None)?.session_id;
    core.open_session(id.clone())?;
    wait_for(core, &id, |view| view.online).await?;
    let enrollment = core.enrollment();
    fixture
        .revoker
        .invalidate_device_policy(&DeviceId::try_from_str("phone-device")?);
    tokio::time::timeout(WAIT, async {
        loop {
            if core.status().phase == ConnectionPhase::Revoked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    // Outcome is irrelevant here; the invariant is that the revocation stays.
    let _ = core.network_available();
    let status = core.status();
    assert_eq!(status.phase, ConnectionPhase::Revoked);
    assert!(!status.can_submit);
    assert_eq!(status.next_retry_at_ms, None);
    assert!(matches!(core.list_sessions(), Err(MobileError::Revoked)));
    assert!(core.snapshot(id).is_err());
    assert_eq!(core.enrollment(), enrollment);
    assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_link_observes_revocation_without_an_attachment_or_probe() -> TestResult {
    let fixture = HostFixture::start().await?;
    let core = &fixture.core;
    core.connect(fixture.profile.clone())?;
    let enrollment = core.enrollment();
    fixture
        .revoker
        .invalidate_device_policy(&DeviceId::try_from_str("phone-device")?);

    tokio::time::timeout(WAIT, async {
        while core.status().phase != ConnectionPhase::Revoked {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    core.network_available()?;
    assert_eq!(core.status().phase, ConnectionPhase::Revoked);
    assert_eq!(core.status().next_retry_at_ms, None);
    assert_eq!(core.enrollment(), enrollment);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn network_available_is_noop_when_disconnected() -> TestResult {
    let fixture = HostFixture::start().await?;
    let core = &fixture.core;
    core.connect(fixture.profile.clone())?;
    core.disconnect();
    assert_eq!(core.status().phase, ConnectionPhase::Disconnected);
    core.network_available()?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let status = core.status();
    assert_eq!(status.phase, ConnectionPhase::Disconnected);
    assert_eq!(status.next_retry_at_ms, None);
    assert!(matches!(
        core.list_sessions(),
        Err(MobileError::Disconnected)
    ));
    assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn network_available_is_noop_when_connected() -> TestResult {
    let fixture = HostFixture::start().await?;
    let core = &fixture.core;
    core.connect(fixture.profile.clone())?;
    let id = core.create_session(None)?.session_id;
    core.open_session(id.clone())?;
    wait_for(core, &id, |view| view.online).await?;
    let enrollment = core.enrollment();
    core.network_available()?;
    let status = core.status();
    assert_eq!(status.phase, ConnectionPhase::Connected);
    assert_eq!(status.attempt, 0);
    assert_eq!(status.next_retry_at_ms, None);
    assert_eq!(
        status.endpoint.as_deref(),
        Some(fixture.profile.endpoint.as_str())
    );
    assert_eq!(core.enrollment(), enrollment);
    assert!(core.snapshot(id).is_ok_and(|view| view.online));
    assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

const ONION_VECTOR: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";
const HUB_ONION_VECTOR: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";

fn host_profile(onion: Option<&str>) -> Result<ServerProfile, MobileError> {
    let enrollment = generate_identity("Host".into())?.enrollment;
    Ok(ServerProfile {
        version: 1,
        label: enrollment.label,
        endpoint: "[::1]:7410".into(),
        server_node_id: enrollment.node_id,
        server_public_key_hex: enrollment.public_key_hex,
        onion: onion.map(str::to_owned),
        admin_url: None,
        owner_status_hub: None,
    })
}

#[test]
fn onion_profile_round_trips_lowercased_and_none_is_omitted() -> TestResult {
    let upper = format!(
        "{}{}",
        ONION_VECTOR[..56].to_uppercase(),
        &ONION_VECTOR[56..]
    );
    let profile = host_profile(Some(&upper))?;
    let parsed = parse_server_profile(profile_json(&profile))?;
    assert_eq!(parsed.onion.as_deref(), Some(ONION_VECTOR));
    let plain = host_profile(None)?;
    let json = profile_json(&plain);
    assert!(!json.contains("onion"));
    assert_eq!(parse_server_profile(json)?, plain);
    Ok(())
}

#[test]
fn imported_owner_status_hub_preserves_both_addresses_and_requires_independent_pins() -> TestResult
{
    let hub = generate_identity("Status Hub".into())?.enrollment;
    let mut profile = host_profile(Some(ONION_VECTOR))?;
    profile.owner_status_hub = Some(OwnerStatusHubPin {
        node_id: hub.node_id,
        public_key_hex: hub.public_key_hex,
        onion: HUB_ONION_VECTOR.to_owned(),
    });
    let parsed = parse_server_profile(profile_json(&profile))?;
    assert_eq!(parsed.onion.as_deref(), Some(ONION_VECTOR));
    assert_eq!(
        parsed
            .owner_status_hub
            .as_ref()
            .map(|pin| pin.onion.as_str()),
        Some(HUB_ONION_VECTOR)
    );
    assert_eq!(parsed, profile);

    let mut invalid = profile_json(&profile).parse::<serde_json::Value>()?;
    for (field, duplicate) in [
        ("node_id", profile.server_node_id.as_str()),
        ("public_key_hex", profile.server_public_key_hex.as_str()),
        ("onion", ONION_VECTOR),
    ] {
        let previous = std::mem::replace(&mut invalid["owner_status_hub"][field], duplicate.into());
        assert!(
            matches!(
                parse_server_profile(invalid.to_string()),
                Err(MobileError::InvalidProfile { .. })
            ),
            "duplicate {field}"
        );
        invalid["owner_status_hub"][field] = previous;
    }
    invalid["onion"] = serde_json::Value::Null;
    assert!(matches!(
        parse_server_profile(invalid.to_string()),
        Err(MobileError::InvalidProfile { .. })
    ));
    Ok(())
}

#[cfg(feature = "onion")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_status_offer_requires_an_onion_attachment_even_with_both_pins() -> TestResult {
    let fixture = HostFixture::start().await?;
    let core = &fixture.core;
    let hub = generate_identity("Status Hub".into())?.enrollment;
    let mut profile = fixture.profile.clone();
    profile.onion = Some(ONION_VECTOR.to_owned());
    profile.owner_status_hub = Some(OwnerStatusHubPin {
        node_id: hub.node_id,
        public_key_hex: hub.public_key_hex,
        onion: HUB_ONION_VECTOR.to_owned(),
    });
    core.set_profile_route_preference(profile.clone(), RoutePreference::Direct)?;
    core.connect(profile.clone())?;
    let session = core.create_session(None)?.session_id;
    core.open_session(session.clone())?;
    wait_for(core, &session, |view| view.online).await?;

    assert!(!core.can_read_fenced_owner_status(profile, session));
    Ok(())
}

#[test]
fn invalid_onion_values_are_rejected_as_invalid_profile() -> TestResult {
    let wrong_checksum = format!("3{}", &ONION_VECTOR[1..]);
    for bad in [
        "x.onion:443",
        "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion",
        "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:0",
        wrong_checksum.as_str(),
    ] {
        let json = profile_json(&host_profile(Some(bad))?);
        assert!(
            matches!(
                parse_server_profile(json),
                Err(MobileError::InvalidProfile { .. })
            ),
            "{bad}"
        );
    }
    let mut value: serde_json::Value = serde_json::from_str(&profile_json(&host_profile(None)?))?;
    value["onion2"] = ONION_VECTOR.into();
    assert!(matches!(
        parse_server_profile(value.to_string()),
        Err(MobileError::InvalidProfile { .. })
    ));
    Ok(())
}

#[test]
fn route_plan_orders_routes_by_preference_and_profile() -> TestResult {
    use crate::core::route::{available_routes, route_plan};
    let with = crate::identity::ValidatedProfile::new(host_profile(Some(ONION_VECTOR))?)?;
    let without = crate::identity::ValidatedProfile::new(host_profile(None)?)?;
    assert_eq!(
        route_plan(RoutePreference::Auto, &with)?,
        vec![ConnectionRoute::Onion, ConnectionRoute::Direct]
    );
    assert_eq!(
        route_plan(RoutePreference::Auto, &without)?,
        vec![ConnectionRoute::Direct]
    );
    assert!(matches!(
        route_plan(RoutePreference::Onion, &without),
        Err(MobileError::InvalidProfile { .. })
    ));
    assert_eq!(
        route_plan(RoutePreference::Onion, &with)?,
        vec![ConnectionRoute::Onion]
    );
    assert_eq!(
        route_plan(RoutePreference::Direct, &with)?,
        vec![ConnectionRoute::Direct]
    );
    assert_eq!(
        available_routes(&with),
        vec![ConnectionRoute::Onion, ConnectionRoute::Direct]
    );
    assert_eq!(available_routes(&without), vec![ConnectionRoute::Direct]);
    Ok(())
}

#[test]
fn tor_storage_must_be_absolute_and_is_created_private() -> TestResult {
    let core = MobileCore::new(
        generate_identity("Phone".into())?.private_key,
        "Phone".into(),
    )?;
    assert!(matches!(
        core.set_tor_directories("relative/state".into(), "relative/cache".into()),
        Err(MobileError::Internal { .. })
    ));
    let dir = tempfile::tempdir()?;
    let state = dir.path().join("tor/state");
    let cache = dir.path().join("tor/cache");
    let args = || {
        (
            state.to_string_lossy().into_owned(),
            cache.to_string_lossy().into_owned(),
        )
    };
    let (s, c) = args();
    core.set_tor_directories(s, c)?;
    for path in [&state, &cache] {
        assert!(path.is_dir());
        assert_eq!(std::fs::metadata(path)?.permissions().mode() & 0o777, 0o700);
    }
    let (s, c) = args();
    core.set_tor_directories(s, c)?;
    let status = core.status();
    assert!(status.tor.is_none());
    assert_eq!(status.route_preference, RoutePreference::Onion);
    // This old, unbound API cannot broaden the default policy.
    core.set_route_preference(RoutePreference::Direct);
    assert_eq!(core.status().route_preference, RoutePreference::Onion);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_runs_end_to_end_over_a_non_tcp_stream() -> TestResult {
    let fixture = HostFixture::start().await?;
    tokio::time::timeout(WAIT, async {
        while fixture.host.listener_enabled("node") != Some(true) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let intake = fixture.intake.clone();
    let serving = tokio::spawn(async move {
        let _ = intake.serve(server_io, Duration::from_secs(10)).await;
    });
    let (_, local) = crate::identity::restore_identity(&fixture.phone_key, "Phone".into())?;
    let validated = crate::identity::ValidatedProfile::new(fixture.profile.clone())?;
    let connection = harw_session_remote::conn::connect_node_over(
        client_io,
        &validated.expected_node,
        &local,
        &validated.verifier,
        ConnectOptions::new("Phone"),
        &harw_node_transport::ClientOptions::default(),
    )
    .await?;
    let port = RemotePort::new(connection);
    assert!(port.list().await?.is_empty());
    serving.abort();
    Ok(())
}

/// Fixture profile that additionally advertises a (never reachable) onion route.
fn with_onion(profile: &ServerProfile) -> ServerProfile {
    let mut profile = profile.clone();
    profile.onion = Some(ONION_VECTOR.to_owned());
    profile
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn onion_only_preference_fails_on_tor_setup_and_never_dials_direct() -> TestResult {
    let fixture = HostFixture::start().await?;
    // The direct endpoint is a bare counting listener: any direct dial would show up here.
    let counter = TcpListener::bind("127.0.0.1:0").await?;
    let mut profile = with_onion(&fixture.profile);
    profile.endpoint = counter.local_addr()?.to_string();
    fixture.core.set_route_preference(RoutePreference::Onion);
    assert!(matches!(
        fixture.core.connect(profile),
        Err(MobileError::Connect { detail }) if detail.contains("tor:")
    ));
    assert_eq!(fixture.core.status().phase, ConnectionPhase::Failed);
    assert!(fixture.core.status().tor.is_none());
    assert!(
        tokio::time::timeout(Duration::from_millis(300), counter.accept())
            .await
            .is_err(),
        "the onion-only route must never dial the direct endpoint"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_preference_falls_back_to_direct_and_says_so() -> TestResult {
    let fixture = HostFixture::start().await?;
    let profile = with_onion(&fixture.profile);
    fixture
        .core
        .set_profile_route_preference(profile.clone(), RoutePreference::Auto)?;
    fixture.core.connect(profile)?;
    let status = fixture.core.status();
    assert_eq!(status.phase, ConnectionPhase::Connected);
    assert_eq!(status.route, Some(ConnectionRoute::Direct));
    assert_eq!(
        status.available_routes,
        vec![ConnectionRoute::Onion, ConnectionRoute::Direct]
    );
    assert!(status.tor.is_none(), "Tor storage was never configured");
    assert!(
        status.detail.is_some(),
        "the fallback to direct must leave a visible note"
    );
    assert!(fixture.core.list_sessions()?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_preference_never_touches_tor() -> TestResult {
    let fixture = HostFixture::start().await?;
    let profile = with_onion(&fixture.profile);
    fixture
        .core
        .set_profile_route_preference(profile.clone(), RoutePreference::Direct)?;
    fixture.core.connect(profile)?;
    let status = fixture.core.status();
    assert_eq!(status.phase, ConnectionPhase::Connected);
    assert_eq!(status.route, Some(ConnectionRoute::Direct));
    assert!(status.tor.is_none());
    Ok(())
}

use std::sync::{Mutex, PoisonError};

#[derive(Default)]
struct CountingListener {
    status: AtomicUsize,
    sessions: AtomicUsize,
    ids: Mutex<Vec<String>>,
}

impl CountingListener {
    fn counts(&self) -> (usize, usize, usize) {
        let ids = self
            .ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        (
            self.status.load(Ordering::SeqCst),
            self.sessions.load(Ordering::SeqCst),
            ids,
        )
    }

    fn heard(&self, id: &str) -> bool {
        self.ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|heard| heard == id)
    }
}

impl CoreListener for CountingListener {
    fn status_changed(&self) {
        self.status.fetch_add(1, Ordering::SeqCst);
    }

    fn sessions_changed(&self) {
        self.sessions.fetch_add(1, Ordering::SeqCst);
    }

    fn session_changed(&self, session_id: String) {
        self.ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(session_id);
    }
}

async fn until(cond: impl Fn() -> bool) -> TestResult {
    tokio::time::timeout(WAIT, async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| "condition not met".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listener_hears_status_and_session_changes() -> TestResult {
    let fixture = HostFixture::start().await?;
    let listener = Arc::new(CountingListener::default());
    fixture
        .core
        .set_listener(Arc::clone(&listener) as Arc<dyn CoreListener>);
    fixture.core.connect(fixture.profile.clone())?;
    let id = fixture.core.create_session(None)?.session_id;
    fixture.core.open_session(id.clone())?;
    wait_for(&fixture.core, &id, |view| view.online).await?;
    until(|| {
        let (status, sessions, _) = listener.counts();
        status > 0 && sessions > 0 && listener.heard(&id)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_listener_stops_notifications() -> TestResult {
    let fixture = HostFixture::start().await?;
    let listener = Arc::new(CountingListener::default());
    fixture
        .core
        .set_listener(Arc::clone(&listener) as Arc<dyn CoreListener>);
    fixture.core.connect(fixture.profile.clone())?;
    until(|| listener.counts().0 > 0).await?;
    fixture.core.clear_listener();
    let before = listener.counts();
    let id = fixture.core.create_session(None)?.session_id;
    fixture.core.open_session(id.clone())?;
    wait_for(&fixture.core, &id, |view| view.online).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(listener.counts(), before);
    Ok(())
}

#[cfg(not(feature = "local-host"))]
#[test]
fn connect_local_reports_unavailable_without_the_feature() -> TestResult {
    let core = MobileCore::new(
        generate_identity("Phone".into())?.private_key,
        "Phone".into(),
    )?;
    let dir = tempfile::tempdir()?;
    let result = core.connect_local(
        dir.path().to_string_lossy().into_owned(),
        crate::secrets::test_support::MemoryKeystore::new(),
    );
    assert!(matches!(
        result,
        Err(MobileError::Session { ref detail })
            if detail == "the on-device host is not available in this build"
    ));
    assert_eq!(core.status().phase, ConnectionPhase::Disconnected);
    assert_eq!(core.active_host(), None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_host_names_the_remote_server() -> TestResult {
    let fixture = HostFixture::start().await?;
    assert_eq!(fixture.core.active_host(), None);
    fixture.core.connect(fixture.profile.clone())?;
    let host = |reachable| HostRef {
        id: "remote".into(),
        kind: HostKind::Server,
        label: fixture.profile.label.clone(),
        reachable,
    };
    assert_eq!(fixture.core.active_host(), Some(host(true)));
    fixture.core.disconnect();
    assert_eq!(fixture.core.active_host(), Some(host(false)));
    Ok(())
}

pub(super) const CHAT_FILE_MARKER: &str = "UTF-8-Grüße aus dem Original • HARW-93c6ab";

async fn await_chat_file_view(
    core: &MobileCore,
    id: &str,
    stage: &str,
    ready: impl Fn(&SessionSnapshot) -> bool,
) -> TestResult<SessionSnapshot> {
    wait_for(core, id, ready).await.map_err(|err| {
        format!(
            "{stage}: {err}; snapshot = {:?}",
            core.snapshot(id.to_owned())
        )
        .into()
    })
}

/// Exercises the same public UniFFI methods for an authenticated remote host and for the phone host.
pub(super) async fn check_chat_files_roundtrip(
    core: &MobileCore,
    profile: Option<ServerProfile>,
    dir: &std::path::Path,
) -> TestResult {
    use aws_lc_rs::digest::{SHA256, digest};
    use harw_protocol::session_wire::SESSION_FILE_CHUNK_BYTES;

    assert!(core.supports_chat_files());
    let start = std::time::Instant::now();
    let at = |step: &'static str| {
        move |error: MobileError| format!("chat files {step} after {:?}: {error}", start.elapsed())
    };
    let id = core.create_session(None).map_err(at("create"))?.session_id;
    core.open_session(id.clone())?;
    let head = await_chat_file_view(core, &id, "attached", |view| view.can_submit)
        .await?
        .head
        .ok_or("session head")?;
    let scope = core.chat_file_scope(profile.clone(), id.clone())?;
    let bytes: Vec<u8> = (0..SESSION_FILE_CHUNK_BYTES + 701)
        .map(|n| (n % 251) as u8)
        .collect();
    let source = dir.join("source");
    let empty = dir.join("empty");
    let txt = dir.join("note");
    std::fs::write(&txt, CHAT_FILE_MARKER)?;
    std::fs::write(&source, &bytes)?;
    std::fs::write(&empty, [])?;
    let stage = |path: &std::path::Path, name: &str| {
        core.stage_chat_file(
            scope.clone(),
            path.to_string_lossy().into_owned(),
            name.into(),
            "application/octet-stream".into(),
        )
    };
    let attachment = stage(&source, "Original.bin").map_err(at("upload"))?;
    let empty_attachment = stage(&empty, "Leer.bin").map_err(at("empty upload"))?;
    let note = core
        .stage_chat_file(
            scope.clone(),
            txt.to_string_lossy().into_owned(),
            "Notiz.txt".into(),
            "text/plain".into(),
        )
        .map_err(at("text upload"))?;
    let other = core
        .create_session(None)
        .map_err(at("second create"))?
        .session_id;
    core.open_session(other.clone())?;
    let other_head = await_chat_file_view(core, &other, "second attached", |v| v.can_submit)
        .await?
        .head
        .ok_or("second head")?;
    let other_scope = core.chat_file_scope(profile.clone(), other)?;
    assert!(
        core.submit_chat_files(
            other_scope.clone(),
            String::new(),
            other_head,
            "cross-session".into(),
            vec![],
            vec![attachment.clone()],
            None
        )
        .is_err()
    );
    let receipt = core
        .submit_chat_files(
            scope.clone(),
            String::new(),
            head,
            "file-only".into(),
            vec![],
            vec![attachment, empty_attachment, note],
            None,
        )
        .map_err(at("file-only submit"))?;
    assert_eq!(receipt.outcome, SubmitOutcome::Accepted);
    let has_files = |view: &SessionSnapshot| {
        view.online
            && view.can_submit
            && view.running_turn_id.is_none()
            && view
                .transcript
                .iter()
                .any(|entry| entry.kind == TranscriptKind::Assistant)
            && view
                .transcript
                .iter()
                .any(|entry| entry.files.len() == 3 && !entry.id.starts_with("mobile-"))
    };
    await_chat_file_view(core, &id, "file-only roundtrip", has_files).await?;
    core.detach_session(id.clone()).map_err(at("detach"))?;
    core.open_session(id.clone())?;
    let history = await_chat_file_view(core, &id, "file-only reopen", has_files).await?;
    let row = history
        .transcript
        .iter()
        .find(|entry| entry.files.len() == 3)
        .ok_or("missing file row")?;
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let first = &row.files[0];
    assert_eq!(first.name, "Original.bin");
    assert_eq!(first.size_bytes, bytes.len() as u64);
    assert_eq!(first.sha256, hex::encode(digest(&SHA256, &bytes)));
    assert!(
        core.save_chat_file(scope, row.id.clone(), 0, first.clone(), path("stale"))
            .is_err()
    );
    let reopened = core.chat_file_scope(profile, id.clone())?;
    let mut oversized = first.clone();
    oversized.size_bytes = harw_protocol::session_wire::MAX_SESSION_FILE_BYTES + 1;
    let mut replaced = first.clone();
    replaced.file_id = row.files[2].file_id.clone();
    for (name, attempt, index, file) in [
        ("other-session", other_scope, 0, first.clone()),
        ("other-ordinal", reopened.clone(), 1, first.clone()),
        ("other-upload", reopened.clone(), 0, replaced),
        ("oversized", reopened.clone(), 0, oversized),
    ] {
        assert!(
            core.save_chat_file(attempt, row.id.clone(), index, file, path(name))
                .is_err()
        );
        assert!(!dir.join(name).exists());
    }
    let mut wrong = first.clone();
    wrong.sha256 = "0".repeat(64);
    assert!(
        core.save_chat_file(reopened.clone(), row.id.clone(), 0, wrong, path("wrong"))
            .is_err()
    );
    assert!(!dir.join("wrong").exists());
    core.save_chat_file(
        reopened.clone(),
        row.id.clone(),
        0,
        first.clone(),
        path("retrieved"),
    )
    .map_err(at("download"))?;
    assert_eq!(std::fs::read(dir.join("retrieved"))?, bytes);
    std::fs::write(dir.join("existing"), b"previous data")?;
    assert!(
        core.save_chat_file(
            reopened.clone(),
            row.id.clone(),
            0,
            first.clone(),
            path("existing")
        )
        .is_err()
    );
    assert_eq!(std::fs::read(dir.join("existing"))?, b"previous data");
    core.save_chat_file(
        reopened.clone(),
        row.id.clone(),
        1,
        row.files[1].clone(),
        path("retrieved-empty"),
    )
    .map_err(at("empty download"))?;
    assert_eq!(std::fs::metadata(dir.join("retrieved-empty"))?.len(), 0);
    core.save_chat_file(
        reopened.clone(),
        row.id.clone(),
        2,
        row.files[2].clone(),
        path("retrieved-note"),
    )
    .map_err(at("text download"))?;
    assert_eq!(
        std::fs::read_to_string(dir.join("retrieved-note"))?,
        CHAT_FILE_MARKER
    );
    assert_eq!(
        row.files[2].sha256,
        hex::encode(digest(&SHA256, CHAT_FILE_MARKER.as_bytes()))
    );

    let resumed = core
        .stage_chat_file(
            reopened.clone(),
            path("source"),
            first.name.clone(),
            first.mime.clone(),
        )
        .map_err(at("repeat upload"))?;
    if cfg!(not(feature = "local-host")) {
        // The test host only has a media store in builds that link `harw-media`.
        return Ok(());
    }
    let image = PromptImage {
        mime: "image/png".into(),
        data_b64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGP4DwABAQEAsTj2FAAAAABJRU5ErkJggg==".into(),
    };
    let mixed = core
        .submit_chat_files(
            reopened,
            "mixed".into(),
            history.head.ok_or("reopened head")?,
            "mixed-file".into(),
            vec![image],
            vec![resumed],
            None,
        )
        .map_err(at("mixed submit"))?;
    assert_eq!(mixed.outcome, SubmitOutcome::Accepted);
    await_chat_file_view(core, &id, "mixed", |view| {
        view.transcript.iter().any(|row| {
            row.files.len() == 1
                && row
                    .user_presentation
                    .as_ref()
                    .is_some_and(|it| it.text == "mixed" && it.image_count == 1)
        })
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_chat_files_roundtrip() -> TestResult {
    let fixture = HostFixture::start().await?;
    fixture.core.connect(fixture.profile.clone())?;
    check_chat_files_roundtrip(
        &fixture.core,
        Some(fixture.profile.clone()),
        fixture.dir.path(),
    )
    .await
}

/// Images of a message against a real host: inline, uploaded, cut off and refused.
#[cfg(feature = "local-host")]
mod prompt_images {
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Mutex, PoisonError};

    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use harw_types::ContentDigest;

    use super::*;

    type Hook = Box<dyn FnOnce() + Send>;

    /// Media store of the test driver.
    pub(super) struct Media {
        store: harw_media::MediaStore,
        /// While connecting this makes an older host: images, but no uploaded ones.
        hidden: AtomicBool,
        /// Runs once, when the host next asks for the store.
        on_use: Mutex<Option<Hook>>,
    }

    impl Media {
        pub(super) fn open(dir: &Path) -> TestResult<Self> {
            Ok(Self {
                store: harw_media::MediaStore::open(dir.join("media"))?,
                hidden: AtomicBool::new(false),
                on_use: Mutex::new(None),
            })
        }

        pub(super) fn store(&self) -> Option<&harw_media::MediaStore> {
            let hook = self.hook().take();
            if let Some(hook) = hook {
                hook();
            }
            (!self.hidden.load(Ordering::SeqCst)).then_some(&self.store)
        }

        fn hook(&self) -> std::sync::MutexGuard<'_, Option<Hook>> {
            self.on_use.lock().unwrap_or_else(PoisonError::into_inner)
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

    fn picture(bytes: &[u8]) -> PromptImage {
        PromptImage {
            mime: "image/png".into(),
            data_b64: STANDARD.encode(bytes),
        }
    }

    /// Different images of 180,000 bytes and what must arrive for them.
    fn pictures(count: u8) -> (Vec<PromptImage>, Vec<ContentDigest>) {
        (0..count)
            .map(|seed| {
                let bytes = png(seed, 179_943);
                assert_eq!(bytes.len(), 180_000);
                (picture(&bytes), ContentDigest::of(&bytes))
            })
            .unzip()
    }

    async fn open_chat(core: &MobileCore) -> TestResult<(String, SessionCursor)> {
        let id = core.create_session(None)?.session_id;
        core.open_session(id.clone())?;
        let head = wait_for(core, &id, |view| view.can_submit)
            .await?
            .head
            .ok_or("session head")?;
        Ok((id, head))
    }

    async fn answered(core: &MobileCore, id: &str) -> TestResult {
        wait_for(core, id, |view| {
            view.online
                && view.running_turn_id.is_none()
                && view
                    .transcript
                    .iter()
                    .any(|entry| entry.kind == TranscriptKind::Assistant)
        })
        .await?;
        Ok(())
    }

    /// The images of the first message, in the order the host stored them.
    fn arrived(driver: &Driver, id: &str) -> TestResult<Vec<ContentDigest>> {
        let records = driver
            .transcripts
            .read_from(&SessionId::try_from_str(id)?, 0, 10)?;
        let first = records.first().ok_or("missing prompt")?;
        let TurnItem::UserMessage(user) = serde_json::from_value(first.payload.clone())? else {
            return Err("wrong prompt type".into());
        };
        Ok(user
            .content
            .iter()
            .filter_map(|part| match part {
                ContentPart::Media { media, .. } => Some(*media.digest()),
                _ => None,
            })
            .collect())
    }

    /// Whether the host ever stored an upload.
    fn uploads_exist(fixture: &HostFixture) -> bool {
        fixture
            .dir
            .path()
            .join("host/hosted-sessions/session-files-v1")
            .exists()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn many_images_arrive_in_order_and_a_small_one_stays_inline() -> TestResult {
        let fixture = HostFixture::start().await?;
        let core = &fixture.core;
        core.connect(fixture.profile.clone())?;

        let (id, head) = open_chat(core).await?;
        let small = png(1, 64);
        let receipt = core.submit_with_images(
            id.clone(),
            "small".into(),
            head,
            "small".into(),
            vec![picture(&small)],
        )?;
        assert_eq!(receipt.outcome, SubmitOutcome::Accepted);
        answered(core, &id).await?;
        assert_eq!(arrived(&fixture.driver, &id)?, [ContentDigest::of(&small)]);
        assert!(!uploads_exist(&fixture));

        let (id, head) = open_chat(core).await?;
        let (images, expected) = pictures(12);
        let receipt =
            core.submit_with_images(id.clone(), "many".into(), head, "many".into(), images)?;
        assert_eq!(receipt.outcome, SubmitOutcome::Accepted);
        assert_eq!(core.prompt_image_progress("many".into()), None);
        answered(core, &id).await?;
        assert_eq!(arrived(&fixture.driver, &id)?, expected);
        assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 2);
        assert!(uploads_exist(&fixture));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cut_upload_is_a_plain_error_and_a_new_send_continues() -> TestResult {
        let fixture = HostFixture::start().await?;
        let core = &fixture.core;
        core.connect(fixture.profile.clone())?;
        let (id, head) = open_chat(core).await?;
        let (images, expected) = pictures(40);
        let sending = tokio::task::spawn_blocking({
            let (core, id, images) = (Arc::clone(core), id.clone(), images.clone());
            move || core.submit_with_images(id, "cut".into(), head, "cut-1".into(), images)
        });
        tokio::time::timeout(WAIT, async {
            while core
                .prompt_image_progress("cut-1".into())
                .is_none_or(|progress| progress.done < 2)
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await?;
        core.disconnect();
        let cut = sending.await?;
        assert!(matches!(cut, Err(MobileError::Disconnected)), "{cut:?}");
        assert_eq!(core.prompt_image_progress("cut-1".into()), None);
        assert_eq!(core.submission_entries(), 0);
        assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 0);

        core.reconnect()?;
        let head = wait_for(core, &id, |view| view.can_submit)
            .await?
            .head
            .ok_or("head after the reconnect")?;
        let receipt =
            core.submit_with_images(id.clone(), "cut".into(), head, "cut-2".into(), images)?;
        assert_eq!(receipt.outcome, SubmitOutcome::Accepted);
        answered(core, &id).await?;
        assert_eq!(arrived(&fixture.driver, &id)?, expected);
        assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lost_answer_stays_ambiguous_and_is_never_sent_again() -> TestResult {
        let fixture = HostFixture::start().await?;
        let core = &fixture.core;
        core.connect(fixture.profile.clone())?;
        let (id, head) = open_chat(core).await?;
        // The host has the message in hand when the connection ends.
        let phone = Arc::downgrade(core);
        *fixture.driver.media.hook() = Some(Box::new(move || {
            if let Some(phone) = phone.upgrade() {
                phone.disconnect();
            }
        }));
        let send = || {
            core.submit_with_images(
                id.clone(),
                "lost".into(),
                head,
                "lost".into(),
                vec![picture(&png(1, 64))],
            )
        };
        let lost = send();
        assert!(matches!(lost, Err(MobileError::Ambiguous { .. })), "{lost:?}");

        core.reconnect()?;
        wait_for(core, &id, |view| view.online).await?;
        let again = send();
        assert!(matches!(again, Err(MobileError::Ambiguous { .. })), "{again:?}");
        assert!(fixture.driver.calls.load(Ordering::SeqCst) <= 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_older_host_takes_four_images_and_five_are_refused_unsent() -> TestResult {
        let fixture = HostFixture::start().await?;
        let core = &fixture.core;
        let media = &fixture.driver.media;
        media.hidden.store(true, Ordering::SeqCst);
        core.connect(fixture.profile.clone())?;
        media.hidden.store(false, Ordering::SeqCst);
        assert!(core.supports_images());
        let (id, head) = open_chat(core).await?;

        let (five, _) = pictures(5);
        let refused = core.submit_with_images(id.clone(), "five".into(), head, "five".into(), five);
        let Err(MobileError::Denied { detail }) = refused else {
            return Err(format!("expected a refusal, got {refused:?}").into());
        };
        assert!(detail.contains("ungefähr 4 dieser Bilder"), "{detail}");
        assert!(detail.contains("Es wurde nichts gesendet"), "{detail}");
        assert_eq!(core.submission_entries(), 0);
        assert_eq!(core.list_sessions()?.len(), 1);
        assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 0);

        let (four, expected) = pictures(4);
        let receipt =
            core.submit_with_images(id.clone(), "four".into(), head, "four".into(), four)?;
        assert_eq!(receipt.outcome, SubmitOutcome::Accepted);
        answered(core, &id).await?;
        assert_eq!(arrived(&fixture.driver, &id)?, expected);
        assert!(!uploads_exist(&fixture));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_with_a_file_carries_many_images() -> TestResult {
        let fixture = HostFixture::start().await?;
        let core = &fixture.core;
        core.connect(fixture.profile.clone())?;
        let (id, head) = open_chat(core).await?;
        let scope = core.chat_file_scope(Some(fixture.profile.clone()), id.clone())?;
        let note = fixture.dir.path().join("note");
        std::fs::write(&note, CHAT_FILE_MARKER)?;
        let file = core.stage_chat_file(
            Arc::clone(&scope),
            note.to_string_lossy().into_owned(),
            "Notiz.txt".into(),
            "text/plain".into(),
        )?;
        let (images, expected) = pictures(12);
        let receipt = core.submit_chat_files(
            scope,
            "file and images".into(),
            head,
            "file-images".into(),
            images,
            vec![file],
            None,
        )?;
        assert_eq!(receipt.outcome, SubmitOutcome::Accepted);
        answered(core, &id).await?;
        assert_eq!(arrived(&fixture.driver, &id)?, expected);
        assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cloud_library_message_carries_many_images() -> TestResult {
        let fixture = HostFixture::start().await?;
        let core = &fixture.core;
        let dir = fixture.dir.path();
        let state = dir.join("host");
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700))?;
        let key = dir.join("library-key");
        std::fs::write(&key, [7; 32])?;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))?;
        fixture
            .host
            .install_cloud_library(&dir.join("profile"), &key)?;
        core.connect(fixture.profile.clone())?;
        let (id, head) = open_chat(core).await?;
        let scope = core.cloud_library_scope().ok_or("Cloud Library scope")?;
        let (images, expected) = pictures(12);
        let receipt = core.submit_cloud_library_images(
            scope,
            id.clone(),
            "library images".into(),
            head,
            "library".into(),
            images,
        )?;
        assert_eq!(receipt.outcome, SubmitOutcome::Accepted);
        answered(core, &id).await?;
        assert_eq!(arrived(&fixture.driver, &id)?, expected);
        assert_eq!(fixture.driver.calls.load(Ordering::SeqCst), 1);
        Ok(())
    }
}
