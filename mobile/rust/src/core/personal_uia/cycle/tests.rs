use std::num::NonZeroU64;

use harw_protocol::uia::AssistantInstanceRef;
use harw_types::ItemId;
use serde_json::json;

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn request() -> TestResult<AssistantJobStatusRequest> {
    let request = serde_json::from_value(json!({
        "instance": {
            "key": {
                "scope": {
                    "issuer": "fixture",
                    "issuer_key_fingerprint": vec![1; 32],
                    "tenant": "fixture-tenant",
                    "user_id": "fixture-owner"
                },
                "instance_id": "fixture-assistant"
            },
            "coordinator": {
                "node": "fixture",
                "key_fingerprint": vec![1; 32],
                "epoch": 3
            }
        },
        "config_revision": 5,
        "trigger_id": "approved-trigger",
        "work_id": "exact-work"
    }))?;
    Ok(request)
}

#[test]
fn cycle_preview_owns_one_carrier_and_cannot_cross_receipts() -> TestResult {
    let capacity = Arc::new(tokio::sync::Semaphore::new(1));
    let first = Arc::new("same text");
    let second = Arc::new("same text");
    let mut slot = Slot::default();
    slot.replace(&first);
    assert!(!slot.matches(&second));
    slot.publish(
        &first,
        "old".into(),
        Arc::clone(&capacity).try_acquire_owned()?,
    )?;
    assert_eq!(capacity.available_permits(), 0);
    slot.replace(&second);
    assert_eq!(capacity.available_permits(), 1);
    // A previous response cannot publish into the new selection.
    assert!(
        slot.publish(
            &first,
            "late".into(),
            Arc::clone(&capacity).try_acquire_owned()?
        )
        .is_err()
    );
    slot.publish(
        &second,
        "review".into(),
        Arc::clone(&capacity).try_acquire_owned()?,
    )?;
    slot.discard("old");
    assert!(slot.consume("old").is_err());
    assert_eq!(capacity.available_permits(), 0);
    let (active, carrier) = slot.consume("review")?;
    assert!(Arc::ptr_eq(&second, &active));
    assert!(slot.consume("review").is_err());
    assert!(!slot.matches(&second));
    assert_eq!(capacity.available_permits(), 0);
    drop(carrier);
    assert_eq!(capacity.available_permits(), 1);
    Ok(())
}

#[test]
fn cycle_preview_cancel_and_lost_receipt_release_the_carrier() -> TestResult {
    let capacity = Arc::new(tokio::sync::Semaphore::new(1));
    let receipt = Arc::new(());
    let mut slot = Slot::default();
    slot.replace(&receipt);
    slot.publish(
        &receipt,
        "cancel".into(),
        Arc::clone(&capacity).try_acquire_owned()?,
    )?;
    slot.discard("cancel");
    assert!(slot.consume("cancel").is_err());
    assert_eq!(capacity.available_permits(), 1);
    slot.publish(
        &receipt,
        "new".into(),
        Arc::clone(&capacity).try_acquire_owned()?,
    )?;
    drop(receipt);
    assert!(slot.consume("new").is_err());
    assert_eq!(capacity.available_permits(), 1);
    Ok(())
}

#[test]
fn cycle_preview_checks_offer_expiry_and_monotonic_deadline() -> TestResult {
    let wall: Timestamp = "2026-03-01T10:00:00Z".parse()?;
    let at = |n| wall.checked_add(SignedDuration::from_secs(n));
    let start = Instant::now();
    assert!(Expiry::new(wall, start, wall).is_err());
    let short = Expiry::new(wall, start, at(7)?)?;
    assert!(short.live(at(6)?, start + Duration::from_secs(6)));
    assert!(!short.live(at(7)?, start));
    assert!(!short.live(wall, start + Duration::from_secs(7)));
    let long = Expiry::new(wall, start, at(3600)?)?;
    assert_eq!(long.wall, at(120)?);
    assert!(!long.live(at(-1)?, start + Duration::from_secs(120)));
    Ok(())
}

#[test]
fn cycle_source_requires_the_current_unmodified_message_pair() -> TestResult {
    let request = request()?;
    let source = AssistantOwnerWorkReference {
        version: AssistantOwnerWorkReference::VERSION,
        instance: request.instance,
        config_revision: request.config_revision,
        client_request_id: ItemId::from_str("client"),
        user_message: ItemId::from_str("original"),
        assistant_message: ItemId::from_str("answer"),
        text_digest: ContentDigest::of(b"review this"),
    };
    source.validate()?;
    let mut user = AssistantHistoryMessage {
        id: source.user_message.clone(),
        role: AssistantHistoryRole::User,
        text: "review this".into(),
        truncated: false,
    };
    let answer = AssistantHistoryMessage {
        id: source.assistant_message.clone(),
        role: AssistantHistoryRole::Assistant,
        text: "acknowledged".into(),
        truncated: false,
    };
    assert!(latest_pair(&[user.clone(), answer.clone()], &source));
    assert!(!latest_pair(
        &[user.clone(), answer.clone(), user.clone()],
        &source
    ));
    user.text.push('!');
    assert!(!latest_pair(&[user.clone(), answer.clone()], &source));
    user.text = "review this".into();
    user.id = ItemId::from_str("other");
    assert!(!latest_pair(&[user, answer], &source));
    Ok(())
}

#[test]
fn cycle_recovery_preserves_only_the_exact_read_selector() -> TestResult {
    let request = request()?;
    let binding = ContentDigest::of(b"profile-device-source-definition");
    let document = ActivityDocument::encode(binding, &request)?;
    let wire: serde_json::Value = serde_json::from_slice(&document)?;
    assert_eq!(wire.as_object().ok_or("object")?.len(), 3);
    assert!(wire.get("proof").is_none() && wire.get("source").is_none());
    assert!(wire["request"] == serde_json::to_value(&request)?);
    let restore = |bytes: &[u8], key, instance: &AssistantInstanceRef, revision| {
        ActivityDocument::decode(bytes, key, instance, revision)
    };
    let current = &request.instance;
    let revision = request.config_revision;
    assert!(restore(&document, binding, current, revision)? == request);
    let next = refresh_personal_instance(current, 4)?;
    let restored = restore(&document, binding, &next, revision)?;
    assert!(restored.instance == next);
    assert_eq!(restored.work_id, request.work_id);
    assert_eq!(restored.trigger_id, request.trigger_id);
    let mut stale = next.clone();
    stale.coordinator.epoch = NonZeroU64::MIN;
    assert!(restore(&document, binding, &stale, revision).is_err());
    stale = next;
    stale.coordinator.key_fingerprint = [9; 32];
    assert!(restore(&document, binding, &stale, revision).is_err());
    assert!(restore(&document, binding, current, NonZeroU64::MIN).is_err());
    assert!(restore(&document, ContentDigest::of(b"other"), current, revision).is_err());
    let mut extra = wire;
    extra["proof"] = json!("unexpected");
    assert!(restore(&serde_json::to_vec(&extra)?, binding, current, revision).is_err());
    let oversized = vec![b' '; ActivityDocument::MAX_BYTES + 1];
    assert!(restore(&oversized, binding, current, revision).is_err());
    Ok(())
}

#[test]
fn cycle_lost_confirmation_requires_status_instead_of_retry() -> TestResult {
    use MobilePersonalUiaCycleStartResult as ResultState;
    assert!(confirmation_result(false, Err(MobileError::Disconnected)).is_err());
    assert!(
        confirmation_result(true, Err(MobileError::Disconnected))? == ResultState::OutcomeUnknown
    );
    assert!(confirmation_result(true, Ok(ResultState::Admitted))? == ResultState::Admitted);
    assert!(
        confirmation_result(true, Ok(ResultState::AlreadyAdmitted))?
            == ResultState::AlreadyAdmitted
    );
    Ok(())
}
