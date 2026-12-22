use super::*;
use harw_session_store::TriggerKey;
use harw_types::TenantId;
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
