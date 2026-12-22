use std::{num::NonZeroU64, os::unix::fs::PermissionsExt as _};

use harw_ops::proactive::{ContactDecision, ContactKind};
use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantScope, DefinitionRef,
    personal_interaction_item_id,
};
use harw_session_host::AssistantInteractionReceipt;
use harw_types::{NodeId, SessionId, TenantId};
use jiff::SignedDuration;

use super::{
    policy::{Authorization, Effect},
    storage::Journal,
    *,
};
use crate::personal_uia_provision::open_private;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub(super) fn timing(now: Timestamp) -> TestResult<Timing> {
    Ok(Timing {
        zone: "Europe/Berlin".to_owned(),
        quiet_from: "22:00".parse()?,
        quiet_until: "08:00".parse()?,
        interval_hours: 24,
        weekly_limit: 1,
        not_before: None,
        expires_at: now.checked_add(SignedDuration::from_hours(24))?,
    })
}

pub(super) fn approved(fact: &str, now: Timestamp) -> TestResult<Authorization> {
    let expires_at = timing(now)?.expires_at;
    Ok(Authorization {
        topic: Topic {
            space: "ideas".to_owned(),
            fact: fact.to_owned(),
        },
        device: DeviceId::try_from_str("device")?,
        owner: ContentDigest::of(b"owner"),
        instance: digest(&fixture()?.0.instance)?,
        send_revision: NonZeroU64::MIN,
        send_expires_at: expires_at,
        catalog: ContentDigest::of(b"catalog"),
        definition_revision: NonZeroU64::MIN,
        config_revision: NonZeroU64::MIN,
        processor: "pinned".to_owned(),
        persona_revision: 0,
        persona_digest: ContentDigest::of(b"persona"),
        persona_grant_revision: NonZeroU64::MIN,
        fact_revision: 1,
        fact_digest: ContentDigest::of(fact.as_bytes()),
        fact_grant_revision: NonZeroU64::MIN,
        expires_at,
    })
}

#[test]
fn local_quiet_hours_cover_repeated_and_skipped_clocks_and_clip_publication() -> TestResult {
    let now = timestamp("2026-10-25T00:15:00Z")?;
    let mut rule = timing(now)?;
    assert!(rule.quiet(now)? && rule.quiet(timestamp("2026-10-25T01:15:00Z")?)?);
    assert!(!rule.quiet(timestamp("2026-10-25T07:00:00Z")?)?);
    let cutoff = timestamp("2026-10-25T21:00:00Z")?;
    assert_eq!(
        rule.write_deadline(timestamp("2026-10-25T20:59:59.999Z")?)?,
        cutoff
    );
    assert!(rule.write_deadline(cutoff).is_err());
    rule.quiet_from = "02:00".parse()?;
    rule.quiet_until = "02:30".parse()?;
    assert!(rule.quiet(now)? && rule.quiet(timestamp("2026-10-25T01:15:00Z")?)?);
    assert!(!rule.quiet(timestamp("2026-10-25T00:30:00Z")?)?);
    assert!(!rule.quiet(timestamp("2026-03-29T01:00:00Z")?)?);
    rule.zone = "never/a-zone".into();
    assert!(rule.validate_new(now, rule.expires_at).is_err());
    rule.zone = "UTC".into();
    rule.quiet_until = rule.quiet_from;
    assert!(rule.validate_new(now, rule.expires_at).is_err());
    Ok(())
}

#[test]
fn no_default_contact_or_revival_by_unmute_regrant_or_another_device() -> TestResult {
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let mut outbox = Outbox::default();
    assert!(!outbox.enabled && outbox.events.is_empty());
    let first = approved("sketch", now)?;
    let rule = timing(now)?;
    let mut too_late = rule.clone();
    too_late.expires_at = too_late
        .expires_at
        .checked_add(SignedDuration::from_secs(1))?;
    assert!(outbox.issue(first.clone(), too_late, now).is_err());
    let occurrence = outbox.issue(first.clone(), rule.clone(), now)?;
    let index = outbox.index(occurrence)?;
    assert!(outbox.permitted(&outbox.events[index], now)?);
    let until = now.checked_add(SignedDuration::from_secs(20))?;
    outbox.pause(until);
    assert!(!outbox.permitted(&outbox.events[index], now)?);
    assert!(outbox.permitted(&outbox.events[index], until)?);
    outbox.mute(&first.topic)?;
    assert!(matches!(
        outbox.events[index].state,
        State::Suppressed {
            reason: Suppression::Muted
        }
    ));
    let mut second = first.clone();
    second.fact_revision += 1;
    assert!(outbox.issue(second.clone(), rule.clone(), until).is_err());
    outbox.muted.remove(&first.topic.key()?);
    assert!(!outbox.permitted(&outbox.events[index], until)?);
    let mut regrant = first.clone();
    regrant.device = DeviceId::try_from_str("other")?;
    regrant.processor = "new-route".into();
    regrant.send_revision = NonZeroU64::new(2).ok_or("revision")?;
    assert!(outbox.issue(regrant, rule.clone(), until).is_err());
    outbox.issue(second, rule.clone(), until)?;
    outbox.events[1].suppress(Suppression::Withdrawn);
    outbox.issue(approved("guitar", now)?, rule, until)?;
    outbox.stop();
    assert!(!outbox.enabled && outbox.valid());
    assert!(matches!(
        outbox.events[1].state,
        State::Suppressed {
            reason: Suppression::Withdrawn
        }
    ));
    assert!(matches!(
        outbox.events[2].state,
        State::Suppressed {
            reason: Suppression::Stopped
        }
    ));
    Ok(())
}

#[test]
fn interruption_reserves_budget_and_reconciliation_never_reenters_composition() -> TestResult {
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let mut outbox = Outbox::default();
    outbox.issue(approved("sketch", now)?, timing(now)?, now)?;
    let epoch = NonZeroU64::MIN;
    outbox.events[0].attempted_at = Some(now);
    outbox.events[0].state = State::Composing { epoch };
    assert!(outbox.recover(now));
    assert!(!outbox.recover(now));
    assert!(matches!(
        outbox.events[0].state,
        State::Suppressed {
            reason: Suppression::Uncertain
        }
    ));
    let tomorrow = now.checked_add(SignedDuration::from_hours(24))?;
    outbox.issue(approved("guitar", tomorrow)?, timing(tomorrow)?, tomorrow)?;
    assert!(!outbox.permitted(&outbox.events[1], tomorrow)?);
    assert!(!outbox.permitted(&outbox.events[1], now)?);
    let next_week = now.checked_add(SignedDuration::from_hours(168))?;
    assert!(outbox.recover(next_week));
    outbox.issue(approved("piano", next_week)?, timing(next_week)?, next_week)?;
    assert!(outbox.permitted(&outbox.events[2], next_week)?);
    let text_digest = ContentDigest::of(b"a question?");
    outbox.events[2].attempted_at = Some(next_week);
    outbox.events[2].state = State::Publishing { epoch, text_digest };
    assert!(!outbox.recover(next_week));
    assert!(outbox.valid());
    let (record, _) = fixture()?;
    let mut copy: Outbox = serde_json::from_slice(&serde_json::to_vec(&outbox)?)?;
    copy.events[2].reconcile(&record, None)?;
    assert!(matches!(
        copy.events[2].state,
        State::Suppressed {
            reason: Suppression::Uncertain
        }
    ));
    let receipt = AssistantInteractionReceipt {
        id: AssistantInteractionReceipt::event_id(&record, outbox.events[2].occurrence)?,
        sequence: 4,
        recorded_at: next_week,
        text_digest,
    };
    let other = AssistantInteractionReceipt {
        text_digest: ContentDigest::of(b"other"),
        ..receipt.clone()
    };
    assert!(outbox.events[2].reconcile(&record, Some(other)).is_err());
    outbox.events[2].reconcile(&record, Some(receipt))?;
    assert!(outbox.events[2].reconcile(&record, None).is_err());
    assert!(matches!(outbox.events[2].state, State::Published { .. }));
    assert!(!outbox.permitted(&outbox.events[2], next_week)?);
    Ok(())
}

/// Device grant, source disclosures and the rule all stand until revoked.
pub(super) fn standing(fact: &str, now: Timestamp) -> TestResult<(Authorization, Timing)> {
    let mut authorization = approved(fact, now)?;
    authorization.expires_at = Timestamp::MAX;
    authorization.send_expires_at = Timestamp::MAX;
    let mut rule = timing(now)?;
    rule.expires_at = Timestamp::MAX;
    Ok((authorization, rule))
}

#[test]
fn standing_rule_outlives_a_day_and_still_obeys_every_control() -> TestResult {
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let later = now.checked_add(SignedDuration::from_hours(48))?;
    let (authorization, rule) = standing("sketch", now)?;
    let issued = || -> TestResult<Outbox> {
        let mut outbox = Outbox::default();
        outbox.issue(authorization.clone(), rule.clone(), now)?;
        assert!(outbox.valid());
        Ok(serde_json::from_slice(&serde_json::to_vec(&outbox)?)?)
    };
    let mut outbox = issued()?;
    assert!(outbox.valid() && outbox.events[0].timing.expires_at == Timestamp::MAX);
    assert!(!outbox.recover(later));
    assert!(outbox.permitted(&outbox.events[0], later)?);
    let night = later.checked_add(SignedDuration::from_hours(12))?;
    assert!(!outbox.permitted(&outbox.events[0], night)?);
    let resume = later.checked_add(SignedDuration::from_secs(20))?;
    outbox.pause(resume);
    assert!(!outbox.permitted(&outbox.events[0], later)?);
    assert!(outbox.permitted(&outbox.events[0], resume)?);
    outbox.mute(&authorization.topic)?;
    assert!(matches!(
        outbox.events[0].state,
        State::Suppressed {
            reason: Suppression::Muted
        }
    ));
    let mut stopped = issued()?;
    stopped.stop();
    assert!(!stopped.permitted(&stopped.events[0], later)?);
    Ok(())
}

#[test]
fn a_rule_never_outlives_its_authorization_and_a_timed_rule_keeps_its_date() -> TestResult {
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let (open, rule) = standing("sketch", now)?;
    let timed = approved("sketch", now)?;
    let mut outbox = Outbox::default();
    assert!(outbox.issue(timed.clone(), rule.clone(), now).is_err());
    for (expires_at, send_expires_at) in [
        (timed.expires_at, Timestamp::MAX),
        (Timestamp::MAX, timed.send_expires_at),
    ] {
        let bounded = Authorization {
            expires_at,
            send_expires_at,
            ..open.clone()
        };
        assert!(outbox.issue(bounded, rule.clone(), now).is_err());
    }
    assert!(outbox.events.is_empty());
    // A date chosen by the owner holds even when the grants stand longer.
    let rule = timing(now)?;
    let end = rule.expires_at;
    outbox.issue(open, rule, now)?;
    let before = end.checked_sub(SignedDuration::from_secs(1))?;
    assert!(!outbox.recover(before) && outbox.permitted(&outbox.events[0], before)?);
    assert!(!outbox.permitted(&outbox.events[0], end)?);
    assert!(outbox.recover(end));
    Ok(())
}

#[test]
fn an_omitted_deadline_is_standing_and_readable_but_never_skips_the_review_flags() -> TestResult {
    let mut request = Enable {
        topic: Topic {
            space: "ideas".into(),
            fact: "sketch".into(),
        },
        time_zone: "Europe/Berlin".into(),
        quiet_from: "22:00".into(),
        quiet_until: "08:00".into(),
        interval_hours: 24,
        weekly_limit: 3,
        not_before: None,
        expires_at: None,
        low_risk: true,
        allow_canonical_readership: true,
        confirm: None,
    };
    let rule = request.timing()?;
    assert_eq!(rule.expires_at, Timestamp::MAX);
    let shown = readable(&rule);
    assert!(shown["expires_at"].is_null() && shown["until_revoked"] == true);
    request.expires_at = Some("2026-05-01T10:00:00Z".into());
    let rule = request.timing()?;
    assert_eq!(rule.expires_at, timestamp("2026-05-01T10:00:00Z")?);
    assert_eq!(readable(&rule), serde_json::to_value(&rule)?);
    request.expires_at = Some("tomorrow".into());
    assert!(request.timing().is_err());
    request.expires_at = None;
    request.low_risk = false;
    assert!(request.timing().is_err());
    request.low_risk = true;
    request.allow_canonical_readership = false;
    assert!(request.timing().is_err());
    Ok(())
}

pub(super) fn private_directory() -> TestResult<(tempfile::TempDir, File)> {
    let folder = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let directory = open_private(folder.path())?;
    Ok((folder, directory))
}

pub(super) fn fixture() -> TestResult<(PersonalUiaRecord, VerifiedUserMembership)> {
    let member = VerifiedUserMembership {
        user_id: "u_10000000000000000000000000000000".into(),
        tenant: TenantId::try_from_str("tenant")?,
        device: DeviceId::try_from_str("phone")?,
        node: NodeId::try_from_str("client")?,
        key_fingerprint: [1; 32],
        issued_revision: 1,
    };
    let record = PersonalUiaRecord {
        created_at: None,
        lifecycle: Default::default(),
        profile_policy: None,
        instance: AssistantInstanceKey {
            scope: AssistantScope {
                user_id: member.user_id.clone(),
                tenant: member.tenant.clone(),
                issuer: NodeId::try_from_str("server")?,
                issuer_key_fingerprint: [2; 32],
            },
            instance_id: AssistantInstanceId::parse("first")?,
        },
        coordinator_node: NodeId::try_from_str("server")?,
        coordinator_key: [2; 32],
        canonical_session: SessionId::try_from_str("session")?,
        definition: DefinitionRef {
            id: "harwness.agent.fixture-uia@1".into(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"definition"),
        },
        config_revision: NonZeroU64::MIN,
        model_route: None,
    };
    Ok((record, member))
}

#[test]
fn sealed_journal_excludes_second_worker_and_detects_replacement_or_foreign_instance() -> TestResult
{
    let (folder, dir) = private_directory()?;
    let (mut record, _) = fixture()?;
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let mut store = Transaction::<Outbox>::begin(&dir, &record.instance)?;
    assert!(Transaction::<Outbox>::begin(&dir, &record.instance).is_err());
    store
        .data
        .issue(approved("private-sketch", now)?, timing(now)?, now)?;
    store.save()?;
    drop(store);
    assert!(storage::read::<Outbox>(&dir, &record.instance)?.enabled);
    let path = folder.path().join(Outbox::FILE);
    let sealed = std::fs::read(&path)?;
    assert!(!String::from_utf8_lossy(&sealed).contains("private-sketch"));
    let actual = record.instance.clone();
    record.instance.instance_id = AssistantInstanceId::parse("second")?;
    assert!(storage::read::<Outbox>(&dir, &record.instance).is_err());
    std::fs::write(&path, &sealed[..sealed.len() / 2])?;
    assert!(storage::read::<Outbox>(&dir, &actual).is_err());
    Ok(())
}

#[test]
fn repeated_reopen_never_reissues_a_request_or_accepts_another_events_receipt() -> TestResult {
    let (_folder, dir) = private_directory()?;
    let (record, _) = fixture()?;
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let text_digest = ContentDigest::of(b"Where did you go?");
    for publishing in [false, true] {
        let fact = if publishing { "trip" } else { "sketch" };
        let mut store = Transaction::<Outbox>::begin(&dir, &record.instance)?;
        let occurrence = store.data.issue(approved(fact, now)?, timing(now)?, now)?;
        let index = store.data.index(occurrence)?;
        let row = &mut store.data.events[index];
        row.attempted_at = Some(now);
        let epoch = NonZeroU64::MIN;
        row.state = if publishing {
            State::Publishing { epoch, text_digest }
        } else {
            State::Composing { epoch }
        };
        store.save()?;
        drop(store);
        let valid = AssistantInteractionReceipt {
            id: AssistantInteractionReceipt::event_id(&record, occurrence)?,
            sequence: 0,
            recorded_at: now,
            text_digest,
        };
        for restart in 0..3 {
            let mut store = Transaction::<Outbox>::begin(&dir, &record.instance)?;
            assert_eq!(store.data.recover(now), !publishing && restart == 0);
            assert!(
                store
                    .data
                    .issue(approved(fact, now)?, timing(now)?, now)
                    .is_err()
            );
            let row = &mut store.data.events[index];
            assert_eq!(row.attempted_at, Some(now));
            if publishing {
                for bad in [
                    AssistantInteractionReceipt {
                        id: personal_interaction_item_id(occurrence)?,
                        ..valid.clone()
                    },
                    AssistantInteractionReceipt {
                        text_digest: ContentDigest::of(b"wrong"),
                        ..valid.clone()
                    },
                    AssistantInteractionReceipt {
                        recorded_at: row.timing.expires_at,
                        ..valid.clone()
                    },
                    AssistantInteractionReceipt {
                        recorded_at: now.checked_sub(SignedDuration::from_secs(1))?,
                        ..valid.clone()
                    },
                ] {
                    assert!(row.reconcile(&record, Some(bad)).is_err());
                    assert!(matches!(row.state, State::Publishing { .. }));
                }
                if restart == 2 {
                    row.reconcile(&record, Some(valid.clone()))?;
                }
            } else {
                assert!(matches!(
                    row.state,
                    State::Suppressed {
                        reason: Suppression::Uncertain
                    }
                ));
            }
            store.save()?;
        }
    }
    let reopened = storage::read::<Outbox>(&dir, &record.instance)?;
    assert_eq!(reopened.events.len(), 2);
    assert!(matches!(reopened.events[1].state, State::Published { .. }));
    Ok(())
}

/// Recreate the sealed state immediately after a canonical append, before
/// the coordinator persisted its receipt. Never available in production.
pub(crate) fn simulate_receipt_loss(
    dir: &File,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
) -> Result<(), harw_session_host::HostError> {
    let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
    let [row] = store.data.events.as_mut_slice() else {
        return Err(invalid());
    };
    let State::Published { receipt } = &row.state else {
        return Err(invalid());
    };
    row.state = State::Publishing {
        epoch,
        text_digest: receipt.text_digest,
    };
    row.delivery = Default::default();
    store.save()
}

fn quiet(from: &str, until: &str) -> TestResult<Option<Quiet>> {
    Ok(Some(Quiet {
        zone: "Europe/Berlin".into(),
        from: from.parse()?,
        until: until.parse()?,
    }))
}

/// The personal mode with one allowed topic. Nothing is queued.
fn personal(authorization: &Authorization) -> TestResult<Outbox> {
    let mut outbox = Outbox::default();
    outbox.change(Update::Quiet(quiet("22:00", "08:00")?))?;
    outbox.allow(AllowedTopic {
        topic: authorization.topic.clone(),
        device: authorization.device.clone(),
        owner: authorization.owner,
    })?;
    outbox.change(Update::Mode(ContactMode::Personal))?;
    assert!(outbox.valid() && outbox.events.is_empty());
    Ok(outbox)
}

#[test]
fn a_journal_from_before_the_standing_choice_is_written_back_unchanged() -> TestResult {
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let mut outbox = Outbox::default();
    assert_eq!(outbox.mode(), ContactMode::Off);
    outbox.issue(approved("sketch", now)?, timing(now)?, now)?;
    let old = serde_json::to_value(&outbox)?;
    assert!(old.get("standing").is_none() && old["events"][0].get("rule").is_none());
    let loaded: Outbox = serde_json::from_value(old.clone())?;
    assert!(loaded.valid() && loaded.mode() == ContactMode::FollowUps);
    assert_eq!(serde_json::to_value(&loaded)?, old);
    let mut unknown = old;
    unknown["events"][0]["rule"] = json!("anything");
    assert!(serde_json::from_value::<Outbox>(unknown).is_err());
    Ok(())
}

#[test]
fn every_wider_choice_raises_and_needs_its_quiet_hours() -> TestResult {
    let mut outbox = Outbox::default();
    let personal = Update::Mode(ContactMode::Personal);
    assert_eq!(outbox.effect(&personal), Effect::Refused);
    assert_eq!(outbox.effect(&Update::Research(true)), Effect::Refused);
    let follow_ups = Update::Mode(ContactMode::FollowUps);
    assert_eq!(outbox.effect(&follow_ups), Effect::Raises);
    let first = Update::Quiet(quiet("22:00", "08:00")?);
    assert_eq!(outbox.effect(&first), Effect::Reduces);
    outbox.change(first)?;
    assert_eq!(outbox.effect(&personal), Effect::Raises);
    // Research needs contact to be on at all.
    assert_eq!(outbox.effect(&Update::Research(true)), Effect::Refused);
    let before = outbox.revision;
    outbox.change(personal)?;
    assert_eq!(outbox.revision, before + 1);
    outbox.change(Update::Mode(ContactMode::Personal))?;
    assert_eq!(outbox.revision, before + 1);

    for (update, effect) in [
        (Update::Mode(ContactMode::Off), Effect::Reduces),
        (Update::Mode(ContactMode::FollowUps), Effect::Reduces),
        (Update::Research(true), Effect::Raises),
        (Update::Research(false), Effect::Unchanged),
        (Update::Interval(24), Effect::Unchanged),
        (Update::Interval(720), Effect::Reduces),
        (Update::Interval(721), Effect::Refused),
        (Update::Interval(23), Effect::Refused),
        (Update::Weekly(Some(2)), Effect::Reduces),
        (Update::Weekly(Some(8)), Effect::Refused),
        (Update::Quiet(None), Effect::Refused),
        (Update::Quiet(quiet("22:00", "08:00")?), Effect::Unchanged),
        (Update::Quiet(quiet("21:00", "08:00")?), Effect::Reduces),
        (Update::Quiet(quiet("22:00", "07:59")?), Effect::Raises),
        (Update::Quiet(quiet("23:00", "10:00")?), Effect::Raises),
        (Update::Quiet(quiet("08:00", "22:00")?), Effect::Raises),
        (
            Update::Quiet(Some(Quiet {
                zone: "UTC".into(),
                from: "20:00".parse()?,
                until: "12:00".parse()?,
            })),
            Effect::Raises,
        ),
        (
            Update::Quiet(Some(Quiet {
                zone: "never/a-zone".into(),
                from: "20:00".parse()?,
                until: "12:00".parse()?,
            })),
            Effect::Refused,
        ),
    ] {
        assert_eq!(outbox.effect(&update), effect);
    }
    outbox.change(Update::Interval(72))?;
    assert_eq!(outbox.effect(&Update::Interval(48)), Effect::Raises);
    outbox.change(Update::Weekly(Some(2)))?;
    assert_eq!(outbox.effect(&Update::Weekly(None)), Effect::Raises);
    assert_eq!(outbox.effect(&Update::Weekly(Some(3))), Effect::Raises);
    Ok(())
}

#[test]
fn stopping_clears_every_initiative_and_an_approval_brings_back_follow_ups_only() -> TestResult {
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let authorization = approved("sketch", now)?;
    let mut outbox = personal(&authorization)?;
    outbox.change(Update::Research(true))?;
    outbox.stop();
    assert!(outbox.valid() && outbox.mode() == ContactMode::Off);
    outbox.issue(approved("garden", now)?, timing(now)?, now)?;
    assert_eq!(outbox.mode(), ContactMode::FollowUps);
    let standing = outbox.standing.as_ref().ok_or("standing")?;
    assert!(!standing.personal && !standing.research_initiative);
    assert!(standing.quiet.is_some() && standing.topics.len() == 1);
    Ok(())
}

#[test]
fn standing_limits_also_bind_a_single_approval() -> TestResult {
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let mut outbox = Outbox::default();
    let mut rule = timing(now)?;
    rule.weekly_limit = 7;
    outbox.issue(approved("sketch", now)?, rule.clone(), now)?;
    assert!(outbox.permitted(&outbox.events[0], now)?);
    // Noon in Berlin is quiet now, although the approval itself allows it.
    outbox.change(Update::Quiet(quiet("11:00", "13:00")?))?;
    assert!(!outbox.permitted(&outbox.events[0], now)?);
    assert_eq!(
        outbox.assess(&outbox.events[0], true, now)?,
        ContactDecision::QuietHours
    );
    assert!(outbox.write_deadline(0, now).is_err());
    let before = timestamp("2026-05-01T08:59:30Z")?;
    assert_eq!(
        outbox.write_deadline(0, before)?,
        timestamp("2026-05-01T09:00:00Z")?
    );

    let earlier = now.checked_sub(SignedDuration::from_hours(36))?;
    let mut outbox = Outbox::default();
    outbox.issue(approved("piano", earlier)?, timing(earlier)?, earlier)?;
    outbox.events[0].attempted_at = Some(earlier);
    outbox.events[0].suppress(Suppression::NoOpening);
    outbox.issue(approved("sketch", now)?, rule, now)?;
    assert!(outbox.permitted(&outbox.events[1], now)?);
    outbox.change(Update::Interval(48))?;
    assert!(!outbox.permitted(&outbox.events[1], now)?);
    assert_eq!(
        outbox.assess(&outbox.events[1], true, now)?,
        ContactDecision::Cooldown
    );
    outbox.change(Update::Interval(24))?;
    outbox.change(Update::Weekly(Some(1)))?;
    assert!(!outbox.permitted(&outbox.events[1], now)?);
    Ok(())
}

#[test]
fn an_approval_until_revoked_passes_the_policy_and_every_control_still_refuses_it() -> TestResult {
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let later = now.checked_add(SignedDuration::from_hours(24 * 30))?;
    let (authorization, rule) = standing("sketch", now)?;
    let mut outbox = Outbox::default();
    outbox.issue(authorization.clone(), rule, now)?;
    let decide = |outbox: &Outbox, free| outbox.assess(&outbox.events[0], free, later);
    assert_eq!(decide(&outbox, true)?, ContactDecision::Eligible);
    assert_eq!(decide(&outbox, false)?, ContactDecision::Unanswered);
    outbox.pause(later.checked_add(SignedDuration::from_secs(1))?);
    assert_eq!(decide(&outbox, true)?, ContactDecision::Paused);
    outbox.paused_until = None;
    outbox.muted.insert(authorization.topic.key()?);
    assert_eq!(decide(&outbox, true)?, ContactDecision::ExcludedTopic);
    outbox.muted.clear();
    outbox.events[0].timing.not_before = Some(later.checked_add(SignedDuration::from_secs(1))?);
    assert_eq!(decide(&outbox, true)?, ContactDecision::TooEarly);
    outbox.stop();
    assert_eq!(decide(&outbox, true)?, ContactDecision::Disabled);
    Ok(())
}

#[test]
fn a_proposal_needs_its_mode_topic_source_and_current_policy() -> TestResult {
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let authorization = approved("sketch", now)?;
    let mut outbox = personal(&authorization)?;
    let kind = ContactKind::PersonalConversation;
    let candidate = outbox.candidate(&authorization, kind, now)?;

    let mut stale = candidate.clone();
    stale.revision += 1;
    assert_eq!(
        outbox.propose(&stale, &authorization, true, now)?,
        ContactDecision::StaleScopeOrPolicy
    );
    let mut foreign = candidate.clone();
    foreign.source = ContentDigest::of(b"another fact");
    assert_eq!(
        outbox.propose(&foreign, &authorization, true, now)?,
        ContactDecision::SourceNotAuthorized
    );
    let mut agreed = candidate.clone();
    agreed.kind = ContactKind::AgreedFollowUp;
    assert_eq!(
        outbox.propose(&agreed, &authorization, true, now)?,
        ContactDecision::SourceNotAuthorized
    );
    let other = approved("garden", now)?;
    let unlisted = outbox.candidate(&other, kind, now)?;
    assert_eq!(
        outbox.propose(&unlisted, &other, true, now)?,
        ContactDecision::ExcludedTopic
    );
    assert_eq!(
        outbox.propose(&candidate, &authorization, false, now)?,
        ContactDecision::Unanswered
    );
    let research = outbox.candidate(&authorization, ContactKind::ResearchFinding, now)?;
    assert_eq!(
        outbox.propose(&research, &authorization, true, now)?,
        ContactDecision::SourceNotAuthorized
    );
    assert!(outbox.events.is_empty());

    for mode in [ContactMode::FollowUps, ContactMode::Off] {
        let mut reduced = personal(&authorization)?;
        reduced.change(Update::Mode(mode))?;
        let candidate = reduced.candidate(&authorization, kind, now)?;
        assert_ne!(
            reduced.propose(&candidate, &authorization, true, now)?,
            ContactDecision::Eligible
        );
        assert!(reduced.events.is_empty() && !reduced.may_open(now)?);
    }

    assert!(outbox.may_open(now)?);
    let revision = outbox.revision;
    assert_eq!(
        outbox.propose(&candidate, &authorization, true, now)?,
        ContactDecision::Eligible
    );
    assert!(outbox.valid() && outbox.revision == revision && !outbox.may_open(now)?);
    assert!(outbox.events[0].rule == Some(Rule::Personal));
    assert!(outbox.permitted(&outbox.events[0], now)?);
    assert_eq!(
        outbox.propose(&candidate, &authorization, true, now)?,
        ContactDecision::Duplicate
    );
    Ok(())
}

#[test]
fn leaving_a_choice_withdraws_only_what_that_choice_queued() -> TestResult {
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let authorization = approved("sketch", now)?;
    let mut outbox = personal(&authorization)?;
    outbox.change(Update::Research(true))?;
    outbox.issue(approved("garden", now)?, timing(now)?, now)?;
    let finding = outbox.candidate(&authorization, ContactKind::ResearchFinding, now)?;
    assert_eq!(
        outbox.propose(&finding, &authorization, true, now)?,
        ContactDecision::Eligible
    );
    assert_eq!(outbox.change(Update::Mode(ContactMode::FollowUps))?, 0);
    assert_eq!(outbox.change(Update::Research(false))?, 1);
    assert!(outbox.events[0].state.cancellable() && !outbox.events[1].state.cancellable());

    let mut outbox = personal(&authorization)?;
    let candidate = outbox.candidate(&authorization, ContactKind::PersonalConversation, now)?;
    outbox.propose(&candidate, &authorization, true, now)?;
    outbox.issue(approved("garden", now)?, timing(now)?, now)?;
    outbox.disallow(&authorization.topic);
    assert!(!outbox.events[0].state.cancellable() && outbox.events[1].state.cancellable());
    assert!(!outbox.may_open(now)?);
    // A publication may already be durable. It is never touched.
    outbox.events[1].attempted_at = Some(now);
    outbox.events[1].state = State::Publishing {
        epoch: NonZeroU64::MIN,
        text_digest: ContentDigest::of(b"text"),
    };
    assert_eq!(outbox.change(Update::Mode(ContactMode::Off))?, 0);
    assert!(matches!(outbox.events[1].state, State::Publishing { .. }));
    Ok(())
}

#[test]
fn a_fruitless_search_waits_and_a_changed_choice_starts_a_new_one() -> TestResult {
    let now = timestamp("2026-05-01T10:00:00Z")?;
    let mut outbox = personal(&approved("sketch", now)?)?;
    outbox.considered(now);
    let soon = now.checked_add(SignedDuration::from_secs(20))?;
    assert!(!outbox.may_open(soon)?);
    assert!(outbox.may_open(now.checked_add(SignedDuration::from_hours(1))?)?);
    outbox.change(Update::Interval(48))?;
    assert!(outbox.may_open(soon)?);
    // Late evening in Berlin.
    assert!(!outbox.may_open(timestamp("2026-05-01T21:00:00Z")?)?);
    outbox.mute(&approved("sketch", now)?.topic)?;
    assert!(!outbox.may_open(soon)?);
    Ok(())
}

#[test]
fn one_call_may_set_quiet_hours_and_raise_but_needs_a_review() -> TestResult {
    let mut request = ModeArgs {
        mode: Some(Mode::Personal),
        research: Some(Switch::On),
        interval_hours: Some(48),
        weekly_limit: None,
        time_zone: Some("Europe/Berlin".into()),
        quiet_from: Some("22:00".into()),
        quiet_until: Some("08:00".into()),
        allow_kind: Vec::new(),
        stop_kind: Vec::new(),
        confirm: None,
    };
    let mut outbox = Outbox::default();
    let change = outbox.revise(request.updates()?)?;
    assert!(change.changed && change.raises && outbox.valid());
    assert_eq!((outbox.mode(), outbox.revision), (ContactMode::Personal, 0));
    let record = fixture()?.0;
    let review = policy_review("default", (1, 2), &record, 0, &outbox)?;
    assert!(accepted(Some(&review), &review)? && !accepted(None, &review)?);
    outbox.change(Update::Interval(72))?;
    let other = policy_review("default", (1, 2), &record, 0, &outbox)?;
    assert!(accepted(Some(&review), &other).is_err());

    request.mode = Some(Mode::FollowUps);
    request.research = Some(Switch::Off);
    request.interval_hours = None;
    let change = outbox.revise(request.updates()?)?;
    assert!(change.changed && !change.raises);
    request.quiet_from = Some("late".into());
    assert!(request.updates().is_err());
    Ok(())
}
