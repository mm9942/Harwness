//! Resume interrupted chats with and without a saved request after changing the designated phone.

use super::*;
use harw_core::{StateStore as _, TranscriptStateStore};
use harw_protocol::{HostedState, ToolCallItem};
use harw_session_host::record::RecordStore;
use harw_session_store::TranscriptStore;
use harw_types::{ThreadRef, ToolCallId};

const EARLIER: &str = "earlier request";
const CONTINUE: &str = "ask me which report to write";

struct AskThenWrite;

impl ModelProvider for AskThenWrite {
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        let items = request.history.items();
        let start = items.iter().rposition(|item| {
            matches!(
                item,
                TurnItem::UserMessage(message) if message.content.iter().any(|part| matches!(
                    part, ContentPart::Text { text } if text == CONTINUE,
                )),
            )
        });
        let calls = start.map(|index| {
            items[index..]
                .iter()
                .filter(|item| matches!(item, TurnItem::ToolCall(_)))
                .count()
        });
        let (tool, arguments) = match calls {
            // The first host parks a normal tool request before any report turn.
            None => return RequestWrite.respond(request),
            Some(0) => (
                "ask_user",
                serde_json::json!({"questions": [{
                    "question": "Which report?",
                    "options": [{"label": "Daily"}, {"label": "Weekly"}]
                }]}),
            ),
            Some(1) => (
                "fs.write",
                serde_json::json!({"path": "weekly.txt", "content": "test"}),
            ),
            _ => return Box::pin(async { Ok(ModelResponse::text("done")) }),
        };
        Box::pin(async move {
            Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: ToolCallId::new(),
                    name: ToolName::new(tool),
                    arguments,
                }],
                stop: StopReason::ToolUse,
                ..Default::default()
            })
        })
    }
}

/// Keep the authenticated creator from the previous host. Seed only the
/// historical fixture, without issuing a modern request or removing a payload.
async fn legacy_chat(
    config: &RemoteServeConfig,
    session: &SessionId,
    root: &Path,
) -> TestResult<ApprovalRecord> {
    let records = RecordStore::new(&config.remote_dir().join("host"));
    let mut chat = records.load(session)?.ok_or("missing chat")?;
    let then = jiff::Timestamp::now().checked_sub(jiff::SignedDuration::from_hours(48))?;
    chat.state = HostedState::WaitingForApproval;
    chat.created_at = then;
    chat.updated_at = then;
    records.save(&chat)?;

    let legacy = ApprovalRecord {
        request: ItemId::new(),
        session: session.clone(),
        call_id: ToolCallId::new(),
        actor: config.actor(),
        issued_at: then,
        tenant: chat.tenant,
    };
    let transcript = TranscriptStateStore::new(TranscriptStore::new(root), |id| {
        ThreadRef::from_str(format!("session-host:{id}"))
    });
    transcript
        .save_turn(session, &text_item(true, EARLIER))
        .await?;
    let interrupted = TurnItem::ToolCall(ToolCallItem {
        id: ItemId::new(),
        call_id: legacy.call_id.clone(),
        tool_name: "fs.write".into(),
        arguments: serde_json::json!({"path": "earlier.txt", "content": "test"}),
    });
    transcript.save_turn(session, &interrupted).await?;
    ApprovalStore::new(root).issue(&legacy)?;
    Ok(legacy)
}

async fn read_recovery(
    frames: &mut dyn harw_protocol::FrameSource,
    previous_prompt: &str,
    expected_notices: usize,
) -> TestResult {
    let mut earlier = false;
    let mut notices = 0;
    for _ in 0..32 {
        let frame = frames.next().await?.ok_or("missing recovery frames")?;
        match frame.frame {
            SessionFrame::Turn(TurnEvent::ItemAdded {
                item: TurnItem::UserMessage(message),
                ..
            }) => {
                earlier |= message.content.iter().any(|part| {
                    matches!(
                        part, ContentPart::Text { text } if text == previous_prompt
                    )
                });
            }
            SessionFrame::Session(SessionEvent::SessionError {
                message, retryable, ..
            }) => {
                if message.starts_with("An earlier approval record has no request details.") {
                    assert!(!retryable);
                    notices += 1;
                } else {
                    assert!(message.starts_with("session was interrupted by a host restart"));
                }
            }
            SessionFrame::ApprovalRequested(_) => return Err("stale approval replayed".into()),
            SessionFrame::Presence { .. } => {
                assert!(earlier);
                assert_eq!(notices, expected_notices);
                return Ok(());
            }
            _ => {}
        }
    }
    Err("missing recovery boundary".into())
}

async fn submit_report(
    phone: &RemotePort,
    session: &SessionId,
    head: harw_protocol::Cursor,
) -> TestResult {
    let result = phone
        .submit(SubmitParams {
            session_id: session.clone(),
            text: CONTINUE.into(),
            expect_head: head,
            client_msg_id: "resume-report".into(),
            force: false,
            images: Vec::new(),
            files: Vec::new(),
            rewind_before: None,
        })
        .await?;
    assert!(
        matches!(result, SubmitResult::Accepted { .. }),
        "{result:?}"
    );
    Ok(())
}

fn report_reply(fresh: &ApprovalRecord, tool: &str) -> ApprovalRespondParams {
    let mut reply = reject(fresh);
    if tool == "ask_user" {
        reply.decision = ReviewDecision::Approved;
        reply.reason = Some(
            serde_json::json!({
                "answers": [{"question": "Which report?", "selected": ["Weekly"]}]
            })
            .to_string(),
        );
    }
    reply
}

async fn report_completed(frames: &mut dyn harw_protocol::FrameSource) -> TestResult {
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(frame) = frames.next().await? {
            match frame.frame {
                SessionFrame::Turn(TurnEvent::TurnCompleted { .. }) => return TestResult::Ok(()),
                SessionFrame::Turn(TurnEvent::TurnFailed { reason, .. })
                | SessionFrame::Session(SessionEvent::SessionError {
                    message: reason, ..
                }) => {
                    return Err(reason.into());
                }
                SessionFrame::ApprovalRequested(_) => return Err("unexpected new request".into()),
                _ => {}
            }
        }
        Err("chat closed before the new turn completed".into())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn old_unbound_row_survives_owner_resume_question_and_new_tool_request() -> TestResult {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    write_fixture_uia(dir)?;
    let gateway = node("gateway", 1)?;
    let owner = node("owner", 2)?;
    let old = node("old", 3)?;
    let mut peers = pinned(&owner.identity)?;
    peers.pin_identity(&old.identity)?;
    let peers = Arc::new(peers);
    let mut config = injected_config(dir);
    config.tier = PermissionTier::Operator;
    config.approval_device = Some(DeviceId::try_from_str("phone-1001")?);
    private_dir(&config.remote_dir())?;
    let registry = config.remote_dir().join("node-devices.conf");
    std::fs::write(
        &registry,
        "old|phone-1001|tenant-a|operator|active|old|approve\n\
         owner|phone-3990|tenant-a|owner|active|owner\n",
    )?;
    let first = start_remote_with_driver(
        &config,
        Arc::new(NoopDriver),
        gateway.local.clone(),
        peers.clone(),
        TcpListener::bind("127.0.0.1:0").await?,
    )
    .await?;
    let addr = first.addr().ok_or("missing first listener")?;
    let creator = dial(addr, &gateway, &owner).await?;
    let session = creator.create(CreateParams::default()).await?.session_id;
    drop(creator);
    first.shutdown().await;

    let root = transcript_root(&config, None)?;
    let legacy = legacy_chat(&config, &session, &root).await?;
    let store = ApprovalStore::new(&root);
    let path = store
        .root()
        .join(session.as_str())
        .join(format!("{}.pending.json", legacy.request));
    let before = std::fs::read(&path)?;
    config.approval_device = Some(DeviceId::try_from_str("phone-3990")?);
    std::fs::write(
        &registry,
        "old|phone-1001|tenant-a|operator|active|old\n\
         owner|phone-3990|tenant-a|owner|active|owner|approve\n",
    )?;
    let current = start_remote(
        &config,
        Arc::new(AskThenWrite),
        gateway.local.clone(),
        peers,
        TcpListener::bind("127.0.0.1:0").await?,
    )
    .await?;
    let addr = current.addr().ok_or("missing second listener")?;
    let phone = dial(addr, &gateway, &owner).await?;
    let (ack, mut frames) = phone
        .attach(AttachParams {
            session_id: session.clone(),
            from: None,
            profile: Default::default(),
            tail_items: 50,
        })
        .await?;
    assert_eq!(ack.session.state, HostedState::Interrupted);
    assert!(ack.granted.steer && ack.granted.approve);
    // Android resumes before consuming the attachment's replay controls.
    phone.resume(session.clone()).await?;
    tokio::time::timeout(
        Duration::from_secs(30),
        read_recovery(frames.as_mut(), EARLIER, 1),
    )
    .await??;
    assert!(matches!(
        phone.respond(reject(&legacy)).await,
        Err(PortError::Denied(_))
    ));

    submit_report(&phone, &session, ack.head).await?;
    let other = dial(addr, &gateway, &old).await?;
    for tool in ["ask_user", "fs.write"] {
        let id = next_approval(frames.as_mut()).await?;
        assert_ne!(id, legacy.request);
        let fresh = store.pending(&session, &id)?;
        assert_ne!(fresh.actor, legacy.actor);
        assert_eq!(fresh.actor, config.actor());
        let payload = store.payload(&session, &id)?.ok_or("missing request")?;
        let wire: harw_protocol::ApprovalRequest = serde_json::from_value(payload)?;
        assert!(matches!(
            wire.kind,
            harw_protocol::ApprovalKind::DynamicTool { tool_name, .. } if tool_name == tool
        ));
        assert!(matches!(
            other.respond(reject(&fresh)).await,
            Err(PortError::Denied(_))
        ));
        let reply = report_reply(&fresh, tool);
        assert_eq!(phone.respond(reply.clone()).await?, RespondResult::Resolved);
        let saved = store.resolution(&session, &id)?.ok_or("missing decision")?;
        assert_eq!(saved.actor, config.actor());
        assert_eq!(saved.decision, reply.decision);
        assert_eq!(saved.comment, reply.reason);
    }
    report_completed(frames.as_mut()).await?;

    assert_eq!(std::fs::read(path)?, before);
    assert!(store.payload(&session, &legacy.request)?.is_none());
    assert!(store.resolution(&session, &legacy.request)?.is_none());
    assert!(!dir.join("earlier.txt").exists() && !dir.join("weekly.txt").exists());
    drop((frames, phone, other));
    current.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn approval_device_handoff_retargets_only_new_requests_in_same_chat() -> TestResult {
    tokio::time::timeout(Duration::from_secs(60), Box::pin(approval_handoff())).await?
}

async fn check_replay(
    responder: &RemotePort,
    visit: AttachParams,
    store: &ApprovalStore,
    fresh: &ApprovalRecord,
    tool: &str,
) -> TestResult {
    let (ack, mut reopened) = responder.attach(visit).await?;
    assert!(ack.granted.approve);
    assert_eq!(ack.session.state, HostedState::WaitingForApproval);
    let mut replayed = None;
    loop {
        let frame = reopened.next().await?.ok_or("missing approval replay")?;
        match frame.frame {
            SessionFrame::ApprovalRequested(wire) => {
                assert!(replayed.replace(wire).is_none());
            }
            SessionFrame::Presence { .. } => break,
            SessionFrame::Session(SessionEvent::SessionError { message, .. }) => {
                return Err(message.into());
            }
            _ => {}
        }
    }
    let wire = replayed.ok_or("current request not replayed")?;
    assert_eq!(wire.id.as_str(), fresh.request.as_str());
    assert_eq!(
        Some(serde_json::to_value(&wire)?),
        store.payload(&fresh.session, &fresh.request)?
    );
    let harw_protocol::ApprovalKind::DynamicTool {
        tool_name,
        arguments,
        ..
    } = wire.kind
    else {
        return Err("wrong approval kind".into());
    };
    assert_eq!(tool_name, tool);
    if tool == "ask_user" {
        assert_eq!(arguments["questions"][0]["question"], "Which report?");
        assert_eq!(arguments["questions"][0]["options"][1]["label"], "Weekly");
    } else {
        assert_eq!(arguments["path"], "weekly.txt");
    }
    Ok(())
}

async fn approval_handoff() -> TestResult {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    write_fixture_uia(dir)?;
    let gateway = node("gateway", 1)?;
    let creator = node("creator", 2)?;
    let a = node("node-a", 3)?;
    let b = node("node-b", 4)?;
    let mut peers = pinned(&creator.identity)?;
    peers.pin_identity(&a.identity)?;
    peers.pin_identity(&b.identity)?;
    let peers = Arc::new(peers);
    let mut config = injected_config(dir);
    config.tier = PermissionTier::Operator;
    private_dir(&config.remote_dir())?;
    // Only the designated device changes on restart. The creator cannot
    // approve, while both opted-in phones remain authorized responders.
    std::fs::write(
        config.remote_dir().join("node-devices.conf"),
        "creator|submitter|tenant-a|operator|active|creator\n\
         node-a|phone-1001|tenant-a|operator|active|A|approve\n\
         node-b|phone-3990|tenant-a|operator|active|B|approve\n",
    )?;
    let start = async |config: &RemoteServeConfig| -> TestResult<RemoteIngress> {
        Ok(start_remote(
            config,
            Arc::new(AskThenWrite),
            gateway.local.clone(),
            peers.clone(),
            TcpListener::bind("127.0.0.1:0").await?,
        )
        .await?)
    };
    config.approval_device = Some(DeviceId::try_from_str("phone-1001")?);
    let first = start(&config).await?;
    let addr = first.addr().ok_or("missing first listener")?;
    let requester = dial(addr, &gateway, &creator).await?;
    let store = ApprovalStore::new(&transcript_root(&config, None)?);
    let parked = park_request(&requester, &store).await?;
    assert_eq!(parked.actor, config.actor());
    let session = &parked.session;
    let base = store
        .root()
        .join(session.as_str())
        .join(parked.request.as_str());
    let parked_bytes = || -> TestResult<(Vec<u8>, Vec<u8>)> {
        Ok((
            std::fs::read(base.with_extension("pending.json"))?,
            std::fs::read(base.with_extension("payload.json"))?,
        ))
    };
    let before = parked_bytes()?;
    drop(requester);
    first.shutdown().await;

    config.approval_device = Some(DeviceId::try_from_str("phone-3990")?);
    let second = start(&config).await?;
    let addr = second.addr().ok_or("missing second listener")?;
    let requester = dial(addr, &gateway, &creator).await?;
    let a = dial(addr, &gateway, &a).await?;
    let b = dial(addr, &gateway, &b).await?;
    let visit = || AttachParams {
        session_id: session.clone(),
        from: None,
        profile: Default::default(),
        tail_items: 50,
    };
    let (ack, mut frames) = requester.attach(visit()).await?;
    assert_eq!(ack.session.state, HostedState::Interrupted);
    assert!(ack.granted.steer && !ack.granted.approve);
    requester.resume(session.clone()).await?;
    read_recovery(frames.as_mut(), PROMPT, 0).await?;
    for responder in [&a, &b] {
        assert_eq!(
            responder.respond(reject(&parked)).await?,
            RespondResult::Expired
        );
    }
    assert_eq!(parked_bytes()?, before);
    assert!(store.resolution(session, &parked.request)?.is_none());

    submit_report(&requester, session, ack.head).await?;
    for (tool, responder, actor) in [
        ("ask_user", &a, parked.actor.clone()),
        ("fs.write", &b, config.actor()),
    ] {
        let id = next_approval(frames.as_mut()).await?;
        assert_ne!(id, parked.request);
        let fresh = store.pending(session, &id)?;
        assert_eq!(fresh.actor, config.actor());
        assert_ne!(fresh.actor, parked.actor);
        assert!(matches!(
            requester.respond(reject(&fresh)).await,
            Err(PortError::Denied(_))
        ));
        assert!(store.resolution(session, &id)?.is_none());

        // Reopening must deliver only the current, complete request, even
        // while the creator's original stream remains attached.
        check_replay(responder, visit(), &store, &fresh, tool).await?;
        assert_eq!(
            responder.respond(reject(&parked)).await?,
            RespondResult::Expired
        );
        assert!(store.resolution(session, &id)?.is_none());
        let reply = report_reply(&fresh, tool);
        assert_eq!(
            responder.respond(reply.clone()).await?,
            RespondResult::Resolved
        );
        let saved = store.resolution(session, &id)?.ok_or("missing decision")?;
        assert_eq!(saved.actor, actor);
        assert_eq!(saved.decision, reply.decision);
        assert_eq!(saved.comment, reply.reason);
        assert_eq!(store.pending(session, &id)?, fresh);
    }
    report_completed(frames.as_mut()).await?;
    assert_eq!(parked_bytes()?, before);
    assert!(store.resolution(session, &parked.request)?.is_none());
    assert!(!dir.join("route-check.txt").exists() && !dir.join("weekly.txt").exists());
    drop((frames, requester, a, b));
    second.shutdown().await;
    Ok(())
}
