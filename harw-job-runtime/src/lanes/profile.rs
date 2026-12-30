//! Profile admission shared by the daemon and detached workers.
//!
//! Lock order: the v1 shared compatibility barrier, a short profile writer,
//! the per-work presence lock, then the job's ordinary claim lock. All
//! locks are try-locks. Never hold a job lock while entering this layer.
//! The durable charge names the exact next epoch and immutable job scope.
//! It is synced before claim. A dead worker's lock disappears but its
//! Running lease stays charged through a fenced expiry or terminal state.
//! No changes to lane limits cancel or reassign an existing charge.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    time::{Duration, Instant},
};

use harw_job_store::{RecordLock, RecordStore, StoreError};
use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{LANE_MEMORY, LANE_NAMES, LANE_WORK_DRIVER, LaneStatus};
use crate::{JobClaim, JobKind, JobScope, JobState, MAX_PERMITS, MIN_PERMITS, StoredJob};

/// Legacy versions acquire this barrier exclusively until their run ends.
pub const COMPATIBILITY_LOCK: &str = "durable-job-worker-owner-v1";
const GATE: &str = "durable-job-lanes-admission-v2";
const USAGE: &str = "lane-profile-v2";
const LIMITS: &str = "lane-limits";
const STATUS: &str = "lane-status";
const MAX_STATE: u64 = 512 * 1024;
const MAX_CONFIG: u64 = 4096;

mod paired;

type Records = RecordStore<StoredJob>;

fn malformed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid profile job lane state")
}

fn invalid_limits() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid job lane limits in lane-limits.json",
    )
}

fn lock_writer(records: &Records) -> io::Result<RecordLock> {
    let start = Instant::now();
    loop {
        match records.lock(GATE) {
            Ok(held) => return Ok(held),
            Err(StoreError::Contended { .. }) if start.elapsed() < Duration::from_millis(300) => {
                std::thread::sleep(Duration::from_millis(4));
            }
            Err(StoreError::Contended { .. }) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "profile job lanes busy",
                ));
            }
            Err(error) => return Err(io::Error::other(error)),
        }
    }
}

fn lock(result: Result<RecordLock, StoreError>) -> io::Result<Option<RecordLock>> {
    match result {
        Ok(lock) => Ok(Some(lock)),
        Err(StoreError::Contended { .. }) => Ok(None),
        Err(error) => Err(io::Error::other(error)),
    }
}

fn limits(records: &Records) -> io::Result<BTreeMap<String, usize>> {
    // A real struct also rejects duplicate keys, unlike a generic map.
    #[derive(Deserialize, Default)]
    #[serde(deny_unknown_fields, default)]
    struct Limits {
        #[serde(deserialize_with = "present")]
        work_driver: Option<usize>,
        #[serde(deserialize_with = "present")]
        memory: Option<usize>,
    }
    fn present<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<usize>, D::Error> {
        usize::deserialize(de).map(Some)
    }
    let Some(bytes) = records
        .read_control(LIMITS, MAX_CONFIG)
        .map_err(|_| invalid_limits())?
    else {
        return Ok(BTreeMap::new());
    };
    let value: Limits = serde_json::from_slice(&bytes).map_err(|_| invalid_limits())?;
    let mut result = BTreeMap::new();
    for (name, value) in [
        (LANE_WORK_DRIVER, value.work_driver),
        (LANE_MEMORY, value.memory),
    ] {
        if let Some(value) = value {
            if !(MIN_PERMITS..=MAX_PERMITS).contains(&value) {
                return Err(invalid_limits());
            }
            result.insert(name.to_owned(), value);
        }
    }
    Ok(result)
}

/// Read and validate every override, failing closed on a malformed file.
///
/// # Errors
/// Invalid schema, values, names or I/O errors.
pub fn read_limits_checked(root: &Path) -> io::Result<BTreeMap<String, usize>> {
    match Records::open_existing_ambient(root).map_err(io::Error::other)? {
        None => Ok(BTreeMap::new()),
        Some(records) => limits(&records),
    }
}

pub(super) fn write_limit(root: &Path, lane: &str, value: usize) -> io::Result<()> {
    let records = Records::create_ambient(root).map_err(io::Error::other)?;
    let _writer = lock_writer(&records)?;
    let mut overrides = limits(&records)?;
    overrides.insert(lane.to_owned(), value);
    let bytes = serde_json::to_vec(&overrides).map_err(io::Error::other)?;
    records
        .write_control(LIMITS, &bytes)
        .map_err(io::Error::other)
}

pub(super) fn write_legacy_status(root: &Path, status: &[LaneStatus]) -> io::Result<()> {
    let records = Records::create_ambient(root).map_err(io::Error::other)?;
    let bytes = serde_json::to_vec(status).map_err(io::Error::other)?;
    records
        .write_control(STATUS, &bytes)
        .map_err(io::Error::other)
}

fn lane_for(job: &StoredJob) -> Option<&'static str> {
    match &job.job.kind {
        JobKind::Custom(name) => match name.as_str() {
            // `harw_ops::memory_job` wraps only these two kinds in the last one.
            "work_driver" | "intent_cycle" | "released_source_work" => Some(LANE_WORK_DRIVER),
            "memory_maintenance" | "retention_sweep" | "learning_extract" => Some(LANE_MEMORY),
            _ => None,
        },
        _ => None,
    }
}

fn binding(row: &StoredJob) -> io::Result<ContentDigest> {
    let encoded = serde_json::to_vec(&(
        "harw.profile.job-lane/v2",
        &row.job.id,
        &row.scope,
        &row.job.kind,
        &row.job.budget,
        &row.job.retry,
        row.job.created_at,
        row.submitted_at,
        &row.input,
    ))
    .map_err(io::Error::other)?;
    Ok(ContentDigest::of(&encoded))
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Charge {
    work: WorkId,
    lane: String,
    holder: String,
    epoch: u64,
    binding: ContentDigest,
    /// None for all pre-existing profile jobs. An older reader rejects an
    /// active private charge instead of resolving its ID in the wrong store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    paired_store: Option<ContentDigest>,
    /// Present after activation. Never publish a bearer credential in
    /// the profile index. A failure before activation leaves the expected
    /// holder, immutable job identity and next epoch as recovery evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<ContentDigest>,
    /// Imported pre-upgrade leases still consume capacity while valid.
    /// Only our own reservations convey authority to reconcile expiry.
    reserved: bool,
}

impl Charge {
    fn new(
        job: &StoredJob,
        holder: &str,
        epoch: u64,
        paired_store: Option<ContentDigest>,
    ) -> io::Result<Self> {
        let lane = paired::lane(job, paired_store.is_some()).ok_or_else(malformed)?;
        if holder.is_empty() || holder.len() > 128 || epoch == 0 {
            return Err(malformed());
        }
        Ok(Self {
            work: job.job.id.clone(),
            lane: lane.to_owned(),
            holder: holder.to_owned(),
            epoch,
            binding: binding(job)?,
            paired_store,
            token: None,
            reserved: true,
        })
    }

    fn key(&self) -> String {
        format!(
            "profile-lane-owner-{}",
            ContentDigest::of(self.work.as_str().as_bytes())
        )
    }

    fn matches(&self, row: &StoredJob) -> io::Result<bool> {
        Ok(row.job.id == self.work
            && row.job.state == JobState::Running
            && row.lease_epoch == self.epoch
            && row.lease.as_ref().is_some_and(|lease| {
                lease.work_id == self.work
                    && lease.epoch == self.epoch
                    && lease.holder == self.holder
                    && self.token.is_none_or(|token| lease_digest(lease) == token)
            })
            && paired::lane(row, self.paired_store.is_some()) == Some(self.lane.as_str())
            && binding(row)? == self.binding)
    }
}

fn lease_digest(lease: &crate::Lease) -> ContentDigest {
    let mut bytes = b"harw.profile.claim/v2\0".to_vec();
    bytes.extend_from_slice(lease.nonce.as_bytes());
    ContentDigest::of(&bytes)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    version: u8,
    defaults: [usize; 2],
    charges: Vec<Charge>,
}

fn read_index(records: &Records) -> io::Result<Option<Index>> {
    let Some(bytes) = records
        .read_control(USAGE, MAX_STATE)
        .map_err(io::Error::other)?
    else {
        return Ok(None);
    };
    let index: Index = serde_json::from_slice(&bytes).map_err(|_| malformed())?;
    let mut seen = BTreeSet::new();
    if index.version != 2
        || index
            .defaults
            .iter()
            .any(|n| !(MIN_PERMITS..=MAX_PERMITS).contains(n))
        || index.charges.len() > MAX_PERMITS * LANE_NAMES.len()
        || index.charges.iter().any(|entry| {
            entry.epoch == 0
                || (entry.paired_store.is_some()
                    && (!entry.reserved || entry.epoch != 1 || entry.lane != LANE_WORK_DRIVER))
                || !LANE_NAMES.contains(&entry.lane.as_str())
                || !seen.insert(entry.work.as_str().to_owned())
        })
    {
        return Err(malformed());
    }
    Ok(Some(index))
}

impl Index {
    fn apply_defaults(&mut self, requested: [usize; 2]) {
        // Two workers can straddle a profile config edit. During a drain,
        // the stricter default wins. An operator override is always live.
        if self.charges.is_empty() {
            self.defaults = requested;
        } else {
            for (current, value) in self.defaults.iter_mut().zip(requested) {
                *current = (*current).min(value);
            }
        }
    }

    fn write(&self, records: &Records) -> io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_STATE {
            return Err(malformed());
        }
        records
            .write_control(USAGE, &bytes)
            .map_err(io::Error::other)
    }

    fn refresh(
        &mut self,
        records: &Records,
        mut expire: impl FnMut(&StoredJob) -> io::Result<bool>,
    ) -> io::Result<()> {
        let mut active = Vec::new();
        for entry in self.charges.drain(..) {
            if entry.paired_store.is_some() {
                // Only refresh_private can read the bound private record.
                active.push(entry);
                continue;
            }
            // A live process still owns this reservation, including the
            // pre-claim and post-commit windows. It must release it itself.
            let Some(_presence) = lock(records.lock(&entry.key()))? else {
                active.push(entry);
                continue;
            };
            let row = records
                .load(entry.work.as_str())
                .map_err(io::Error::other)?;
            if row.job.state != JobState::Running {
                continue;
            }
            if !entry.matches(&row)? {
                return Err(malformed());
            }
            let lease = row.lease.as_ref().ok_or_else(malformed)?;
            if !lease.is_expired(Timestamp::now()) || (entry.reserved && !expire(&row)?) {
                active.push(entry);
            }
        }
        self.charges = active;
        Ok(())
    }

    fn status(&self, overrides: &BTreeMap<String, usize>) -> Vec<LaneStatus> {
        LANE_NAMES
            .into_iter()
            .zip(self.defaults)
            .map(|(lane, default)| {
                let limit = overrides.get(lane).copied().unwrap_or(default);
                let in_use = self
                    .charges
                    .iter()
                    .filter(|entry| entry.lane == lane)
                    .count();
                LaneStatus {
                    lane: lane.to_owned(),
                    limit,
                    in_use,
                    available: limit.saturating_sub(in_use),
                }
            })
            .collect()
    }
}

// Only constructed after the reserved charge and original claim have been
// matched against the actual row and the profile index has been synced.
// Do not retain, expose or serialize the bearer nonce.
struct ActivatedClaim {
    work: WorkId,
    scope: JobScope,
    kind: JobKind,
    holder: String,
    epoch: u64,
    token: ContentDigest,
    acquired_at: Timestamp,
}

/// A live process reservation. Keep through delivery of the terminal
/// result. Dropping during interruption does not free a live job lease.
#[must_use]
pub struct ProfilePermit {
    _compatibility: RecordLock,
    _presence: RecordLock,
    activated: Option<ActivatedClaim>,
    // Drop last, after both locks. See paired::Source::drop.
    paired: Option<paired::Source>,
}

impl ProfilePermit {
    /// Does this physical reservation correspond to the originally activated
    /// claim? This is only a custody comparison, never a lease-liveness check
    /// or proof that a clone of the raw claim was issued by a specific store.
    #[must_use]
    pub fn matches_activated_claim(&self, claim: &JobClaim) -> bool {
        self.activated.as_ref().is_some_and(|active| {
            active.work == claim.job.id
                && active.work == claim.lease.work_id
                && active.scope == claim.scope
                && active.kind == claim.job.kind
                && active.holder == claim.lease.holder
                && active.epoch == claim.lease.epoch
                && active.token == lease_digest(&claim.lease)
                && active.acquired_at == claim.lease.acquired_at
                && claim.lease.token() == claim.token
        })
    }
}

/// Locked pre-claim admission. Drop without claiming on any failed final
/// authority check. Never await while this short transaction is open.
#[must_use]
pub struct ProfileAdmission {
    _writer: RecordLock,
    records: Records,
    charge: Charge,
    permit: ProfilePermit,
}

impl ProfileAdmission {
    /// Reserve exactly one approved Ready job. None means full, occupied,
    /// or an old worker has exclusive ownership. A crashed holder remains
    /// charged until the trusted job adapter confirms its exact expiry.
    /// Call on a blocking worker, before acquiring the job lock.
    ///
    /// # Errors
    /// Invalid candidate, damaged controls, inability to sync the charge
    /// or validate the current ledger and lease.
    pub fn reserve(
        root: &Path,
        defaults: [usize; 2],
        job: &StoredJob,
        holder: &str,
        expire: impl FnMut(&StoredJob) -> io::Result<bool>,
    ) -> io::Result<Option<Self>> {
        Self::reserve_from(root, defaults, job, holder, expire, None)
    }

    fn reserve_from(
        root: &Path,
        defaults: [usize; 2],
        job: &StoredJob,
        holder: &str,
        expire: impl FnMut(&StoredJob) -> io::Result<bool>,
        mut paired: Option<paired::Source>,
    ) -> io::Result<Option<Self>> {
        if job.job.state != JobState::Ready
            || job.lease.is_some()
            || job.not_before > Timestamp::now()
            || defaults
                .iter()
                .any(|n| !(MIN_PERMITS..=MAX_PERMITS).contains(n))
        {
            return Err(malformed());
        }
        let charge = Charge::new(
            job,
            holder,
            job.lease_epoch.checked_add(1).ok_or_else(malformed)?,
            paired.as_ref().map(|source| source.id),
        )?;
        let records = Records::create_ambient(root).map_err(io::Error::other)?;
        let Some(compatibility) = lock(records.lock_shared(COMPATIBILITY_LOCK))? else {
            return Ok(None);
        };
        let writer = lock_writer(&records)?;
        let overrides = limits(&records)?;
        let mut index = index_for_consumer(&records, defaults)?;
        let prior = (index.defaults, index.charges.len());
        index.refresh(&records, expire)?;
        if let Some(source) = &mut paired {
            source.bind(&records)?;
            index.refresh_private(&records, source)?;
        }
        index.apply_defaults(defaults);
        if index.charges.iter().any(|c| c.work == charge.work)
            || index
                .status(&overrides)
                .iter()
                .any(|s| s.lane == charge.lane && s.available == 0)
        {
            if prior != (index.defaults, index.charges.len()) {
                index.write(&records)?;
            }
            return Ok(None);
        }
        let Some(presence) = lock(records.lock(&charge.key()))? else {
            return Ok(None);
        };
        let jobs = paired.as_ref().map_or(&records, |source| &source.jobs);
        if jobs
            .load(job.job.id.as_str())
            .map_err(io::Error::other)?
            != *job
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "job changed before reservation",
            ));
        }
        index.charges.push(charge.clone());
        index.write(&records)?;
        Ok(Some(Self {
            _writer: writer,
            records,
            charge,
            permit: ProfilePermit {
                _compatibility: compatibility,
                _presence: presence,
                activated: None,
                paired,
            },
        }))
    }

    /// Check the exact lease returned by claim and release the profile
    /// writer. Only the presence and compatibility locks survive.
    ///
    /// # Errors
    /// Wrong work, worker, lease or fencing epoch.
    pub fn activate(mut self, claim: &JobClaim) -> io::Result<ProfilePermit> {
        if claim.job.id != self.charge.work
            || claim.lease.work_id != self.charge.work
            || claim.lease.holder != self.charge.holder
            || claim.lease.epoch != self.charge.epoch
            || claim.lease.token() != claim.token
            || claim.lease.is_expired(Timestamp::now())
        {
            return Err(malformed());
        }
        let jobs = self.permit.paired.as_ref().map_or(&self.records, |source| &source.jobs);
        let current = jobs
            .load(self.charge.work.as_str())
            .map_err(io::Error::other)?;
        if !self.charge.matches(&current)?
            || current.scope != claim.scope
            || current.job != claim.job
            || current.lease.as_ref() != Some(&claim.lease)
        {
            return Err(malformed());
        }
        let mut index = read_index(&self.records)?.ok_or_else(malformed)?;
        let entry = index
            .charges
            .iter_mut()
            .find(|c| **c == self.charge)
            .ok_or_else(malformed)?;
        let token = lease_digest(&claim.lease);
        entry.token = Some(token);
        index.write(&self.records)?;
        self.permit.activated = Some(ActivatedClaim {
            work: claim.job.id.clone(),
            scope: claim.scope.clone(),
            kind: claim.job.kind.clone(),
            holder: claim.lease.holder.clone(),
            epoch: claim.lease.epoch,
            token,
            acquired_at: claim.lease.acquired_at,
        });
        Ok(self.permit)
    }
}

fn index_for_consumer(records: &Records, defaults: [usize; 2]) -> io::Result<Index> {
    if let Some(index) = read_index(records)? {
        return Ok(index);
    }
    // Upgrade while holding the v1 barrier. A previously interrupted
    // worker's durable lease cannot be forgotten when a profile is opened.
    let mut charges = Vec::new();
    for row in records
        .list_all(|row| row.job.state == JobState::Running && lane_for(row).is_some())
        .map_err(io::Error::other)?
    {
        let lease = row.lease.as_ref().ok_or_else(malformed)?;
        let mut charge = Charge::new(&row, &lease.holder, row.lease_epoch, None)?;
        charge.reserved = false;
        charge.token = Some(lease_digest(lease));
        if !charge.matches(&row)? || charges.len() >= LANE_NAMES.len() * MAX_PERMITS {
            return Err(malformed());
        }
        charges.push(charge);
    }
    Ok(Index {
        version: 2,
        defaults,
        charges,
    })
}

/// Open a profile and reconcile its recorded charges, even if its queue
/// currently has no Ready job. Does not publish a second status counter.
///
/// # Errors
/// Invalid defaults, damaged controls or errors during reconciliation.
pub fn refresh_profile(
    root: &Path,
    defaults: [usize; 2],
    expire: impl FnMut(&StoredJob) -> io::Result<bool>,
) -> io::Result<Option<Vec<LaneStatus>>> {
    if defaults
        .iter()
        .any(|n| !(MIN_PERMITS..=MAX_PERMITS).contains(n))
    {
        return Err(malformed());
    }
    let records = Records::create_ambient(root).map_err(io::Error::other)?;
    let Some(_compatibility) = lock(records.lock_shared(COMPATIBILITY_LOCK))? else {
        return Ok(None);
    };
    let _writer = lock_writer(&records)?;
    let overrides = limits(&records)?;
    let prior = read_index(&records)?;
    let initial = prior.as_ref().map(|idx| (idx.defaults, idx.charges.len()));
    let mut index = match prior {
        Some(idx) => idx,
        None => index_for_consumer(&records, defaults)?,
    };
    index.refresh(&records, expire)?;
    index.apply_defaults(defaults);
    if initial != Some((index.defaults, index.charges.len())) {
        index.write(&records)?;
    }
    Ok(Some(index.status(&overrides)))
}

/// Is this precise interrupted claim still charged, with no live owner?
/// A read-only recovery hint. The authorized launcher must still check its
/// workspace and revalidate the observed lease under the job lock.
///
/// # Errors
/// Unreadable state or a damaged control document.
pub fn abandoned_charge(root: &Path, observed: &StoredJob) -> io::Result<bool> {
    if observed.job.state != JobState::Running {
        return Ok(false);
    }
    let Some(records) = Records::open_existing_ambient(root).map_err(io::Error::other)? else {
        return Ok(false);
    };
    let Some(_compatibility) = lock(records.lock_shared(COMPATIBILITY_LOCK))? else {
        return Ok(false);
    };
    let _writer = lock_writer(&records)?;
    let Some(index) = read_index(&records)? else {
        return Ok(false);
    };
    let Some(entry) = index
        .charges
        .iter()
        .find(|charge| charge.reserved && charge.paired_store.is_none() && charge.work == observed.job.id)
    else {
        return Ok(false);
    };
    if !entry.matches(observed)? {
        return Ok(false);
    }
    let Some(_presence) = lock(records.lock(&entry.key()))? else {
        return Ok(false);
    };
    Ok(records
        .load(observed.job.id.as_str())
        .map_err(io::Error::other)?
        == *observed)
}

/// Profile-wide live demand, including draining and interrupted leases.
/// Legacy status remains readable only until the first profile admission.
/// This projection never expires a job or changes the operator's limits.
///
/// # Errors
/// Invalid controls or an unreadable job referenced by a current charge.
pub fn read_status_checked(root: &Path) -> io::Result<Vec<LaneStatus>> {
    let Some(records) = Records::open_existing_ambient(root).map_err(io::Error::other)? else {
        return Ok(Vec::new());
    };
    let _writer = lock_writer(&records)?;
    let overrides = limits(&records)?;
    if let Some(mut index) = read_index(&records)? {
        index.refresh(&records, |_| Ok(false))?;
        return Ok(index.status(&overrides));
    }
    match records
        .read_control(STATUS, MAX_CONFIG)
        .map_err(io::Error::other)?
    {
        Some(bytes) => serde_json::from_slice(&bytes).map_err(|_| malformed()),
        None => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod kind_tests {
    use super::*;
    use crate::{Budget, Job, JobScope, RetryPolicy};
    use harw_types::{ApprovalActor, TenantId, WorkspaceId};

    fn job(kind: &str) -> StoredJob {
        let now = Timestamp::now();
        StoredJob {
            job: Job::new(
                WorkId::from_str("kind"),
                JobKind::Custom(kind.to_owned()),
                Budget::unbounded(),
                RetryPolicy {
                    max_attempts: 1,
                    base_delay: jiff::SignedDuration::from_secs(1),
                    factor: 1.0,
                    max_delay: jiff::SignedDuration::from_secs(1),
                    jitter: 0.0,
                },
                now,
            ),
            scope: JobScope::new(
                TenantId::from_str("tenant"),
                WorkspaceId::from_str("workspace"),
                ApprovalActor::Operator { id: "local".into() },
            ),
            input: serde_json::Value::Null,
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        }
    }

    #[test]
    fn work_with_released_sources_counts_as_a_driver_run() {
        for (kind, lane) in [
            ("work_driver", Some(LANE_WORK_DRIVER)),
            ("intent_cycle", Some(LANE_WORK_DRIVER)),
            ("released_source_work", Some(LANE_WORK_DRIVER)),
            ("retention_sweep", Some(LANE_MEMORY)),
            ("released_source_worker", None),
        ] {
            assert_eq!(lane_for(&job(kind)), lane, "{kind}");
        }
    }
}

#[cfg(test)]
mod tests;
