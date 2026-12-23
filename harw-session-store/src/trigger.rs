//! Durable admission outbox for an approved one-shot assistant trigger.
//!
//! The coordinator resolves authority and logical time before calling this
//! blocking store. A per-trigger lock serializes schedule changes and the
//! handoff to the existing JobStore. A crash between those stores leaves
//! the exact original WorkId and payload commitment available for recovery.

use std::path::{Path, PathBuf};

use harw_job_core::{JobState, StoredJob};
use harw_job_store::{RECORDS_DIR, RecordLock, RecordStore, StoreError};
use harw_macros::HarwError;
use harw_types::{ContentDigest, TenantId, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::durability::sync_parent_directory;
use crate::{JobStore, SessionStoreError};

mod status;
#[cfg(feature = "admission-test-barrier")]
#[doc(hidden)]
pub mod test_barrier;
pub use status::{TriggerJobState, TriggerJobStatus, TriggerPendingAdmission};

const OUTBOX: &str = "admission";

/// Stable tenant, assistant instance and trigger identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerKey {
    pub tenant: TenantId,
    pub instance: WorkId,
    pub trigger: WorkId,
}

impl TriggerKey {
    fn storage_key(&self) -> String {
        framed_digest(
            "harw.trigger.registry/v1",
            &[
                self.tenant.as_str(),
                self.instance.as_str(),
                self.trigger.as_str(),
            ],
        )
        .to_string()
    }

    fn occurrence_id(&self, revision: u64, due: Timestamp) -> WorkId {
        let digest = framed_digest(
            "harw.trigger.time-occurrence/v1",
            &[
                self.tenant.as_str(),
                self.instance.as_str(),
                self.trigger.as_str(),
                &revision.to_string(),
                &due.as_nanosecond().to_string(),
            ],
        );
        WorkId::from_str(format!("trigger-{digest}"))
    }
}

/// Exact coordinator, grant and trigger revisions used when admitting work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerFence {
    pub owner_epoch: u64,
    pub grant_revision: u64,
    pub trigger_revision: u64,
}

/// Server-resolved one-shot schedule. `due_at: None` stops new admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerSchedule {
    pub key: TriggerKey,
    pub fence: TriggerFence,
    pub source: ContentDigest,
    pub source_revision: u64,
    pub approval: ContentDigest,
    pub due_at: Option<Timestamp>,
}

impl TriggerSchedule {
    /// Deterministic work ID for this revision and its logical UTC due instant.
    #[must_use]
    pub fn occurrence_id(&self) -> Option<WorkId> {
        self.due_at
            .map(|due| self.key.occurrence_id(self.fence.trigger_revision, due))
    }

    fn valid(&self) -> bool {
        self.fence.owner_epoch != 0
            && self.fence.grant_revision != 0
            && self.fence.trigger_revision != 0
            && self.source_revision != 0
    }
}

/// Committed handoff. The acknowledgment records only JobStore admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerOccurrence {
    work_id: WorkId,
    fence: TriggerFence,
    due_at: Timestamp,
    payload: ContentDigest,
    admitted: bool,
}

impl TriggerOccurrence {
    #[must_use]
    pub fn work_id(&self) -> &WorkId {
        &self.work_id
    }

    #[must_use]
    pub fn admitted(&self) -> bool {
        self.admitted
    }

    fn matches_job(&self, record: &StoredJob) -> TriggerStoreResult<()> {
        if self.work_id != record.job.id || self.payload != job_commitment(record)? {
            return Err(TriggerStoreError::PayloadConflict);
        }
        Ok(())
    }
}

#[derive(Debug, HarwError)]
pub enum TriggerStoreError {
    #[from]
    Storage(StoreError),
    #[from]
    JobStore(SessionStoreError),
    #[from]
    Codec(serde_json::Error),
    #[msg("trigger schedule or transition is invalid")]
    InvalidSchedule,
    #[msg("trigger record is missing")]
    Missing,
    #[msg("trigger record already exists")]
    AlreadyExists,
    #[msg("trigger record does not match its stored identity or version")]
    InvalidRecord,
    #[msg("trigger revision, source, authority, or occurrence is stale")]
    Stale,
    #[msg("trigger has no eligible due instant")]
    NotDue,
    #[msg("previous trigger admission is unresolved or its job remains active")]
    PreviousAdmissionPending,
    #[msg("trigger occurrence does not match the exact job request")]
    PayloadConflict,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TriggerRecord {
    version: u32,
    schedule: TriggerSchedule,
    occurrence: Option<TriggerOccurrence>,
}

/// Persistence only. This store does not schedule, execute, or report delivery.
pub struct TriggerAdmissionStore {
    root: PathBuf,
}

impl TriggerAdmissionStore {
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.join("assistant-triggers"),
        }
    }

    /// Creates the first revision without overwriting an existing trigger.
    pub fn create(&self, schedule: &TriggerSchedule) -> TriggerStoreResult<()> {
        self.create_schedule(schedule, false)
    }

    /// Create an initial schedule or verify the exact current schedule under
    /// the same lock. This never updates or resurrects an existing revision.
    pub fn create_or_verify(&self, schedule: &TriggerSchedule) -> TriggerStoreResult<()> {
        self.create_schedule(schedule, true)
    }

    fn create_schedule(
        &self,
        schedule: &TriggerSchedule,
        verify_existing: bool,
    ) -> TriggerStoreResult<()> {
        if !schedule.valid() || (!verify_existing && schedule.fence.trigger_revision != 1) {
            return Err(TriggerStoreError::InvalidSchedule);
        }
        let store = RecordStore::create_ambient(&self.root)?;
        let id = schedule.key.storage_key();
        let _lock = store.lock(&id)?;
        if let Some(record) = load(&store, &schedule.key, &id)? {
            return if !verify_existing {
                Err(TriggerStoreError::AlreadyExists)
            } else if &record.schedule == schedule {
                Ok(())
            } else {
                Err(TriggerStoreError::Stale)
            };
        }
        if schedule.fence.trigger_revision != 1 {
            return Err(TriggerStoreError::InvalidSchedule);
        }
        sync_directory_entry(&self.root)?;
        save(
            &store,
            &id,
            &TriggerRecord {
                version: 1,
                schedule: schedule.clone(),
                occurrence: None,
            },
        )
    }

    /// Reads the current schedule for this exact scope.
    pub fn get(&self, key: &TriggerKey) -> TriggerStoreResult<Option<TriggerSchedule>> {
        let Some(store) = RecordStore::open_existing_ambient(&self.root)? else {
            return Ok(None);
        };
        Ok(load(&store, key, &key.storage_key())?.map(|record| record.schedule))
    }

    /// Replaces the schedule under revision CAS and fences its old occurrence.
    /// A possibly admitted job remains available for read-only reconciliation.
    pub fn replace(
        &self,
        expected: &TriggerFence,
        schedule: &TriggerSchedule,
    ) -> TriggerStoreResult<()> {
        if !schedule.valid()
            || expected.trigger_revision.checked_add(1) != Some(schedule.fence.trigger_revision)
            || schedule.fence.owner_epoch < expected.owner_epoch
            || (schedule.fence.owner_epoch == expected.owner_epoch
                && schedule.fence.grant_revision < expected.grant_revision)
        {
            return Err(TriggerStoreError::InvalidSchedule);
        }
        let (store, id, mut record, _lock) = self.locked(&schedule.key)?;
        if &record.schedule.fence != expected {
            return Err(TriggerStoreError::Stale);
        }
        record.schedule = schedule.clone();
        save(&store, &id, &record)
    }

    /// Commits the exact due occurrence before any JobStore admission.
    /// An exact retry returns the original intent. A conflicting payload or a
    /// stale schedule cannot overwrite it.
    pub fn commit_due(
        &self,
        schedule: &TriggerSchedule,
        job: &StoredJob,
        now: Timestamp,
    ) -> TriggerStoreResult<TriggerOccurrence> {
        let (store, id, mut record, _lock) = self.locked(&schedule.key)?;
        if &record.schedule != schedule {
            return Err(TriggerStoreError::Stale);
        }
        let due_at = schedule.due_at.ok_or(TriggerStoreError::NotDue)?;
        let occurrence = TriggerOccurrence {
            work_id: schedule
                .key
                .occurrence_id(schedule.fence.trigger_revision, due_at),
            fence: schedule.fence,
            due_at,
            payload: job_commitment(job)?,
            admitted: false,
        };
        if let Some(previous) = &record.occurrence {
            if previous.fence == occurrence.fence {
                previous.matches_job(job)?;
                save(&store, &id, &record)?;
                return Ok(previous.clone());
            }
            return Err(TriggerStoreError::PreviousAdmissionPending);
        }
        if now < due_at {
            return Err(TriggerStoreError::NotDue);
        }
        require_fresh_job(&schedule.key, &occurrence, job)?;
        record.occurrence = Some(occurrence.clone());
        save(&store, &id, &record)?;
        #[cfg(feature = "admission-test-barrier")]
        test_barrier::arrive(test_barrier::Point::Outbox, schedule, &occurrence, job);
        Ok(occurrence)
    }

    /// Acquires the sole admission claim for a committed current occurrence.
    /// Dropping an unconsumed claim leaves the outbox entry available. A
    /// competing claimant receives `StoreError::Contended`.
    pub fn claim(
        &self,
        schedule: &TriggerSchedule,
        occurrence: &TriggerOccurrence,
    ) -> TriggerStoreResult<Option<TriggerAdmissionClaim>> {
        let (store, id, record, guard) = self.locked(&schedule.key)?;
        let current = record.occurrence.as_ref().ok_or(TriggerStoreError::Stale)?;
        if &record.schedule != schedule
            || occurrence.fence != schedule.fence
            || current.work_id != occurrence.work_id
            || current.payload != occurrence.payload
        {
            return Err(TriggerStoreError::Stale);
        }
        if current.admitted {
            return Ok(None);
        }
        // Reconfirm durability even if the prior writer reported an
        // ambiguous directory sync immediately after publishing its intent.
        save(&store, &id, &record)?;
        Ok(Some(TriggerAdmissionClaim {
            store,
            id,
            record,
            _guard: guard,
        }))
    }

    /// Reconciles only by the original WorkId. A fenced intent clears once its
    /// unacknowledged job is absent or the known job is terminal. Absence is
    /// never recorded as completion. The current intent remains for deduplication.
    pub fn reconcile(
        &self,
        key: &TriggerKey,
        jobs: &JobStore,
    ) -> TriggerStoreResult<Option<TriggerOccurrence>> {
        let (store, id, mut record, _lock) = self.locked(key)?;
        let Some(occurrence) = record.occurrence.as_mut() else {
            return Ok(None);
        };
        let current = occurrence.fence == record.schedule.fence;
        if occurrence.admitted && current {
            return Ok(Some(occurrence.clone()));
        }
        match jobs.get(&occurrence.work_id) {
            Ok(job) => {
                acknowledge(jobs, occurrence, &job)?;
                if !current
                    && matches!(
                        job.job.state,
                        JobState::Completed | JobState::Failed | JobState::Cancelled
                    )
                {
                    record.occurrence = None;
                }
            }
            Err(SessionStoreError::JobNotFound { .. }) if !occurrence.admitted => {
                if current {
                    return Ok(Some(occurrence.clone()));
                }
                record.occurrence = None;
            }
            Err(error) => return Err(error.into()),
        }
        save(&store, &id, &record)?;
        Ok(record.occurrence)
    }

    fn locked(
        &self,
        key: &TriggerKey,
    ) -> TriggerStoreResult<(RecordStore<()>, String, TriggerRecord, RecordLock)> {
        let store =
            RecordStore::open_existing_ambient(&self.root)?.ok_or(TriggerStoreError::Missing)?;
        let id = key.storage_key();
        let lock = store.lock(&id)?;
        let record = load(&store, key, &id)?.ok_or(TriggerStoreError::Missing)?;
        Ok((store, id, record, lock))
    }
}

/// An exclusive, short-lived claim held through the durable JobStore handoff.
pub struct TriggerAdmissionClaim {
    store: RecordStore<()>,
    id: String,
    record: TriggerRecord,
    _guard: RecordLock,
}

impl TriggerAdmissionClaim {
    /// Admits the committed job or verifies the same immutable payload on an
    /// existing WorkId. A collision with different authority or payload fails
    /// closed. No job lifecycle transition is performed here.
    pub fn admit_or_reconcile(
        mut self,
        jobs: &JobStore,
        job: &StoredJob,
    ) -> TriggerStoreResult<TriggerOccurrence> {
        let occurrence = self
            .record
            .occurrence
            .as_mut()
            .ok_or(TriggerStoreError::Stale)?;
        require_fresh_job(&self.record.schedule.key, occurrence, job)?;
        match jobs.admit(job) {
            Ok(()) | Err(SessionStoreError::JobAlreadyExists { .. }) => {}
            Err(error) => return Err(error.into()),
        }
        #[cfg(feature = "admission-test-barrier")]
        test_barrier::arrive(
            test_barrier::Point::Job,
            &self.record.schedule,
            occurrence,
            job,
        );
        let stored = jobs.get(&occurrence.work_id)?;
        acknowledge(jobs, occurrence, &stored)?;
        let acknowledged = occurrence.clone();
        save(&self.store, &self.id, &self.record)?;
        Ok(acknowledged)
    }
}

fn load(
    store: &RecordStore<()>,
    key: &TriggerKey,
    id: &str,
) -> TriggerStoreResult<Option<TriggerRecord>> {
    let Some(bytes) = store.read_sidecar(OUTBOX, id)? else {
        return Ok(None);
    };
    let record: TriggerRecord = serde_json::from_slice(&bytes)?;
    if record.version != 1
        || &record.schedule.key != key
        || !record.schedule.valid()
        || record.occurrence.as_ref().is_some_and(|occurrence| {
            occurrence.fence.trigger_revision == 0
                || occurrence.fence.trigger_revision > record.schedule.fence.trigger_revision
                || occurrence.work_id
                    != key.occurrence_id(occurrence.fence.trigger_revision, occurrence.due_at)
                || (occurrence.fence.trigger_revision == record.schedule.fence.trigger_revision
                    && (occurrence.fence != record.schedule.fence
                        || Some(occurrence.due_at) != record.schedule.due_at))
        })
    {
        return Err(TriggerStoreError::InvalidRecord);
    }
    Ok(Some(record))
}

fn save(store: &RecordStore<()>, id: &str, record: &TriggerRecord) -> TriggerStoreResult<()> {
    let bytes = serde_json::to_vec(record)?;
    store.write_sidecar_checked(OUTBOX, id, &bytes, || Ok(()))
}

fn require_fresh_job(
    key: &TriggerKey,
    occurrence: &TriggerOccurrence,
    job: &StoredJob,
) -> TriggerStoreResult<()> {
    occurrence.matches_job(job)?;
    if job.scope.tenant() != &key.tenant
        || job.not_before != occurrence.due_at
        || job.job.state != JobState::Ready
        || job.job.attempts != 0
        || job.job.usage != harw_job_core::BudgetUsage::default()
        || job.lease.is_some()
        || job.lease_epoch != 0
        || job.completion.is_some()
        || job.cancellation.is_some()
        || job.revision != 0
    {
        return Err(TriggerStoreError::PayloadConflict);
    }
    Ok(())
}

fn acknowledge(
    jobs: &JobStore,
    occurrence: &mut TriggerOccurrence,
    job: &StoredJob,
) -> TriggerStoreResult<()> {
    occurrence.matches_job(job)?;
    // The target may be a recovered rename whose earlier directory sync
    // failed. Reconfirm its durable path before acknowledging the outbox.
    sync_directory_entry(&jobs.root().join(RECORDS_DIR))?;
    sync_directory_entry(jobs.root())?;
    sync_parent_directory(&jobs.root().join(RECORDS_DIR))?;
    occurrence.admitted = true;
    Ok(())
}

fn sync_directory_entry(path: &Path) -> TriggerStoreResult<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    sync_parent_directory(parent)?;
    Ok(())
}

// Hash the immutable effective job request. Retry timing and lifecycle fields
// change after admission. The original due instant is in the WorkId itself.
fn job_commitment(job: &StoredJob) -> TriggerStoreResult<ContentDigest> {
    let bytes = serde_json::to_vec(&(
        "harw.trigger.job-request/v1",
        &job.job.id,
        &job.scope,
        &job.job.kind,
        &job.job.budget,
        &job.job.retry,
        &job.input,
    ))?;
    Ok(ContentDigest::of(&bytes))
}

fn framed_digest(domain: &str, fields: &[&str]) -> ContentDigest {
    let mut bytes = domain.as_bytes().to_vec();
    for field in fields {
        bytes.extend_from_slice(&(field.len() as u64).to_be_bytes());
        bytes.extend_from_slice(field.as_bytes());
    }
    ContentDigest::of(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CancelRequest;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_job_core::{Budget, Job, JobKind, JobScope, RetryPolicy};
    use harw_types::{ApprovalActor, WorkspaceId};
    use jiff::SignedDuration;
    use serde_json::json;

    pub(super) fn schedule() -> TriggerSchedule {
        TriggerSchedule {
            key: TriggerKey {
                tenant: TenantId::from_str("tenant"),
                instance: WorkId::from_str("assistant"),
                trigger: WorkId::from_str("reminder"),
            },
            fence: TriggerFence {
                owner_epoch: 1,
                grant_revision: 3,
                trigger_revision: 1,
            },
            source: ContentDigest::of(b"note reference"),
            source_revision: 2,
            approval: ContentDigest::of(b"owner approval"),
            due_at: Some(Timestamp::UNIX_EPOCH),
        }
    }

    pub(super) fn job(schedule: &TriggerSchedule) -> TestResult<StoredJob> {
        let due = schedule.due_at.ok_or(TestError::Missing("due time"))?;
        let mut job = Job::new(
            schedule
                .occurrence_id()
                .ok_or(TestError::Missing("work ID"))?,
            JobKind::Worker,
            Budget::unbounded(),
            RetryPolicy {
                max_attempts: 1,
                base_delay: SignedDuration::from_secs(1),
                factor: 2.0,
                max_delay: SignedDuration::from_secs(10),
                jitter: 0.0,
            },
            due,
        );
        job.mark_ready(due).map_err(ctx("mark test job ready"))?;
        Ok(StoredJob {
            job,
            scope: JobScope::new(
                schedule.key.tenant.clone(),
                WorkspaceId::from_str("workspace"),
                ApprovalActor::Operator {
                    id: "owner".to_owned(),
                },
            ),
            input: json!({"reminder": "read the review"}),
            submitted_at: due,
            not_before: due,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        })
    }

    #[test]
    fn exact_replay_recovers_the_original_admission_after_interrupted_ack() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = TriggerAdmissionStore::new(root.path());
        let jobs = JobStore::new(root.path());
        let schedule = schedule();
        let job = job(&schedule)?;
        store.create(&schedule).map_err(ctx("create trigger"))?;
        assert!(matches!(
            store.commit_due(&schedule, &job, Timestamp::MIN),
            Err(TriggerStoreError::NotDue)
        ));
        let occurrence = store
            .commit_due(&schedule, &job, Timestamp::UNIX_EPOCH)
            .map_err(ctx("commit intent"))?;

        let claim = store
            .claim(&schedule, &occurrence)
            .map_err(ctx("first claimant"))?
            .ok_or(TestError::Missing("claim"))?;
        assert!(matches!(
            store.claim(&schedule, &occurrence),
            Err(TriggerStoreError::Storage(StoreError::Contended { .. }))
        ));
        // Simulate process loss after the target commit and before the outbox ack.
        jobs.admit(&job)?;
        drop(claim);

        let reopened = TriggerAdmissionStore::new(root.path());
        let ack = reopened
            .reconcile(&schedule.key, &jobs)
            .map_err(ctx("reconcile after restart"))?
            .ok_or(TestError::Missing("acknowledged occurrence"))?;
        assert!(ack.admitted());
        assert_eq!(ack.work_id(), occurrence.work_id());
        assert!(
            reopened
                .claim(&schedule, &occurrence)
                .map_err(ctx("repeated claim"))?
                .is_none()
        );
        assert_eq!(
            ack,
            reopened
                .commit_due(&schedule, &job, Timestamp::UNIX_EPOCH)
                .map_err(ctx("identical replay"))?
        );
        let mut before = job.clone();
        before.input = json!({"reminder": "a different occurrence payload"});
        assert!(matches!(
            reopened.commit_due(&schedule, &before, Timestamp::UNIX_EPOCH),
            Err(TriggerStoreError::PayloadConflict)
        ));
        assert_eq!(jobs.get(ack.work_id())?, job);
        Ok(())
    }

    #[test]
    fn revision_cas_fences_unadmitted_work_and_preserves_a_new_due_identity() -> TestResult {
        let root = tempfile::tempdir()?;
        let store = TriggerAdmissionStore::new(root.path());
        let jobs = JobStore::new(root.path());
        let first = schedule();
        let first_job = job(&first)?;
        store.create(&first).map_err(ctx("create trigger"))?;
        let old = store
            .commit_due(&first, &first_job, Timestamp::UNIX_EPOCH)
            .map_err(ctx("commit original occurrence"))?;

        let mut second = first.clone();
        second.fence.trigger_revision += 1;
        second.fence.grant_revision += 1;
        let second_job = job(&second)?;
        store
            .replace(&first.fence, &second)
            .map_err(ctx("replace original revision"))?;
        assert!(matches!(
            store.claim(&first, &old),
            Err(TriggerStoreError::Stale)
        ));
        assert!(matches!(
            store.replace(&first.fence, &second),
            Err(TriggerStoreError::Stale)
        ));
        assert!(matches!(
            store.commit_due(&second, &second_job, Timestamp::UNIX_EPOCH),
            Err(TriggerStoreError::PreviousAdmissionPending)
        ));
        assert!(
            store
                .reconcile(&first.key, &jobs)
                .map_err(ctx("reconcile fenced intent"))?
                .is_none()
        );
        assert!(matches!(
            jobs.get(old.work_id()),
            Err(SessionStoreError::JobNotFound { .. })
        ));

        let occurrence = store
            .commit_due(&second, &second_job, Timestamp::UNIX_EPOCH)
            .map_err(ctx("commit replacement"))?;
        assert_ne!(occurrence.work_id(), old.work_id());
        let acknowledged = store
            .claim(&second, &occurrence)
            .map_err(ctx("claim replacement"))?
            .ok_or(TestError::Missing("replacement claim"))?
            .admit_or_reconcile(&jobs, &second_job)
            .map_err(ctx("admit replacement"))?;
        assert!(acknowledged.admitted());
        assert_eq!(jobs.get(acknowledged.work_id())?, second_job);

        let mut third = second.clone();
        third.fence.trigger_revision += 1;
        let third_job = job(&third)?;
        store
            .replace(&second.fence, &third)
            .map_err(ctx("edit while prior job is active"))?;
        assert_eq!(
            store
                .reconcile(&third.key, &jobs)
                .map_err(ctx("observe active prior job"))?,
            Some(acknowledged.clone())
        );
        assert!(matches!(
            store.commit_due(&third, &third_job, Timestamp::UNIX_EPOCH),
            Err(TriggerStoreError::PreviousAdmissionPending)
        ));
        jobs.cancel(
            acknowledged.work_id(),
            &CancelRequest {
                cancelled_at: Timestamp::UNIX_EPOCH,
                cancelled_by: ApprovalActor::Operator {
                    id: "owner".to_owned(),
                },
                reason: "test cancellation".to_owned(),
            },
        )?;
        assert!(
            store
                .reconcile(&third.key, &jobs)
                .map_err(ctx("reconcile terminal job"))?
                .is_none()
        );
        store
            .commit_due(&third, &third_job, Timestamp::UNIX_EPOCH)
            .map_err(ctx("commit after prior job finished"))?;
        Ok(())
    }
}
