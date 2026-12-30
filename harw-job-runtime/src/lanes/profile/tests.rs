use super::*;
use crate::{
    Budget, Job, JobOutcome, JobScope, RetryPolicy,
    lanes::write_limit as set_limit,
    test_support::{TestError, TestResult, ctx},
};
use harw_job_store::mechanics;
use harw_types::{ApprovalActor, TenantId, WorkspaceId};
use jiff::SignedDuration;

const HOLDER: &str = "profile-test";
const DEFAULTS: [usize; 2] = [2, 1];

fn ready(records: &Records, id: &str, kind: &str) -> TestResult<StoredJob> {
    let now = Timestamp::now();
    let mut job = Job::new(
        WorkId::from_str(id),
        JobKind::Custom(kind.to_owned()),
        Budget::unbounded(),
        RetryPolicy {
            max_attempts: 1,
            base_delay: SignedDuration::from_secs(1),
            factor: 1.0,
            max_delay: SignedDuration::from_secs(1),
            jitter: 0.0,
        },
        now,
    );
    job.mark_ready(now).map_err(ctx("ready"))?;
    let row = StoredJob {
        job,
        scope: JobScope::new(
            TenantId::from_str("tenant"),
            WorkspaceId::from_str("workspace"),
            ApprovalActor::Operator { id: "local".into() },
        ),
        input: serde_json::json!({"request":"fixture only"}),
        submitted_at: now,
        not_before: now,
        lease: None,
        lease_epoch: 0,
        completion: None,
        cancellation: None,
        revision: 0,
        trace: None,
    };
    records.create(&row).map_err(ctx("create"))?;
    Ok(row)
}

fn reserve(root: &Path, job: &StoredJob) -> TestResult<Option<ProfileAdmission>> {
    ProfileAdmission::reserve(root, DEFAULTS, job, HOLDER, |_| Ok(false)).map_err(ctx("reserve"))
}

fn claim(records: &Records, job: &StoredJob) -> TestResult<JobClaim> {
    records
        .update_locked(job.job.id.as_str(), |current| {
            mechanics::claim(
                current,
                HOLDER,
                SignedDuration::from_secs(300),
                Timestamp::now(),
                "nonce".into(),
            )
        })
        .map_err(ctx("claim"))
}

struct Running {
    claim: JobClaim,
    permit: ProfilePermit,
}

fn run(root: &Path, records: &Records, job: &StoredJob) -> TestResult<Running> {
    let held = reserve(root, job)?.ok_or(TestError::Missing("admission"))?;
    let claim = claim(records, job)?;
    let permit = held.activate(&claim).map_err(ctx("activate"))?;
    Ok(Running { claim, permit })
}

fn finish(records: &Records, running: Running) -> TestResult {
    let Running { claim, permit } = running;
    records
        .update_locked(claim.job.id.as_str(), |current| {
            mechanics::complete(
                current,
                &claim.token,
                Timestamp::now(),
                JobOutcome::Succeeded {
                    result: serde_json::Value::Null,
                },
            )
        })
        .map_err(ctx("finish"))?;
    drop(permit);
    Ok(())
}

fn counts(root: &Path, lane: &str) -> TestResult<(usize, usize, usize)> {
    let status = read_status_checked(root)
        .map_err(ctx("status"))?
        .into_iter()
        .find(|s| s.lane == lane)
        .ok_or(TestError::Missing("lane"))?;
    Ok((status.limit, status.in_use, status.available))
}

#[test]
fn shared_capacity_drains_raises_and_counts_all_consumers() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("temp"))?;
    let root = temp.path();
    let records = Records::create_ambient(root).map_err(ctx("open"))?;
    let a = ready(&records, "a", "work_driver")?;
    let b = ready(&records, "b", "intent_cycle")?;
    let c = ready(&records, "c", "work_driver")?;
    let d = ready(&records, "d", "work_driver")?;
    let memory = ready(&records, "memory", "retention_sweep")?;
    let first = run(root, &records, &a)?;
    let second = run(root, &records, &b)?;
    let independent = run(root, &records, &memory)?;
    assert_eq!(counts(root, LANE_MEMORY)?, (1, 1, 0));
    assert_eq!(counts(root, LANE_WORK_DRIVER)?, (2, 2, 0));
    assert!(reserve(root, &c)?.is_none());
    set_limit(root, LANE_WORK_DRIVER, 1).map_err(ctx("lower"))?;
    assert_eq!(counts(root, LANE_WORK_DRIVER)?, (1, 2, 0));
    finish(&records, first)?;
    assert_eq!(counts(root, LANE_WORK_DRIVER)?, (1, 1, 0));
    assert!(reserve(root, &c)?.is_none());
    set_limit(root, LANE_WORK_DRIVER, 2).map_err(ctx("raise"))?;
    assert_eq!(counts(root, LANE_WORK_DRIVER)?, (2, 1, 1));
    let third = run(root, &records, &c)?;
    assert!(reserve(root, &d)?.is_none());
    assert_eq!(records.load("d").map_err(ctx("d"))?, d);
    finish(&records, second)?;
    finish(&records, third)?;
    finish(&records, independent)?;
    assert_eq!(counts(root, LANE_WORK_DRIVER)?, (2, 0, 2));
    Ok(())
}

#[test]
fn interrupted_before_claim_frees_capacity_but_running_lease_stays_charged() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("temp"))?;
    let root = temp.path();
    let records = Records::create_ambient(root).map_err(ctx("open"))?;
    let job = ready(&records, "work", "work_driver")?;
    let next = ready(&records, "next", "work_driver")?;
    let exclusive = records.lock(COMPATIBILITY_LOCK).map_err(ctx("v1 owner"))?;
    assert!(reserve(root, &job)?.is_none());
    drop(exclusive);
    let held = reserve(root, &job)?.ok_or(TestError::Missing("initial slot"))?;
    assert!(records.lock(COMPATIBILITY_LOCK).is_err());
    drop(held);
    assert_eq!(counts(root, LANE_WORK_DRIVER)?, (2, 0, 2));
    let running = run(root, &records, &job)?;
    assert!(reserve(root, &job)?.is_none());
    let row = records.load("work").map_err(ctx("snapshot"))?;
    assert!(!abandoned_charge(root, &row).map_err(ctx("held"))?);
    drop(running.permit);
    assert!(abandoned_charge(root, &row).map_err(ctx("abandoned"))?);
    set_limit(root, LANE_WORK_DRIVER, 1).map_err(ctx("lower"))?;
    assert_eq!(counts(root, LANE_WORK_DRIVER)?, (1, 1, 0));
    assert!(reserve(root, &next)?.is_none());
    let mut calls = 0;
    refresh_profile(root, DEFAULTS, |_| {
        calls += 1;
        Ok(true)
    })
    .map_err(ctx("reopen"))?;
    assert_eq!(calls, 0);
    assert_eq!(
        records.load("work").map_err(ctx("running"))?.job.state,
        JobState::Running
    );
    Ok(())
}

#[test]
fn current_slot_requires_the_exact_persisted_token_without_disclosing_it() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("temp"))?;
    let root = temp.path();
    let records = Records::create_ambient(root).map_err(ctx("open"))?;
    let row = ready(&records, "token-proof", "work_driver")?;
    let running = run(root, &records, &row)?;
    let nonce = &running.claim.token.nonce;
    let bytes = records
        .read_control(USAGE, MAX_STATE)
        .map_err(ctx("index"))?
        .ok_or(TestError::Missing("index"))?;
    assert!(!String::from_utf8_lossy(&bytes).contains(nonce.as_str()));
    drop(running.permit);
    records
        .update_locked(row.job.id.as_str(), |current| {
            let lease = current
                .lease
                .as_mut()
                .ok_or_else(|| StoreError::Io(malformed()))?;
            lease.nonce = "different-at-same-epoch".into();
            Ok::<(), StoreError>(())
        })
        .map_err(ctx("changed nonce"))?;
    let mut calls = 0;
    assert!(
        refresh_profile(root, DEFAULTS, |_| {
            calls += 1;
            Ok(true)
        })
        .is_err()
    );
    assert_eq!(calls, 0);
    assert!(read_status_checked(root).is_err());
    let next = ready(&records, "next", "work_driver")?;
    assert!(reserve(root, &next).is_err());
    assert_eq!(records.load("next").map_err(ctx("unchanged"))?, next);
    Ok(())
}

#[test]
fn active_profile_permit_binds_exact_original_claim_without_granting_a_lease() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("temp"))?;
    let root = temp.path();
    let records = Records::create_ambient(root).map_err(ctx("open"))?;
    let row = ready(&records, "bound-permit", "work_driver")?;
    let running = run(root, &records, &row)?;
    assert!(running.permit.matches_activated_claim(&running.claim));
    let mut wrong = running.claim.clone();
    wrong.scope = JobScope::new(
        TenantId::from_str("tenant"),
        WorkspaceId::from_str("other-workspace"),
        ApprovalActor::Operator { id: "local".into() },
    );
    assert!(!running.permit.matches_activated_claim(&wrong));
    wrong = running.claim.clone();
    wrong.lease.nonce = "other-nonce".into();
    wrong.token = wrong.lease.token();
    assert!(!running.permit.matches_activated_claim(&wrong));
    wrong = running.claim.clone();
    wrong.lease.holder = "other-worker".into();
    assert!(!running.permit.matches_activated_claim(&wrong));
    wrong = running.claim.clone();
    wrong.job.kind = JobKind::Custom("intent_cycle".into());
    assert!(!running.permit.matches_activated_claim(&wrong));
    let other_row = ready(&records, "other-bound-permit", "work_driver")?;
    let other = run(root, &records, &other_row)?;
    assert!(!running.permit.matches_activated_claim(&other.claim));
    assert!(!other.permit.matches_activated_claim(&running.claim));
    finish(&records, other)?;
    finish(&records, running)?;
    assert_eq!(counts(root, LANE_WORK_DRIVER)?, (2, 0, 2));
    Ok(())
}

#[test]
fn matching_id_and_epoch_from_another_store_cannot_activate_a_reservation() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("temp"))?;
    let root = temp.path();
    let records = Records::create_ambient(root).map_err(ctx("open"))?;
    let second = Records::create_ambient(&root.join("other")).map_err(ctx("second"))?;
    let row = ready(&records, "same-id", "work_driver")?;
    let duplicate = ready(&second, "same-id", "work_driver")?;
    let seat = reserve(root, &row)?.ok_or(TestError::Missing("admission"))?;
    let other = claim(&second, &duplicate)?;
    assert!(seat.activate(&other).is_err());
    assert_eq!(counts(root, LANE_WORK_DRIVER)?, (2, 0, 2));
    assert_eq!(records.load("same-id").map_err(ctx("unchanged"))?, row);
    Ok(())
}

#[test]
fn imported_foreign_lease_never_gives_a_new_worker_expiry_authority() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("temp"))?;
    let root = temp.path();
    let records = Records::create_ambient(root).map_err(ctx("open"))?;
    let other = ready(&records, "foreign", "intent_cycle")?;
    records
        .update_locked(other.job.id.as_str(), |row| {
            let start = row
                .not_before
                .checked_sub(SignedDuration::from_secs(120))
                .map_err(|error| StoreError::Io(io::Error::other(error)))?;
            row.not_before = start;
            row.submitted_at = start;
            row.job.created_at = start;
            mechanics::claim(
                row,
                "other",
                SignedDuration::from_secs(30),
                start,
                "foreign-nonce".into(),
            )
        })
        .map_err(ctx("old claim"))?;
    let observed = records.load("foreign").map_err(ctx("before"))?;
    let mut calls = 0;
    refresh_profile(root, DEFAULTS, |_| {
        calls += 1;
        Ok(true)
    })
    .map_err(ctx("reopen"))?;
    assert_eq!(calls, 0);
    assert_eq!(records.load("foreign").map_err(ctx("after"))?, observed);
    assert!(!abandoned_charge(root, &observed).map_err(ctx("foreign"))?);
    assert_eq!(counts(root, LANE_WORK_DRIVER)?, (2, 0, 2));
    Ok(())
}

#[test]
fn overrides_and_reservations_fail_closed_on_damaged_or_ambiguous_documents() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("temp"))?;
    let root = temp.path();
    let records = Records::create_ambient(root).map_err(ctx("open"))?;
    let job = ready(&records, "work", "work_driver")?;
    for bytes in [
        r#"{"work_driver":0}"#,
        r#"{"work_driver":null}"#,
        r#"{"memory":257}"#,
        r#"{"work_driver":1,"work_driver":2}"#,
        r#"{"unknown":1}"#,
        "{",
    ] {
        records
            .write_control(LIMITS, bytes.as_bytes())
            .map_err(ctx("invalid limits"))?;
        assert!(read_limits_checked(root).is_err());
        assert!(set_limit(root, LANE_MEMORY, 1).is_err());
        assert!(reserve(root, &job).is_err());
        assert_eq!(records.load("work").map_err(ctx("unchanged"))?, job);
    }
    records
        .write_control(LIMITS, b"{}")
        .map_err(ctx("clear limits"))?;
    records
        .write_control(USAGE, b"{}")
        .map_err(ctx("invalid state"))?;
    assert!(read_status_checked(root).is_err());
    assert!(reserve(root, &job).is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn lane_limit_symlink_is_neither_followed_nor_replaced() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("temp"))?;
    let root = temp.path();
    std::fs::write(root.join("elsewhere"), b"{}").map_err(ctx("other"))?;
    std::os::unix::fs::symlink("elsewhere", root.join("lane-limits.json")).map_err(ctx("link"))?;
    assert!(read_limits_checked(root).is_err());
    assert!(set_limit(root, LANE_WORK_DRIVER, 3).is_err());
    assert!(root.join("lane-limits.json").is_symlink());
    assert_eq!(
        std::fs::read(root.join("elsewhere")).map_err(ctx("other unchanged"))?,
        b"{}"
    );
    Ok(())
}

#[cfg(unix)]
mod paired_jobs {
    use super::*;

    const KIND: &str = "app-adapter.private-translate.v1";

    fn seat(root: &Path, private: &Records, job: &StoredJob) -> TestResult<ProfileAdmission> {
        ProfileAdmission::reserve_paired(root, [1, 1], private, job, HOLDER, |_| Ok(false))
            .map_err(ctx("private reserve"))?
            .ok_or(TestError::Missing("private seat"))
    }

    #[test]
    fn private_claim_and_ordinary_worker_share_one_limit() -> TestResult {
        let profile = tempfile::tempdir().map_err(ctx("profile"))?;
        let private = tempfile::tempdir().map_err(ctx("private"))?;
        let root = profile.path();
        let ordinary = Records::create_ambient(root).map_err(ctx("ordinary"))?;
        let jobs = Records::create_ambient(private.path()).map_err(ctx("app"))?;
        let app = ready(&jobs, "paired", KIND)?;
        let other = ready(&ordinary, "ordinary", "work_driver")?;
        assert!(reserve(root, &app).is_err());
        assert!(ProfileAdmission::reserve_paired(
            root, DEFAULTS, &jobs, &other, HOLDER, |_| Ok(false),
        ).is_err());
        let admission = seat(root, &jobs, &app)?;
        let token = claim(&jobs, &app)?;
        let permit = admission.activate(&token).map_err(ctx("activate"))?;
        assert_eq!(counts(root, LANE_WORK_DRIVER)?, (1, 1, 0));
        assert!(reserve(root, &other)?.is_none());
        finish(&jobs, Running { claim: token, permit })?;
        assert_eq!(counts(root, LANE_WORK_DRIVER)?, (1, 0, 1));
        assert!(reserve(root, &other)?.is_some());
        Ok(())
    }

    #[test]
    fn same_id_in_another_store_never_activates_or_releases_the_charge() -> TestResult {
        let profile = tempfile::tempdir().map_err(ctx("profile"))?;
        let a = tempfile::tempdir().map_err(ctx("first"))?;
        let b = tempfile::tempdir().map_err(ctx("second"))?;
        let root = profile.path();
        let first = Records::create_ambient(a.path()).map_err(ctx("app"))?;
        let second = Records::create_ambient(b.path()).map_err(ctx("other app"))?;
        let job = ready(&first, "same-id", KIND)?;
        second.create(&job).map_err(ctx("same row"))?;
        let held = seat(root, &first, &job)?;
        assert!(held.activate(&claim(&second, &job)?).is_err());
        let held = seat(root, &first, &job)?;
        let token = claim(&first, &job)?;
        let permit = held.activate(&token).map_err(ctx("activate"))?;
        drop(permit);
        let observed = first.load("same-id").map_err(ctx("private row"))?;
        assert!(!abandoned_charge(root, &observed).map_err(ctx("ordinary recovery"))?);
        let ordinary = Records::create_ambient(root).map_err(ctx("ordinary"))?;
        let unrelated = ready(&ordinary, "same-id", "work_driver")?;
        ProfileAdmission::reconcile_paired(root, &second).map_err(ctx("wrong store"))?;
        refresh_profile(root, [1, 1], |_| Ok(true)).map_err(ctx("profile only"))?;
        assert_eq!(counts(root, LANE_WORK_DRIVER)?, (1, 1, 0));
        assert_eq!(ordinary.load("same-id").map_err(ctx("untouched"))?, unrelated);
        Ok(())
    }

    #[test]
    fn restart_expires_only_the_bound_one_attempt_claim() -> TestResult {
        let profile = tempfile::tempdir().map_err(ctx("profile"))?;
        let private = tempfile::tempdir().map_err(ctx("private"))?;
        let root = profile.path();
        let ordinary = Records::create_ambient(root).map_err(ctx("ordinary"))?;
        let jobs = Records::create_ambient(private.path()).map_err(ctx("app"))?;
        let mut app = ready(&jobs, "lost-worker", KIND)?;
        let old = app.not_before.checked_sub(SignedDuration::from_secs(120))
            .map_err(ctx("backdate"))?;
        app.not_before = old;
        app.job.created_at = old;
        app.submitted_at = old;
        jobs.update_locked("lost-worker", |row| {
            *row = app.clone();
            Ok::<(), StoreError>(())
        }).map_err(ctx("fixture"))?;
        let admission = seat(root, &jobs, &app)?;
        jobs.update_locked("lost-worker", |row| {
            mechanics::claim(row, HOLDER, SignedDuration::from_secs(30), old, "lost".into())
        }).map_err(ctx("interrupted claim"))?;
        // Simulate death after the job CAS and before activation: leave only
        // the durable reservation, with no in-process release callback.
        let permit = admission.permit;
        drop(admission._writer);
        let busy = ordinary.lock(GATE).map_err(ctx("busy profile writer"))?;
        drop(permit);
        drop(busy);
        assert_eq!(counts(root, LANE_WORK_DRIVER)?, (1, 1, 0));
        ProfileAdmission::reconcile_paired(root, &jobs).map_err(ctx("restart"))?;
        let failed = jobs.load("lost-worker").map_err(ctx("expired"))?;
        assert_eq!(failed.job.state, JobState::Failed);
        assert!(failed.lease.is_none());
        assert_eq!(counts(root, LANE_WORK_DRIVER)?, (1, 0, 1));
        Ok(())
    }
}
