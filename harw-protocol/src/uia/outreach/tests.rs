use super::*;
use serde_json::json;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn request() -> TestResult<AssistantOutreachRequest> {
    Ok(serde_json::from_value(json!({
        "instance": {
            "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
            "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
        },
        "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
        "config_revision":5, "grant_revision":2, "sharing_revision":7,
        "action":{"kind":"inspect"}
    }))?)
}

fn contact() -> AssistantOutreachContact {
    AssistantOutreachContact {
        id: "ab".repeat(32),
        time_zone: "Etc/UTC".into(),
        from_minute: 1320,
        until_minute: 480,
        expires_at: Timestamp::from_second(3600).unwrap(),
    }
}

#[test]
fn tightening_preserves_every_previous_local_minute_including_midnight() {
    let mut row = contact();
    assert!(row.extends_quiet_hours(1260, 480));
    assert!(row.extends_quiet_hours(1320, 481));
    assert!(!row.extends_quiet_hours(1320, 480));
    assert!(!row.extends_quiet_hours(1321, 481));
    assert!(!row.extends_quiet_hours(1260, 479));
    assert!(!row.extends_quiet_hours(0, 0));
    assert!(!row.extends_quiet_hours(1440, 480));
    row.from_minute = 30;
    row.until_minute = 90;
    assert!(row.extends_quiet_hours(1400, 90));
    assert!(row.extends_quiet_hours(0, 100));
    assert!(!row.extends_quiet_hours(80, 30));
}

#[test]
fn release_never_carries_a_recipient_external_source_or_activation() -> TestResult {
    let mut request = request()?;
    request.action = AssistantOutreachAction::Preview {
        expected: 7,
        change: AssistantOutreachChange::QuietHours {
            id: contact().id,
            from_minute: 1200,
            until_minute: 600,
        },
    };
    request.validate()?;
    for field in [
        "recipient",
        "instance",
        "path",
        "topic",
        "processor",
        "time_zone",
        "push",
    ] {
        let mut raw = serde_json::to_value(&request)?;
        raw["action"]["change"][field] = json!("external");
        assert!(serde_json::from_value::<AssistantOutreachRequest>(raw).is_err());
    }
    let mut raw = serde_json::to_value(&request)?;
    raw["action"]["change"] = json!({"kind":"enable"});
    assert!(serde_json::from_value::<AssistantOutreachRequest>(raw).is_err());
    request.sharing_revision = None;
    assert!(request.validate().is_err());
    Ok(())
}

#[test]
fn watch_pairs_only_a_fresh_matching_unacknowledged_view() -> TestResult {
    let request = request()?;
    let now = Timestamp::UNIX_EPOCH;
    let end = Timestamp::from_second(90)?;
    let mut answer = AssistantOutreachReply {
        instance: request.instance.clone(),
        definition: request.definition.clone(),
        config_revision: request.config_revision,
        grant_revision: request.grant_revision,
        sharing_revision: request.sharing_revision.ok_or("grant")?,
        policy_revision: 8,
        checked_at: now,
        expires_at: end,
        writable: true,
        result: AssistantOutreachResult::View {
            enabled: true,
            paused_until: None,
            watching: true,
            can_watch: true,
            contacts: vec![contact()],
        },
    };
    answer.validate_for(&request)?;
    let mut inbox = AssistantInboxReply {
        instance: request.instance.clone(),
        definition: request.definition.clone(),
        grant_revision: request.grant_revision,
        config_revision: request.config_revision,
        checked_at: now,
        expires_at: end,
        unread_count: 0,
        latest_unread: None,
        initials: "A".into(),
        avatar_png: None,
        through: None,
    };
    assert!(answer.watches_inbox(&inbox, now));
    assert!(!answer.watches_inbox(&inbox, end));
    inbox.grant_revision = NonZeroU64::MIN;
    assert!(!answer.watches_inbox(&inbox, now));
    answer.writable = false;
    assert!(answer.validate_for(&request).is_err());
    answer.writable = true;
    if let AssistantOutreachResult::View { contacts, .. } = &mut answer.result {
        contacts.push(contact());
    }
    assert!(answer.validate_for(&request).is_err());
    Ok(())
}
