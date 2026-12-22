use std::{num::NonZeroU64, os::unix::fs::PermissionsExt as _};

use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantScope, DefinitionRef,
    personal_interaction_item_id,
};
use harw_session_host::AssistantInteractionReceipt;
use harw_types::{NodeId, SessionId, TenantId};
use jiff::SignedDuration;

use super::{policy::Authorization, storage::Journal, *};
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
