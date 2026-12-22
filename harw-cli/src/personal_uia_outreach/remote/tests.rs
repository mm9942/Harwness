use super::super::tests::{approved, standing, timing};
use super::*;
use crate::personal_uia_grant::Target;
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
