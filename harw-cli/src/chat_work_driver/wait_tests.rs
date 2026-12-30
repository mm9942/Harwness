//! A fake wait changes only the durable row. No provider, sleep or process.

use super::{
    ApprovalActor, ContentDigest, DetachedLaunch, EntryKind, IngressSurface, JobState, JobStore,
    OWNER_CHECK, Path, StoredJob, WorkId, drive_detached, prepare, require_start_budget,
};
use crate::test_support::{TestError, TestResult, ctx};
use harw_job_runtime::{Budget, Job, JobKind, JobScope, RetryPolicy};
use harw_session_store::job_store::{CancelRequest, ClaimRequest, RetryRequest};
use jiff::{SignedDuration, Timestamp};

fn ready(cwd: &Path, seed: &[u8]) -> TestResult<StoredJob> {
    let operator = crate::runtime_entry::local_principal(IngressSurface::Tui);
    let sandbox = harw_runtime::root_sandbox(EntryKind::Tui, cwd).map_err(ctx("sandbox"))?;
    let now = Timestamp::now();
    let delay = SignedDuration::from_secs(1);
    let mut job = Job::new(
        WorkId::from_str(format!("work-driver-{}", ContentDigest::of(seed))),
        JobKind::Custom(harw_ops::work_driver::WORK_DRIVER_JOB_KIND.to_owned()),
        Budget {
            max_tokens: Some(20),
            max_tool_calls: Some(3),
            max_wall: Some(SignedDuration::from_secs(120)),
        },
        RetryPolicy::try_new(1, delay, 1.0, delay).map_err(ctx("retry policy"))?,
        now,
    );
    job.mark_ready(now).map_err(ctx("mark ready"))?;
    Ok(StoredJob {
        job,
        scope: JobScope::new(
            sandbox.workspace().tenant().clone(),
            sandbox.workspace().workspace().clone(),
            ApprovalActor::Operator { id: operator.id().to_owned() },
        ),
        input: serde_json::json!({}),
        submitted_at: now,
        not_before: now,
        lease: None,
        lease_epoch: 0,
        completion: None,
        cancellation: None,
        revision: 0,
        trace: None,
    })
}

#[test]
fn exhausted_or_impossible_detached_wait_neither_dispatches_nor_claims_completion() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("work root"))?;
    let cwd = temp.path().canonicalize().map_err(ctx("canonical root"))?;
    let jobs = JobStore::new(&cwd.join("profile"));
    for case in 0..5_u8 {
        let mut row = ready(&cwd, &[case])?;
        row.job.usage.tokens = 19;
        row.job.usage.tool_calls = 2;
        require_start_budget(&row).map_err(TestError::Unexpected)?;
        match case {
            0 => row.job.usage.tokens = 20,
            1 => row.job.usage.tool_calls = 3,
            2 => row.job.usage.wall = SignedDuration::from_secs(120),
            3 => row.job.usage.wall = SignedDuration::from_secs(-1),
            _ => {
                row.not_before = row.submitted_at
                    .checked_add(SignedDuration::from_secs(120))
                    .map_err(ctx("backoff at deadline"))?;
            }
        }
        let work = &row.job.id;
        prepare(&jobs, &cwd, work, false).map_err(TestError::Unexpected)?;
        jobs.admit(&row).map_err(ctx("admit"))?;
        let mut dispatched = false;
        let mut waited = false;
        let result = drive_detached(
            &jobs,
            &cwd,
            work,
            None,
            |_, _, _| {
                dispatched = true;
                Ok(())
            },
            |_| waited = true,
        );
        assert!(result.is_err());
        assert!(!dispatched && !waited);
        assert_eq!(jobs.get(work).map_err(ctx("unchanged job"))?, row);
    }
    Ok(())
}

#[test]
fn detached_backoff_preserves_stop_and_never_adopts_an_operator_retry() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("work root"))?;
    let cwd = temp.path().canonicalize().map_err(ctx("canonical root"))?;
    let jobs = JobStore::new(&cwd.join("profile"));
    for retry in [false, true] {
        let mut row = ready(&cwd, &[u8::from(retry)])?;
        row.not_before = row.submitted_at
            .checked_add(SignedDuration::from_secs(60))
            .map_err(ctx("backoff"))?;
        let work = &row.job.id;
        prepare(&jobs, &cwd, work, false).map_err(TestError::Unexpected)?;
        jobs.admit(&row).map_err(ctx("admit"))?;
        let launch = DetachedLaunch::capture(work, &cwd, None);
        assert!(launch.check(&jobs, &cwd, &row).is_err());
        let mut waits = 0;
        let mut dispatched = false;
        let result = drive_detached(
            &jobs,
            &cwd,
            work,
            None,
            |_, _, _| {
                dispatched = true;
                Ok(())
            },
            |delay| {
                waits += 1;
                assert_eq!(waits, 1);
                assert!(delay <= OWNER_CHECK && !delay.is_zero());
                let operator = row.scope.submitter().clone();
                let stop = CancelRequest {
                    cancelled_at: Timestamp::now(),
                    cancelled_by: operator.clone(),
                    reason: "stop this exact attempt".into(),
                };
                assert!(jobs.cancel(work, &stop).is_ok());
                if retry {
                    let request = RetryRequest {
                        retried_at: Timestamp::now(),
                        retried_by: operator,
                    };
                    assert!(jobs.retry(work, &request).is_ok());
                }
            },
        );
        assert_eq!(waits, 1);
        assert!(!dispatched);
        assert_eq!(result.is_err(), retry);
        let current = jobs.get(work).map_err(ctx("after stop"))?;
        assert!(current.lease.is_none());
        if retry {
            assert_eq!(current.job.state, JobState::Ready);
            assert_eq!(current.job.attempts, 1);
            assert!(current.revision > row.revision);
            let fresh = DetachedLaunch::capture(work, &cwd, None);
            assert!(fresh.check(&jobs, &cwd, &current).is_ok());
        } else {
            assert_eq!(current.job.state, JobState::Cancelled);
            assert!(current.cancellation.is_some());
        }
    }
    Ok(())
}

#[test]
fn detached_launch_rechecks_ready_at_claim_and_rejects_the_spent_snapshot() -> TestResult {
    let temp = tempfile::tempdir().map_err(ctx("work root"))?;
    let cwd = temp.path().canonicalize().map_err(ctx("canonical root"))?;
    let jobs = JobStore::new(&cwd.join("profile"));
    let row = ready(&cwd, b"single claim")?;
    let work = &row.job.id;
    prepare(&jobs, &cwd, work, false).map_err(TestError::Unexpected)?;
    jobs.admit(&row).map_err(ctx("admit"))?;
    let launch = DetachedLaunch::capture(work, &cwd, None);
    let request = ClaimRequest {
        worker_id: "fixture-worker".into(),
        lease_ttl: SignedDuration::from_secs(60),
        now: Timestamp::now(),
    };
    let claim = jobs
        .claim_worker_exact(&row, &request, || launch.check(&jobs, &cwd, &row).is_ok())
        .map_err(ctx("publish one claim"))?;
    let running = jobs.get(work).map_err(ctx("new lease"))?;
    assert_eq!(running.job.state, JobState::Running);
    assert_eq!(running.lease_epoch, claim.lease.epoch);
    assert!(launch.check(&jobs, &cwd, &row).is_err());
    assert!(launch.check(&jobs, &cwd, &running).is_err());
    assert_eq!(jobs.get(work).map_err(ctx("no repeated claim"))?, running);
    Ok(())
}
