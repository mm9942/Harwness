//! Exercise the regular hosted approval path across a static gateway restart.

mod legacy_resume;

use super::*;
use harw_core::{ModelFuture, ModelRequest, ModelResponse, model::StopReason};
use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachParams, CreateParams, RespondResult, SubmitParams, SubmitResult,
};
use harw_protocol::{ContentPart, PortError, SessionEvent, SessionFrame, TurnEvent, TurnItem};
use harw_session_store::{ApprovalRecord, ApprovalStore};
use harw_tools::{ToolCall, ToolName};
use harw_types::{ApprovalId, ItemId, ReviewDecision};

pub(super) const PROMPT: &str = "request a test write";

pub(super) struct RequestWrite;

impl ModelProvider for RequestWrite {
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        let history = request.history.items();
        let asked = history.iter().any(|item| {
            matches!(
                item,
                TurnItem::UserMessage(message) if message.content.iter().any(|part| matches!(
                    part, ContentPart::Text { text } if text == PROMPT,
                )),
            )
        });
        let started = history
            .iter()
            .any(|item| matches!(item, TurnItem::ToolCall(_)));
        let response = if asked && !started {
            ModelResponse {
                tool_calls: vec![ToolCall {
                    id: Default::default(),
                    name: ToolName::new("fs.write"),
                    arguments: serde_json::json!({"path": "route-check.txt", "content": "test"}),
                }],
                stop: StopReason::ToolUse,
                ..Default::default()
            }
        } else {
            ModelResponse::text("done")
        };
        Box::pin(async move { Ok(response) })
    }
}

pub(super) fn reject(record: &ApprovalRecord) -> ApprovalRespondParams {
    ApprovalRespondParams {
        request_id: ApprovalId::from_str(record.request.as_str()),
        decision: ReviewDecision::Rejected,
        reason: None,
    }
}

async fn next_approval(frames: &mut dyn harw_protocol::FrameSource) -> TestResult<ItemId> {
    let request = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let frame = frames.next().await?.ok_or("approval stream ended")?;
            match frame.frame {
                SessionFrame::ApprovalRequested(request) => return TestResult::<_>::Ok(request),
                SessionFrame::Session(SessionEvent::SessionError { message, .. })
                | SessionFrame::Session(SessionEvent::SessionFailed {
                    reason: message, ..
                })
                | SessionFrame::Turn(TurnEvent::TurnFailed {
                    reason: message, ..
                }) => {
                    return Err(message.into());
                }
                SessionFrame::Turn(TurnEvent::TurnCompleted { .. }) => {
                    return Err("turn completed without requesting approval".into());
                }
                _ => {}
            }
        }
    })
    .await??;
    Ok(ItemId::try_from_str(request.id.as_str())?)
}

async fn park_request(port: &RemotePort, store: &ApprovalStore) -> TestResult<ApprovalRecord> {
    let session = port.create(CreateParams::default()).await?.session_id;
    park_in_session(port, store, session).await
}

pub(super) async fn park_in_session(
    port: &RemotePort,
    store: &ApprovalStore,
    session: SessionId,
) -> TestResult<ApprovalRecord> {
    let (ack, mut frames) = port
        .attach(AttachParams {
            session_id: session.clone(),
            from: None,
            profile: Default::default(),
            tail_items: 50,
        })
        .await?;
    assert!(ack.granted.steer && !ack.granted.approve);
    let result = port
        .submit(SubmitParams {
            session_id: session.clone(),
            text: PROMPT.into(),
            expect_head: ack.head,
            client_msg_id: "approval-route".into(),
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
    let id = next_approval(frames.as_mut()).await?;
    assert!(store.is_hosted_turn(&session, &id)?);
    let record = store.pending(&session, &id)?;
    assert!(matches!(
        port.respond(reject(&record)).await,
        Err(PortError::Denied(_))
    ));
    assert!(store.resolution(&session, &id)?.is_none());
    Ok(record)
}

#[tokio::test]
async fn restart_routes_new_approvals_to_3990_without_rebinding_parked_requests() -> TestResult {
    #[derive(serde::Deserialize)]
    struct Fixture {
        session_listener: harw_config::SessionListenerSection,
    }

    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    write_fixture_uia(dir)?;
    let gateway = node("gateway-route", 1)?;
    let old = node("node-old", 2)?;
    let new = node("node-new", 3)?;
    let pins = format!(
        "{}|{}\n{}|{}\n",
        old.id,
        data_encoding::HEXLOWER.encode(&old.identity.public_key),
        new.id,
        data_encoding::HEXLOWER.encode(&new.identity.public_key),
    );
    let remote = RemoteServeConfig::new(dir, dir, dir).remote_dir();
    private_dir(&remote)?;
    let pins_file = remote.join(crate::session_listener::PEERS_FILE);
    std::fs::write(&pins_file, pins)?;
    let mut previous: Option<ApprovalRecord> = None;

    // Always submit from the other phone so that falling back to the
    // creator's actor would break both checks.
    for (device, approver, creator, old_opt, new_opt) in [
        ("phone-1001", &old, &new, "|approve", ""),
        ("phone-3990", &new, &old, "", "|approve"),
    ] {
        let fixture: Fixture = toml::from_str(&format!(
            "[session_listener]\nenabled = true\nnode_id = 'gateway-route'\n\
             tier = 'operator'\napproval_device = '{device}'\n"
        ))?;
        let mut config = RemoteServeConfig::new(dir, dir, dir);
        crate::session_listener::plan(&fixture.session_listener)?.apply_device_policy(&mut config);
        let pins = read_peer_pins(&pins_file)?;
        config.peer_pins_digest = Some(*blake3::hash(pins.as_bytes()).as_bytes());
        let (peers, skipped) = crate::session_listener::parse_peers(&pins);
        assert_eq!(skipped, 0);
        std::fs::write(
            config.remote_dir().join("node-devices.conf"),
            format!(
                "node-old|phone-1001|tenant-a|operator|active|old{old_opt}\n\
                 node-new|phone-3990|tenant-a|operator|active|new{new_opt}\n"
            ),
        )?;
        let ingress = start_remote(
            &config,
            Arc::new(RequestWrite),
            gateway.local.clone(),
            Arc::new(peers),
            TcpListener::bind("127.0.0.1:0").await?,
        )
        .await?;
        let addr = ingress.addr().ok_or("test listener unavailable")?;
        let store = ApprovalStore::new(&transcript_root(&config, None)?);
        let requester = dial(addr, &gateway, creator).await?;
        let current = park_request(&requester, &store).await?;
        assert_eq!(
            current.actor,
            ApprovalActor::Operator {
                id: format!("device:{device}")
            }
        );

        let responder = dial(addr, &gateway, approver).await?;
        let (ack, mut frames) = responder
            .attach(AttachParams {
                session_id: current.session.clone(),
                from: None,
                profile: Default::default(),
                tail_items: 50,
            })
            .await?;
        assert!(ack.granted.approve);
        assert_eq!(next_approval(frames.as_mut()).await?, current.request);
        if let Some(first) = &previous {
            assert_ne!(first.request, current.request);
            assert_eq!(
                responder.respond(reject(first)).await?,
                RespondResult::Expired
            );
            assert_eq!(store.pending(&first.session, &first.request)?, *first);
            assert!(store.resolution(&first.session, &first.request)?.is_none());
            assert_eq!(
                responder.respond(reject(&current)).await?,
                RespondResult::Resolved
            );
            let resolution = store
                .resolution(&current.session, &current.request)?
                .ok_or("rejection missing")?;
            assert_eq!(resolution.actor, current.actor);
            assert_eq!(resolution.decision, ReviewDecision::Rejected);
        }
        previous = Some(current);
        drop((frames, responder, requester));
        ingress.shutdown().await;
    }
    assert!(!dir.join("route-check.txt").exists());
    Ok(())
}
