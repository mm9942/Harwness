use super::*;
use crate::{ProtocolVersion, RequestEnvelope, WireMessage, methods::METHOD_DOD_WAKE};
use serde_json::json;

fn register(revision: u64, token: String) -> WakeRequest {
    WakeRequest::Register {
        expected_authority: "a".repeat(64),
        expected_revision: revision,
        token,
    }
}

#[test]
fn token_grammar_is_bounded_and_never_part_of_a_diagnostic() -> Result<(), serde_json::Error> {
    for token in ["Z9._:-a0".repeat(4), "a".repeat(4096)] {
        let query = register(0, token.clone());
        assert!(query.validate().is_ok());
        let params = serde_json::to_value(&query)?;
        assert!(serde_json::from_value::<WakeRequest>(params.clone())? == query);
        let wire = WireMessage::Request(RequestEnvelope {
            id: "c1".into(),
            jsonrpc: "2.0".into(),
            method: METHOD_DOD_WAKE.into(),
            params,
            protocol: ProtocolVersion::default(),
        });
        assert!(!format!("{wire:?}").contains(&token));
    }
    let marker = "sensitive".repeat(5);
    for token in [
        "x".repeat(31),
        "a".repeat(4097),
        format!("{marker}/"),
        format!("{marker}\n"),
        format!("{marker}ä"),
        format!("{marker}="),
        format!("{marker} "),
    ] {
        let Err(error) = register(0, token).validate() else {
            panic!("accepted a malformed token")
        };
        assert!(!error.to_string().contains(&marker));
    }
    Ok(())
}

#[test]
fn no_caller_scope_or_token_on_inspection_withdrawal_or_replies() -> Result<(), serde_json::Error> {
    assert!(matches!(
        serde_json::from_value(json!({"kind":"inspect"}))?,
        WakeRequest::Inspect
    ));
    for bad in [
        json!({"kind":"inspect","token":"x"}),
        json!({"kind":"inspect","expected_revision":0}),
        json!({"kind":"inspect","device":"other"}),
        json!({"kind":"withdraw","expected_authority":"a".repeat(64),"expected_revision":4,"token":"x"}),
        json!({"kind":"withdraw","expected_revision":4}),
        json!({"kind":"register","token":"x"}),
        json!({"kind":"register","token":"x","expected_authority":"a".repeat(64),"expected_revision":1,"tenant":"other"}),
        json!({"kind":"withdraw","expected_authority":"a".repeat(64),"expected_revision":-1}),
        json!({"kind":"list"}),
    ] {
        assert!(serde_json::from_value::<WakeRequest>(bad).is_err());
    }
    let initial = WakeReply {
        authority: "a".repeat(64),
        revision: 0,
        expires_unix: None,
    };
    assert!(register(0, "x".repeat(32)).matches_inspection(&initial));
    assert!(!register(1, "x".repeat(32)).matches_inspection(&initial));
    assert!(!register(0, "x".repeat(31)).matches_inspection(&initial));
    assert!(!WakeRequest::Inspect.matches_inspection(&initial));
    assert_eq!(
        serde_json::to_value(initial)?,
        json!({"authority":"a".repeat(64),"revision":0,"expires_unix":null})
    );
    for bad in [
        json!({"authority":"a".repeat(64),"revision":0}),
        json!({"revision":0,"expires_unix":null}),
        json!({"authority":"a".repeat(64),"revision":0,"expires_unix":null,"token":"x"}),
        json!({"authority":"a".repeat(64),"revision":0,"expires_unix":null,"device":"other"}),
    ] {
        assert!(serde_json::from_value::<WakeReply>(bad).is_err());
    }
    for expires in [json!(null), json!(9)] {
        let wire = json!({"authority":"a".repeat(64),"revision":1,"expires_unix":expires});
        let reply = serde_json::from_value::<WakeReply>(wire.clone())?;
        assert_eq!(serde_json::to_value(reply)?, wire);
    }
    Ok(())
}

#[test]
fn only_the_exact_successor_can_acknowledge_a_write() {
    let now = 1_800_000_000;
    let register_request = register(2, "a".repeat(32));
    let withdraw = WakeRequest::Withdraw {
        expected_authority: "a".repeat(64),
        expected_revision: 2,
    };
    for revision in [0, 1, 2, 3, 4, u64::MAX] {
        let inactive = WakeReply {
            authority: "a".repeat(64),
            revision,
            expires_unix: None,
        };
        let active = WakeReply {
            authority: "a".repeat(64),
            revision,
            expires_unix: Some(now + MAX_WAKE_TTL_SECS),
        };
        assert!(inactive.validate_at(&WakeRequest::Inspect, now).is_ok());
        assert_eq!(
            active.validate_at(&WakeRequest::Inspect, now).is_ok(),
            revision != 0
        );
        assert_eq!(
            active.validate_at(&register_request, now).is_ok(),
            revision == 3
        );
        assert_eq!(inactive.validate_at(&withdraw, now).is_ok(), revision == 3);
        assert!(inactive.validate_at(&register_request, now).is_err());
        assert!(active.validate_at(&withdraw, now).is_err());
    }
    for expiry in [-1, 0, now, now - 1, now + MAX_WAKE_TTL_SECS + 1, i64::MAX] {
        let invalid = WakeReply {
            authority: "a".repeat(64),
            revision: 3,
            expires_unix: Some(expiry),
        };
        assert!(invalid.validate_at(&register_request, now).is_err());
        assert!(invalid.validate_at(&WakeRequest::Inspect, now).is_err());
    }
    assert!(register(u64::MAX, "a".repeat(32)).validate().is_err());
    assert!(
        WakeRequest::Withdraw {
            expected_authority: "a".repeat(64),
            expected_revision: u64::MAX
        }
        .validate()
        .is_err()
    );
}

#[test]
fn matching_revision_does_not_transfer_consent_to_a_different_authority() {
    let mut reply = WakeReply {
        authority: "b".repeat(64),
        revision: 1,
        expires_unix: Some(200),
    };
    assert!(
        reply
            .validate_at(&register(0, "x".repeat(32)), 100)
            .is_err()
    );
    reply.expires_unix = None;
    let withdraw = WakeRequest::Withdraw {
        expected_authority: "a".repeat(64),
        expected_revision: 0,
    };
    assert!(reply.validate_at(&withdraw, 100).is_err());
    assert!(!register(1, "x".repeat(32)).matches_inspection(&reply));
    for malformed in [
        "g".repeat(64),
        "A".repeat(64),
        "a".repeat(63),
        "a".repeat(65),
    ] {
        reply.authority.clone_from(&malformed);
        assert!(reply.validate_for(&WakeRequest::Inspect).is_err());
        assert!(
            WakeRequest::Withdraw {
                expected_authority: malformed,
                expected_revision: 0
            }
            .validate()
            .is_err()
        );
    }
}

#[test]
fn mutation_preserves_the_original_opt_in_expiry_without_retaining_a_token() {
    let now = jiff::Timestamp::now().as_second();
    let empty = WakeReply {
        authority: "a".repeat(64),
        revision: 0,
        expires_unix: None,
    };
    let active = WakeReply {
        authority: empty.authority.clone(),
        revision: 1,
        expires_unix: Some(now + 600),
    };
    assert!(active.validate_change_after(&empty, true).is_ok());
    assert!(active.validate_change_after(&empty, false).is_err());
    let mut next = WakeReply {
        revision: 2,
        ..active.clone()
    };
    assert!(next.validate_change_after(&active, true).is_ok());
    for changed in [now + 599, now + 601, now + 3600] {
        next.expires_unix = Some(changed);
        assert!(next.validate_change_after(&active, true).is_err());
    }
    next.expires_unix = None;
    assert!(next.validate_change_after(&active, false).is_ok());
    assert!(next.validate_change_after(&active, true).is_err());
    next.revision = 3;
    assert!(next.validate_change_after(&active, false).is_err());
    next.revision = 2;
    next.authority = "b".repeat(64);
    assert!(next.validate_change_after(&active, false).is_err());
}

#[test]
fn standing_kinds_are_separate_and_keep_every_bound_of_a_lease() -> Result<(), serde_json::Error> {
    let standing = |token: String| WakeRequest::RegisterStanding {
        expected_authority: "a".repeat(64),
        expected_revision: 2,
        token,
    };
    let token = "x".repeat(32);
    assert_eq!(
        serde_json::to_value(WakeRequest::InspectStanding)?,
        json!({"kind":"inspect_standing"})
    );
    let wire = json!({"kind":"register_standing","expected_authority":"a".repeat(64),"expected_revision":2,"token":token.clone()});
    assert_eq!(serde_json::to_value(standing(token.clone()))?, wire);
    assert!(serde_json::from_value::<WakeRequest>(wire)? == standing(token.clone()));
    assert!(matches!(
        serde_json::from_value(json!({"kind":"inspect_standing"}))?,
        WakeRequest::InspectStanding
    ));
    for bad in [
        json!({"kind":"inspect_standing","token":"x"}),
        json!({"kind":"inspect_standing","expected_revision":0}),
        json!({"kind":"register_standing","token":"x"}),
        json!({"kind":"register_standing","token":"x","expected_authority":"a".repeat(64),"expected_revision":1,"expires_unix":1}),
    ] {
        assert!(serde_json::from_value::<WakeRequest>(bad).is_err());
    }
    for bad in ["x".repeat(31), "x".repeat(4097), "x/".repeat(32)] {
        assert!(standing(bad).validate().is_err());
    }
    let request = standing(token);
    assert!(request.registers() && !request.is_inspection());
    assert!(WakeRequest::InspectStanding.is_inspection());
    assert!(!WakeRequest::InspectStanding.registers());

    let now = 1_800_000_000;
    let reply = |revision, expires_unix| WakeReply {
        authority: "a".repeat(64),
        revision,
        expires_unix,
    };
    let end = Some(now + MAX_WAKE_TTL_SECS);
    for revision in [0, 1, 2, 3, 4, u64::MAX] {
        assert_eq!(
            reply(revision, end).validate_at(&request, now).is_ok(),
            revision == 3
        );
        assert!(reply(revision, None).validate_at(&request, now).is_err());
    }
    // A consent without an end never reports a longer lease.
    let beyond = reply(3, Some(now + MAX_WAKE_TTL_SECS + 1));
    assert!(beyond.validate_at(&request, now).is_err());
    assert!(
        beyond
            .validate_at(&WakeRequest::InspectStanding, now)
            .is_err()
    );
    Ok(())
}
