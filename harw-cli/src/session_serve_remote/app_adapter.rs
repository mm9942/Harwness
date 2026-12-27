//! Server half of paired translation jobs. Only opaque references cross this
//! boundary. A device cannot supply a runner, lease, grant, route or budget.
//! Keep the transport disabled until the owner grant and worker are mounted.
use harw_job_runtime::{
    Budget, Job, JobClaim, JobKind, JobOutcome, JobScope, JobState, RetryPolicy, StoredJob, WorkId,
};
use harw_job_store::{FsJobRecordStore, StoreError};
use harw_session_host::{HostConnection, HostError, membership::VerifiedUserMembership};
use jiff::{SignedDuration, Timestamp};
use harw_protocol::app_adapter::{Reply, Request, SealedReceipt, Status};

mod mount;
pub(super) use mount::mount;

const KIND: &str = "app-adapter.private-translate.v1";

/// Produced only by the server's owner-approved Workbench index. The binding
/// commits to the app installation and signing lineage, membership revision,
/// session, grant epoch, projection, model route, work memory scope and budget
/// allocation. Never deserialize this type from an app or model.
pub(super) struct ApprovedJob {
    pub(super) member: VerifiedUserMembership,
    pub(super) scope: JobScope,
    pub(super) id: WorkId,
    pub(super) binding: [u8; 32],
    pub(super) expires: Timestamp,
    pub(super) tokens: u64,
}

/// The trusted mount must verify the paired app and the requested right
/// independently of membership. Hold its live grant through this short effect.
/// Never run a model or wait for a worker while holding that guard.
pub(super) trait GrantIndex {
    fn with_current<T>(
        &self,
        member: &VerifiedUserMembership,
        request: &Request,
        effect: impl FnOnce(&ApprovedJob) -> Result<T, HostError>,
    ) -> Result<T, HostError>;
}

fn unavailable() -> HostError {
    HostError::Storage("Private job store unavailable".into())
}

impl ApprovedJob {
    fn budget(&self) -> Budget {
        Budget {
            max_tokens: Some(self.tokens),
            max_wall: Some(SignedDuration::from_secs(30)),
            max_tool_calls: Some(0),
        }
    }

    fn check(&self, now: Timestamp) -> Result<(), HostError> {
        if now >= self.expires
            || self.binding == [0; 32]
            || self.scope.tenant() != &self.member.tenant
            || !(1..=4000).contains(&self.tokens)
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    fn input(&self) -> serde_json::Value {
        serde_json::json!({ "adapter_binding_v1": self.binding })
    }

    fn load(&self, store: &FsJobRecordStore) -> Result<StoredJob, HostError> {
        self.check(Timestamp::now())?;
        let row = store.load(&self.id).map_err(|_| HostError::Revoked)?;
        if row.job.id != self.id
            || row.scope != self.scope
            || row.job.kind != JobKind::Custom(KIND.into())
            || row.job.budget != self.budget()
            || row.input != self.input()
        {
            return Err(HostError::Revoked);
        }
        Ok(row)
    }

    fn submit(&self, store: &FsJobRecordStore) -> Result<(), HostError> {
        let now = Timestamp::now();
        self.check(now)?;
        let retry = RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0, SignedDuration::ZERO)
            .map_err(|_| unavailable())?;
        let mut job = Job::new(
            self.id.clone(), JobKind::Custom(KIND.into()), self.budget(), retry, now,
        );
        job.mark_ready(now).map_err(|_| unavailable())?;
        let row = StoredJob {
            job,
            scope: self.scope.clone(),
            input: self.input(),
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 1,
            trace: None,
        };
        // Never resurrect a quarantined record. An existing row is checked
        // against the full binding by load before returning any state.
        match store.records().create_once(&row) {
            Ok(()) | Err(StoreError::AlreadyExists { .. }) => Ok(()),
            Err(_) => Err(unavailable()),
        }
    }

    /// Check the coordinator's existing claim before SDK admission. Never
    /// acquire another lease or return lease credentials to the app.
    pub(super) fn check_claim(
        &self,
        store: &FsJobRecordStore,
        claim: &JobClaim,
    ) -> Result<(), HostError> {
        let row = self.load(store)?;
        let lease = row.lease.as_ref().ok_or(HostError::Revoked)?;
        if row.job.state != JobState::Running
            || row.job.id != claim.job.id
            || row.job.attempts != claim.job.attempts
            || row.scope != claim.scope
            || row.completion.is_some()
            || row.cancellation.is_some()
            || row.lease_epoch == 0
            || row.lease_epoch != claim.token.epoch
            || lease.holder != claim.lease.holder
            || !lease.matches_token(&claim.token)
            || !claim.lease.matches_token(&claim.token)
            || lease.is_expired(Timestamp::now())
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    fn handle(&self, store: &FsJobRecordStore, request: &Request) -> Result<Reply, HostError> {
        if request.job() != &self.id {
            return Err(HostError::Revoked);
        }
        if matches!(request, Request::Submit { .. }) {
            self.submit(store)?;
        }
        let row = self.load(store)?;
        if row.job.state == JobState::Running {
            let lease = row.lease.clone().ok_or(HostError::Revoked)?;
            let claim = JobClaim {
                job: row.job.clone(),
                scope: row.scope.clone(),
                token: lease.token(),
                lease,
            };
            self.check_claim(store, &claim)?;
        }
        if matches!(request, Request::Submit { .. })
            && (row.cancellation.is_some() || row.job.state == JobState::Cancelled)
        {
            return Err(HostError::Revoked);
        }
        if !matches!(request, Request::Result { .. }) {
            let state = match row.job.state {
                JobState::Pending => Status::Pending,
                JobState::Ready => Status::Ready,
                JobState::Running => Status::Running,
                JobState::Completed => Status::Completed,
                JobState::Blocked => Status::Blocked,
                JobState::Failed => Status::Failed,
                JobState::Cancelled => Status::Cancelled,
            };
            return Ok(Reply::Status { state, revision: row.revision });
        }
        if row.job.state != JobState::Completed || row.cancellation.is_some() || row.lease.is_some() {
            return Err(HostError::Revoked);
        }
        let Some(JobOutcome::Succeeded { result }) = row.completion.map(|c| c.outcome) else {
            return Err(HostError::Revoked);
        };
        let receipt: SealedReceipt = serde_json::from_value(result).map_err(|_| unavailable())?;
        if receipt.job != self.id || receipt.binding != self.binding || receipt.epoch == 0
            || receipt.epoch != row.lease_epoch || receipt.digest == [0; 32]
        {
            return Err(HostError::Revoked);
        }
        Ok(Reply::Result { receipt })
    }
}

/// Installed only by a paired listener with an authoritative index.
pub(super) struct Server<I> {
    pub(super) index: I,
    pub(super) store: std::sync::Arc<FsJobRecordStore>,
}

impl<I: GrantIndex + Send + Sync> harw_session_host::host::AppJobService for Server<I> {
    fn request<'a>(
        &'a self,
        connection: &'a HostConnection,
        member: &'a VerifiedUserMembership,
        request: Request,
    ) -> harw_protocol::PortFuture<'a, Reply> {
        Box::pin(async move {
            let response = self.index.with_current(member, &request, |approved| {
                if member != &approved.member || !connection.identity_is_current() {
                    return Err(HostError::Revoked);
                }
                let response = approved.handle(&self.store, &request)?;
                approved.check(Timestamp::now())?;
                Ok(response)
            })?;
            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests;
