//! Target-local custody of one claimed receipt read. No controller can enqueue a turn.

use std::{
    fs::DirBuilder,
    future::Future,
    num::{NonZeroU32, NonZeroU64},
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use harw_job_runtime::{Budget, Job, JobKind, JobScope, JobState, RetryPolicy, StoredJob};
use harw_protocol::e2ee::child_info::SealedChildInfo;
use harw_session_driver::{CoreDriverConfig, CoreTurnDriver};
use harw_session_host::{HostConfig, SessionHost, ToolHost};
use harw_session_remote::endpoint_credentials::ChildInfoTranscriptReference;
use harw_session_store::{CancelRequest, ClaimRequest, JobListQuery, JobStore};
use harw_types::{ApprovalActor, ContentDigest, SessionId, TenantId, WorkId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};

use super::super::{ChildInfoOwner, Grant, GrantDeadline, Role};
use super::{Identity, Paths, TestResult, archive};

#[derive(Clone)]
pub(super) struct Owner(Arc<Active>);

struct Active {
    target: PathBuf,
    host: SessionHost,
    jobs: JobStore,
    directory: (u64, u64),
    running: StoredJob,
    proof: ContentDigest,
    parent: SessionId,
    child: SessionId,
    valid_until_ms: NonZeroU64,
    deadline: GrantDeadline,
    withdrawn: AtomicBool,
}

fn directory(path: &Path) -> TestResult<(u64, u64)> {
    super::super::super::owned_directory(path)?;
    let metadata = path.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

pub(super) fn claim(paths: &Paths) -> TestResult<(Owner, Identity)> {
    let sessions = paths.target.join("sessions");
    let jobs = JobStore::new(&paths.target);
    for path in [sessions.as_path(), jobs.root()] {
        DirBuilder::new().mode(0o700).create(path)?;
    }
    let driver = CoreTurnDriver::new(CoreDriverConfig::new(sessions.clone()))?;
    let host = SessionHost::open_with_journals(
        HostConfig::new(paths.target.join("host")),
        Arc::new(driver),
        &sessions,
        ToolHost::disabled(),
        None,
    )?;
    let epoch = NonZeroU64::new(host.epoch()).ok_or("missing host epoch")?;
    let parent = SessionId::new();
    let child = SessionId::new();
    let now = Timestamp::now();
    let lease_ttl = SignedDuration::from_secs(600);
    let delay = SignedDuration::from_secs(1);
    let mut job = Job::new(
        WorkId::new(),
        JobKind::Worker,
        Budget {
            max_tokens: Some(0),
            max_wall: Some(lease_ttl),
            max_tool_calls: Some(0),
        },
        RetryPolicy::try_new(1, delay, 2.0, delay)?,
        now,
    );
    job.mark_ready(now)?;
    let ready = StoredJob {
        job,
        scope: JobScope::new(
            TenantId::try_from_str("ac15-tenant")?,
            WorkspaceId::try_from_str("ac15-workspace")?,
            ApprovalActor::Operator {
                id: "ac15-owner".into(),
            },
        ),
        input: serde_json::json!({
            "operation": "read-child-info-receipt", "parent": parent, "child": child,
        }),
        submitted_at: now,
        not_before: now,
        lease: None,
        lease_epoch: 0,
        completion: None,
        cancellation: None,
        revision: 0,
        trace: None,
    };
    jobs.admit(&ready)?;
    let claimed = jobs.claim_exact(
        &ready,
        &ClaimRequest {
            worker_id: "ac15-source".into(),
            lease_ttl,
            now,
        },
    )?;
    let running = jobs.get(&ready.job.id)?;
    let attempt = claimed
        .job
        .attempts
        .checked_add(1)
        .ok_or("attempt overflow")?;
    assert_eq!(attempt, 1);
    let proof = claimed.token.endpoint_commitment();
    assert!(running.admits_endpoint_attempt(attempt, claimed.token.epoch, proof, now));
    let valid_until_ms = NonZeroU64::new(claimed.lease.expires_at.as_millisecond().try_into()?)
        .ok_or("missing lease expiry")?;
    let identity = Identity {
        root: parent.clone(),
        parent: parent.clone(),
        child: child.clone(),
        work: ready.job.id,
        attempt: NonZeroU32::new(attempt).ok_or("missing attempt")?,
        epoch,
        lease_epoch: NonZeroU64::new(claimed.token.epoch).ok_or("missing lease epoch")?,
        valid_until_ms,
        now_ms: now.as_millisecond().try_into()?,
    };
    let owner = Owner(Arc::new(Active {
        target: paths.target.clone(),
        host,
        directory: directory(jobs.root())?,
        jobs,
        running,
        proof,
        parent,
        child,
        valid_until_ms,
        deadline: GrantDeadline::observe(valid_until_ms.get()),
        withdrawn: AtomicBool::new(false),
    }));
    Ok((owner, identity))
}

impl Active {
    fn matches(&self, grant: &Grant) -> bool {
        grant.matches_work()
            && matches!(&grant.recipient.role, Role::Owner)
            && grant.deployment == "ac15-deployment"
            && grant.tenant == self.running.scope.tenant().as_str()
            && grant.workspace == self.running.scope.workspace().as_str()
            && grant.root == self.parent
            && grant.sender.session == self.child
            && grant.recipient.session == self.parent
            && grant.work_id == self.running.job.id.as_str()
            && Some(grant.attempt.get()) == self.running.job.attempts.checked_add(1)
            && grant.grant_revision.get() == self.running.lease_epoch
            && grant.owner_epoch.get() == self.host.epoch()
            && grant.valid_until_ms == self.valid_until_ms
            && grant.journal == self.target.join("journal")
            && grant.checkpoint_floor == self.target.join("floor")
    }

    fn current(&self, job: &StoredJob) -> bool {
        job == &self.running
            && self.deadline.is_live()
            && directory(self.jobs.root()).is_ok_and(|id| id == self.directory)
            && !self.withdrawn.load(Ordering::Acquire)
    }
}

impl ChildInfoOwner for Owner {
    fn is_current(&self, grant: &Grant) -> bool {
        let state = &self.0;
        if !state.matches(grant) || state.withdrawn.load(Ordering::Acquire) {
            return false;
        }
        let live = state.host.admits_owner_epoch(grant.owner_epoch)
            && state.jobs.get(&state.running.job.id).is_ok_and(|job| {
                state.current(&job)
                    && job.admits_endpoint_attempt(
                        grant.attempt.get(),
                        grant.grant_revision.get(),
                        state.proof,
                        Timestamp::now(),
                    )
            });
        if !live {
            state.withdrawn.store(true, Ordering::Release);
        }
        !state.withdrawn.load(Ordering::Acquire)
    }

    fn with_live_attempt<T>(&self, grant: &Grant, effect: impl FnOnce() -> T) -> Option<T> {
        if !self.is_current(grant) {
            return None;
        }
        let state = &self.0;
        state.host.with_live_owner_epoch(grant.owner_epoch, || {
            state
                .jobs
                .with_admitted_endpoint_attempt(
                    &state.running.job.id,
                    grant.attempt.get(),
                    grant.grant_revision.get(),
                    state.proof,
                    |job| state.current(job).then(effect),
                )
                .ok()
                .flatten()
                .flatten()
        })?
    }

    fn identify(&self, _: &Grant, _: &SealedChildInfo<'_>) -> Option<ContentDigest> {
        None
    }

    fn enqueue(&self, _: &Grant, _: &SealedChildInfo<'_>, _: ContentDigest) -> bool {
        false
    }

    fn has_committed<'a>(
        &'a self,
        grant: &'a Grant,
        proof: &'a ChildInfoTranscriptReference,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ()>> + Send + 'a>> {
        Box::pin(async move {
            if !self.is_current(grant) {
                return Err(());
            }
            let committed = archive::committed(&self.0.target, grant, proof)
                .await
                .map_err(|_| ())?;
            self.is_current(grant).then_some(committed).ok_or(())
        })
    }
}

impl Owner {
    pub(super) fn verify_unchanged(&self) -> TestResult {
        let state = &self.0;
        let page = JobStore::new(&state.target).list(&JobListQuery::default())?;
        assert!(page.next_cursor.is_none());
        // Avoid printing a lease nonce on assertion failure.
        assert!(page.jobs.as_slice() == std::slice::from_ref(&state.running));
        Ok(())
    }

    pub(super) fn withdraw(&self) -> TestResult {
        self.verify_unchanged()?;
        let state = &self.0;
        let work = &state.running.job.id;
        let transition = state.jobs.cancel(
            work,
            &CancelRequest {
                cancelled_at: Timestamp::now(),
                cancelled_by: state.running.scope.submitter().clone(),
                reason: "withdraw the selected receipt read".into(),
            },
        )?;
        assert!(transition.prior_lease == state.running.lease);
        let cancelled = JobStore::new(&state.target).get(work)?;
        assert_eq!(cancelled.job.state, JobState::Cancelled);
        assert_eq!(cancelled.revision, state.running.revision + 1);
        assert!(cancelled.lease.is_none() && cancelled.lease_epoch > state.running.lease_epoch);
        assert!(
            state
                .jobs
                .with_admitted_endpoint_attempt(
                    work,
                    1,
                    state.running.lease_epoch,
                    state.proof,
                    |_| ()
                )?
                .is_none()
        );
        Ok(())
    }
}
