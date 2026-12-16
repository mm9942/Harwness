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
fn busy_or_abandoned_confirmation_burns_only_the_selected_preview() -> TestResult {
    let shared = super::super::Shared::default();
    let occupied = PersonalUiaLane::Conversation.acquire(&shared)?;
    let capacity = Arc::new(tokio::sync::Semaphore::new(1));
    let state = Arc::new(Mutex::new(Slot::default()));
    let receipt = Arc::new(());
    let publish = |id: &str| -> TestResult {
        let mut slot = state.lock().map_err(|_| unavailable())?;
        slot.replace(&receipt);
        slot.publish(
            &receipt,
            id.into(),
            Arc::clone(&capacity).try_acquire_owned()?,
        )?;
        Ok(())
    };

    publish("busy")?;
    let confirmation = Confirmation::new(&state, "busy".into());
    let dispatch = || {
        let _lane = PersonalUiaLane::Conversation.acquire(&shared)?;
        confirmation.consume()
    };
    let result = dispatch();
    assert!(matches!(result, Err(MobileError::Busy { .. })));
    drop(occupied);
    let _lane = PersonalUiaLane::Conversation.acquire(&shared)?;
    assert_eq!(capacity.available_permits(), 1);
    assert!(!state.lock().map_err(|_| unavailable())?.matches(&receipt));
    assert!(Confirmation::new(&state, "busy".into()).consume().is_err());

    publish("cancelled")?;
    let abandoned = Confirmation::new(&state, "cancelled".into());
    drop(async move { abandoned.consume() });
    assert_eq!(capacity.available_permits(), 1);
    assert!(
        Confirmation::new(&state, "cancelled".into())
            .consume()
            .is_err()
    );

    publish("original")?;
    let late = Confirmation::new(&state, "original".into());
    publish("replacement")?;
    drop(late);
    assert_eq!(capacity.available_permits(), 0);
    let (active, carrier) = Confirmation::new(&state, "replacement".into()).consume()?;
    assert!(Arc::ptr_eq(&active, &receipt));
    assert!(
        Confirmation::new(&state, "replacement".into())
            .consume()
            .is_err()
    );
    drop(carrier);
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
    assert!(recent_pair(false, &[user.clone(), answer.clone()]).is_none());
    user.truncated = true;
    assert!(recent_pair(true, &[user.clone(), answer.clone()]).is_none());
    user.truncated = false;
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
fn reopening_after_export_never_migrates_or_rearms_a_confirmation() -> TestResult {
    let request = request()?;
    let source = AssistantOwnerWorkReference {
        version: AssistantOwnerWorkReference::VERSION,
        instance: request.instance,
        config_revision: request.config_revision,
        client_request_id: ItemId::from_str("client"),
        user_message: ItemId::from_str("original"),
        assistant_message: ItemId::from_str("reply"),
        text_digest: ContentDigest::of(b"review this"),
    };
    let receipt = Arc::new(1u8);
    let first = Arc::new(Mutex::new(Slot::<u8, u8>::default()));
    let next = Arc::new(Mutex::new(Slot::<u8, u8>::default()));
    let origin = Origin::new(ContentDigest::of(b"binding"), &first);
    let matching = (
        source.user_message.clone(),
        source.assistant_message.clone(),
        source.text_digest,
    );
    {
        let mut slot = first.lock().map_err(|_| unavailable())?;
        slot.replace(&receipt);
        slot.spent = Some(Arc::clone(&origin.spent));
        slot.publish(&receipt, "old".into(), 1)?;
    }
    next.lock().map_err(|_| unavailable())?.recent = Some(matching.clone());
    assert!(!origin.resume(&next, &receipt, &source));
    first.lock().map_err(|_| unavailable())?.retire();
    let mut different = source.clone();
    different.assistant_message = ItemId::from_str("different");
    assert!(!origin.resume(&next, &receipt, &different));
    different = source.clone();
    different.text_digest = ContentDigest::of(b"changed");
    assert!(!origin.resume(&next, &receipt, &different));
    assert!(origin.resume(&next, &receipt, &source));
    {
        let mut slot = next.lock().map_err(|_| unavailable())?;
        assert!(slot.consume("old").is_err());
        slot.publish(&receipt, "new".into(), 2)?;
    }
    // A canceled or lost confirmation spends the original even if no ACK arrives.
    drop(Confirmation::new(&next, "new".into()));
    next.lock().map_err(|_| unavailable())?.retire();
    let after = Arc::new(Mutex::new(Slot {
        recent: Some(matching),
        ..Slot::default()
    }));
    assert!(!origin.resume(&after, &receipt, &source));
    assert!(origin.spent.load(Ordering::Acquire));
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
fn recovered_cycle_accepts_only_the_original_job_on_the_reverified_epoch() -> TestResult {
    use harw_protocol::uia::{AssistantJobState, AssistantJobStatusReply};

    let original = request()?;
    let binding = ContentDigest::of(b"profile-device-source-definition");
    let checkpoint = ActivityDocument::encode(binding, &original)?;
    let current = refresh_personal_instance(&original.instance, 4)?;
    let restored =
        ActivityDocument::decode(&checkpoint, binding, &current, original.config_revision)?;
    let mut reply = AssistantJobStatusReply {
        instance: current,
        config_revision: original.config_revision,
        trigger_id: original.trigger_id.clone(),
        work_id: original.work_id.clone(),
        job_revision: 3,
        state: AssistantJobState::Running,
        updated_at: "2026-03-01T10:00:00Z".parse()?,
        result: None,
    };
    let device = ContentDigest::of(b"phone");
    let foreign = ContentDigest::of(b"other-device-or-route");
    let activity = ScopedActivity::prepared_cycle(restored, binding);
    activity.check_binding(|| Ok(binding))?;
    assert!(activity.check_binding(|| Ok(foreign)).is_err());
    assert!(activity.check_binding(|| Err(unavailable())).is_err());
    let observed = activity.observe_cycle(reply.clone(), device)?;
    assert!(matches!(
        observed.state,
        super::super::MobilePersonalUiaActivityState::Running
    ));
    assert!(observed.completion_notice_id.is_none());
    reply.instance = original.instance;
    assert!(activity.observe_cycle(reply.clone(), device).is_err());
    reply.instance = activity.instance().clone();
    reply.work_id = original.trigger_id.clone();
    assert!(activity.observe_cycle(reply.clone(), device).is_err());
    reply.work_id = original.work_id;
    reply.trigger_id = reply.work_id.clone();
    assert!(activity.observe_cycle(reply.clone(), device).is_err());

    let next = refresh_personal_instance(activity.instance(), 5)?;
    let rebound = activity.with_instance(next.clone())?;
    rebound.check_binding(|| Ok(binding))?;
    assert!(rebound.check_binding(|| Ok(foreign)).is_err());
    reply.instance = next;
    reply.trigger_id = original.trigger_id;
    reply.job_revision -= 1;
    assert!(rebound.observe_cycle(reply.clone(), device).is_err());
    reply.job_revision = 4;
    reply.state = AssistantJobState::Completed;
    let completed = rebound.observe_cycle(reply, device)?;
    assert!(matches!(
        completed.state,
        super::super::MobilePersonalUiaActivityState::Completed
    ));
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
