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
