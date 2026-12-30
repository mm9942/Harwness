//! Append-only job observations. The journal and the ordinary checkpoint
//! have separate commit points. Neither a checkpoint nor a final outcome
//! is needed for recovery. Only a domain verifier can interpret the bytes.
//!
//! The job lock serializes publishers. One atomic sidecar rename commits an
//! entry. A second, redundant tip detects lost tails. A crash between those
//! two renames leaves exactly one complete, unindexed entry. Never replace
//! a damaged entry or silently start a new chain after corruption.

use super::*;
use std::sync::{Mutex, Weak};

const JOURNAL: &str = "work-driver-observations-v1";
const MAX_PAYLOAD: usize = 128 * 1024;
const MAX_ENTRIES: usize = 128;
const MAX_TOTAL: usize = 4 * 1024 * 1024;
// JSON encodes an opaque byte with at most three digits plus a comma.
const MAX_WIRE: u64 = (4 * MAX_PAYLOAD + 2048) as u64;

/// One durable observation, without the bearer nonce or any grant of authority.
/// Attempt is one-based. Renewals update the record revision, never the epoch.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverObservation {
    pub payload: Vec<u8>,
    pub attempt: u32,
    pub epoch: u64,
    pub revision: u64,
    pub lease: ContentDigest,
    pub digest: ContentDigest,
}

fn refused(work: &WorkId) -> SessionStoreError {
    SessionStoreError::JobClaimChanged { work_id: work.clone() }
}

fn damaged(row: &StoredJob) -> SessionStoreError {
    SessionStoreError::CorruptJob {
        work_id: row.job.id.clone(),
        detail: "invalid WorkDriver observation history".into(),
    }
}

// Storage cannot depend on harw-ops. Its typed Memory decoder is supplied
// by the caller. A decoder can reject a row but cannot change the job,
// scope, lease, counters or input that this store binds.
pub(super) fn driver_candidate(row: &StoredJob) -> bool {
    matches!(&row.job.kind, harw_job_core::JobKind::Custom(name)
        if name == "work_driver"
            || (name == "released_source_work" && row.input["work_kind"] == "work_driver"))
}

fn direct_driver(row: &StoredJob) -> Option<StoredJob> {
    matches!(&row.job.kind, harw_job_core::JobKind::Custom(name) if name == "work_driver")
        .then(|| row.clone())
}

// Independently enforce the v1 envelope's exact projection. In particular
// the presence of a nested "work_kind" field alone cannot select this route.
fn released_input(row: &StoredJob) -> Option<&serde_json::Value> {
    let envelope = row.input.as_object()?;
    let reader = envelope.get("reader")?.as_str()?;
    let sources = envelope.get("sources")?.as_array()?;
    let input = envelope.get("input")?;
    let valid_id = |v: &str, len: usize| v.len() == len && v.bytes().all(|c|
        matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    let fields = if let Some(origin) = envelope.get("driver_origin") {
        let fields = origin.as_object()?;
        serde_json::from_value::<ContentDigest>(fields.get("reader")?.clone()).ok()?;
        if fields.len() != 2 || !fields.get("goal")?.is_object() { return None; }
        6
    } else { 5 };
    if envelope.len() != fields || envelope.get("schema_version")?.as_u64()? != 1
        || envelope.get("work_kind")?.as_str()? != "work_driver"
        || !valid_id(reader, 32) || sources.is_empty()
        || !input.is_object() || input.get("personal_execution").is_some()
        || input.get("work_kind").is_some() || input.get("schema_version")?.as_u64()? != 1
        || !input.get("spec")?.is_object()
        || input.get("tenant").is_some_and(|id| id.as_str() != Some(row.scope.tenant().as_str()))
        || input.get("orchestrator_role")?.as_str()?.trim().is_empty()
        || !matches!(row.scope.submitter(), ApprovalActor::Operator { id }
            if input.get("requested_by").and_then(serde_json::Value::as_str) == Some(id.as_str()))
    {
        return None;
    }
    match (input.get("goal_id"), input.get("target")) {
        (Some(goal), None) if !goal.as_str()?.trim().is_empty() => {}
        (None, Some(plan)) if !plan.get("plan_id")?.as_str()?.trim().is_empty()
            && plan.get("plan_revision")?.is_u64() => {}
        _ => return None,
    }
    let mut parts = std::collections::BTreeSet::new();
    for source in sources {
        let project = source.get("project")?.as_str()?;
        let part = source.get("part")?.as_str()?;
        if source.as_object()?.len() != 3 || !source.get("epoch")?.is_u64()
            || !valid_id(project, 32) || project == reader || !valid_id(part, 64)
            || !parts.insert(part)
        {
            return None;
        }
    }
    Some(input)
}

fn projected_driver(
    row: &StoredJob, effective: fn(&StoredJob) -> Option<StoredJob>,
) -> SessionStoreResult<StoredJob> {
    let deny = || refused(&row.job.id);
    if !driver_candidate(row) { return Err(deny()); }
    let mut expected = row.clone();
    if matches!(&row.job.kind, harw_job_core::JobKind::Custom(name) if name == "released_source_work") {
        expected.input = released_input(row).ok_or_else(deny)?.clone();
        expected.job.kind = harw_job_core::JobKind::Custom("work_driver".into());
    } else if row.input.get("work_kind").is_some() {
        return Err(deny());
    }
    if effective(row).as_ref() != Some(&expected) { return Err(deny()); }
    Ok(expected)
}

fn bound_identity(
    jobs: &JobStore, store: &RecordStore<StoredJob>, row: &StoredJob,
    effective: fn(&StoredJob) -> Option<StoredJob>,
) -> SessionStoreResult<ContentDigest> {
    let inner = projected_driver(row, effective)?;
    // Validate the launch pin inside the actual input, not on its envelope.
    let binding = identity(jobs, store, &inner)?;
    if row.job.kind == inner.job.kind { return Ok(binding); }
    if store.read_sidecar(WORK_DRIVER_PERSONAL_ROUTES, row.job.id.as_str())?.is_some() {
        return Err(refused(&row.job.id));
    }
    // Only the wrapped format gets a new domain. Existing direct journal
    // links have the same digest, even when read through the effective API.
    let bytes = serde_json::to_vec(&(
        "harw.driver.released-observations/v1", &row.job.kind, &row.input, binding,
    ))?;
    Ok(ContentDigest::of(&bytes))
}

fn identity(
    jobs: &JobStore, store: &RecordStore<StoredJob>, row: &StoredJob,
) -> SessionStoreResult<ContentDigest> {
    if !matches!(&row.job.kind, harw_job_core::JobKind::Custom(name) if name == "work_driver") {
        return Err(refused(&row.job.id));
    }
    let launch = match driver_launch_origin(row, store)? {
        DriverLaunch::Direct => None,
        DriverLaunch::Local(binding) => Some(("local", ContentDigest::of(&binding))),
        DriverLaunch::Personal { binding, .. } => Some(("personal", binding)),
    };
    identity_for_launch(jobs,row,launch)
}

fn identity_for_launch(jobs:&JobStore,row:&StoredJob,
    launch:Option<(&str,ContentDigest)>)->SessionStoreResult<ContentDigest>{
    let bytes = serde_json::to_vec(&(
        "harw.driver.observations/v1", jobs.root(), &row.job.id, &row.job.kind,
        &row.scope, &row.input, row.submitted_at, row.job.created_at, &row.job.budget,
        &row.job.retry, launch,
    ))?;
    Ok(ContentDigest::of(&bytes))
}

fn link(
    previous: ContentDigest, ordinal: usize, attempt: u32, epoch: u64,
    revision: u64, lease: ContentDigest, payload: &[u8],
) -> SessionStoreResult<ContentDigest> {
    let bytes = serde_json::to_vec(&(
        "harw.driver.observation/v1", previous, ordinal, attempt, epoch, revision,
        lease, ContentDigest::of(payload),
    ))?;
    Ok(ContentDigest::of(&bytes))
}

// Distinct fixed prefixes keep all slots separate even for job IDs ending
// in digits, underscores or "tip". The store applies its own ID validation.
fn slot(row: &StoredJob, index: usize) -> String {
    format!("item-{index:03}-{}", row.job.id.as_str())
}

fn tip(row: &StoredJob) -> String {
    format!("tip-{}", row.job.id.as_str())
}

fn journal(store: &RecordStore<StoredJob>) -> SessionStoreResult<Option<RecordStore<StoredJob>>> {
    let dir = store.root_dir();
    match dir.symlink_metadata(JOURNAL) {
        Ok(meta) if meta.is_dir() => Ok(Some(RecordStore::from_dir(dir.open_dir(JOURNAL)?))),
        Ok(_) => Err(std::io::Error::other("invalid observation directory").into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

struct History {
    entries: Vec<DriverObservation>,
    size: usize,
    unindexed: bool,
}

/// A cumulative budget for journal control-document bytes and records.
/// Not an authorization or the total coverage-source budget (job/Plan/Goal
/// and retained process receipts need their own accounting).
pub struct DriverJournalReadBudget {
    remaining: u64,
    used: u64,
    max_records: usize,
    failed: bool,
}
impl DriverJournalReadBudget {
    #[must_use]
    pub fn new(max_bytes: u64, max_records: usize) -> Option<Self> {
        (max_bytes > 0 && max_bytes <= 16*1024*1024 && max_records <= MAX_ENTRIES)
            .then_some(Self {remaining:max_bytes,used:0,max_records,failed:false})
    }
    pub fn used_bytes(&self)->u64 { self.used }
    pub fn available(&self)->bool { !self.failed }
    fn fail(&mut self) {self.failed=true;self.remaining=0;}
}

fn read_history_control(dir:&RecordStore<StoredJob>,name:&str,limit:u64,row:&StoredJob,
    budget:Option<&mut DriverJournalReadBudget>)->SessionStoreResult<Option<Vec<u8>>> {
    let Some(budget)=budget else {return Ok(dir.read_control(name,limit)?);};
    if budget.failed || budget.remaining==0 {return Err(refused(&row.job.id));}
    // read_control may read one sentinel byte to detect growth. Reserve that
    // byte inside, not in addition to, the caller's remaining allowance.
    let allowed=limit.min(budget.remaining-1);
    let bytes=dir.read_control(name,allowed)?;
    if let Some(ref bytes)=bytes {
        let n=u64::try_from(bytes.len()).map_err(|_|refused(&row.job.id))?;
        budget.remaining=budget.remaining.checked_sub(n).ok_or_else(||refused(&row.job.id))?;
        budget.used=budget.used.checked_add(n).ok_or_else(||refused(&row.job.id))?;
    }
    Ok(bytes)
}

fn history(
    store: &RecordStore<StoredJob>, row: &StoredJob, origin: ContentDigest,
) -> SessionStoreResult<History> {
    history_guarded(store,row,origin,None,||true)
}

fn history_guarded(
    store:&RecordStore<StoredJob>,row:&StoredJob,origin:ContentDigest,
    mut budget:Option<&mut DriverJournalReadBudget>,mut live:impl FnMut()->bool,
)->SessionStoreResult<History> {
    if !live() || budget.as_ref().is_some_and(|b|b.failed) {return Err(refused(&row.job.id));}
    let Some(dir)=journal(store)? else {return Ok(History{entries:Vec::new(),size:0,unindexed:false});};
    let max_records=budget.as_ref().map_or(MAX_ENTRIES,|b|b.max_records);
    history_from_reader(row,origin,max_records,&mut live,|name,limit,_live|{
        read_history_control(&dir,name,limit,row,budget.as_deref_mut())
    })
}

fn history_from_reader(row:&StoredJob,origin:ContentDigest,max_records:usize,
    live:&mut dyn FnMut()->bool,
    mut read:impl FnMut(&str,u64,&mut dyn FnMut()->bool)->SessionStoreResult<Option<Vec<u8>>>,
)->SessionStoreResult<History> {
    if !live() || max_records>MAX_ENTRIES{return Err(refused(&row.job.id));}
    let mut result=History{entries:Vec::new(),size:0,unindexed:false};
    let mut previous = origin;
    // Scan the bounded suffix too. An absent internal entry must not look
    // like a shorter history, even if the secondary tip is missing.
    for index in 0..MAX_ENTRIES {
        if !live() {return Err(refused(&row.job.id));}
        let Some(bytes) = read(&slot(row,index),MAX_WIRE,live)?
            else { continue };
        if !live() || result.entries.len()>=max_records {
            return Err(refused(&row.job.id));
        }
        if result.entries.len() != index { return Err(damaged(row)); }
        let item: DriverObservation = serde_json::from_slice(&bytes).map_err(|_| damaged(row))?;
        let prior = result.entries.last();
        if item.payload.is_empty() || item.payload.len() > MAX_PAYLOAD
            || item.payload.len() > MAX_TOTAL - result.size
            || item.attempt == 0 || item.attempt > row.job.attempts.saturating_add(1)
            || item.epoch == 0 || item.epoch > row.lease_epoch
            || item.revision == 0 || item.revision > row.revision
            || prior.is_some_and(|p| item.epoch < p.epoch || item.attempt < p.attempt
                || item.revision <= p.revision || (item.epoch == p.epoch
                    && (item.attempt != p.attempt || item.lease != p.lease)))
            || (item.epoch == row.lease_epoch && row.lease.as_ref().is_some_and(|l|
                l.token().endpoint_commitment() != item.lease
                    || row.job.attempts.checked_add(1) != Some(item.attempt)))
            || result.entries.iter().any(|p| p.epoch == item.epoch && p.payload == item.payload)
            || serde_json::to_vec(&item)? != bytes
            || item.digest != link(previous, index, item.attempt, item.epoch,
                item.revision, item.lease, &item.payload)?
        {
            return Err(damaged(row));
        }
        previous = item.digest;
        result.size += item.payload.len();
        result.entries.push(item);
    }
    let count = result.entries.len();
    if !live() {return Err(refused(&row.job.id));}
    let indexed = match read(&tip(row),256,live)? {
        None => 0,
        Some(bytes) => {
            let (n, digest): (usize, ContentDigest) =
                serde_json::from_slice(&bytes).map_err(|_| damaged(row))?;
            if n == 0 || n > count || result.entries[n - 1].digest != digest
                || serde_json::to_vec(&(n, digest))? != bytes
            {
                return Err(damaged(row));
            }
            n
        }
    };
    if count > indexed + 1 { return Err(damaged(row)); }
    result.unindexed = count > indexed;
    if !live() {return Err(refused(&row.job.id));}
    Ok(result)
}

// A durable observation is evidence about the job, never permission to
// reattach to a live turn. Only an already present observer of the exact
// first claim can follow the same store instance across journal renewals.
pub(super) type DriverStarts =
    Mutex<std::collections::HashMap<WorkId, Weak<DriverStartWatch>>>;

pub(super) type DriverPins =
    Mutex<std::collections::HashMap<WorkId, Weak<DriverJournalPin>>>;

/// Read-only Ready observer. Only the original store's publication path can
/// fill the slot. Neither a consumer nor a recovered record can seed it.
pub struct DriverStartWatch {
    first: std::sync::OnceLock<(StoredJob, Arc<DriverJournalPin>)>,
    source:RecordStore<StoredJob>,
}

impl DriverStartWatch {
    /// A borrowed witness, not a permission or a new claim. The caller must
    /// still verify the current lease and its own live source/turn fences.
    #[must_use]
    pub fn observed<'a>(&'a self, store: &'a JobStore, issued: &'a IssuedWorkerClaim)
        -> Option<(&'a StoredJob, &'a Arc<DriverJournalPin>)>
    {
        let claim = issued.claim_for(store)?;
        if !same_source_root(&self.source,&issued.source){return None;}
        let (row, pin) = self.first.get()?;
        if row.job != claim.job || row.scope != claim.scope
            || row.lease.as_ref()? != &claim.lease || claim.lease.token() != claim.token
        { return None; }
        // A watch from a different opened store cannot be combined with a
        // current receipt even if the underlying directory is the same.
        let active = store.driver_pins.lock().ok()?.get(&row.job.id)?.upgrade()?;
        Arc::ptr_eq(&active, pin).then_some((row,pin))
    }

    #[cfg(test)]
    pub(super) fn get(&self) -> Option<&(StoredJob, Arc<DriverJournalPin>)> {
        self.first.get()
    }
}

/// Process-local continuity witness. No persistence or authorization API.
pub struct DriverJournalPin(Mutex<JournalCursor>,RecordStore<StoredJob>);

struct JournalCursor {
    row: StoredJob,
    first_deadline: Timestamp,
    // At most one publisher-witnessed runner startup renewal. This is a
    // separate lifecycle transition, not a journal observation.
    startup: bool,
    tip: Option<ContentDigest>,
}

impl JournalCursor {
    fn first_observation_revision(&self) -> u64 {
        if self.startup { 3 } else { 2 }
    }

    fn expected_row_revision(&self, count: usize) -> Option<u64> {
        u64::try_from(count).ok()?.checked_add(self.first_observation_revision() - 1)
    }

    // hold_live_lease renews once via mechanics::renew. Only the lease
    // heartbeat, its derived expiry and the revision may have changed.
    // In particular, never accept an intervening usage update, standalone
    // heartbeat, failed append, new attempt or a replacement of the journal.
    fn follows(&self, row: &StoredJob, log: &History, now: Timestamp) -> Option<()> {
        let mut next = self.row.clone();
        let lease = next.lease.as_mut()?;
        let renewed = row.lease.as_ref()?;
        let heartbeat = renewed.heartbeat_at;
        if now >= self.first_deadline || heartbeat < lease.heartbeat_at || heartbeat > now
            || log.unindexed || self.tip != log.entries.last().map(|e| e.digest)
            || self.expected_row_revision(log.entries.len())? != self.row.revision
            || !row.admits_endpoint_attempt(1, 1, lease.token().endpoint_commitment(), now)
        {
            return None;
        }
        lease.renew(heartbeat).ok()?;
        next.revision = next.revision.checked_add(1)?;
        (next == *row).then_some(())
    }
}

impl JobStore {
    /// Register a passive observer only while the exact admission is
    /// still Ready. The origin control owns the strong reference. No
    /// persisted lookup, reattachment, authority or lease extension.
    #[must_use]
    pub fn watch_driver_start(&self, ready: &StoredJob)
        -> Option<Arc<DriverStartWatch>>
    {
        let work = &ready.job.id;
        let store = self.existing_store().ok()??;
        let _lock = store.lock(work.as_str()).ok()?;
        if ready.revision != 0 || ready.job.state != JobState::Ready || ready.lease.is_some()
            || ready.lease_epoch != 0 || ready.job.attempts != 0
            || !matches!(&ready.job.kind, harw_job_core::JobKind::Custom(kind) if kind == "work_driver")
            || store.load(work.as_str()).ok()? != *ready
            || store.read_sidecar(WORK_DRIVER_LAUNCHES,work.as_str()).ok()?.is_some()
            || store.read_sidecar(WORK_DRIVER_PERSONAL_ROUTES,work.as_str()).ok()?.is_some()
            || !source_root_current(self.root(),&store)
        { return None; }
        let mut starts = self.driver_starts.lock().ok()?;
        starts.retain(|_, slot| slot.strong_count() != 0);
        if starts.contains_key(work) { return None; }
        let first = Arc::new(DriverStartWatch {first:std::sync::OnceLock::new(),
            source:RecordStore::from_dir(store.root_dir().try_clone().ok()?)});
        starts.insert(work.clone(), Arc::downgrade(&first));
        Some(first)
    }

    pub(super) fn observe_driver_start(&self,store:&RecordStore<StoredJob>,claim:&JobClaim)->Option<()> {
        let work = &claim.token.work_id;
        let first = self.driver_starts.lock().ok()?.remove(work)?.upgrade()?;
        if !same_source_root(&first.source,store) || !source_root_current(self.root(),store){return None;}
        let row = store.load(work.as_str()).ok()?;
        if row.job != claim.job || row.scope != claim.scope
            || row.lease.as_ref()? != &claim.lease || claim.lease.token() != claim.token
        { return None; }
        let pin = self.pin_driver_first_claim_in(store,&row)?;
        first.first.set((row, pin)).ok()
    }

    /// Internal publisher-side pin, not a public attach operation. Only
    /// observe_driver_start (the live Ready watcher) may create this pin
    /// during actual claim publication. Parent-module tests exercise expiry
    /// and journal fencing independently.
    #[cfg(test)]
    #[must_use]
    pub(super) fn pin_driver_first_claim(&self, first: &StoredJob) -> Option<Arc<DriverJournalPin>> {
        let store=self.existing_store().ok()??;
        self.pin_driver_first_claim_in(&store,first)
    }

    fn pin_driver_first_claim_in(&self,store:&RecordStore<StoredJob>,first:&StoredJob)->Option<Arc<DriverJournalPin>> {
        let work = &first.job.id;
        let _lock = store.lock(work.as_str()).ok()?;
        let lease = first.lease.as_ref()?;
        let now = Timestamp::now();
        if store.load(work.as_str()).ok()? != *first || first.revision != 1
            || lease.acquired_at != lease.heartbeat_at || lease.acquired_at > now
            || lease.acquired_at.checked_add(lease.ttl).ok()? != lease.expires_at
            || !first.admits_endpoint_attempt(1, 1, lease.token().endpoint_commitment(), now)
            || store.read_sidecar(WORK_DRIVER_LAUNCHES,work.as_str()).ok()?.is_some()
            || store.read_sidecar(WORK_DRIVER_PERSONAL_ROUTES,work.as_str()).ok()?.is_some()
            || !source_root_current(self.root(),store)
        {
            return None;
        }
        let origin = bound_identity(self,store,first,direct_driver).ok()?;
        if !history(store,first,origin).ok()?.entries.is_empty() || !source_root_current(self.root(),store) { return None; }
        let mut pins = self.driver_pins.lock().ok()?;
        pins.retain(|_, slot| slot.strong_count() != 0);
        if let Some(pin) = pins.get(work).and_then(Weak::upgrade) {
            let same = same_source_root(&pin.1,store) && pin.0.lock().ok()?.row == *first;
            return same.then_some(pin);
        }
        let pin = Arc::new(DriverJournalPin(Mutex::new(JournalCursor {
            row: first.clone(), first_deadline: lease.expires_at, startup: false, tip: None,
        }),RecordStore::from_dir(store.root_dir().try_clone().ok()?)));
        pins.insert(work.clone(), Arc::downgrade(&pin));
        Some(pin)
    }

    /// Only the prepared startup publisher invokes this under its successful
    /// renewed record's lock with the exact before/after snapshots. No new
    /// pin is created from a persisted row, no arbitrary renewal is credited.
    pub(super) fn note_driver_startup(
        &self, store: &RecordStore<StoredJob>, before: &StoredJob, after: &StoredJob,
        live: &std::sync::atomic::AtomicBool,
    ) -> Option<()> {
        let pin = self.driver_pins.lock().ok()?.get(&before.job.id)?.upgrade()?;
        let mut cursor = pin.0.lock().ok()?;
        if !same_source_root(&pin.1,store) || !source_root_current(self.root(),store)
            || cursor.startup || cursor.tip.is_some() || cursor.row != *before
            || before.revision != 1 || after.revision != 2
            || !matches!(driver_launch_origin(after, store).ok()?, DriverLaunch::Direct)
        {
            return None;
        }
        let origin = bound_identity(self, store, after, direct_driver).ok()?;
        let log = history(store, after, origin).ok()?;
        if !log.entries.is_empty() { return None; }
        cursor.follows(after, &log, Timestamp::now())?;
        if !live.load(std::sync::atomic::Ordering::Acquire) { return None; }
        cursor.row = after.clone();
        cursor.startup = true;
        Some(())
    }

    // Called only under the successful publisher's job lock, after both
    // syncs. Failure to advance the observer must not erase a durable fact.
    fn note_driver_commit(&self,store:&RecordStore<StoredJob>,row:&StoredJob,log:&History,digest:ContentDigest)->Option<()> {
        let pin = self.driver_pins.lock().ok()?.get(&row.job.id)?.upgrade()?;
        if !same_source_root(&pin.1,store) || !source_root_current(self.root(),store){return None;}
        let mut cursor = pin.0.lock().ok()?;
        cursor.follows(row, log, Timestamp::now())?;
        cursor.row = row.clone();
        cursor.tip = Some(digest);
        Some(())
    }

    /// Read only a fully indexed, uninterrupted journal prefix witnessed
    /// by this in-process store. No recovered, revived or expired ownership.
    #[must_use]
    pub fn continued_driver_row(
        &self, work: &WorkId, pin: &Arc<DriverJournalPin>, expected: &[DriverObservation],
    ) -> Option<StoredJob> {
        self.continued_driver_row_and_first_revision(work, pin, expected).map(|(row, _)| row)
    }

    /// As continued_driver_row, also return the first observation revision
    /// from the sealed live cursor. The consumer must not infer the offset
    /// from a persisted journal, or treat a startup renewal as evidence.
    #[must_use]
    pub fn continued_driver_row_and_first_revision(
        &self, work: &WorkId, pin: &Arc<DriverJournalPin>, expected: &[DriverObservation],
    ) -> Option<(StoredJob, u64)> {
        if expected.is_empty() || expected.len() > MAX_ENTRIES { return None; }
        let store=&pin.1;
        if !source_root_current(self.root(),store){return None;}
        let _lock = store.lock(work.as_str()).ok()?;
        let active = self.driver_pins.lock().ok()?.get(work)?.upgrade()?;
        if !Arc::ptr_eq(&active, pin) { return None; }
        let row = store.load(work.as_str()).ok()?;
        let cursor = pin.0.lock().ok()?;
        let first = cursor.first_observation_revision();
        if cursor.row != row || cursor.tip != Some(expected.last()?.digest)
            || cursor.expected_row_revision(expected.len())? != row.revision
            || !expected.iter().enumerate().all(|(index, item)|
                u64::try_from(index).ok().and_then(|i| i.checked_add(first)) == Some(item.revision))
            || store.read_sidecar(WORK_DRIVER_LAUNCHES,work.as_str()).ok()?.is_some()
            || store.read_sidecar(WORK_DRIVER_PERSONAL_ROUTES,work.as_str()).ok()?.is_some()
        {
            return None;
        }
        let origin = bound_identity(self,store,&row,direct_driver).ok()?;
        let log = history(store,&row,origin).ok()?;
        let now = Timestamp::now();
        if !source_root_current(self.root(),store) || log.unindexed || log.entries != expected || now >= cursor.first_deadline
            || !row.admits_endpoint_attempt(1, 1, expected.last()?.lease, now)
            || row.lease.as_ref()?.heartbeat_at > now
        {
            return None;
        }
        Some((row, first))
    }
}

impl JobStore {
    /// Append one new observation under the exact live WorkDriver claim.
    /// The caller validates its obligation and source revision after temp sync,
    /// without re-entering the job lock. A sync error can follow publication.
    /// Reopen the history before deciding whether an observed effect is missing.
    ///
    /// # Errors
    /// Invalid lease, scope, payload, duplicate entry in an attempt, refusal
    /// at the fence, corrupt history, exhausted bounds or storage failure.
    pub fn append_driver_observation(
        &self, token: &LeaseToken, payload: &[u8],
        check: impl FnOnce(&StoredJob) -> SessionStoreResult<()>,
    ) -> SessionStoreResult<()> {
        self.append_effective_driver_observation(token, payload, direct_driver, check)
    }

    /// Append to a direct or released-source WorkDriver. The decoder must
    /// return the exact typed run. The guard sees the original stored job,
    /// including the reader and every release epoch, at the commit point.
    ///
    /// # Errors
    /// As for [Self::append_driver_observation], plus malformed Memory
    /// envelopes, decoder disagreement or a missing inner launch pin target.
    pub fn append_effective_driver_observation(
        &self, token: &LeaseToken, payload: &[u8],
        effective: fn(&StoredJob) -> Option<StoredJob>,
        check: impl FnOnce(&StoredJob) -> SessionStoreResult<()>,
    ) -> SessionStoreResult<()> {
        let work = &token.work_id;
        if payload.is_empty() || payload.len() > MAX_PAYLOAD { return Err(refused(work)); }
        projected_driver(&self.get(work)?, effective)?;
        let held = self.hold_live_lease(token)?;
        let store=held.source.as_ref();
        held.still_live()?;
        let row = store.load(work.as_str())?;
        let attempt = row.job.attempts.checked_add(1).ok_or_else(|| refused(work))?;
        let lease = token.endpoint_commitment();
        if row.job.id != *work || row.revision == u64::MAX
            || !row.admits_endpoint_attempt(attempt, token.epoch, lease, Timestamp::now())
        {
            return Err(refused(work));
        }
        let origin = bound_identity(self,store,&row,effective)?;
        let log = history(store,&row,origin)?;
        let index = log.entries.len();
        if index >= MAX_ENTRIES || payload.len() > MAX_TOTAL - log.size
            || log.entries.last().is_some_and(|p| p.revision >= row.revision)
            || log.entries.iter().any(|p| p.epoch == token.epoch && p.payload == payload)
        {
            return Err(refused(work));
        }
        let previous = log.entries.last().map_or(origin, |p| p.digest);
        let write_tip = |n: usize, digest| -> SessionStoreResult<()> {
            let bytes = serde_json::to_vec(&(n, digest))?;
            store.write_sidecar_checked(JOURNAL, &tip(&row), &bytes, || held.still_live())
        };
        if log.unindexed { write_tip(index, previous)?; }
        let digest = link(previous, index, attempt, token.epoch, row.revision, lease, payload)?;
        let entry = DriverObservation {
            payload: payload.to_vec(), attempt, epoch: token.epoch,
            revision: row.revision, lease, digest,
        };
        let name = slot(&row, index);
        store.write_sidecar_checked(JOURNAL, &name, &serde_json::to_vec(&entry)?, || {
            check(&row)?;
            if store.load(work.as_str())? != row || bound_identity(self,store,&row,effective)? != origin
                || journal(store)?.ok_or_else(|| damaged(&row))?.read_control(&name, MAX_WIRE)?.is_some()
            {
                return Err(refused(work));
            }
            held.still_live()
        })?;
        write_tip(index + 1, digest)?;
        let _ = self.note_driver_commit(store,&row,&log,digest);
        Ok(())
    }

    /// Read verified history for this exact stored snapshot, including after
    /// cancellation or terminal completion. Call outside an existing job lock.
    ///
    /// # Errors
    /// Stale snapshot, changed origin, corrupt or missing links or I/O error.
    pub fn driver_observations(&self, row: &StoredJob) -> SessionStoreResult<Vec<DriverObservation>> {
        self.effective_driver_observations(row, direct_driver)
    }

    /// Read the complete direct live claim journal with a cumulative byte
    /// budget, bounded record count and cancellation check. A failed or
    /// interrupted read invalidates its budget: never return a partial
    /// prefix or retry it as an empty history.
    pub fn bounded_direct_driver_observations(&self,row:&StoredJob,token:&LeaseToken,
        budget:&mut DriverJournalReadBudget,mut live:impl FnMut()->bool)
        ->SessionStoreResult<Vec<DriverObservation>> {
        let result=(|| {
            if !live() || budget.failed || row.job.id!=token.work_id {return Err(refused(&row.job.id));}
            let (store,current,held)=self.lock_live_claim_read(token)?;
            if current!=*row || !matches!(driver_launch_origin(row,&store)?,DriverLaunch::Direct) {
                return Err(refused(&row.job.id));
            }
            let origin=bound_identity(self,&store,row,direct_driver)?;
            let result=history_guarded(&store,row,origin,Some(&mut *budget),
                || live() && held.still_live().is_ok())?;
            if result.unindexed {return Err(damaged(row));}
            if !live(){return Err(refused(&row.job.id));}
            held.still_live()?;
            Ok(result.entries)
        })();
        if result.is_err(){budget.fail();}
        result
    }

    /// One actual direct, issued-claim source read, on its retained physical
    /// publisher. The same cumulative SourceReadBudget charges current job
    /// rows (including readback), direct route metadata and all journal/tip
    /// bytes, and can be passed onward to the retained verifier reader.
    /// Does not authorize a model, establish total Goal/Plan/policy budgets
    /// or renew the job. Refusal is never returned as an empty journal.
    #[cfg(unix)]
    pub fn bounded_issued_driver_source(&self,issued:&IssuedWorkerClaim,row:&StoredJob,
        max_records:usize,budget:&mut harw_job_store::bounded_source::SourceReadBudget,
        mut live:impl FnMut()->bool)->SessionStoreResult<Vec<DriverObservation>> {
        use std::sync::atomic::Ordering;
        const MAX_ROW:u64=1024*1024;
        const MAX_ROUTE:u64=64*1024;
        let deny=||refused(&row.job.id);
        let result=(||{
            let claim=issued.claim_for(self).ok_or_else(deny)?;
            let token=&claim.token;
            if max_records>MAX_ENTRIES || row.job.id!=token.work_id || row.scope!=claim.scope
                || !matches!(&row.job.kind,harw_job_core::JobKind::Custom(kind) if kind=="work_driver")
                || !row.input.is_object() || ["work_kind","personal_execution","admitted_launch_digest","project_observation_origin"]
                    .iter().any(|key|row.input.get(*key).is_some())
                || row.job.budget.check(&row.job.usage).is_err()
                || issued.job_policy_scope.is_none()
                || self.job_owned_review_scope(row).ok()!=issued.job_policy_scope
            {return Err(deny());}
            let attempt=row.job.attempts.checked_add(1).ok_or_else(deny)?;
            let lease=token.endpoint_commitment();
            let store=issued.source.as_ref();
            let mut gate=||{
                if !source_root_current(self.root(),store){
                    issued.startup_live.store(false,Ordering::Release);
                    return false;
                }
                issued.startup_live.load(Ordering::Acquire) && live()
                    && row.admits_endpoint_attempt(attempt,token.epoch,lease,Timestamp::now())
                    && row.lease.as_ref().is_some_and(|l|l.matches_token(token))
            };
            let held=store.lock_existing_source(row.job.id.as_str(),budget,&mut gate).map_err(|_|deny())?;
            let mut held_gate=||{
                if !held.current(){
                    issued.startup_live.store(false,Ordering::Release);
                    return false;
                }
                gate()
            };
            let read_row=|budget:&mut harw_job_store::bounded_source::SourceReadBudget,
                live:&mut dyn FnMut()->bool|->SessionStoreResult<()> {
                let actual=store.read_bounded_record(row.job.id.as_str(),MAX_ROW,budget,live)
                    .map_err(|_|deny())?.ok_or_else(deny)?;
                if actual!=*row{return Err(deny());}
                // The new job-owned purpose is deliberately narrower than
                // legacy hosted coverage: direct admission only. A present
                // route/launch/approval is not reinterpreted as direct.
                for kind in [WORK_DRIVER_LAUNCHES,WORK_DRIVER_PERSONAL_ROUTES,APPROVALS_KIND] {
                    if store.read_bounded_sidecar(kind,row.job.id.as_str(),MAX_ROUTE,budget,live)
                        .map_err(|_|deny())?.is_some(){return Err(deny());}
                }
                Ok(())
            };
            read_row(budget,&mut held_gate)?;
            let origin=identity_for_launch(self,row,None)?;
            let history=history_from_reader(row,origin,max_records,&mut held_gate,|name,limit,live|{
                store.read_bounded_sidecar(JOURNAL,name,limit,budget,live).map_err(|_|deny())
            })?;
            if history.unindexed{return Err(damaged(row));}
            read_row(budget,&mut held_gate)?;
            budget.check(&mut held_gate).map_err(|_|deny())?;
            Ok(history.entries)
        })();
        if result.is_err(){budget.retire();}
        result
    }

    /// Read the verified journal of the exact **outer** snapshot. The
    /// caller checks current Memory release authority before disclosing it.
    ///
    /// # Errors
    /// As for [Self::driver_observations], plus decoder or envelope mismatch.
    pub fn effective_driver_observations(
        &self, row: &StoredJob, effective: fn(&StoredJob) -> Option<StoredJob>,
    ) -> SessionStoreResult<Vec<DriverObservation>> {
        let work = &row.job.id;
        let store = self.existing_store()?.ok_or_else(|| refused(work))?;
        let _lock = store.lock(work.as_str())?;
        if store.load(work.as_str())? != *row { return Err(refused(work)); }
        let origin = bound_identity(self, &store, row, effective)?;
        Ok(history(&store, row, origin)?.entries)
    }
}
