//! Server half of paired translation jobs. Only opaque references cross this
//! boundary. A device cannot supply a runner, lease, grant, route or budget.
//! Keep the transport disabled until the owner grant and worker are mounted.
use harw_job_runtime::{
    Budget, Job, JobClaim, JobKind, JobOutcome, JobScope, JobState, RetryPolicy, StoredJob, WorkId,
};
use harw_job_store::{FsJobRecordStore, StoreError};
use harw_session_host::{HostError, host::AppJobVisit, membership::VerifiedUserMembership};
use jiff::{SignedDuration, Timestamp};
use harw_protocol::app_adapter::{Reply, Request, SealedReceipt, Status};

pub(crate) mod mount;
pub(crate) mod worker;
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
    pub(super) reviewed_stage: [u8; 32],
    pub(super) recipient: [u8; 32],
}

/// Only a live, locally reviewed visit can start work or receive a reply.
/// Accounting for an already invoked job must survive loss of the transport.
#[derive(Clone, Copy)]
pub(super) enum Origin<'a> {
    Remote(&'a AppJobVisit),
    Companion(&'a AppJobVisit),
    Dispatch(&'a VerifiedUserMembership),
    Settlement(&'a VerifiedUserMembership),
}

/// The trusted mount must verify the paired app and the requested right
/// independently of membership. Hold its live grant through this short effect.
/// Never run a model or wait for a worker while holding that guard.
pub(super) trait GrantIndex {
    fn browser_offer(&self,_visit:&AppJobVisit,_call:harw_protocol::app_adapter::page::offer_transport::OfferCall)
        ->Result<harw_protocol::app_adapter::page::offer_transport::OfferReply,HostError>{Err(HostError::Revoked)}
    fn attributed(
        &self, visit: &AppJobVisit, call: &harw_protocol::app_adapter::companion::Call,
        effect: impl FnOnce(&ApprovedJob) -> Result<Reply, HostError>,
    ) -> Result<harw_protocol::app_adapter::companion::Response, HostError>;

    fn with_current<T>(
        &self,
        origin: Origin<'_>,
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
            || self.reviewed_stage == [0; 32]
            || self.recipient == [0; 32]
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
    ) -> Result<Timestamp, HostError> {
        let row = self.load(store)?;
        let now = Timestamp::now();
        let until = harw_app_adapter_worker::delivery::live_until(&row, claim, self.binding, now)
            .map_err(|_| HostError::Revoked)?;
        self.check(now)?;
        Ok(until.min(self.expires))
    }

    /// Compare the exact revision again under the same lock as the worker.
    /// Never pause a live call or represent an uncertain charge as unsent.
    fn control(
        &self,
        store: &FsJobRecordStore,
        request: &Request,
        revision: u64,
    ) -> Result<(), HostError> {
        let before = self.load(store)?;
        if before.revision != revision || revision == u64::MAX {
            return Err(HostError::Revoked);
        }
        struct Refused;
        impl From<StoreError> for Refused {
            fn from(_: StoreError) -> Self { Self }
        }
        store.records().update_locked_checked(
            self.id.as_str(),
            |row| {
                let now = Timestamp::now();
                if row != &before || row.completion.is_some() || row.cancellation.is_some() {
                    return Err(Refused);
                }
                match request {
                    Request::Cancel { .. } => {
                        harw_job_store::mechanics::cancel(row, harw_job_runtime::JobCancellation {
                            cancelled_at: now,
                            cancelled_by: self.scope.submitter().clone(),
                            reason: "owner cancelled translation".into(),
                        })?;
                        return Ok(());
                    }
                    Request::Pause { .. } if row.job.state == JobState::Ready
                        && row.lease.is_none() => {
                        row.job.state = JobState::Pending;
                        row.job.updated_at = now;
                    }
                    Request::Resume { .. } if row.job.state == JobState::Pending
                        && row.lease.is_none() => {
                        row.job.mark_ready(now).map_err(|_| Refused)?;
                    }
                    _ => return Err(Refused),
                }
                row.revision += 1;
                Ok(())
            },
            || self.check(Timestamp::now()).map_err(|_| Refused),
        ).map_err(|_| HostError::Revoked)
    }

    fn handle(&self, store: &FsJobRecordStore, request: &Request) -> Result<Reply, HostError> {
        if request.job() != &self.id {
            return Err(HostError::Revoked);
        }
        if matches!(request, Request::Submit { .. }) {
            self.submit(store)?;
        }
        if let Request::Pause { revision, .. } | Request::Resume { revision, .. }
            | Request::Cancel { revision, .. } = request
        {
            self.control(store, request, *revision)?;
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
        if !matches!(request, Request::Result { .. } | Request::Resolve { .. }) {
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
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Published {
            receipt: SealedReceipt,
            envelope: Vec<u8>,
        }
        let Published { receipt, envelope } =
            serde_json::from_value(result).map_err(|_| unavailable())?;
        if envelope.is_empty() || envelope.len() > 65_536
            || blake3::hash(&envelope).as_bytes() != &receipt.digest
        {
            return Err(HostError::Revoked);
        }
        let sealed: harw_secrets::SecretRecord =
            serde_json::from_slice(&envelope).map_err(|_| HostError::Revoked)?;
        let key = sealed.key_id.as_deref().ok_or(HostError::Revoked)?;
        let profile = sealed.crypto_profile_id.as_deref().ok_or(HostError::Revoked)?;
        let recipient = serde_json::to_vec(&(profile, key, sealed.key_generation))
            .map_err(|_| unavailable())?;
        if sealed.envelope_format != harw_secrets::SecretEnvelopeFormat::KmsWrappedV3
            || sealed.ciphertext.is_empty() || sealed.wrapped_dek.is_empty()
            || sealed.key_generation.is_none()
            || blake3::derive_key("harwness.app-adapter.recipient.v1", &recipient) != self.recipient
        {
            return Err(HostError::Revoked);
        }
        if receipt.job != self.id || receipt.binding != self.binding || receipt.epoch == 0
            || receipt.epoch != row.lease_epoch || receipt.digest == [0; 32]
        {
            return Err(HostError::Revoked);
        }
        if let Request::Resolve { epoch, digest, .. } = request {
            if *epoch != receipt.epoch || *digest != receipt.digest {
                return Err(HostError::Revoked);
            }
            return Ok(Reply::Encrypted { receipt, envelope });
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
    fn browser_offer(&self,visit:&AppJobVisit,call:harw_protocol::app_adapter::page::offer_transport::OfferCall)
        ->Result<harw_protocol::app_adapter::page::offer_transport::OfferReply,HostError>{self.index.browser_offer(visit,call)}
    fn companion(
        &self,
        visit: &AppJobVisit,
        call: harw_protocol::app_adapter::companion::Call,
    ) -> Result<harw_protocol::app_adapter::companion::Response, HostError> {
        self.index.attributed(visit, &call, |approved| {
            if visit.member() != &approved.member || !visit.current() {
                return Err(HostError::Revoked);
            }
            approved.check(Timestamp::now())?;
            let response = approved.handle(&self.store, call.request())?;
            approved.check(Timestamp::now())?;
            Ok(response)
        })
    }

    fn request(
        &self,
        visit: &AppJobVisit,
        request: Request,
    ) -> Result<Reply, HostError> {
        self.index.with_current(Origin::Remote(visit), &request, |approved| {
            if visit.member() != &approved.member || !visit.current() {
                return Err(HostError::Revoked);
            }
            let response = approved.handle(&self.store, &request)?;
            approved.check(Timestamp::now())?;
            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests;
