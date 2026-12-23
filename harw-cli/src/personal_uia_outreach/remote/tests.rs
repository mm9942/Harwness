use super::super::{
    policy::{AllowedTopic, Quiet, Update},
    tests::{approved, standing, timing},
};
use super::grant::ContactAccess;
use super::*;
use crate::personal_uia_grant::Target;
use harw_ops::proactive::ContactMode;
use harw_protocol::uia::{
    AssistantContactAction, AssistantContactChange, AssistantContactMode, AssistantContactReply,
    AssistantContactRequest, AssistantContactResult, AssistantContactTarget, CoordinatorRef,
};
use harw_types::DeviceId;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub(crate) fn fixture(
    home: &Path,
    target: &Target,
    sharing_revision: Option<NonZeroU64>,
    action: Action,
    attached: &dyn Fn() -> bool,
) -> Result<Projection, HostError> {
    target.with_current_work_directory_at_live_epoch(|dir, _, record, epoch| {
        let source = grant::source(home, target, dir, epoch)?;
        let grant = target.current_send_grant()?;
        let visit = Visit {
            source: &source,
            record,
            member: target.member(),
            revision: grant.revision,
            expires_at: grant.expires_at,
        };
        let request = Request {
            instance: source.instance.clone(),
            definition: record.definition.clone(),
            config_revision: record.config_revision,
            grant_revision: grant.revision,
            sharing_revision,
            action,
        };
        target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
            visit.execute(&request, attached)
        })
    })
}

fn store(now: Timestamp) -> TestResult<Outbox> {
    let mut store = Outbox::default();
    store.issue(approved("example", now)?, timing(now)?, now)?;
    for (device, byte) in [("phone", 7), ("desktop", 8)] {
        store.advance()?;
        store.sharing.push(Share {
            device: DeviceId::try_from_str(device)?,
            binding: ContentDigest::of(device.as_bytes()),
            expires_at: Timestamp::MAX,
            revision: NonZeroU64::new(store.revision).ok_or("revision")?,
            writable: true,
            can_watch: true,
            watching: false,
            key: [byte; 32],
            contact: None,
            epoch: None,
        });
    }
    Ok(store)
}

fn evaluate(
    store: &mut Outbox,
    device: usize,
    action: &Action,
    now: Timestamp,
) -> TestResult<Outcome> {
    let mut until = now.checked_add(SignedDuration::from_secs(90))?;
    Ok(change::evaluate(
        store,
        device,
        ContentDigest::of(b"catalog"),
        action,
        now,
        &mut until,
    )?)
}

fn review(store: &mut Outbox, device: usize, change: Change, now: Timestamp) -> TestResult<Action> {
    let expected = store.revision;
    let action = Action::Preview {
        expected,
        change: change.clone(),
    };
    let Outcome::Review {
        review,
        review_until,
    } = evaluate(store, device, &action, now)?
    else {
        return Err("missing review".into());
    };
    Ok(Action::Apply {
        expected,
        change,
        review,
        review_until,
    })
}

#[test]
fn foreground_watch_is_per_device_reversible_and_never_activates_contact() -> TestResult {
    let now = Timestamp::UNIX_EPOCH;
    let mut store = store(now)?;
    store.stop();
    let action = review(&mut store, 0, Change::Watch { enabled: true }, now)?;
    assert!(matches!(
        evaluate(&mut store, 1, &action, now)?,
        Outcome::Protected
    ));
    assert!(matches!(
        evaluate(
            &mut store,
            0,
            &action,
            now.checked_add(SignedDuration::from_secs(90))?
        )?,
        Outcome::Protected
    ));
    assert!(matches!(
        evaluate(&mut store, 0, &action, now)?,
        Outcome::Applied { .. }
    ));
    assert!(matches!(
        evaluate(&mut store, 0, &action, now)?,
        Outcome::Conflict
    ));
    assert!(store.sharing[0].watching && !store.sharing[1].watching && !store.enabled);
    let cancel = review(&mut store, 0, Change::Watch { enabled: false }, now)?;
    evaluate(&mut store, 0, &cancel, now)?;
    assert!(!store.sharing[0].watching && !store.enabled);
    store.sharing[0].can_watch = false;
    assert!(review(&mut store, 0, Change::Watch { enabled: true }, now).is_err());
    Ok(())
}

#[test]
fn quiet_only_expands_and_a_device_cannot_spend_another_review_or_handle() -> TestResult {
    let now = Timestamp::UNIX_EPOCH;
    let mut store = store(now)?;
    let Outcome::View { contacts, .. } = evaluate(&mut store, 0, &Action::Inspect, now)? else {
        return Err("missing contact".into());
    };
    let id = contacts[0].id.clone();
    let expand = Change::QuietHours {
        id: id.clone(),
        from_minute: 21 * 60,
        until_minute: 9 * 60,
    };
    assert!(review(&mut store, 1, expand.clone(), now).is_err());
    assert!(
        review(
            &mut store,
            0,
            Change::QuietHours {
                id: id.clone(),
                from_minute: 23 * 60,
                until_minute: 9 * 60
            },
            now
        )
        .is_err()
    );
    let action = review(&mut store, 0, expand, now)?;
    let mut changed = action.clone();
    if let Action::Apply { change, .. } = &mut changed {
        *change = Change::Stop;
    }
    assert!(matches!(
        evaluate(&mut store, 0, &changed, now)?,
        Outcome::Protected
    ));
    let before = store.events[0].authorization.clone();
    evaluate(&mut store, 0, &action, now)?;
    assert!(before == store.events[0].authorization);
    let Outcome::View { contacts, .. } = evaluate(&mut store, 1, &Action::Inspect, now)? else {
        return Err("missing sibling contact".into());
    };
    assert_ne!(contacts[0].id, id);
    assert_eq!(
        (contacts[0].from_minute, contacts[0].until_minute),
        (1260, 540)
    );
    let remove = review(
        &mut store,
        1,
        Change::Withdraw {
            id: contacts[0].id.clone(),
        },
        now,
    )?;
    evaluate(&mut store, 1, &remove, now)?;
    assert!(matches!(
        store.events[0].state,
        State::Suppressed {
            reason: Suppression::Withdrawn
        }
    ));
    assert!(review(&mut store, 0, Change::Withdraw { id }, now).is_err());
    Ok(())
}

#[test]
fn a_standing_contact_is_shown_one_day_ahead_with_a_stable_handle() -> TestResult {
    let now = Timestamp::UNIX_EPOCH;
    let mut store = store(now)?;
    store.events.clear();
    let (authorization, rule) = standing("example", now)?;
    store.issue(authorization, rule, now)?;
    let mut handles = Vec::new();
    for hours in [0, 48] {
        let checked = now.checked_add(SignedDuration::from_hours(hours))?;
        let Outcome::View { contacts, .. } = evaluate(&mut store, 0, &Action::Inspect, checked)?
        else {
            return Err("missing standing contact".into());
        };
        let [contact] = contacts.as_slice() else {
            return Err("exactly one standing contact required".into());
        };
        assert_eq!(
            contact.expires_at,
            checked.checked_add(SignedDuration::from_hours(24))?
        );
        handles.push(contact.id.clone());
    }
    assert_eq!(handles[0], handles[1]);
    assert_eq!(store.events[0].timing.expires_at, Timestamp::MAX);
    let later = now.checked_add(SignedDuration::from_hours(48))?;
    let id = handles.remove(0);
    let remove = review(&mut store, 0, Change::Withdraw { id }, later)?;
    assert!(matches!(
        evaluate(&mut store, 0, &remove, later)?,
        Outcome::Applied { .. }
    ));
    Ok(())
}

#[test]
fn pause_is_stricter_and_bounded_and_no_clock_shift_revives_an_expired_contact() -> TestResult {
    let now = Timestamp::UNIX_EPOCH;
    let mut store = store(now)?;
    let later = |hours| now.checked_add(SignedDuration::from_hours(hours));
    assert!(review(&mut store, 0, Change::Pause { until: later(25)? }, now).is_err());
    let pause = review(&mut store, 0, Change::Pause { until: later(2)? }, now)?;
    evaluate(&mut store, 0, &pause, now)?;
    assert!(review(&mut store, 1, Change::Pause { until: later(1)? }, now).is_err());
    assert!(
        matches!(evaluate(&mut store,1,&Action::Inspect,later(24)?)?,
        Outcome::View{contacts,paused_until:None,..} if contacts.is_empty())
    );
    assert!(store.recover(later(24)?));
    assert!(matches!(evaluate(&mut store,1,&Action::Inspect,now)?,
        Outcome::View{contacts,..} if contacts.is_empty()));
    Ok(())
}

/// Two devices that may raise contact, and one that may only reduce it.
fn released(now: Timestamp) -> TestResult<Outbox> {
    let mut store = store(now)?;
    let authorization = approved("example", now)?;
    store.allow(AllowedTopic {
        topic: authorization.topic,
        device: authorization.device.clone(),
        owner: authorization.owner,
    })?;
    store.change(Update::Quiet(Some(Quiet {
        zone: "Europe/Berlin".into(),
        from: "22:00".parse()?,
        until: "08:00".parse()?,
    })))?;
    store.sharing[0].contact = Some(ContactAccess::Raise);
    store.sharing[1].contact = Some(ContactAccess::Raise);
    store.advance()?;
    store.sharing.push(Share {
        device: DeviceId::try_from_str("tablet")?,
        binding: ContentDigest::of(b"tablet"),
        expires_at: Timestamp::MAX,
        revision: NonZeroU64::new(store.revision).ok_or("revision")?,
        writable: true,
        can_watch: false,
        watching: false,
        key: [9; 32],
        contact: Some(ContactAccess::View),
        epoch: None,
    });
    Ok(store)
}

fn instance() -> TestResult<(
    PersonalUiaRecord,
    VerifiedUserMembership,
    AssistantInstanceRef,
)> {
    let (record, member) = super::super::tests::fixture()?;
    let instance = AssistantInstanceRef {
        key: record.instance.clone(),
        coordinator: CoordinatorRef {
            epoch: NonZeroU64::MIN,
            node: record.coordinator_node.clone(),
            key_fingerprint: record.coordinator_key,
        },
    };
    Ok((record, member, instance))
}

/// Every answer must also satisfy the wire rules for its request.
fn ask(
    store: &mut Outbox,
    device: usize,
    action: &AssistantContactAction,
    now: Timestamp,
) -> TestResult<AssistantContactResult> {
    let mut until = now.checked_add(SignedDuration::from_secs(90))?;
    let result = contact::evaluate(store, device, action, now, &mut until)?;
    let (record, _, instance) = instance()?;
    let share = &store.sharing[device];
    let request = AssistantContactRequest {
        instance: instance.clone(),
        definition: record.definition.clone(),
        config_revision: record.config_revision,
        grant_revision: NonZeroU64::MIN,
        sharing_revision: Some(share.revision),
        action: action.clone(),
    };
    AssistantContactReply {
        instance,
        definition: record.definition,
        config_revision: record.config_revision,
        grant_revision: NonZeroU64::MIN,
        sharing_revision: share.revision,
        policy_revision: store.revision,
        checked_at: now,
        expires_at: until,
        writable: share.writable,
        result: result.clone(),
    }
    .validate_for(&request)?;
    Ok(result)
}

const PERSONAL: AssistantContactChange = AssistantContactChange::SetMode {
    mode: AssistantContactMode::Personal,
};

fn preview(
    store: &mut Outbox,
    device: usize,
    change: AssistantContactChange,
    now: Timestamp,
) -> TestResult<AssistantContactAction> {
    let expected = store.revision;
    let action = AssistantContactAction::Preview {
        expected,
        change: change.clone(),
    };
    let AssistantContactResult::Review {
        review,
        review_until,
        raises: true,
    } = ask(store, device, &action, now)?
    else {
        return Err("missing contact review".into());
    };
    Ok(AssistantContactAction::Apply {
        expected,
        change,
        review,
        review_until,
    })
}

#[test]
fn a_release_from_before_the_contact_policy_neither_shows_nor_changes_it() -> TestResult {
    let now = Timestamp::UNIX_EPOCH;
    let mut old = store(now)?;
    let row = serde_json::to_value(&old.sharing[0])?;
    assert!(row.get("contact").is_none());
    let inspect = AssistantContactAction::Inspect { after: None };
    assert!(ask(&mut old, 0, &inspect, now).is_err());

    let (folder, directory) = super::super::tests::private_directory()?;
    let (record, member, instance) = instance()?;
    let source = Source {
        home: folder.path().to_owned(),
        remote: folder.path().to_owned(),
        profile: "default".into(),
        identity: identity(&directory)?,
        instance,
        directory: Arc::new(directory),
    };
    let visit = Visit {
        source: &source,
        record: &record,
        member: &member,
        revision: NonZeroU64::MIN,
        expires_at: Timestamp::MAX,
    };
    assert!(visit.contact_access(&Outbox::default(), None).is_err());
    old.sharing[0].binding = visit.binding(RELEASE)?;
    assert_eq!(visit.access(&old, None)?, 0);
    assert!(visit.contact_access(&old, None).is_err());
    old.sharing[0].contact = Some(ContactAccess::View);
    assert_eq!(visit.contact_access(&old, None)?, 0);
    assert_eq!(std::fs::read_dir(folder.path())?.count(), 0);
    Ok(())
}

#[test]
fn a_restricted_device_reduces_at_once_and_never_raises() -> TestResult {
    let now = Timestamp::UNIX_EPOCH;
    let mut store = released(now)?;
    let AssistantContactResult::View { view } = ask(
        &mut store,
        2,
        &AssistantContactAction::Inspect { after: None },
        now,
    )?
    else {
        return Err("missing contact view".into());
    };
    assert!(view.mode == AssistantContactMode::FollowUps && !view.research_initiative);
    assert_eq!((view.interval_hours, view.weekly_limit), (24, None));
    // The queued event and the standing topic are the same one.
    assert_eq!(view.topics.len(), 1);
    assert!(view.topics[0].label.is_none() && view.next.is_none());

    let expected = store.revision;
    let raise = AssistantContactAction::Preview {
        expected,
        change: PERSONAL,
    };
    assert!(ask(&mut store, 2, &raise, now)? == AssistantContactResult::Protected);
    let same = AssistantContactAction::Reduce {
        expected,
        change: AssistantContactChange::SetInterval { hours: 24 },
    };
    assert!(ask(&mut store, 2, &same, now)? == AssistantContactResult::Unchanged);
    let reserved = AssistantContactAction::Reduce {
        expected,
        change: AssistantContactChange::Mute {
            target: AssistantContactTarget::Topic {
                id: view.topics[0].id.clone(),
            },
        },
    };
    assert!(ask(&mut store, 2, &reserved, now)? == AssistantContactResult::Protected);
    assert_eq!(store.revision, expected);

    let off = AssistantContactAction::Reduce {
        expected,
        change: AssistantContactChange::SetMode {
            mode: AssistantContactMode::Off,
        },
    };
    let applied = AssistantContactResult::Applied {
        revision: expected + 1,
        withdrawn: Some(1),
    };
    assert!(ask(&mut store, 2, &off, now)? == applied);
    assert!(ask(&mut store, 2, &off, now)? == AssistantContactResult::Conflict);
    assert_eq!(store.mode(), ContactMode::Off);
    Ok(())
}

#[test]
fn a_raise_is_bound_to_its_device_change_and_review_time() -> TestResult {
    let now = Timestamp::UNIX_EPOCH;
    let mut store = released(now)?;
    let expected = store.revision;
    let direct = AssistantContactAction::Reduce {
        expected,
        change: AssistantContactChange::SetMode {
            mode: AssistantContactMode::FollowUps,
        },
    };
    store.stop();
    assert!(ask(&mut store, 0, &direct, now)? == AssistantContactResult::Protected);
    store.enabled = true;

    let action = preview(&mut store, 0, PERSONAL, now)?;
    assert!(ask(&mut store, 1, &action, now)? == AssistantContactResult::Protected);
    let mut changed = action.clone();
    if let AssistantContactAction::Apply { change, .. } = &mut changed {
        *change = AssistantContactChange::SetResearch { enabled: true };
    }
    assert!(ask(&mut store, 0, &changed, now)? == AssistantContactResult::Protected);
    let late = now.checked_add(SignedDuration::from_secs(90))?;
    assert!(ask(&mut store, 0, &action, late)? == AssistantContactResult::Protected);
    assert_eq!(store.mode(), ContactMode::FollowUps);

    let applied = AssistantContactResult::Applied {
        revision: expected + 1,
        withdrawn: Some(0),
    };
    assert!(ask(&mut store, 0, &action, now)? == applied);
    assert_eq!(store.mode(), ContactMode::Personal);
    assert!(ask(&mut store, 0, &action, now)? == AssistantContactResult::Conflict);
    let research = AssistantContactChange::SetResearch { enabled: true };
    let research = preview(&mut store, 0, research, now)?;
    assert!(matches!(
        ask(&mut store, 0, &research, now)?,
        AssistantContactResult::Applied { .. }
    ));
    Ok(())
}
