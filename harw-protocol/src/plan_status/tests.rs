use super::*;
use crate::{ClientCaps, channel::ClientChannel, methods::METHOD_PLAN_STATUS};
use serde_json::json;

fn bind() -> PlanStatusRequest {
    PlanStatusRequest {
        session_id: SessionId::from_str("root"),
        head: Cursor {
            generation: 1,
            durable: 2,
            live: 3,
        },
        expected_binding: None,
    }
}

fn receipt() -> Result<PlanStatusReply, jiff::Error> {
    Ok(PlanStatusReply {
        session_id: bind().session_id,
        head: bind().head,
        binding: "a".repeat(64),
        checked_at: Timestamp::UNIX_EPOCH,
        expires_at: Timestamp::from_second(60)?,
        goal: None,
        plan: None,
        kanban: None,
    })
}

#[test]
fn version_cap_and_feature_are_all_required_on_the_session_route() {
    let mut ack = HelloAck {
        wire_minor: PLAN_STATUS_WIRE_MINOR,
        host_epoch: 7,
        features: vec![PLAN_STATUS_V1.into()],
        granted: ClientCaps::OBSERVE,
    };
    assert!(negotiated(&ack));
    ack.host_epoch = 0;
    assert!(!negotiated(&ack));
    ack.host_epoch = 7;
    ack.wire_minor = crate::session_wire::SESSION_WIRE_MINOR + 1;
    assert!(!negotiated(&ack));
    ack.wire_minor = PLAN_STATUS_WIRE_MINOR;
    ack.granted = ClientCaps::NONE;
    assert!(!negotiated(&ack));
    ack.granted = ClientCaps::OBSERVE;
    ack.wire_minor -= 1;
    assert!(!negotiated(&ack));
    ack.wire_minor += 1;
    ack.features.clear();
    assert!(!negotiated(&ack));
    assert!(ClientChannel::Session.session_method_allowed(METHOD_PLAN_STATUS));
    for channel in [
        ClientChannel::SessionQuery,
        ClientChannel::Dod,
        ClientChannel::Assistant,
        ClientChannel::Files,
    ] {
        assert!(!channel.session_method_allowed(METHOD_PLAN_STATUS));
    }
}

#[test]
fn request_cannot_choose_another_owner_or_store() -> Result<(), serde_json::Error> {
    for selector in [
        "workspace",
        "plan_id",
        "board",
        "tenant",
        "owner",
        "device",
        "command",
        "actor",
    ] {
        let mut raw = serde_json::to_value(bind())?;
        raw[selector] = json!("foreign");
        assert!(serde_json::from_value::<PlanStatusRequest>(raw).is_err());
    }
    let mut query = bind();
    for bad in ["../other", "x/y", " owner", "private\n", ".hidden"] {
        assert!(
            PlanStatusRequest {
                session_id: SessionId::from_str(bad),
                ..query.clone()
            }
            .validate()
            .is_err()
        );
    }
    for invalid in ["A".repeat(64), "0".repeat(63), "".to_owned()] {
        query.expected_binding = Some(invalid);
        assert!(query.validate().is_err());
    }
    Ok(())
}

#[test]
fn bind_is_empty_and_selection_head_session_and_time_are_exact() -> Result<(), jiff::Error> {
    let first = bind();
    let mut reply = receipt()?;
    let now = Timestamp::UNIX_EPOCH;
    assert!(reply.validate_at(&first, now).is_ok());
    assert!(
        reply
            .validate_at(&first, Timestamp::from_second(-1)?)
            .is_err()
    );
    assert!(reply.validate_at(&first, reply.expires_at).is_err());
    reply.expires_at = Timestamp::from_second(61)?;
    assert!(reply.validate_at(&first, now).is_err());
    reply.expires_at = Timestamp::from_second(60)?;
    let inspect = PlanStatusRequest {
        expected_binding: Some(reply.binding.clone()),
        ..first.clone()
    };
    assert!(reply.validate_at(&inspect, now).is_err());
    reply.goal = Some(GoalStatusV1 {
        id: "c".repeat(16),
        revision: 3,
        status: GoalPhaseV1::Active,
    });
    assert!(reply.validate_at(&first, now).is_err());
    assert!(reply.validate_at(&inspect, now).is_ok());
    let mut changed = inspect.clone();
    changed.head.live += 1;
    assert!(reply.validate_at(&changed, now).is_err());
    changed = inspect.clone();
    changed.session_id = SessionId::from_str("foreign");
    assert!(reply.validate_at(&changed, now).is_err());
    reply.binding = "b".repeat(64);
    assert!(reply.validate_at(&inspect, now).is_err());
    Ok(())
}

#[test]
fn independent_counts_do_not_fabricate_job_visibility_or_overflow() -> Result<(), jiff::Error> {
    let mut reply = receipt()?;
    let inspect = PlanStatusRequest {
        expected_binding: Some(reply.binding.clone()),
        ..bind()
    };
    let valid =
        |reply: &PlanStatusReply| reply.validate_at(&inspect, Timestamp::UNIX_EPOCH).is_ok();
    reply.kanban = Some(KanbanStatusV1 {
        id: "b".repeat(16),
        revision: "c".repeat(64),
        total: 2,
        completed: None,
        blocked: None,
    });
    assert!(valid(&reply));
    if let Some(board) = &mut reply.kanban {
        board.completed = Some(0);
    }
    assert!(!valid(&reply));
    if let Some(board) = &mut reply.kanban {
        board.blocked = Some(2);
    }
    assert!(valid(&reply));
    reply.plan = Some(PlanStatusV1 {
        id: "d".repeat(16),
        revision: 3,
        total: u32::MAX,
        completed: u32::MAX,
        blocked: 1,
    });
    assert!(!valid(&reply));
    Ok(())
}
