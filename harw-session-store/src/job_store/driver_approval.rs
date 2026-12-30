//! A personal decision must be durable before its Ready row. Keep the
//! previous release in the same slot until the record replacement succeeds.
//! The normal claim resolves this slot while it holds the owning job lock.

use super::*;

// A versioned outer key keeps old JobApproval decoders from treating either
// nested decision as current. A new stage always contains at most one prior
// plain release, including after an interrupted preparation.
#[derive(PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Staged {
    work_driver_approval_v1: ContentDigest,
    previous: Option<JobApproval>,
    release: JobApproval,
    blocked: JobCompletion,
}

// Retain the exact commitment if the process stops after publishing a flat
// JobApproval but before the Running rename. Older flat readers ignore the
// extra field. It carries no earlier answer, question or launch metadata.
#[derive(Serialize, Deserialize)]
struct Published {
    #[serde(flatten)]
    release: JobApproval,
    work_driver_claim_v1: ContentDigest,
}

enum Entry {
    Staged(Box<Staged>),
    Published(Published),
    Plain(JobApproval),
}

fn read(store: &RecordStore<StoredJob>, work: &WorkId) -> SessionStoreResult<Option<Entry>> {
    let Some(bytes) = store.read_sidecar(APPROVALS_KIND, work.as_str())? else {
        return Ok(None);
    };
    // Never fall back to a flat approval for an unknown or malformed
    // envelope, even when it also carries otherwise valid flat fields.
    let keys: std::collections::BTreeMap<String, serde::de::IgnoredAny> =
        serde_json::from_slice(&bytes)?;
    let entry = if keys.keys().any(|key| {
        key.starts_with("work_driver_approval_")
            || (key.starts_with("work_driver_claim_") && key != "work_driver_claim_v1")
            || matches!(key.as_str(), "previous" | "release" | "blocked")
    }) {
        Entry::Staged(serde_json::from_slice(&bytes)?)
    } else if keys.contains_key("work_driver_claim_v1") {
        Entry::Published(serde_json::from_slice(&bytes)?)
    } else {
        Entry::Plain(serde_json::from_slice(&bytes)?)
    };
    Ok(Some(entry))
}

// This marker survives even if both launch sidecars and the checkpoint
// disappear. Its presence always rules out a direct enqueue.
pub(super) fn personal_release(
    store: &RecordStore<StoredJob>,
    work: &WorkId,
) -> SessionStoreResult<bool> {
    Ok(matches!(
        read(store, work)?,
        Some(Entry::Staged(_) | Entry::Published(_))
    ))
}

fn mismatch(row: &StoredJob) -> SessionStoreError {
    SessionStoreError::JobApprovalMismatch {
        work_id: row.job.id.clone(),
    }
}

fn claim_commitment(
    store: &RecordStore<StoredJob>,
    row: &StoredJob,
    release: &JobApproval,
) -> SessionStoreResult<ContentDigest> {
    let DriverLaunch::Personal { binding, .. } = driver_launch(row, store)? else {
        return Err(mismatch(row));
    };
    let (checkpoint, _) = parked_checkpoint(row, store)?;
    Ok(ContentDigest::of(&serde_json::to_vec(&(
        "harw/personal-work-driver/claim/v1",
        row,
        binding,
        ContentDigest::of(&checkpoint),
        release,
    ))?))
}

impl Published {
    fn visible(
        self,
        store: &RecordStore<StoredJob>,
        row: &StoredJob,
    ) -> SessionStoreResult<JobApproval> {
        // After the winning claim the worker can update its checkpoint.
        // The flat approval remains the historical decision for that pause.
        if self.release.work_id != row.job.id
            || (row.job.state == JobState::Ready
                && self.work_driver_claim_v1 != claim_commitment(store, row, &self.release)?)
        {
            return Err(mismatch(row));
        }
        Ok(self.release)
    }
}

fn commitment(
    approval_id: &str,
    previous: &Option<JobApproval>,
    release: &JobApproval,
) -> SessionStoreResult<ContentDigest> {
    Ok(ContentDigest::of(&serde_json::to_vec(&(
        "harw/personal-work-driver/release/v1",
        approval_id,
        previous,
        release,
    ))?))
}

impl Staged {
    fn visible(self,jobs:&JobStore,store:&RecordStore<StoredJob>,row:&StoredJob)->SessionStoreResult<Option<JobApproval>> {
        let reject = || mismatch(row);
        let release = &self.release;
        let prior_revision = release.revision.checked_sub(1).ok_or_else(reject)?;
        if release.work_id != row.job.id
            || release.unblocked_lease_epoch != Some(row.lease_epoch)
            || !matches!(release.approved_by, ApprovalActor::Operator { .. })
            || release.approved_at < self.blocked.completed_at
            || row.job.attempts != 0
            || row.lease.is_some()
        {
            return Err(reject());
        }
        let committed = match row.job.state {
            JobState::Blocked
                if row.revision == prior_revision
                    && row.job.updated_at == self.blocked.completed_at
                    && row.completion.as_ref() == Some(&self.blocked)
                    && row.cancellation.is_none() =>
            {
                false
            }
            JobState::Ready
                if row.revision == release.revision
                    && row.job.updated_at == release.approved_at
                    && row.completion.is_none()
                    && row.cancellation.is_none() =>
            {
                true
            }
            // A cancellation can win from either side of the record rename.
            // Retain the right audit history without ever reviving the job.
            JobState::Cancelled if row.cancellation.is_some() => {
                match row.revision.checked_sub(release.revision) {
                    Some(0) => false,
                    Some(1) => true,
                    _ => return Err(reject()),
                }
            }
            _ => return Err(reject()),
        };
        // Recreate only the fields changed by unblock (and possibly cancel).
        // The original selector commits every other field, the exact launch
        // and every byte of the live checkpoint, even beyond the summary.
        let mut source = row.clone();
        source.job.state = JobState::Blocked;
        source.job.updated_at = self.blocked.completed_at;
        source.revision = prior_revision;
        source.completion = Some(self.blocked);
        source.cancellation = None;
        let pause = jobs.work_driver_pause_at(&source,Some(store))?.ok_or_else(reject)?;
        if self.work_driver_approval_v1 != commitment(&pause.approval_id, &self.previous, release)?
        {
            return Err(reject());
        }
        Ok(if committed {
            Some(self.release)
        } else {
            self.previous
        })
    }
}

impl JobStore {
    pub(super) fn read_approval(
        &self,
        store: &RecordStore<StoredJob>,
        work: &WorkId,
    ) -> SessionStoreResult<Option<JobApproval>> {
        match read(store, work)? {
            None => Ok(None),
            Some(Entry::Plain(approval)) => Ok(Some(approval)),
            Some(Entry::Published(entry)) => {
                let row = store.load(work.as_str())?;
                entry.visible(store, &row).map(Some)
            }
            Some(Entry::Staged(stage)) => {
                let row = store.load(work.as_str())?;
                // A failed proposal and its replacement can share a timestamp.
                // Never pair the old answer with the new Ready row across a
                // concurrent replacement of the approval slot.
                if !matches!(read(store, work)?, Some(Entry::Staged(current)) if current == stage) {
                    return Err(mismatch(&row));
                }
                stage.visible(self,store,&row)
            }
        }
    }

    // Called after the exact ApprovalId check, still under the mutation lock.
    pub(super) fn stage_driver_release(
        &self,
        row: &StoredJob,
        approval_id: &str,
        release: JobApproval,
    ) -> SessionStoreResult<()> {
        let previous = self.get_approval(&row.job.id)?;
        let valid_history = match &previous {
            None => row.lease_epoch == 1,
            Some(prior) => {
                prior.work_id == row.job.id
                    && prior.unblocked_lease_epoch == row.lease_epoch.checked_sub(1)
                    && prior.approved_at >= row.submitted_at
                    && prior.approved_at <= row.job.updated_at
                    && matches!(prior.approved_by, ApprovalActor::Operator { .. })
                    && row
                        .revision
                        .checked_sub(prior.revision)
                        .is_some_and(|delta| delta >= 2)
            }
        };
        if !valid_history
            || release.revision <= row.revision
            || release.revision == u64::MAX
            || row
                .lease_epoch
                .checked_mul(3)
                .is_none_or(|min| release.revision < min)
        {
            return Err(mismatch(row));
        }
        let staged = Staged {
            work_driver_approval_v1: commitment(approval_id, &previous, &release)?,
            previous,
            release,
            blocked: row.completion.clone().ok_or_else(|| mismatch(row))?,
        };
        self.store()?.write_sidecar_checked(
            APPROVALS_KIND,
            row.job.id.as_str(),
            &serde_json::to_vec(&staged)?,
            || Ok(()),
        )
    }

    // Both claim and claim_exact reach this point before changing the row.
    // The launcher already checked eligibility. Repeat the durable decision
    // check here so cancellation, checkpoint loss or a stale scan cannot race it.
    pub(super) fn driver_claim_release(
        &self,
        store:&RecordStore<StoredJob>,
        row: &StoredJob,
        now: Timestamp,
    ) -> SessionStoreResult<Option<Vec<u8>>> {
        if row.job.state != JobState::Ready
            || !matches!(&row.job.kind, harw_job_core::JobKind::Custom(name) if name == "work_driver")
        {
            return Ok(None);
        }
        let work = &row.job.id;
        let DriverLaunch::Personal { .. } = driver_launch(row, store)? else {
            return Ok(None);
        };
        let approval = read(store, work)?;
        if row.job.attempts != 0
            || row.lease.is_some()
            || row.cancellation.is_some()
            || row.completion.is_some()
        {
            return Err(mismatch(row));
        }
        if row.lease_epoch == 0 {
            if approval.is_some() || store.read_sidecar("work_driver",work.as_str())?.is_some() {
                return Err(mismatch(row));
            }
            return Ok(None);
        }
        match approval {
            Some(Entry::Staged(stage)) => {
                let current = stage.visible(self,store,row)?.ok_or_else(|| mismatch(row))?;
                if now < current.approved_at {
                    return Err(mismatch(row));
                }
                let flat = Published {
                    work_driver_claim_v1: claim_commitment(store, row, &current)?,
                    release: current,
                };
                Ok(Some(serde_json::to_vec(&flat)?))
            }
            Some(Entry::Published(entry)) => {
                if now < entry.visible(store, row)?.approved_at {
                    return Err(mismatch(row));
                }
                Ok(None)
            }
            // Legacy releases predate both envelopes. Require the exact
            // revision, epoch, timestamp and a matching parked checkpoint.
            Some(Entry::Plain(release))
                if release.work_id == *work
                    && release.revision == row.revision
                    && release.unblocked_lease_epoch == Some(row.lease_epoch)
                    && release.approved_at == row.job.updated_at
                    && release.approved_at <= now
                    && row
                        .lease_epoch
                        .checked_mul(3)
                        .is_some_and(|min| release.revision >= min)
                    && matches!(release.approved_by, ApprovalActor::Operator { .. }) =>
            {
                parked_checkpoint(row, store)?;
                Ok(None)
            }
            _ => Err(mismatch(row)),
        }
    }
}
