use super::*;
use harw_knowledge::workbench::assistant::NoteRef;
use harw_ops::workbench::agenda::{
    Binding, Plan, Recurrence, RecurrenceEnd, RecurrenceRule, Status,
};
use harw_session_store::TriggerKey;
use harw_types::{DeviceId, TenantId};
use std::{fs, os::unix::fs::PermissionsExt as _};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn fixture(root: &Path, now: Timestamp, epoch: u64) -> TestResult<Occurrence> {
    let candidate = TriggerSchedule {
        key: TriggerKey {
            tenant: TenantId::try_from_str("tenant")?,
            instance: WorkId::try_from_str("instance")?,
            trigger: WorkId::try_from_str("reviewed-source")?,
        },
        fence: TriggerFence {
            owner_epoch: epoch,
            trigger_revision: 1,
            grant_revision: 4,
        },
        source: ContentDigest::of(b"note"),
        source_revision: 1,
        approval: ContentDigest::of(b"review"),
        due_at: Some(now),
    };
    let (triggers, jobs, schedule) = current_schedule(root, candidate)?;
    let draft = job(
        &schedule,
        ContentDigest::of(b"scope"),
        ContentDigest::of(b"owner"),
        Reservation {
            due_at: now,
            reserved_at: now,
            revision: 1,
        },
        &Action::Research {
            url: "https://docs.rs/example/".into(),
            term: "version".into(),
            source_turn: None,
            interval_seconds: 300,
            max_runs: 2,
            notify_changes: false,
        },
    )?;
    Ok(Occurrence {
        triggers,
        jobs,
        schedule,
        draft,
    })
}

#[test]
fn crash_at_job_ack_or_publication_replays_the_same_sealed_result() -> TestResult {
    let root = tempfile::tempdir()?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
    let dir = File::open(root.path())?;
    let now = Timestamp::now();
    let first = fixture(root.path(), now, 1)?;
    first.triggers.create(&first.schedule)?;
    first
        .triggers
        .commit_due(&first.schedule, &first.draft, now)?;
    first.jobs.admit(&first.draft)?;
    let work = first.draft.job.id.clone();
    drop(first);
    let second = fixture(root.path(), now, 2)?;
    let pending = second.admit(now)?;
    assert_eq!(pending.job.id, work);
    let claim = second.jobs.claim_exact(
        &pending,
        &ClaimRequest {
            worker_id: "one".into(),
            lease_ttl: LEASE,
            now,
        },
    )?;
    let attempt = Attempt {
        token: claim.token,
        epoch: NonZeroU64::MIN,
        reservation: Reservation {
            due_at: now,
            reserved_at: now,
            revision: 1,
        },
        started_at: now,
        previous_wall: SignedDuration::ZERO,
        tokens: 0,
    };
    let body = "Version 2 at the new location";
    let measured = harw_ops::workbench::agenda::measure(
        "https://docs.rs/example/",
        "version",
        now,
        "text/plain",
        None,
        ContentDigest::of(body.as_bytes()),
        body,
    )
    .map_err(|_| "valid sample rejected")?;
    let result = Observation::Measured(measured);
    second.complete(&dir, &attempt, result.clone(), Timestamp::MAX)?;
    drop(second);
    let third = fixture(root.path(), now, 3)?;
    let terminal = third.admit(Timestamp::now())?;
    assert_eq!(terminal.job.state, JobState::Completed);
    assert_eq!(terminal.job.usage.tool_calls, 1);
    assert_eq!(third.receipt(&dir, &terminal)?.observation, result);
    assert_eq!(third.jobs.list(&Default::default())?.jobs.len(), 1);
    let wire = serde_json::to_string(&terminal)?;
    assert!(!wire.contains("docs.rs"));
    assert!(!wire.contains("Version 2"));
    assert!(
        third
            .jobs
            .claim(
                &work,
                &ClaimRequest {
                    worker_id: "duplicate".into(),
                    lease_ttl: LEASE,
                    now,
                }
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn reissue_only_an_unadmitted_old_epoch_and_reject_payload_collision() -> TestResult {
    let root = tempfile::tempdir()?;
    let now = Timestamp::now();
    let first = fixture(root.path(), now, 1)?;
    first.triggers.create(&first.schedule)?;
    first
        .triggers
        .commit_due(&first.schedule, &first.draft, now)?;
    let second = fixture(root.path(), now, 2)?;
    assert_eq!(second.schedule.fence.owner_epoch, 2);
    assert_ne!(second.draft.job.id, first.draft.job.id);
    let job = second.admit(now)?;
    assert!(first.admit(now).is_err());
    assert_eq!(second.jobs.list(&Default::default())?.jobs.len(), 1);
    let mut conflicting = fixture(root.path(), now, 2)?;
    conflicting.draft.input = json!({"effect": "wider"});
    assert!(conflicting.admit(now).is_err());
    assert_eq!(second.jobs.get(&job.job.id)?, job);
    Ok(())
}

fn reserved_entry(now: Timestamp) -> TestResult<Entry> {
    Ok(Entry {
        plan: Plan {
            id: WorkId::try_from_str("water")?,
            source: NoteRef {
                id: WorkId::try_from_str("note")?,
                revision: 1,
                receipt: ContentDigest::of(b"note"),
            },
            action: Action::Reminder,
            due_at: now,
            timezone: "UTC".into(),
            expires_at: now.checked_add(SignedDuration::from_hours(240))?,
            recurrence: None,
            quiet_hours: None,
        },
        binding: Binding {
            device: DeviceId::try_from_str("device-a")?,
            enrollment: 1,
            grant_revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"credential"),
        },
        approval: ContentDigest::of(b"review"),
        approved_at: now,
        revision: 1,
        status: Status::Scheduled,
        next_due: Some(now),
        reservation: Some(Reservation {
            due_at: now,
            reserved_at: now,
            revision: 1,
        }),
        runs: Vec::new(),
        anchor: None,
        detached: None,
        requests: Vec::new(),
    })
}

#[test]
fn a_recurring_occurrence_is_its_anchor_and_a_single_one_keeps_its_old_key() -> TestResult {
    let now = Timestamp::now();
    let scope = ContentDigest::of(b"scope");
    let key = |row: &Entry| -> TestResult<ContentDigest> {
        let reserved = row.reservation.ok_or("missing reservation")?;
        Ok(occurrence_digest(scope, row, reserved)?)
    };
    let single = reserved_entry(now)?;
    let legacy = serde_json::to_vec(&(
        "harw.personal-uia.notebook.occurrence/v1",
        scope,
        "water",
        1_u64,
        now,
    ))?;
    assert_eq!(key(&single)?, ContentDigest::of(&legacy));

    let mut recurring = single.clone();
    recurring.plan.recurrence = Some(Recurrence {
        rule: RecurrenceRule::Daily {},
        wall_time: "09:00".parse()?,
        timezone: "UTC".into(),
        end: RecurrenceEnd::Count { runs: 3 },
        jitter_seconds: 0,
    });
    // A rule without its anchor has no provable occurrence.
    assert!(key(&recurring).is_err());
    recurring.anchor = Some(now);
    let first = key(&recurring)?;
    assert_ne!(first, key(&single)?);

    let mut moved = recurring.clone();
    let later = now.checked_add(SignedDuration::from_secs(600))?;
    moved.revision = 4;
    moved.next_due = Some(later);
    moved.reservation = Some(Reservation {
        due_at: later,
        reserved_at: later,
        revision: 4,
    });
    assert_eq!(key(&moved)?, first);

    let mut next = recurring.clone();
    next.anchor = Some(now.checked_add(SignedDuration::from_hours(24))?);
    assert_ne!(key(&next)?, first);
    let mut renewed = recurring.clone();
    renewed.approval = ContentDigest::of(b"another review");
    assert_ne!(key(&renewed)?, first);
    let mut inconsistent = single;
    inconsistent.anchor = Some(now);
    assert!(key(&inconsistent).is_err());
    Ok(())
}

#[test]
fn each_step_of_a_research_has_its_own_key_that_survives_a_restart() -> TestResult {
    let now = Timestamp::now();
    let scope = ContentDigest::of(b"scope");
    let key = |row: &Entry| -> TestResult<ContentDigest> {
        let reserved = row.reservation.ok_or("missing reservation")?;
        Ok(occurrence_digest(scope, row, reserved)?)
    };
    let mut row = reserved_entry(now)?;
    row.plan.action = Action::Survey {
        topic: WorkId::try_from_str("topic")?,
        search_host: "search.example.org".into(),
        processor: ContentDigest::of(b"route"),
        only_changes: true,
        records: Vec::new(),
    };
    let first = key(&row)?;
    assert_eq!(first, key(&row.clone())?);
    if let Some(reserved) = &mut row.reservation {
        reserved.reserved_at = now.checked_add(SignedDuration::from_secs(1))?;
    }
    assert_ne!(first, key(&row)?);
    if let Some(reserved) = &mut row.reservation {
        reserved.reserved_at = now;
    }
    row.approval = ContentDigest::of(b"another review");
    assert_ne!(first, key(&row)?);
    Ok(())
}
