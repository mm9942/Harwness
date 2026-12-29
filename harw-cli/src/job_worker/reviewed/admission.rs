//! Only a verified, typed request can reach the durable Ready queue.
//! JobStore create and approval locks are distinct. A concurrent revocation
//! may leave an inert Ready record. Never claim it without a fresh review.
use super::{Bound, FsJobRecordStore, PatchIssuer, ReviewRoute, StoredJob, Timestamp, eligible, ledger};
use harw_job_runtime::{Budget, Job, JobKind, JobScope, RetryPolicy};

pub(super) fn ready(
    id: harw_types::WorkId, kind: &str, scope: JobScope, budget: Budget,
    retry: RetryPolicy, input: serde_json::Value,
) -> Option<StoredJob> {
    if !matches!(kind, JobKind::PYTHON_REVIEWED | JobKind::FRONTEND_PROJECTION)
        || retry.max_attempts != 1
    {
        return None;
    }
    let retry = RetryPolicy::try_new_with_jitter(
        retry.max_attempts, retry.base_delay, retry.factor, retry.max_delay, retry.jitter,
    ).ok()?;
    let now = Timestamp::now();
    let mut job = Job::new(id, JobKind::Custom(kind.into()), budget, retry, now);
    job.mark_ready(now).ok()?;
    Some(StoredJob {
        job, scope, input, submitted_at: now, not_before: now, lease: None, lease_epoch: 0,
        completion: None, cancellation: None, revision: 0,
        trace: Some(harw_runtime::new_root_trace(harw_runtime::EntryKind::SessionHost).ok()?),
    })
}

// A fresh invocation after an uncertain no-clobber create can have a newer
// admission time and trace. Only reuse the prior, still pristine initial row
// from this decision window, preserving its original trace and timestamp.
fn same_admission(
    fresh: &StoredJob, prior: &StoredJob, resolved: Timestamp,
) -> bool {
    if prior.submitted_at < resolved || prior.submitted_at > fresh.submitted_at
        || prior.trace.is_none()
    {
        return false;
    }
    let mut expected = fresh.clone();
    expected.submitted_at = prior.submitted_at;
    expected.not_before = prior.submitted_at;
    expected.job.created_at = prior.submitted_at;
    expected.job.updated_at = prior.submitted_at;
    expected.trace = prior.trace.clone();
    &expected == prior
}

pub(super) fn persist(
    bound: &Bound, jobs: &FsJobRecordStore, fresh: StoredJob, resolved: Timestamp,
    issuer: &PatchIssuer, reviewed: impl Fn() -> bool,
) -> Option<StoredJob> {
    let route = fresh.job.kind.review_route();
    let current = || ledger(&bound.store, jobs) == Some(bound.ledger)
        && issuer.current() && reviewed() && issuer.current();
    if !matches!(route, ReviewRoute::PythonReviewed | ReviewRoute::FrontendProjection)
        || !eligible(&fresh, issuer.reviewer(), route, Timestamp::now())
        || issuer.actor() != fresh.scope.submitter() || issuer.tenant() != fresh.scope.tenant()
        || fresh.submitted_at < resolved || !current()
    {
        return None;
    }
    let published = bound.store.admit(&fresh).is_ok();
    let observed = bound.store.get(&fresh.job.id).ok()?;
    if (published && observed != fresh)
        || !same_admission(&fresh, &observed, resolved)
        || jobs.load(&fresh.job.id).ok().as_ref() != Some(&observed)
        || !current()
    {
        return None;
    }
    Some(observed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_types::{ApprovalActor, TenantId, WorkId, WorkspaceId};
    use jiff::SignedDuration;

    #[test]
    fn ambiguous_create_only_reuses_same_pristine_reviewed_row() -> TestResult {
        let row = ready(
            WorkId::from_str("reviewed"), JobKind::FRONTEND_PROJECTION,
            JobScope::new(TenantId::from_str("tenant"), WorkspaceId::from_str("workspace"),
                ApprovalActor::Operator { id: "uid:7".into() }),
            Budget { max_tokens: Some(0), max_tool_calls: Some(0),
                max_wall: Some(SignedDuration::from_secs(8)) },
            RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0, SignedDuration::ZERO)
                .map_err(ctx("retry"))?,
            serde_json::json!({"frontend_review_v1":harw_types::ContentDigest::of(b"review")}),
        ).ok_or(TestError::Missing("reviewed job"))?;
        assert!(same_admission(&row, &row, row.submitted_at));
        assert!(!same_admission(&row, &row, Timestamp::MAX));
        for change in 0..8 {
            let mut other = row.clone();
            match change {
                0 => other.lease_epoch = 1,
                1 => other.job.attempts = 1,
                2 => other.revision = 1,
                3 => other.input["program"] = serde_json::json!("untrusted"),
                4 => other.not_before = Timestamp::MAX,
                5 => other.job.state = harw_job_runtime::JobState::Cancelled,
                6 => other.trace = None,
                _ => other.job.budget.max_tokens = Some(1),
            }
            assert!(!same_admission(&row, &other, row.submitted_at));
        }
        Ok(())
    }
}
