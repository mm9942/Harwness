//! A private translation job consumes a regular WorkDriver seat. The profile
//! holds only a charge and a digest of the mounted directory identity. Never
//! open a pathname supplied by a charge or look for the job in the profile.

use super::*;

const KIND: &str = "app-adapter.private-translate.v1";

pub(super) fn lane(job: &StoredJob, private: bool) -> Option<&'static str> {
    if !private {
        return lane_for(job);
    }
    (matches!(&job.job.kind, JobKind::Custom(kind) if kind == KIND)
        && job.job.retry.max_attempts == 1)
        .then_some(LANE_WORK_DRIVER)
}

pub(super) struct Source {
    pub(super) id: ContentDigest,
    pub(super) jobs: Records,
    release: Option<Records>,
}

#[cfg(unix)]
fn identity(records: &Records) -> io::Result<ContentDigest> {
    use std::os::unix::fs::MetadataExt;
    let meta = records.root_dir().try_clone()?.into_std_file().metadata()?;
    let mut bytes = b"harw.paired.job-directory/v1\0".to_vec();
    bytes.extend_from_slice(&meta.dev().to_be_bytes());
    bytes.extend_from_slice(&meta.ino().to_be_bytes());
    Ok(ContentDigest::of(&bytes))
}

impl Source {
    #[cfg(unix)]
    fn open(jobs: &Records) -> io::Result<Self> {
        Ok(Self {
            id: identity(jobs)?,
            jobs: Records::from_dir(jobs.root_dir().try_clone()?),
            release: None,
        })
    }

    pub(super) fn bind(&mut self, profile: &Records) -> io::Result<()> {
        #[cfg(unix)]
        if self.id == identity(profile)? {
            return Err(malformed());
        }
        self.release = Some(Records::from_dir(profile.root_dir().try_clone()?));
        Ok(())
    }

    // The profile writer and the per-work presence lock are held. The
    // private job lock is last, in the ordinary admission lock order.
    pub(super) fn keep(&self, entry: &Charge) -> io::Result<bool> {
        if entry.paired_store != Some(self.id) {
            return Ok(true);
        }
        let row = self.jobs.load(entry.work.as_str()).map_err(io::Error::other)?;
        if row.job.id != entry.work || binding(&row)? != entry.binding
            || lane(&row, true) != Some(entry.lane.as_str())
        {
            return Err(malformed());
        }
        if row.job.state != JobState::Running {
            // No claim escaped, or the exact job has already terminated.
            let unstarted = entry.token.is_none() && row.lease_epoch == 0
                && matches!(row.job.state, JobState::Ready | JobState::Pending);
            let terminal = matches!(row.job.state,
                JobState::Cancelled | JobState::Completed | JobState::Failed);
            return if row.lease.is_none() && (unstarted || terminal) {
                Ok(false)
            } else {
                Err(malformed())
            };
        }
        if !entry.matches(&row)? {
            return Err(malformed());
        }
        if !row.lease.as_ref().ok_or_else(malformed)?.is_expired(Timestamp::now()) {
            return Ok(true);
        }

        // Never schedule a retry or settle an owner allocation here. A lost
        // lease terminates only the exact, single-attempt private job.
        struct Changed;
        impl From<StoreError> for Changed {
            fn from(_: StoreError) -> Self { Self }
        }
        self.jobs.update_locked(entry.work.as_str(), |current| {
            if *current != row {
                return Err(Changed);
            }
            let expired = harw_job_store::mechanics::expire_if_due(
                current, Timestamp::now(), harw_job_store::LEASE_EXPIRED_EXHAUSTED_REASON,
            )?;
            if expired.is_none() || current.job.state != JobState::Failed {
                return Err(Changed);
            }
            Ok(false)
        }).map_err(|_| malformed())
    }

    fn reconcile(&self, profile: &Records) -> io::Result<()> {
        let Some(_compatibility) = lock(profile.lock_shared(COMPATIBILITY_LOCK))? else {
            return Ok(());
        };
        let Some(_writer) = lock(profile.lock(GATE))? else {
            return Ok(());
        };
        let Some(mut index) = read_index(profile)? else {
            return Ok(());
        };
        let prior = index.charges.len();
        index.refresh_private(profile, self)?;
        if prior != index.charges.len() {
            index.write(profile)?;
        }
        Ok(())
    }
}

// This field drops after the presence lock. A busy writer or failed read
// leaves the charge intact until the next mounted reconciliation.
impl Drop for Source {
    fn drop(&mut self) {
        if let Some(profile) = &self.release {
            let _ = self.reconcile(profile);
        }
    }
}

impl Index {
    pub(super) fn refresh_private(&mut self, profile: &Records, source: &Source) -> io::Result<()> {
        let mut active = Vec::new();
        for entry in self.charges.drain(..) {
            if entry.paired_store == Some(source.id)
                && let Some(_presence) = lock(profile.lock(&entry.key()))?
                && !source.keep(&entry)?
            {
                continue;
            }
            active.push(entry);
        }
        self.charges = active;
        Ok(())
    }
}

#[cfg(unix)]
impl ProfileAdmission {
    /// Charge the existing profile for a single approved private translation.
    /// The caller supplies the already-open mounted store, never a client path.
    ///
    /// # Errors
    /// Rejects invalid, stale or non-private candidates and unreadable controls.
    pub fn reserve_paired(
        root: &Path,
        defaults: [usize; 2],
        jobs: &RecordStore<StoredJob>,
        job: &StoredJob,
        holder: &str,
        expire: impl FnMut(&StoredJob) -> io::Result<bool>,
    ) -> io::Result<Option<Self>> {
        if job.lease_epoch != 0 || job.job.attempts != 0
            || job.completion.is_some() || job.cancellation.is_some()
        {
            return Err(malformed());
        }
        Self::reserve_from(root, defaults, job, holder, expire, Some(Source::open(jobs)?))
    }

    /// Reconcile lost paired workers when the matching profile is mounted.
    ///
    /// # Errors
    /// An invalid index or mismatched private job keeps its charge.
    pub fn reconcile_paired(root: &Path, jobs: &RecordStore<StoredJob>) -> io::Result<()> {
        let Some(profile) = Records::open_existing_ambient(root).map_err(io::Error::other)? else {
            return Ok(());
        };
        let source = Source::open(jobs)?;
        if source.id == identity(&profile)? {
            return Err(malformed());
        }
        source.reconcile(&profile)
    }
}
