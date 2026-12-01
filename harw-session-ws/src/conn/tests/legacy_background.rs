use harw_protocol::TurnEvent;
use harw_protocol::items::{BackgroundResultItem, ErrorItem, TurnItem, UserMessageItem};
use harw_protocol::methods::METHOD_SESSION_HISTORY;
use harw_protocol::session_wire::{HistoryResult, SESSION_WIRE_MINOR, features};
use harw_types::{
    TurnId,
    background_result::{BackgroundResult, BackgroundSource},
};
use serde::Deserialize;

use super::*;

const PRIVATE_BODY: &str = "the immutable background fixture body";

#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "type", rename_all = "snake_case")]
enum LegacyItem {
    Error(ErrorItem),
    UserMessage(UserMessageItem),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "type", rename_all = "snake_case")]
enum LegacyTurn {
    ItemAdded { turn_id: TurnId, item: LegacyItem },
}

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    tag = "kind",
    content = "data",
    rename_all = "snake_case"
)]
enum LegacyFrame {
    Turn(LegacyTurn),
    Child {
        agent: SessionId,
        parent: Option<SessionId>,
        role: String,
        event: LegacyTurn,
    },
    Snapshot {
        turn_id: TurnId,
        assistant_text: String,
        reasoning_collapsed: bool,
        #[serde(default)]
        reasoning_text: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyEnvelope {
    session_id: SessionId,
    cursor: Cursor,
    frame: LegacyFrame,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyHistory {
    frames: Vec<LegacyEnvelope>,
}

fn result_frame(session: &SessionId, index: u64, child: bool) -> FrameEnvelope {
    let turn = TurnId::new();
    let recipient = if child {
        SessionId::new()
    } else {
        session.clone()
    };
    let result = BackgroundResult::capture(
        recipient.clone(),
        BackgroundSource::ChildCompletion {
            child: SessionId::new(),
            handoff: None,
        },
        PRIVATE_BODY.into(),
    )
    .unwrap();
    let event = TurnEvent::ItemAdded {
        turn_id: turn.clone(),
        item: TurnItem::BackgroundResult(BackgroundResultItem { turn, result }),
    };
    let frame = if child {
        SessionFrame::Child {
            agent: recipient,
            parent: Some(session.clone()),
            role: "worker".into(),
            event,
        }
    } else {
        SessionFrame::Turn(event)
    };
    FrameEnvelope {
        frame,
        ..super::frame(session, index)
    }
}

fn original(envelope: &FrameEnvelope) -> (&TurnId, &BackgroundResult) {
    match &envelope.frame {
        SessionFrame::Turn(TurnEvent::ItemAdded {
            turn_id,
            item: TurnItem::BackgroundResult(item),
        })
        | SessionFrame::Child {
            event:
                TurnEvent::ItemAdded {
                    turn_id,
                    item: TurnItem::BackgroundResult(item),
                },
            ..
        } => (turn_id, &item.result),
        _ => panic!("missing typed fixture result"),
    }
}

async fn frame_payload(
    client: &mut WebSocketStream<tokio::io::DuplexStream>,
) -> TestResult<serde_json::Value> {
    let message = tokio::time::timeout(Duration::from_secs(5), client.next())
        .await?
        .ok_or("stream ended")??;
    let Message::Text(payload) = message else {
        return Err("expected notification text".into());
    };
    let WireMessage::Notification(notice) = serde_json::from_str::<WireMessage>(payload.as_str())?
    else {
        return Err("expected a frame notification".into());
    };
    Ok(notice.params)
}

fn assert_legacy(legacy: LegacyEnvelope, source: &FrameEnvelope) {
    assert_eq!(legacy.cursor, source.cursor);
    assert_eq!(legacy.session_id, source.session_id);
    let (turn, result) = original(source);
    let event = match legacy.frame {
        LegacyFrame::Turn(event) => event,
        LegacyFrame::Child {
            agent,
            parent,
            role,
            event,
        } => {
            assert_eq!(&agent, result.recipient());
            assert_eq!(parent, Some(source.session_id.clone()));
            assert_eq!(role, "worker");
            event
        }
        LegacyFrame::Snapshot { .. } => panic!("expected an item"),
    };
    let LegacyTurn::ItemAdded { turn_id, item } = event;
    assert_eq!(&turn_id, turn);
    let LegacyItem::Error(marker) = item else {
        panic!("legacy row is a display marker");
    };
    assert_eq!(&marker.id, result.id());
    assert!(!marker.retryable);
    assert!(marker.message.starts_with("[background_notice_v1]"));
    assert!(!marker.message.contains(PRIVATE_BODY));
    assert!(
        !marker
            .message
            .contains(result.digest().to_string().as_str())
    );
}

#[tokio::test]
async fn old_strict_decoder_reads_snapshot_live_replay_and_can_submit_again() -> TestResult {
    let session = session("original-session")?;
    let replay = result_frame(&session, 2, false);
    let live_child = result_frame(&session, 3, true);
    assert!(
        serde_json::from_value::<LegacyEnvelope>(serde_json::to_value(&replay)?).is_err(),
        "the old nested schema really rejects the unprojected type",
    );
    let mut rig = harness_with_history(WsLimits::default(), 1, 4, vec![replay.clone()]).await;
    say_hello(&mut rig.client).await?;
    rig.client
        .send(request(
            "a",
            METHOD_SESSION_ATTACH,
            serde_json::json!({"session_id":session}),
        )?)
        .await?;
    let ack: AttachAck =
        serde_json::from_value(response(&mut rig.client).await?.result.ok_or("attach")?)?;
    assert_eq!(ack.session.session_id, session);

    let turn = TurnId::new();
    rig.senders[0]
        .send(FrameEnvelope {
            frame: SessionFrame::Snapshot {
                turn_id: turn.clone(),
                assistant_text: "working".into(),
                reasoning_collapsed: false,
                reasoning_text: None,
            },
            ..super::frame(&session, 1)
        })
        .await?;
    let snapshot: LegacyEnvelope = serde_json::from_value(frame_payload(&mut rig.client).await?)?;
    assert!(matches!(snapshot.frame, LegacyFrame::Snapshot {
        turn_id, assistant_text, reasoning_collapsed: false, reasoning_text: None
    } if turn_id == turn && assistant_text == "working"));
    rig.senders[0].send(replay.clone()).await?;
    rig.senders[0].send(live_child.clone()).await?;
    for expected in [&replay, &live_child] {
        assert_legacy(
            serde_json::from_value(frame_payload(&mut rig.client).await?)?,
            expected,
        );
    }
    rig.client
        .send(request(
            "read",
            METHOD_SESSION_HISTORY,
            serde_json::json!({
                "session_id": session, "before": live_child.cursor, "limit": 4
            }),
        )?)
        .await?;
    let old: LegacyHistory =
        serde_json::from_value(response(&mut rig.client).await?.result.ok_or("history")?)?;
    assert_eq!(old.frames.len(), 1);
    assert_legacy(old.frames.into_iter().next().unwrap(), &replay);

    let literal = "[Nachricht von Nutzer] ordinary follow-up";
    rig.client
        .send(request(
            "send",
            METHOD_TURN_SUBMIT,
            serde_json::json!({
                "session_id": session, "text": literal, "client_msg_id": "legacy-follow-up",
                "expect_head": live_child.cursor,
            }),
        )?)
        .await?;
    rig.release.notify_one();
    assert!(matches!(
        serde_json::from_value::<SubmitResult>(
            response(&mut rig.client).await?.result.ok_or("submit")?
        )?,
        SubmitResult::Accepted { position: 0 }
    ));
    let user = UserMessageItem {
        id: harw_types::ItemId::new(),
        files: Vec::new(),
        file_context: String::new(),
        content: vec![harw_protocol::items::ContentPart::Text {
            text: literal.into(),
        }],
    };
    rig.senders[0]
        .send(FrameEnvelope {
            frame: SessionFrame::Turn(TurnEvent::ItemAdded {
                turn_id: TurnId::new(),
                item: TurnItem::UserMessage(user),
            }),
            ..super::frame(&session, 4)
        })
        .await?;
    let user: LegacyEnvelope = serde_json::from_value(frame_payload(&mut rig.client).await?)?;
    assert!(
        matches!(user.frame, LegacyFrame::Turn(LegacyTurn::ItemAdded { item: LegacyItem::UserMessage(user), .. })
        if matches!(user.content.as_slice(), [harw_protocol::items::ContentPart::Text { text }] if text == literal))
    );
    Ok(())
}

#[tokio::test]
async fn negotiated_reader_gets_exact_original_record_live_and_in_history() -> TestResult {
    let session = session("modern-session")?;
    let typed = result_frame(&session, 2, false);
    let mut rig = harness_with_history(WsLimits::default(), 1, 4, vec![typed.clone()]).await;
    rig.client
        .send(request(
            "h",
            METHOD_SESSION_HELLO,
            serde_json::json!({
                "client_label": "modern fixture", "wire_minor": SESSION_WIRE_MINOR,
                "features": [features::BACKGROUND_RESULTS_V1],
            }),
        )?)
        .await?;
    let ack: HelloAck =
        serde_json::from_value(response(&mut rig.client).await?.result.ok_or("hello")?)?;
    assert!(
        ack.features
            .iter()
            .any(|f| f == features::BACKGROUND_RESULTS_V1)
    );
    rig.client
        .send(request(
            "a",
            METHOD_SESSION_ATTACH,
            serde_json::json!({"session_id":session}),
        )?)
        .await?;
    assert!(response(&mut rig.client).await?.error.is_none());
    rig.senders[0].send(typed.clone()).await?;
    let live: FrameEnvelope = serde_json::from_value(frame_payload(&mut rig.client).await?)?;
    assert_eq!(original(&live), original(&typed));
    assert_eq!(live.cursor, typed.cursor);
    rig.client
        .send(request(
            "read",
            METHOD_SESSION_HISTORY,
            serde_json::json!({
                "session_id": session, "before": typed.cursor, "limit": 1
            }),
        )?)
        .await?;
    let page: HistoryResult =
        serde_json::from_value(response(&mut rig.client).await?.result.ok_or("history")?)?;
    assert_eq!(page.frames.len(), 1);
    assert_eq!(original(&page.frames[0]), original(&typed));
    Ok(())
}
