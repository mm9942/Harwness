use super::*;
use crate::personal_uia_outreach::tests::{fixture, private_directory};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn explicit_reminders_stay_separate_and_tombstones_survive_reordering_and_reopen() -> TestResult {
    let (folder, dir) = private_directory()?;
    let (record, member) = fixture()?;
    let id = WorkId::try_from_str("reminder-01")?;
    let now = Timestamp::now();
    let message = "Practice piano at noon";
    let revision = NonZeroU64::MIN;
    let enqueue = |actor: &VerifiedUserMembership, event: &WorkId, text: &str| {
        enqueue_reminder(
            &dir,
            &record,
            actor,
            event,
            text,
            now,
            now,
            revision,
            Timestamp::MAX,
        )
    };
    let read = || storage::read::<Reminders>(&dir, &record.instance);
    enqueue(&member, &id, message)?;
    enqueue(&member, &id, message)?;
    assert_eq!(read()?.events.len(), 1);
    let sealed = std::fs::read(folder.path().join(Reminders::FILE))?;
    assert!(!String::from_utf8_lossy(&sealed).contains(message));
    assert!(!folder.path().join(Outbox::FILE).exists());
    assert!(enqueue(&member, &id, "different body").is_err());
    let other = VerifiedUserMembership {
        issued_revision: 2,
        ..member.clone()
    };
    assert!(enqueue(&other, &id, message).is_err());
    assert!(withdraw_reminder(&dir, &record, &other, &id).is_err());
    assert!(enqueue(&member, &WorkId::new(), "unsafe\u{202e}text").is_err());
    assert!(
        enqueue_reminder(
            &dir,
            &record,
            &member,
            &id,
            message,
            Timestamp::MAX,
            now,
            revision,
            Timestamp::MAX
        )
        .is_err()
    );
    withdraw_reminder(&dir, &record, &member, &id)?;
    enqueue(&member, &id, message)?;
    let later = WorkId::try_from_str("reminder-02")?;
    withdraw_reminder(&dir, &record, &member, &later)?;
    enqueue(&member, &later, message)?;
    let inbox = read()?;
    assert_eq!(inbox.events.len(), 2);
    assert!(inbox.events.iter().all(|e| e.body.is_none()));
    Ok(())
}

#[test]
fn one_owner_read_does_not_make_another_device_a_delivery_target() -> TestResult {
    let primary = ContentDigest::of(b"phone");
    let other = ContentDigest::of(b"desktop");
    let mut delivery = ReadState::default();
    let first = delivery.ack(primary, false)?;
    assert!(first["read_at"].is_null());
    let read = delivery.ack(primary, true)?;
    assert_eq!(first["device_delivery"], read["device_delivery"]);
    assert_eq!(read, delivery.ack(primary, true)?);
    let sibling = delivery.project(other);
    assert_eq!(sibling["read_at"], read["read_at"]);
    assert!(sibling["device_delivery"].is_null());
    Ok(())
}

/// An unread reminder under the second grant revision. Its last possible
/// retry is three days ago.
fn unread(
    index: usize,
    who: ContentDigest,
    now: Timestamp,
) -> Result<Reminder, Box<dyn std::error::Error>> {
    Ok(Reminder {
        id: WorkId::try_from_str(format!("reminder-{index:03}"))?,
        owner: who,
        body: Some(Body {
            grant_revision: NonZeroU64::MIN.saturating_add(1),
            message: "Water the plants".to_owned(),
            due: now,
            created_at: now,
            kind: None,
            source: None,
            expires_at: None,
        }),
        delivery: ReadState::default(),
        retry_until: Some(now.checked_sub(SignedDuration::from_hours(72))?),
    })
}

fn settled(
    index: usize,
    who: ContentDigest,
    now: Timestamp,
) -> Result<Reminder, Box<dyn std::error::Error>> {
    let mut row = unread(index, who, now)?;
    row.delivery.ack(who, true)?;
    Ok(row)
}

#[test]
fn a_full_inbox_retires_only_the_oldest_settled_rows() -> TestResult {
    let who = ContentDigest::of(b"phone");
    let now = Timestamp::now();
    let current = Some(NonZeroU64::MIN.saturating_add(1));
    let mut inbox = Reminders::default();
    for index in 0..MAX_REMINDERS {
        let mut row = settled(index, who, now)?;
        match index {
            3 => row.delivery = ReadState::default(),
            5 => {
                row.body = None;
                row.retry_until = None;
            }
            7 => row.retry_until = Some(now.checked_sub(SignedDuration::from_hours(47))?),
            9 => row.retry_until = Some(Timestamp::MAX),
            _ => {}
        }
        inbox.events.push(row);
    }
    inbox.make_room("next", who, current, now)?;
    assert_eq!(inbox.events.len(), RETAINED_REMINDERS);
    let ids = |inbox: &Reminders| {
        inbox
            .events
            .iter()
            .map(|row| row.id.as_str().to_owned())
            .collect::<Vec<_>>()
    };
    let kept = ids(&inbox);
    assert_eq!(
        kept[..4],
        [
            "reminder-003",
            "reminder-005",
            "reminder-007",
            "reminder-009"
        ]
    );
    assert_eq!(kept.last().map(String::as_str), Some("reminder-511"));
    assert!(kept.is_sorted() && inbox.valid());
    // With room available even settled rows stay.
    inbox.make_room("next", who, current, now)?;
    assert_eq!(ids(&inbox), kept);
    Ok(())
}

#[test]
fn long_texts_make_room_before_the_row_limit() -> TestResult {
    let who = ContentDigest::of(b"phone");
    let now = Timestamp::now();
    let mut inbox = Reminders::default();
    for index in 0..240 {
        let mut row = settled(index, who, now)?;
        if let Some(body) = &mut row.body {
            body.message = "\"".repeat(4096);
        }
        inbox.events.push(row);
    }
    assert!(!inbox.fits("next")?);
    inbox.make_room("next", who, None, now)?;
    assert_eq!(inbox.events.len(), RETAINED_REMINDERS);
    assert!(inbox.fits("next")? && inbox.valid());
    Ok(())
}

#[test]
fn unread_current_reminders_are_never_dropped_for_a_new_one() -> TestResult {
    let who = ContentDigest::of(b"phone");
    let now = Timestamp::now();
    let mut inbox = Reminders::default();
    for index in 0..MAX_REMINDERS {
        inbox.events.push(unread(index, who, now)?);
    }
    let current = Some(NonZeroU64::MIN.saturating_add(1));
    assert!(matches!(
        inbox.make_room("next", who, current, now),
        Err(HostError::Storage(_))
    ));
    assert_eq!(inbox.events.len(), MAX_REMINDERS);
    Ok(())
}

#[test]
fn a_newer_grant_retires_only_unreachable_rows_of_the_same_owner() -> TestResult {
    let who = ContentDigest::of(b"phone");
    let other = ContentDigest::of(b"desktop");
    let now = Timestamp::now();
    let current = NonZeroU64::MIN.saturating_add(1);
    let mut inbox = Reminders::default();
    for index in 0..MAX_REMINDERS {
        let mut row = unread(index, if index < 10 { other } else { who }, now)?;
        row.retry_until = None;
        if let Some(body) = &mut row.body
            && index < 210
        {
            body.grant_revision = NonZeroU64::MIN;
        }
        inbox.events.push(row);
    }
    // Without a known live revision nothing is provably unreachable.
    assert!(inbox.make_room("", who, None, now).is_err());
    assert_eq!(inbox.events.len(), MAX_REMINDERS);
    inbox.make_room("next", who, Some(current), now)?;
    assert_eq!(inbox.events.len(), MAX_REMINDERS - 200);
    assert!(inbox.events[..10].iter().all(|row| row.owner == other));
    assert!(inbox.events[10..].iter().all(|row| {
        row.owner == who
            && row
                .body
                .as_ref()
                .is_some_and(|body| body.grant_revision == current)
    }));
    Ok(())
}

#[test]
fn rows_without_a_retry_deadline_keep_their_stored_form() -> TestResult {
    let mut row = unread(0, ContentDigest::of(b"phone"), Timestamp::now())?;
    row.retry_until = None;
    let stored = serde_json::to_value(&row)?;
    assert!(stored.get("retry_until").is_none());
    let loaded: Reminder = serde_json::from_value(stored)?;
    assert!(loaded.retry_until.is_none() && loaded.body.is_some());
    row.retry_until = Some(Timestamp::MAX);
    let loaded: Reminder = serde_json::from_value(serde_json::to_value(&row)?)?;
    assert_eq!(loaded.retry_until, Some(Timestamp::MAX));
    Ok(())
}

#[test]
fn a_full_stored_inbox_keeps_delivering_without_publishing_twice() -> TestResult {
    let (_folder, dir) = private_directory()?;
    let (record, member) = fixture()?;
    let who = owner(&record, &member)?;
    let now = Timestamp::now();
    let revision = NonZeroU64::MIN.saturating_add(1);
    {
        let mut store = Transaction::<Reminders>::begin(&dir, &record.instance)?;
        store.data.events.push(unread(0, who, now)?);
        for index in 1..MAX_REMINDERS {
            store.data.events.push(settled(index, who, now)?);
        }
        store.save()?;
    }
    let read = || storage::read::<Reminders>(&dir, &record.instance);
    let enqueue = |event: &WorkId| {
        enqueue_reminder(
            &dir,
            &record,
            &member,
            event,
            "Water the plants",
            now,
            now,
            revision,
            Timestamp::MAX,
        )
    };
    // A known event is recognised before anything is retired.
    enqueue(&WorkId::try_from_str("reminder-001")?)?;
    assert_eq!(read()?.events.len(), MAX_REMINDERS);
    let next = WorkId::try_from_str("reminder-next")?;
    enqueue(&next)?;
    enqueue(&next)?;
    let inbox = read()?;
    assert_eq!(inbox.events.len(), RETAINED_REMINDERS + 1);
    assert_eq!(inbox.events[0].id.as_str(), "reminder-000");
    assert!(inbox.events.last().is_some_and(|row| {
        row.id == next && row.body.is_some() && row.retry_until == Some(Timestamp::MAX)
    }));
    // Withdrawal keeps the known deadline; an unseen event gets a bounded one.
    withdraw_reminder(&dir, &record, &member, &next)?;
    withdraw_reminder(&dir, &record, &member, &WorkId::try_from_str("unseen")?)?;
    let inbox = read()?;
    let [.., known, unseen] = inbox.events.as_slice() else {
        return Err("missing tombstones".into());
    };
    assert!(known.body.is_none() && known.retry_until == Some(Timestamp::MAX));
    assert!(unseen.body.is_none());
    assert!(
        unseen
            .retry_until
            .is_some_and(|until| until > now && until < Timestamp::MAX)
    );
    Ok(())
}

#[test]
fn rows_without_a_kind_keep_their_stored_form_and_accept_their_retry() -> TestResult {
    let (_folder, dir) = private_directory()?;
    let (record, member) = fixture()?;
    let now = Timestamp::now();
    let mut row = unread(0, owner(&record, &member)?, now)?;
    let stored = serde_json::to_value(&row)?;
    let body = stored["body"].as_object().ok_or("no body")?;
    let fields: BTreeSet<_> = body.keys().map(String::as_str).collect();
    assert_eq!(
        fields,
        BTreeSet::from(["created_at", "due", "grant_revision", "message"])
    );
    let loaded: Reminder = serde_json::from_value(stored)?;
    assert!(
        loaded
            .body
            .as_ref()
            .is_some_and(|body| body.kind.is_none() && body.source.is_none())
    );
    let empty = serde_json::to_value(Reminders::default())?;
    assert_eq!(empty, json!({"events": []}));

    row.id = WorkId::try_from_str("older")?;
    {
        let mut store = Transaction::<Reminders>::begin(&dir, &record.instance)?;
        store.data.events.push(row);
        store.save()?;
    }
    let revision = NonZeroU64::MIN.saturating_add(1);
    let retry = |text: &str| {
        enqueue_reminder(
            &dir,
            &record,
            &member,
            &WorkId::try_from_str("older").map_err(|_| invalid())?,
            text,
            now,
            now,
            revision,
            Timestamp::MAX,
        )
    };
    retry("Water the plants")?;
    assert!(retry("Water the garden").is_err());
    let inbox = storage::read::<Reminders>(&dir, &record.instance)?;
    assert_eq!(inbox.events.len(), 1);
    Ok(())
}

#[test]
fn a_known_key_never_changes_and_undeliverable_notices_are_refused() -> TestResult {
    use AssistantNoticeKind::{Briefing, Research};

    let (_folder, dir) = private_directory()?;
    let (record, member) = fixture()?;
    let now = Timestamp::now();
    let writer = Writer {
        dir: &dir,
        record: &record,
        member: &member,
        grant_revision: NonZeroU64::MIN,
        due: None,
        created_at: now,
        retry_until: Timestamp::MAX,
    };
    let send = |kind, id: &str, source, text: &str, expires_at| {
        let id = WorkId::try_from_str(id).map_err(|_| invalid())?;
        notices::enqueue(&writer, kind, &id, source, text, expires_at)
    };
    let source = |id: &str| Some(AssistantNoticeSource::Schedule { id: id.into() });
    let later = now.checked_add(SignedDuration::from_hours(1))?;
    send(Research, "one", source("plan"), "News", Some(later))?;
    send(Research, "one", source("plan"), "News", Some(later))?;
    assert!(send(Briefing, "one", source("plan"), "News", Some(later)).is_err());
    assert!(send(Research, "one", source("other"), "News", Some(later)).is_err());
    assert!(send(Research, "one", source("plan"), "Other", Some(later)).is_err());
    assert!(send(Research, "one", source("plan"), "News", None).is_err());

    assert!(send(Research, "two", None, "a\u{2028}b", None).is_err());
    assert!(send(Research, "two", None, "a\u{2029}b", None).is_err());
    assert!(send(Research, "two", source("not valid"), "News", None).is_err());
    assert!(send(Research, "two", None, "News", Some(now)).is_err());
    let opening = harw_protocol::uia::personal_interaction_item_id(ContentDigest::of(b"x"))?;
    assert!(send(Research, opening.as_str(), None, "News", None).is_err());
    assert!(send(Research, "..", None, "News", None).is_err());
    let inbox = storage::read::<Reminders>(&dir, &record.instance)?;
    assert_eq!(inbox.events.len(), 1);
    Ok(())
}

#[test]
fn reading_for_the_owner_keeps_the_first_time_on_a_full_device_list() -> TestResult {
    let now = Timestamp::now();
    let later = now.checked_add(SignedDuration::from_secs(60))?;
    let mut delivery = ReadState::default();
    for index in 0..MAX_DEVICES {
        delivery.ack(ContentDigest::of(&index.to_be_bytes()), false)?;
    }
    let device = ContentDigest::of(b"tablet");
    assert_eq!(delivery.mark_read(device, now), (now, false));
    assert_eq!(delivery.mark_read(device, later), (now, true));
    assert!(delivery.valid() && delivery.read_at() == Some(now));
    assert!(!delivery.delivered.contains_key(&device));
    Ok(())
}

#[test]
fn an_expired_notice_makes_room_only_after_its_last_retry() -> TestResult {
    let who = ContentDigest::of(b"phone");
    let now = Timestamp::now();
    let mut row = unread(0, who, now)?;
    let expiry = now.checked_add(SignedDuration::from_secs(1))?;
    if let Some(body) = &mut row.body {
        body.expires_at = Some(expiry);
    }
    assert!(!row.settled(who, None, now));
    assert!(row.settled(who, None, expiry));
    row.retry_until = Some(Timestamp::MAX);
    assert!(!row.settled(who, None, expiry));
    Ok(())
}

#[test]
fn notice_shares_are_unique_and_never_ahead_of_their_counter() -> TestResult {
    let share = |device: &str, revision: u64| -> Result<_, Box<dyn std::error::Error>> {
        Ok(NoticeShare {
            device: DeviceId::try_from_str(device)?,
            binding: ContentDigest::of(device.as_bytes()),
            expires_at: Timestamp::MAX,
            revision: NonZeroU64::new(revision).ok_or("revision")?,
            epoch: None,
        })
    };
    let valid = |sharing| {
        Reminders {
            sharing_revision: 2,
            sharing,
            ..Reminders::default()
        }
        .valid()
    };
    assert!(valid(vec![share("phone", 1)?, share("desktop", 2)?]));
    assert!(!valid(vec![share("phone", 1)?, share("phone", 2)?]));
    assert!(!valid(vec![share("phone", 2)?, share("desktop", 2)?]));
    assert!(!valid(vec![share("phone", 3)?]));
    Ok(())
}
