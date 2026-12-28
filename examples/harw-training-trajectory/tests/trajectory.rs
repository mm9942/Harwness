use harw_protocol::TurnEvent;
use harw_protocol::items::{ReasoningItem, ToolCallResult, ToolPlacement, TurnItem};
use harw_training_trajectory::*;
use harw_types::{ItemId, ThreadId, ToolCallId, TurnId};
use serde_json::json;
use std::cell::Cell;
fn scope() -> Scope {
    Scope {
        tenant: [1; 16],
        workspace: [2; 16],
        subject: [3; 16],
        session: [4; 16],
        dataset: [5; 16],
        consent_generation: 6,
        source_revision: 7,
        registry_digest: [8; 32],
        recipient_digest: [9; 32],
    }
}
struct Owner {
    allow: Cell<bool>,
    pin: Cell<Digest>,
}
impl Owner {
    fn new() -> Self {
        Self {
            allow: Cell::new(true),
            pin: Cell::new([0; 32]),
        }
    }
}
impl OwnerAuthority for Owner {
    fn authorize(&self, s: &Scope, _: Stage) -> Result<()> {
        if self.allow.get() && *s == scope() {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
    fn verify_source(&self, s: &Scope, _: &TurnId, _: &[TurnEvent]) -> Result<()> {
        self.authorize(s, Stage::Capture)
    }
    fn admitted_tool(&self, _: &Scope, name: &str) -> Result<ToolClass> {
        match name {
            "fs.search" => Ok(ToolClass::Search),
            "fs.read" => Ok(ToolClass::Read),
            _ => Err(Error::Denied),
        }
    }
    fn verify_review(&self, _: &Scope, pin: Digest, receipt: Digest) -> Result<()> {
        if self.pin.get() == pin && receipt == [44; 32] {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
}
fn turn() -> TurnId {
    TurnId::try_from_str("turn-fixture").unwrap()
}
fn call(v: &str) -> ToolCallId {
    ToolCallId::try_from_str(v).unwrap()
}
fn req(id: &str, name: &str) -> TurnEvent {
    TurnEvent::ToolCallRequested {
        turn_id: turn(),
        call_id: call(id),
        tool_name: name.into(),
        arguments: json!({"query":"PRIVATE_ARG"}),
    }
}
fn res(id: &str) -> TurnEvent {
    TurnEvent::ToolCallCompleted {
        turn_id: turn(),
        call_id: call(id),
        result: ToolCallResult::success(json!("PRIVATE_RESULT")),
        duration_ms: 9,
        placement: Some(ToolPlacement::Gateway {
            node: Some("PRIVATE_NODE".into()),
        }),
    }
}
fn start() -> TurnEvent {
    TurnEvent::TurnStarted {
        turn_id: turn(),
        thread_id: ThreadId::try_from_str("thread-private").unwrap(),
    }
}
fn end() -> TurnEvent {
    TurnEvent::TurnCompleted {
        turn_id: turn(),
        usage: None,
    }
}
fn events() -> Vec<TurnEvent> {
    vec![
        start(),
        req("call-a", "fs.search"),
        req("call-b", "fs.read"),
        TurnEvent::ReasoningDelta {
            turn_id: turn(),
            text: "PRIVATE_RAW_DELTA".into(),
        },
        TurnEvent::ItemAdded {
            turn_id: turn(),
            item: TurnItem::Reasoning(ReasoningItem {
                id: ItemId::try_from_str("private-reason").unwrap(),
                summary_text: vec!["PRIVATE_SUMMARY".into()],
                raw_content: vec!["PRIVATE_RAW".into()],
            }),
        },
        res("call-b"),
        res("call-a"),
        end(),
    ]
}
#[test]
fn exact_concurrent_pairing_and_raw_exclusion() {
    let o = Owner::new();
    let p = project(&o, &scope(), &turn(), &events()).unwrap();
    let value = serde_json::to_value(&p).unwrap();
    assert_eq!(value["events"][2]["ordinal"], 1);
    assert_eq!(value["events"][3]["ordinal"], 0);
    let text = serde_json::to_string(&p).unwrap();
    for s in [
        "PRIVATE",
        "thread-private",
        "call-a",
        "session",
        "registry_digest",
    ] {
        assert!(!text.contains(s));
    }
}
#[test]
fn rejects_missing_duplicate_unknown_and_cross_turn() {
    let o = Owner::new();
    for ev in [
        vec![start(), req("call-a", "fs.search"), end()],
        vec![start(), res("call-a"), end()],
        vec![
            start(),
            req("call-a", "fs.search"),
            req("call-a", "fs.read"),
            end(),
        ],
        vec![start(), req("call-a", "unknown.private"), end()],
    ] {
        assert!(project(&o, &scope(), &turn(), &ev).is_err());
    }
    let other = TurnId::try_from_str("other").unwrap();
    assert!(project(&o, &scope(), &other, &events()).is_err());
}
#[test]
fn aborted_calls_remain_explicit_not_success() {
    let o = Owner::new();
    let p = project(
        &o,
        &scope(),
        &turn(),
        &[
            start(),
            req("call-a", "fs.search"),
            TurnEvent::TurnAborted { turn_id: turn() },
        ],
    )
    .unwrap();
    let v = serde_json::to_value(p).unwrap();
    assert_eq!(v["incomplete_calls"], 1);
    assert_eq!(v["events"][1]["state"], "aborted");
}
#[test]
fn exact_review_payload_and_revocation() {
    let o = Owner::new();
    let p = project(&o, &scope(), &turn(), &events()).unwrap();
    let parts = [
        ReviewedPart::DecisionSummary {
            text: "Reviewed short public explanation".into(),
        },
        ReviewedPart::ApprovedToolArguments {
            ordinal: 0,
            value: json!({"query":"synthetic"}),
        },
        ReviewedPart::VerifiedEffect {
            ordinal: 0,
            status: EffectStatus::NoEffect,
        },
    ];
    let digest = review_pin(&o, &scope(), &p, &parts).unwrap();
    o.pin.set(digest);
    let result = export(&o, &scope(), &p, &parts, [44; 32]).unwrap();
    let text = String::from_utf8(result).unwrap();
    assert!(text.contains("Reviewed short public explanation"));
    assert!(!text.contains("PRIVATE"));
    assert!(export(&o, &scope(), &p, &[], [44; 32]).is_err());
    o.allow.set(false);
    assert!(export(&o, &scope(), &p, &parts, [44; 32]).is_err());
}
#[test]
fn cross_scope_and_orphan_review_denied() {
    let o = Owner::new();
    let p = project(&o, &scope(), &turn(), &events()).unwrap();
    let other = Scope {
        dataset: [11; 16],
        ..scope()
    };
    assert!(review_pin(&o, &other, &p, &[]).is_err());
    assert!(
        review_pin(
            &o,
            &scope(),
            &p,
            &[ReviewedPart::ApprovedToolResult {
                ordinal: 8,
                value: json!("bad")
            }]
        )
        .is_err()
    );
}

impl CaptureAuthority for Owner {
    fn verify_capture(&self, s: &Scope, _: &TurnId, _: &[Shape]) -> Result<()> {
        self.authorize(s, Stage::Capture)
    }
}

fn captured() -> Vec<Shape> {
    vec![
        Shape::Started { turn: turn() },
        Shape::UserMessage { turn: turn() },
        Shape::Requested {
            turn: turn(),
            call: call("a"),
            class: ToolClass::Read,
        },
        Shape::Requested {
            turn: turn(),
            call: call("b"),
            class: ToolClass::Search,
        },
        Shape::Completed {
            turn: turn(),
            call: call("b"),
            success: true,
            placement: Placement::Host,
        },
        Shape::Completed {
            turn: turn(),
            call: call("a"),
            success: false,
            placement: Placement::Unknown,
        },
        Shape::AssistantMessage { turn: turn() },
        Shape::Terminal {
            turn: turn(),
            state: Terminal::Completed,
        },
    ]
}

#[test]
fn captured_shapes_pair_without_raw_turn_events() {
    let owner = Owner::new();
    let p = project_capture(&owner, &scope(), &turn(), &captured()).unwrap();
    let v = serde_json::to_value(p).unwrap();
    assert_eq!(v["events"][3]["ordinal"], 1);
    assert_eq!(v["events"][4]["ordinal"], 0);
    assert_eq!(v["events"][4]["outcome"], "error");
    assert_eq!(v["incomplete_calls"], 0);
    assert!(!v.to_string().contains("verified_effect"));
    assert!(!v.to_string().contains("turn-fixture"));
}

#[test]
fn captured_shapes_reject_missing_duplicate_or_untrusted_evidence() {
    let owner = Owner::new();
    let mut missing = captured();
    missing.remove(4);
    assert!(project_capture(&owner, &scope(), &turn(), &missing).is_err());
    let mut duplicate = captured();
    duplicate.insert(4, duplicate[4].clone());
    assert!(project_capture(&owner, &scope(), &turn(), &duplicate).is_err());
    let mut no_user = captured();
    no_user.remove(1);
    assert!(project_capture(&owner, &scope(), &turn(), &no_user).is_err());
    let mut aborted = missing;
    *aborted.last_mut().unwrap() = Shape::Terminal {
        turn: turn(),
        state: Terminal::Aborted,
    };
    let p = project_capture(&owner, &scope(), &turn(), &aborted).unwrap();
    assert_eq!(serde_json::to_value(p).unwrap()["incomplete_calls"], 1);
    owner.allow.set(false);
    assert!(project_capture(&owner, &scope(), &turn(), &captured()).is_err());
}
