//! One shared daily budget for all personal assistants of one verified owner.
//!
//! This is backpressure and accounting, never execution authority. The trusted
//! host derives the pool key from the verified owner scope, publishes the policy
//! and still checks every launch, grant and claim itself.
//!
//! A job waits, then holds its largest possible use, then settles once. The
//! process of a waiting or running job keeps a [`BudgetSeat`], a file lock which
//! disappears with that process. Dead waiters are dropped. A held entry without
//! a seat is abandoned but stays charged: only evidence from the durable job
//! record, never expiry or a crash, removes it.
//!
//! The pool document is a control file. It is never quarantined, because a
//! missing document means "no pool configured" and thus no limit. Unreadable,
//! oversized or invalid state always refuses.
//!
//! Lock order: the seat of the job, then the pool. No lock is held while
//! waiting for a turn except the seat.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use harw_job_core::WorkId;
use jiff::civil::Date;
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};

use crate::{RecordLock, RecordStore, StoreError, validate_id};

const VERSION: u8 = 1;
const MAX_STATE: u64 = 512 * 1024;
/// Bound of held and waiting entries together.
const MAX_OPEN: usize = 256;
const MAX_QUOTAS: usize = 64;
const MAX_INSTANCE_BYTES: usize = 128;
const MAX_ZONE_BYTES: usize = 96;
const TOKENS_PER_PRICE: u128 = 1_000_000;

const POOL_WAIT: Duration = Duration::from_secs(2);
const SEAT_WAIT: Duration = Duration::from_millis(300);
const LOCK_POLL: Duration = Duration::from_millis(10);

/// Limits of one pool, reserve or quota. `None` is no limit, zero is nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_micro_usd: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_secs: Option<u64>,
    /// Jobs at the same time, unlike the daily limits above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
}

/// The owner's policy. Limits apply per calendar day in `zone`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerBudgetPolicy {
    pub revision: u64,
    /// IANA time zone name.
    pub zone: String,
    pub limits: BudgetLimits,
    /// Upper price bound used to reserve cost. Required by every cost limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_per_mtok_micro_usd: Option<u64>,
    /// Part of `limits` which background work may not use.
    #[serde(default)]
    pub foreground_reserve: BudgetLimits,
    /// Limits of single instances, checked before the pool.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub quotas: BTreeMap<String, BudgetLimits>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetClass {
    Foreground,
    Background,
}

/// The largest possible use of one job attempt. `None` is unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetRequest {
    pub instance: String,
    pub work: WorkId,
    /// The lease epoch which the job claim will get.
    pub attempt: u64,
    pub class: BudgetClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_secs: Option<u64>,
    /// Tokens of earlier attempts, which are already settled.
    pub prior_tokens: u64,
}

/// Exact credential required to settle a reservation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetLease {
    pub owner: String,
    /// Ledger fence, unique for each grant.
    pub epoch: u64,
    pub policy_revision: u64,
    pub request: BudgetRequest,
    /// Reserved cost under the price bound of that policy revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_micro_usd: Option<u64>,
    pub granted_at: Timestamp,
}

/// Measured use of one attempt. `None` is unknown, never zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredUse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_micro_usd: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_secs: Option<u64>,
}

/// Evidence from the durable job record, never from a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetEvidence {
    /// The attempt was never claimed. Nothing is charged.
    NeverStarted,
    /// The attempt is over. Unknown parts charge their whole reservation.
    Ended(MeasuredUse),
}

/// Why a request is not granted yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetWait {
    /// Another waiting job is first.
    Turn,
    PoolBusy,
    PoolSpent,
    QuotaBusy,
    QuotaSpent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetDecision {
    Granted(BudgetLease),
    Waiting(BudgetWait),
}

/// Use settled today. The `*_unmeasured` fields count jobs whose use is
/// unknown. They are charged at their reservation, as far as one is known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetSpent {
    pub tokens: u64,
    pub cost_micro_usd: u64,
    pub wall_secs: u64,
    pub jobs: u64,
    pub tokens_unmeasured: u64,
    pub cost_unmeasured: u64,
    pub wall_unmeasured: u64,
}

/// Presence of the one process which may wait and run for a job.
#[must_use]
pub struct BudgetSeat {
    work: WorkId,
    _lock: RecordLock,
}

/// Read-only projection, never permission to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetSnapshot {
    pub policy: OwnerBudgetPolicy,
    pub day: String,
    pub spent: BudgetSpent,
    pub instances: BTreeMap<String, BudgetSpent>,
    /// Reservations. True marks an abandoned one, which stays charged.
    pub held: Vec<(BudgetLease, bool)>,
    pub waiting: Vec<(BudgetRequest, Timestamp, BudgetWait)>,
}

/// Precise refusal. A caller must not start without a grant.
#[derive(Debug)]
pub enum BudgetError {
    Store(StoreError),
    NotConfigured,
    Damaged,
    InvalidPolicy,
    InvalidRequest,
    PolicyChanged,
    /// A limited dimension has no known maximum for this job.
    Unbounded,
    /// The job is larger than a limit, even with an unused budget.
    NeverFits,
    LedgerFull,
    Overflow,
    StaleLease,
    /// An earlier reservation of the job is not reconciled yet.
    Uncertain,
}

impl From<StoreError> for BudgetError {
    fn from(value: StoreError) -> Self {
        Self::Store(value)
    }
}

// Store errors name the record and thus the owner or job. Keep them out.
impl fmt::Display for BudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Store(StoreError::Contended { .. }) => "owner budget is busy",
            Self::Store(_) => "owner budget storage is unavailable",
            Self::NotConfigured => "no owner budget is configured",
            Self::Damaged => "owner budget state is damaged",
            Self::InvalidPolicy => "owner budget limits are invalid",
            Self::InvalidRequest => "owner budget request is invalid",
            Self::PolicyChanged => "owner budget limits changed",
            Self::Unbounded => {
                "the job has no known maximum for a limited part of the owner budget"
            }
            Self::NeverFits => "the job is larger than the owner budget allows",
            Self::LedgerFull => "too many jobs wait for the owner budget",
            Self::Overflow => "owner budget arithmetic overflowed",
            Self::StaleLease => "owner budget reservation is no longer current",
            Self::Uncertain => "an earlier owner budget reservation of this job is unresolved",
        })
    }
}

impl std::error::Error for BudgetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            _ => None,
        }
    }
}

/// Later variants win over earlier ones across dimensions.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    Now,
    /// Fits as soon as held reservations are released.
    Busy,
    /// Does not fit today.
    Spent,
    Never,
}

#[derive(Clone, Copy)]
struct Standing {
    quota: Fit,
    pool: Fit,
}

impl Standing {
    fn never(self) -> bool {
        self.quota == Fit::Never || self.pool == Fit::Never
    }

    /// Only an eligible request may be first and hold back the others.
    fn eligible(self) -> bool {
        self.quota == Fit::Now && self.pool <= Fit::Busy
    }

    fn reason(self) -> Option<BudgetWait> {
        match (self.quota, self.pool) {
            (Fit::Busy, _) => Some(BudgetWait::QuotaBusy),
            (Fit::Spent | Fit::Never, _) => Some(BudgetWait::QuotaSpent),
            (Fit::Now, Fit::Busy) => Some(BudgetWait::PoolBusy),
            (Fit::Now, Fit::Spent | Fit::Never) => Some(BudgetWait::PoolSpent),
            (Fit::Now, Fit::Now) => None,
        }
    }
}

/// Reserved maxima of one job, or their sum. `None` is unknown.
#[derive(Clone, Copy)]
struct Need {
    tokens: Option<u64>,
    cost_micro_usd: Option<u64>,
    wall_secs: Option<u64>,
}

impl Need {
    const NOTHING: Self = Self {
        tokens: Some(0),
        cost_micro_usd: Some(0),
        wall_secs: Some(0),
    };

    // A saturated sum fails the checked comparison with its limit.
    fn plus(self, other: Self) -> Self {
        let add = |a: Option<u64>, b: Option<u64>| Some(a?.saturating_add(b?));
        Self {
            tokens: add(self.tokens, other.tokens),
            cost_micro_usd: add(self.cost_micro_usd, other.cost_micro_usd),
            wall_secs: add(self.wall_secs, other.wall_secs),
        }
    }
}

#[derive(Clone, Copy)]
struct Load {
    spent: BudgetSpent,
    held: Need,
    jobs: usize,
}

impl Load {
    const EMPTY: Self = Self {
        spent: BudgetSpent {
            tokens: 0,
            cost_micro_usd: 0,
            wall_secs: 0,
            jobs: 0,
            tokens_unmeasured: 0,
            cost_unmeasured: 0,
            wall_unmeasured: 0,
        },
        held: Need::NOTHING,
        jobs: 0,
    };
}

fn fit(limits: &BudgetLimits, load: &Load, need: Need) -> Result<Fit, BudgetError> {
    let mut result = Fit::Now;
    for (limit, spent, held, need) in [
        (
            limits.tokens,
            load.spent.tokens,
            load.held.tokens,
            need.tokens,
        ),
        (
            limits.cost_micro_usd,
            load.spent.cost_micro_usd,
            load.held.cost_micro_usd,
            need.cost_micro_usd,
        ),
        (
            limits.wall_secs,
            load.spent.wall_secs,
            load.held.wall_secs,
            need.wall_secs,
        ),
    ] {
        let Some(limit) = limit else {
            continue;
        };
        let need = need.ok_or(BudgetError::Unbounded)?;
        let today = spent.checked_add(need).ok_or(BudgetError::Overflow)?;
        let next = if need > limit {
            Fit::Never
        } else if today > limit {
            Fit::Spent
        } else {
            // A lease granted before this limit existed can be unknown. It is
            // not zero, so wait for it.
            match held {
                Some(held) if today.checked_add(held).ok_or(BudgetError::Overflow)? <= limit => {
                    Fit::Now
                }
                _ => Fit::Busy,
            }
        };
        result = result.max(next);
    }
    if let Some(limit) = limits.concurrency {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        result = result.max(if limit == 0 {
            Fit::Never
        } else if load.jobs >= limit {
            Fit::Busy
        } else {
            Fit::Now
        });
    }
    Ok(result)
}

/// Rounded up. `None` if the tokens or the price bound are unknown.
fn reserved_cost(tokens: Option<u64>, rate: Option<u64>) -> Result<Option<u64>, BudgetError> {
    let (Some(tokens), Some(rate)) = (tokens, rate) else {
        return Ok(None);
    };
    let cost = u128::from(tokens)
        .checked_mul(u128::from(rate))
        .ok_or(BudgetError::Overflow)?
        .div_ceil(TOKENS_PER_PRICE);
    u64::try_from(cost)
        .map(Some)
        .map_err(|_| BudgetError::Overflow)
}

impl OwnerBudgetPolicy {
    /// Check the policy itself. Publication checks it again.
    ///
    /// # Errors
    /// [`BudgetError::InvalidPolicy`].
    pub fn validate(&self) -> Result<(), BudgetError> {
        let within = |reserve: Option<u64>, limit: Option<u64>| {
            reserve.is_none_or(|reserve| limit.is_some_and(|limit| reserve <= limit))
        };
        let (limits, reserve) = (&self.limits, &self.foreground_reserve);
        let has_cost = limits.cost_micro_usd.is_some()
            || reserve.cost_micro_usd.is_some()
            || self
                .quotas
                .values()
                .any(|quota| quota.cost_micro_usd.is_some());
        if self.revision == 0
            || self.zone.len() > MAX_ZONE_BYTES
            || TimeZone::get(&self.zone).is_err()
            || !within(reserve.tokens, limits.tokens)
            || !within(reserve.cost_micro_usd, limits.cost_micro_usd)
            || !within(reserve.wall_secs, limits.wall_secs)
            || !within(
                reserve.concurrency.map(u64::from),
                limits.concurrency.map(u64::from),
            )
            || (has_cost && self.max_cost_per_mtok_micro_usd.is_none())
            || self.quotas.len() > MAX_QUOTAS
            || self
                .quotas
                .keys()
                .any(|instance| instance.is_empty() || instance.len() > MAX_INSTANCE_BYTES)
        {
            return Err(BudgetError::InvalidPolicy);
        }
        Ok(())
    }

    fn day(&self, now: Timestamp) -> Result<Date, BudgetError> {
        let zone = TimeZone::get(&self.zone).map_err(|_| BudgetError::InvalidPolicy)?;
        Ok(zone.to_datetime(now).date())
    }

    fn pool_for(&self, class: BudgetClass) -> BudgetLimits {
        let (limits, reserve) = (&self.limits, &self.foreground_reserve);
        let less = |limit: Option<u64>, reserve: Option<u64>| {
            limit.map(|limit| limit.saturating_sub(reserve.unwrap_or(0)))
        };
        match class {
            BudgetClass::Foreground => *limits,
            BudgetClass::Background => BudgetLimits {
                tokens: less(limits.tokens, reserve.tokens),
                cost_micro_usd: less(limits.cost_micro_usd, reserve.cost_micro_usd),
                wall_secs: less(limits.wall_secs, reserve.wall_secs),
                concurrency: limits
                    .concurrency
                    .map(|limit| limit.saturating_sub(reserve.concurrency.unwrap_or(0))),
            },
        }
    }

    /// The instance comes first, then the pool.
    fn standing(
        &self,
        request: &BudgetRequest,
        instance: &Load,
        pool: &Load,
    ) -> Result<Standing, BudgetError> {
        let need = Need {
            tokens: request.tokens,
            cost_micro_usd: reserved_cost(request.tokens, self.max_cost_per_mtok_micro_usd)?,
            wall_secs: request.wall_secs,
        };
        Ok(Standing {
            quota: match self.quotas.get(&request.instance) {
                Some(quota) => fit(quota, instance, need)?,
                None => Fit::Now,
            },
            pool: fit(&self.pool_for(request.class), pool, need)?,
        })
    }
}

impl BudgetRequest {
    fn validate(&self) -> Result<(), BudgetError> {
        if self.instance.is_empty()
            || self.instance.len() > MAX_INSTANCE_BYTES
            || self.attempt == 0
            || validate_id(self.work.as_str()).is_err()
        {
            return Err(BudgetError::InvalidRequest);
        }
        Ok(())
    }
}

impl BudgetSpent {
    fn charge(&mut self, lease: &BudgetLease, used: &MeasuredUse) {
        self.jobs = self.jobs.saturating_add(1);
        for (total, unmeasured, used, reserved) in [
            (
                &mut self.tokens,
                &mut self.tokens_unmeasured,
                used.tokens,
                lease.request.tokens,
            ),
            (
                &mut self.cost_micro_usd,
                &mut self.cost_unmeasured,
                used.cost_micro_usd,
                lease.cost_micro_usd,
            ),
            (
                &mut self.wall_secs,
                &mut self.wall_unmeasured,
                used.wall_secs,
                lease.request.wall_secs,
            ),
        ] {
            if used.is_none() {
                *unmeasured = unmeasured.saturating_add(1);
            }
            if let Some(amount) = used.or(reserved) {
                *total = total.saturating_add(amount);
            }
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InstanceUse {
    spent: BudgetSpent,
    /// Ledger epoch of the latest grant, zero if there was none.
    turn: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Waiting {
    request: BudgetRequest,
    since: Timestamp,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    version: u8,
    policy: OwnerBudgetPolicy,
    epoch: u64,
    day: Date,
    spent: BudgetSpent,
    instances: BTreeMap<String, InstanceUse>,
    held: Vec<BudgetLease>,
    waiting: Vec<Waiting>,
}

impl Ledger {
    fn is_valid(&self, owner: &str) -> bool {
        let mut seen = BTreeSet::new();
        self.version == VERSION
            && self.policy.validate().is_ok()
            && self.held.len() + self.waiting.len() <= MAX_OPEN
            && self
                .held
                .iter()
                .all(|lease| lease.owner == owner && (1..=self.epoch).contains(&lease.epoch))
            && self
                .held
                .iter()
                .map(|lease| &lease.request)
                .chain(self.waiting.iter().map(|entry| &entry.request))
                .all(|request| request.validate().is_ok() && seen.insert(request.work.as_str()))
    }

    /// Start a new day. An earlier clock never resets anything, and held
    /// entries are charged to the day on which they settle.
    fn roll(&mut self, now: Timestamp) -> Result<(), BudgetError> {
        let today = self.policy.day(now)?;
        if today > self.day {
            self.day = today;
            self.spent = BudgetSpent::default();
            for entry in self.instances.values_mut() {
                entry.spent = BudgetSpent::default();
            }
        }
        Ok(())
    }

    /// Every held entry counts, abandoned ones too.
    fn load(&self, instance: Option<&str>) -> Load {
        let spent = match instance {
            None => self.spent,
            Some(id) => self
                .instances
                .get(id)
                .map(|entry| entry.spent)
                .unwrap_or_default(),
        };
        let rate = self.policy.max_cost_per_mtok_micro_usd;
        let mut load = Load {
            spent,
            ..Load::EMPTY
        };
        for lease in &self.held {
            if instance.is_some_and(|id| id != lease.request.instance) {
                continue;
            }
            load.jobs += 1;
            load.held = load.held.plus(Need {
                tokens: lease.request.tokens,
                // Granted before a price bound existed: use the current one.
                cost_micro_usd: lease.cost_micro_usd.or_else(|| {
                    reserved_cost(lease.request.tokens, rate).unwrap_or(Some(u64::MAX))
                }),
                wall_secs: lease.request.wall_secs,
            });
        }
        load
    }

    fn standing(&self, request: &BudgetRequest) -> Result<Standing, BudgetError> {
        self.policy.standing(
            request,
            &self.load(Some(&request.instance)),
            &self.load(None),
        )
    }

    /// Round robin between instances, then the oldest request. The first one
    /// blocks smaller later requests, so a large job cannot starve. Requests
    /// which cannot run today never block.
    fn first(&self) -> Option<&WorkId> {
        self.waiting
            .iter()
            .filter(|entry| self.standing(&entry.request).is_ok_and(Standing::eligible))
            .min_by_key(|entry| {
                let turn = self
                    .instances
                    .get(&entry.request.instance)
                    .map_or(0, |instance| instance.turn);
                (turn, entry.since, entry.request.work.as_str())
            })
            .map(|entry| &entry.request.work)
    }

    fn enqueue(&mut self, request: &BudgetRequest, since: Timestamp) -> Result<(), BudgetError> {
        if let Some(entry) = self
            .waiting
            .iter_mut()
            .find(|entry| entry.request.work == request.work)
        {
            if entry.request != *request {
                entry.request = request.clone();
            }
            return Ok(());
        }
        if self.held.len() + self.waiting.len() >= MAX_OPEN {
            return Err(BudgetError::LedgerFull);
        }
        self.waiting.push(Waiting {
            request: request.clone(),
            since,
        });
        Ok(())
    }

    fn grant(
        &mut self,
        owner: &str,
        request: &BudgetRequest,
        now: Timestamp,
    ) -> Result<BudgetDecision, BudgetError> {
        let lease = BudgetLease {
            owner: owner.to_owned(),
            epoch: self.epoch.checked_add(1).ok_or(BudgetError::Overflow)?,
            policy_revision: self.policy.revision,
            cost_micro_usd: reserved_cost(request.tokens, self.policy.max_cost_per_mtok_micro_usd)?,
            request: request.clone(),
            granted_at: now,
        };
        self.waiting
            .retain(|entry| entry.request.work != request.work);
        if self.held.len() + self.waiting.len() >= MAX_OPEN {
            return Err(BudgetError::LedgerFull);
        }
        self.epoch = lease.epoch;
        self.instances
            .entry(request.instance.clone())
            .or_default()
            .turn = lease.epoch;
        self.held.push(lease.clone());
        Ok(BudgetDecision::Granted(lease))
    }

    fn decide(
        &mut self,
        owner: &str,
        request: &BudgetRequest,
        now: Timestamp,
    ) -> Result<BudgetDecision, BudgetError> {
        let standing = self.standing(request)?;
        if standing.never() {
            return Err(BudgetError::NeverFits);
        }
        if request.class == BudgetClass::Foreground {
            return match standing.reason() {
                None => self.grant(owner, request, now),
                Some(reason) => Ok(BudgetDecision::Waiting(reason)),
            };
        }
        self.enqueue(request, now)?;
        if standing.eligible() && self.first() != Some(&request.work) {
            return Ok(BudgetDecision::Waiting(BudgetWait::Turn));
        }
        match standing.reason() {
            None => self.grant(owner, request, now),
            Some(reason) => Ok(BudgetDecision::Waiting(reason)),
        }
    }

    fn waiting_reason(&self, request: &BudgetRequest) -> BudgetWait {
        match self.standing(request) {
            Ok(standing) if standing.eligible() && self.first() != Some(&request.work) => {
                BudgetWait::Turn
            }
            // The first request which fits is granted on its next poll.
            Ok(standing) => standing.reason().unwrap_or(BudgetWait::Turn),
            // A changed policy can no longer admit it. Its next poll refuses.
            Err(_) => BudgetWait::PoolSpent,
        }
    }
}

fn pool_id(owner: &str) -> Result<String, BudgetError> {
    Ok(format!("pool-{}", validate_id(owner)?))
}

fn seat_id(work: &WorkId) -> Result<String, BudgetError> {
    Ok(format!("seat-{}", validate_id(work.as_str())?))
}

/// One ledger per owner. fs4 locks serialize independent processes.
/// Use a dedicated root, separate from job records.
pub struct FsOwnerBudgetStore {
    records: RecordStore<()>,
}

impl FsOwnerBudgetStore {
    /// Open or create a root. Only the owner's confirmed change may call this.
    ///
    /// # Errors
    /// Storage failures.
    pub fn create_ambient(path: &Path) -> Result<Self, BudgetError> {
        Ok(Self {
            records: RecordStore::create_ambient(path)?,
        })
    }

    /// Open an existing root and create nothing.
    ///
    /// # Errors
    /// Any failure except an absent directory.
    pub fn open_existing_ambient(path: &Path) -> Result<Option<Self>, BudgetError> {
        Ok(RecordStore::open_existing_ambient(path)?.map(|records| Self { records }))
    }

    /// The owner's policy, or `None` if no pool is configured.
    ///
    /// # Errors
    /// Unreadable or damaged state, which is never "not configured".
    pub fn policy(&self, owner: &str) -> Result<Option<OwnerBudgetPolicy>, BudgetError> {
        Ok(self.read(owner)?.map(|ledger| ledger.policy))
    }

    /// Publish a policy by compare-and-swap. `None` expects no pool. An update
    /// keeps the spent day and every held or waiting entry.
    ///
    /// # Errors
    /// Invalid limits, a changed revision or storage failures.
    pub fn configure(
        &self,
        owner: &str,
        expected: Option<u64>,
        policy: OwnerBudgetPolicy,
        now: Timestamp,
    ) -> Result<(), BudgetError> {
        policy.validate()?;
        let _pool = self.lock_pool(owner)?;
        let current = self.read(owner)?;
        let next = expected
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(BudgetError::Overflow)?;
        if current.as_ref().map(|ledger| ledger.policy.revision) != expected
            || policy.revision != next
        {
            return Err(BudgetError::PolicyChanged);
        }
        let ledger = match current {
            Some(mut ledger) => {
                ledger.policy = policy;
                ledger.roll(now)?;
                ledger
            }
            None => Ledger {
                version: VERSION,
                epoch: 0,
                day: policy.day(now)?,
                spent: BudgetSpent::default(),
                instances: BTreeMap::new(),
                held: Vec::new(),
                waiting: Vec::new(),
                policy,
            },
        };
        self.write(owner, &ledger)
    }

    /// Take the presence lock of one job, or `None` while another process has
    /// it. A status probe holds it only briefly, so retry for a moment.
    ///
    /// # Errors
    /// Invalid job IDs or lock file failures.
    pub fn seat(&self, work: &WorkId) -> Result<Option<BudgetSeat>, BudgetError> {
        Ok(self
            .lock_within(&seat_id(work)?, SEAT_WAIT)?
            .map(|lock| BudgetSeat {
                work: work.clone(),
                _lock: lock,
            }))
    }

    /// Can this job ever run under the policy, with an unused budget?
    ///
    /// # Errors
    /// [`BudgetError::NeverFits`], [`BudgetError::Unbounded`], an invalid
    /// request or unreadable state.
    pub fn check(&self, owner: &str, request: &BudgetRequest) -> Result<(), BudgetError> {
        request.validate()?;
        let policy = self.policy(owner)?.ok_or(BudgetError::NotConfigured)?;
        if policy
            .standing(request, &Load::EMPTY, &Load::EMPTY)?
            .never()
        {
            return Err(BudgetError::NeverFits);
        }
        Ok(())
    }

    /// Reserve the maximum of one job, or keep its place in the queue. The
    /// caller polls while it holds the seat. An unchanged poll writes nothing.
    ///
    /// # Errors
    /// The refusals of [`Self::check`], an unreconciled earlier reservation,
    /// a full ledger or storage failures.
    pub fn reserve(
        &self,
        owner: &str,
        seat: &BudgetSeat,
        request: &BudgetRequest,
        clock: impl Fn() -> Timestamp,
    ) -> Result<BudgetDecision, BudgetError> {
        request.validate()?;
        if seat.work != request.work {
            return Err(BudgetError::InvalidRequest);
        }
        let _pool = self.lock_pool(owner)?;
        let mut ledger = self.read(owner)?.ok_or(BudgetError::NotConfigured)?;
        if ledger
            .held
            .iter()
            .any(|lease| lease.request.work == request.work)
        {
            return Err(BudgetError::Uncertain);
        }
        let before = ledger.clone();
        let now = clock();
        ledger.roll(now)?;
        self.drop_dead_waiters(&mut ledger, Some(&seat.work))?;
        let decision = ledger.decide(owner, request, now)?;
        if ledger != before {
            self.write(owner, &ledger)?;
        }
        Ok(decision)
    }

    /// Charge the measured use of a finished attempt and release the rest.
    ///
    /// # Errors
    /// See [`Self::reconcile`].
    pub fn settle(&self, lease: &BudgetLease, used: MeasuredUse) -> Result<(), BudgetError> {
        self.reconcile(lease, BudgetEvidence::Ended(used))
    }

    /// Remove exactly this reservation. A second call finds nothing, so no
    /// use is ever charged twice.
    ///
    /// # Errors
    /// [`BudgetError::StaleLease`] for any other lease, or storage failures.
    pub fn reconcile(
        &self,
        lease: &BudgetLease,
        evidence: BudgetEvidence,
    ) -> Result<(), BudgetError> {
        let _pool = self.lock_pool(&lease.owner)?;
        let mut ledger = self.read(&lease.owner)?.ok_or(BudgetError::NotConfigured)?;
        let position = ledger
            .held
            .iter()
            .position(|held| held == lease)
            .ok_or(BudgetError::StaleLease)?;
        ledger.roll(Timestamp::now())?;
        ledger.held.remove(position);
        if let BudgetEvidence::Ended(used) = &evidence {
            ledger.spent.charge(lease, used);
            ledger
                .instances
                .entry(lease.request.instance.clone())
                .or_default()
                .spent
                .charge(lease, used);
        }
        self.write(&lease.owner, &ledger)
    }

    /// Held entries whose process is gone, and the one of the caller's own
    /// seat. They stay charged until reconciled with the durable job record.
    ///
    /// # Errors
    /// Unreadable state or lock file failures.
    pub fn abandoned(
        &self,
        owner: &str,
        own: Option<&BudgetSeat>,
    ) -> Result<Vec<BudgetLease>, BudgetError> {
        let mut result = Vec::new();
        for lease in self.read(owner)?.map_or_else(Vec::new, |state| state.held) {
            let work = &lease.request.work;
            if own.is_some_and(|seat| seat.work == *work) || self.is_unattended(work)? {
                result.push(lease);
            }
        }
        Ok(result)
    }

    /// Current state without any change to the ledger. Dead waiters are left
    /// out. `None` if no pool is configured.
    ///
    /// # Errors
    /// Unreadable state or lock file failures.
    pub fn snapshot(
        &self,
        owner: &str,
        now: Timestamp,
    ) -> Result<Option<BudgetSnapshot>, BudgetError> {
        let Some(mut ledger) = self.read(owner)? else {
            return Ok(None);
        };
        ledger.roll(now)?;
        self.drop_dead_waiters(&mut ledger, None)?;
        let mut held = Vec::with_capacity(ledger.held.len());
        for lease in &ledger.held {
            held.push((lease.clone(), self.is_unattended(&lease.request.work)?));
        }
        let waiting = ledger
            .waiting
            .iter()
            .map(|entry| {
                let reason = ledger.waiting_reason(&entry.request);
                (entry.request.clone(), entry.since, reason)
            })
            .collect();
        Ok(Some(BudgetSnapshot {
            day: ledger.day.to_string(),
            spent: ledger.spent,
            instances: ledger
                .instances
                .iter()
                .map(|(instance, entry)| (instance.clone(), entry.spent))
                .collect(),
            held,
            waiting,
            policy: ledger.policy,
        }))
    }

    fn drop_dead_waiters(
        &self,
        ledger: &mut Ledger,
        own: Option<&WorkId>,
    ) -> Result<(), BudgetError> {
        let mut live = Vec::with_capacity(ledger.waiting.len());
        for entry in std::mem::take(&mut ledger.waiting) {
            let work = &entry.request.work;
            if own == Some(work) || !self.is_unattended(work)? {
                live.push(entry);
            }
        }
        ledger.waiting = live;
        Ok(())
    }

    // A shared probe conflicts with a live seat but not with other probes.
    fn is_unattended(&self, work: &WorkId) -> Result<bool, BudgetError> {
        match self.records.lock_shared(&seat_id(work)?) {
            Ok(_probe) => Ok(true),
            Err(StoreError::Contended { .. }) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn lock_within(&self, id: &str, limit: Duration) -> Result<Option<RecordLock>, BudgetError> {
        let start = Instant::now();
        loop {
            match self.records.lock(id) {
                Ok(lock) => return Ok(Some(lock)),
                Err(StoreError::Contended { .. }) if start.elapsed() < limit => {
                    std::thread::sleep(LOCK_POLL);
                }
                Err(StoreError::Contended { .. }) => return Ok(None),
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn lock_pool(&self, owner: &str) -> Result<RecordLock, BudgetError> {
        let id = pool_id(owner)?;
        self.lock_within(&id, POOL_WAIT)?
            .ok_or(BudgetError::Store(StoreError::Contended { id }))
    }

    fn read(&self, owner: &str) -> Result<Option<Ledger>, BudgetError> {
        let bytes = match self.records.read_control(&pool_id(owner)?, MAX_STATE) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(None),
            Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::InvalidData => {
                return Err(BudgetError::Damaged);
            }
            Err(error) => return Err(error.into()),
        };
        serde_json::from_slice::<Ledger>(&bytes)
            .ok()
            .filter(|ledger| ledger.is_valid(owner))
            .map(Some)
            .ok_or(BudgetError::Damaged)
    }

    fn write(&self, owner: &str, ledger: &Ledger) -> Result<(), BudgetError> {
        let id = pool_id(owner)?;
        let bytes = serde_json::to_vec(ledger).map_err(|source| StoreError::Encode {
            id: id.clone(),
            source,
        })?;
        if bytes.len() as u64 > MAX_STATE {
            return Err(BudgetError::LedgerFull);
        }
        self.records.write_control(&id, &bytes)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const OWNER: &str = "owner";

    // Settlement reads the real clock. It never resets a day which lies ahead.
    fn day(offset_hours: i64) -> Timestamp {
        Timestamp::from_second(4_070_952_000 + offset_hours * 3600).unwrap_or(Timestamp::MAX)
    }

    fn stores(root: &Path) -> TestResult<(FsOwnerBudgetStore, FsOwnerBudgetStore)> {
        let first = FsOwnerBudgetStore::create_ambient(root)?;
        let second = FsOwnerBudgetStore::open_existing_ambient(root)?.ok_or("second handle")?;
        Ok((first, second))
    }

    fn policy(limits: BudgetLimits) -> OwnerBudgetPolicy {
        OwnerBudgetPolicy {
            revision: 1,
            zone: "UTC".into(),
            limits,
            max_cost_per_mtok_micro_usd: None,
            foreground_reserve: BudgetLimits::default(),
            quotas: BTreeMap::new(),
        }
    }

    fn slots(concurrency: u32) -> BudgetLimits {
        BudgetLimits {
            concurrency: Some(concurrency),
            ..BudgetLimits::default()
        }
    }

    fn tokens(tokens: u64) -> BudgetLimits {
        BudgetLimits {
            tokens: Some(tokens),
            ..BudgetLimits::default()
        }
    }

    fn request(instance: &str, work: &str, tokens: u64) -> BudgetRequest {
        BudgetRequest {
            instance: instance.into(),
            work: WorkId::from_str(work),
            attempt: 1,
            class: BudgetClass::Background,
            tokens: Some(tokens),
            wall_secs: Some(60),
            prior_tokens: 0,
        }
    }

    fn sit(store: &FsOwnerBudgetStore, request: &BudgetRequest) -> TestResult<BudgetSeat> {
        Ok(store.seat(&request.work)?.ok_or("seat is taken")?)
    }

    fn granted(decision: BudgetDecision) -> TestResult<BudgetLease> {
        match decision {
            BudgetDecision::Granted(lease) => Ok(lease),
            BudgetDecision::Waiting(reason) => Err(format!("still waiting: {reason:?}").into()),
        }
    }

    fn waits(decision: &BudgetDecision, reason: BudgetWait) -> bool {
        *decision == BudgetDecision::Waiting(reason)
    }

    fn used(tokens: u64) -> MeasuredUse {
        MeasuredUse {
            tokens: Some(tokens),
            cost_micro_usd: Some(0),
            wall_secs: Some(1),
        }
    }

    fn spent(store: &FsOwnerBudgetStore, now: Timestamp) -> TestResult<BudgetSpent> {
        Ok(store.snapshot(OWNER, now)?.ok_or("no pool")?.spent)
    }

    #[test]
    fn one_slot_serves_two_instances_in_turn() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (one, two) = stores(temp.path())?;
        one.configure(OWNER, None, policy(slots(1)), day(0))?;
        let (a1, a2, b1) = (
            request("a", "a1", 1),
            request("a", "a2", 1),
            request("b", "b1", 1),
        );
        let (s1, s2, s3) = (sit(&one, &a1)?, sit(&one, &a2)?, sit(&two, &b1)?);
        assert!(two.seat(&a1.work)?.is_none());

        let first = granted(one.reserve(OWNER, &s1, &a1, || day(0))?)?;
        assert!(waits(
            &one.reserve(OWNER, &s2, &a2, || day(1))?,
            BudgetWait::PoolBusy
        ));
        // A asked first, but it already had a turn.
        assert!(waits(
            &two.reserve(OWNER, &s3, &b1, || day(2))?,
            BudgetWait::PoolBusy
        ));
        one.settle(&first, used(1))?;
        assert!(waits(
            &one.reserve(OWNER, &s2, &a2, || day(3))?,
            BudgetWait::Turn
        ));
        let next = granted(two.reserve(OWNER, &s3, &b1, || day(3))?)?;
        assert!(waits(
            &one.reserve(OWNER, &s2, &a2, || day(4))?,
            BudgetWait::PoolBusy
        ));
        two.settle(&next, used(1))?;
        granted(one.reserve(OWNER, &s2, &a2, || day(5))?)?;
        Ok(())
    }

    #[test]
    fn the_first_request_blocks_smaller_ones_unless_the_day_is_spent() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (one, two) = stores(temp.path())?;
        one.configure(OWNER, None, policy(tokens(100)), day(0))?;
        let (running, large, small) = (
            request("a", "running", 50),
            request("b", "large", 80),
            request("c", "small", 10),
        );
        let (s1, s2, s3) = (sit(&one, &running)?, sit(&one, &large)?, sit(&two, &small)?);
        let lease = granted(one.reserve(OWNER, &s1, &running, || day(0))?)?;
        assert!(waits(
            &one.reserve(OWNER, &s2, &large, || day(0))?,
            BudgetWait::PoolBusy
        ));
        assert!(waits(
            &two.reserve(OWNER, &s3, &small, || day(1))?,
            BudgetWait::Turn
        ));
        // Now the large job cannot run today and must not hold others back.
        one.settle(&lease, used(50))?;
        assert!(waits(
            &one.reserve(OWNER, &s2, &large, || day(1))?,
            BudgetWait::PoolSpent
        ));
        granted(two.reserve(OWNER, &s3, &small, || day(1))?)?;
        Ok(())
    }

    #[test]
    fn the_quota_is_checked_before_the_pool() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (store, _) = stores(temp.path())?;
        let mut limits = policy(slots(1));
        limits.quotas.insert("a".into(), tokens(100));
        store.configure(OWNER, None, limits, day(0))?;
        let (first, second, large) = (
            request("a", "first", 60),
            request("a", "second", 60),
            request("a", "large", 101),
        );
        let (s1, s2, s3) = (
            sit(&store, &first)?,
            sit(&store, &second)?,
            sit(&store, &large)?,
        );
        let lease = granted(store.reserve(OWNER, &s1, &first, || day(0))?)?;
        assert!(waits(
            &store.reserve(OWNER, &s2, &second, || day(0))?,
            BudgetWait::QuotaBusy
        ));
        store.settle(&lease, used(60))?;
        assert!(waits(
            &store.reserve(OWNER, &s2, &second, || day(0))?,
            BudgetWait::QuotaSpent
        ));
        assert!(matches!(
            store.reserve(OWNER, &s3, &large, || day(0)),
            Err(BudgetError::NeverFits)
        ));
        assert!(matches!(
            store.check(OWNER, &large),
            Err(BudgetError::NeverFits)
        ));
        store.check(OWNER, &second)?;
        Ok(())
    }

    #[test]
    fn background_work_leaves_the_foreground_reserve() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (store, _) = stores(temp.path())?;
        let mut limits = policy(slots(2));
        limits.foreground_reserve = slots(1);
        store.configure(OWNER, None, limits, day(0))?;
        let (one, two) = (request("a", "one", 1), request("b", "two", 1));
        let chat = BudgetRequest {
            class: BudgetClass::Foreground,
            ..request("a", "chat", 1)
        };
        let (s1, s2, s3) = (sit(&store, &one)?, sit(&store, &two)?, sit(&store, &chat)?);
        granted(store.reserve(OWNER, &s1, &one, || day(0))?)?;
        assert!(waits(
            &store.reserve(OWNER, &s2, &two, || day(0))?,
            BudgetWait::PoolBusy
        ));
        granted(store.reserve(OWNER, &s3, &chat, || day(0))?)?;
        Ok(())
    }

    #[test]
    fn unknown_use_charges_the_reservation_and_settles_only_once() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (store, other) = stores(temp.path())?;
        let mut limits = policy(BudgetLimits {
            tokens: Some(1_000),
            cost_micro_usd: Some(10_000),
            ..BudgetLimits::default()
        });
        limits.max_cost_per_mtok_micro_usd = Some(3_000_001);
        store.configure(OWNER, None, limits, day(0))?;
        let job = request("a", "job", 500);
        let seat = sit(&store, &job)?;
        let lease = granted(store.reserve(OWNER, &seat, &job, || day(0))?)?;
        assert_eq!(lease.cost_micro_usd, Some(1_501));
        assert!(matches!(
            store.reserve(OWNER, &seat, &job, || day(0)),
            Err(BudgetError::Uncertain)
        ));

        store.settle(&lease, MeasuredUse::default())?;
        let expected = BudgetSpent {
            tokens: 500,
            cost_micro_usd: 1_501,
            wall_secs: 60,
            jobs: 1,
            tokens_unmeasured: 1,
            cost_unmeasured: 1,
            wall_unmeasured: 1,
        };
        assert_eq!(spent(&store, day(0))?, expected);
        assert!(matches!(
            other.settle(&lease, used(1)),
            Err(BudgetError::StaleLease)
        ));
        let snapshot = other.snapshot(OWNER, day(0))?.ok_or("no pool")?;
        assert_eq!(snapshot.spent, expected);
        assert_eq!(snapshot.instances.get("a"), Some(&expected));
        Ok(())
    }

    #[test]
    fn a_dead_process_leaves_its_reservation_but_not_its_place() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (store, other) = stores(temp.path())?;
        store.configure(OWNER, None, policy(slots(1)), day(0))?;
        let (dead, gone, live) = (
            request("a", "dead", 1),
            request("b", "gone", 1),
            request("c", "live", 1),
        );
        let (s1, s2, s3) = (
            sit(&store, &dead)?,
            sit(&store, &gone)?,
            sit(&other, &live)?,
        );
        let lease = granted(store.reserve(OWNER, &s1, &dead, || day(0))?)?;
        store.reserve(OWNER, &s2, &gone, || day(0))?;
        assert!(waits(
            &other.reserve(OWNER, &s3, &live, || day(1))?,
            BudgetWait::Turn
        ));
        assert!(other.abandoned(OWNER, None)?.is_empty());
        assert_eq!(other.abandoned(OWNER, Some(&s1))?, vec![lease.clone()]);

        drop((s1, s2));
        // The dead waiter no longer blocks. The dead reservation still does.
        assert!(waits(
            &other.reserve(OWNER, &s3, &live, || day(1))?,
            BudgetWait::PoolBusy
        ));
        let snapshot = other.snapshot(OWNER, day(1))?.ok_or("no pool")?;
        assert_eq!(snapshot.held, vec![(lease.clone(), true)]);
        assert_eq!(
            snapshot.waiting,
            vec![(live.clone(), day(1), BudgetWait::PoolBusy)]
        );
        assert_eq!(other.abandoned(OWNER, None)?, vec![lease.clone()]);
        other.reconcile(&lease, BudgetEvidence::NeverStarted)?;
        assert_eq!(spent(&other, day(1))?, BudgetSpent::default());
        granted(other.reserve(OWNER, &s3, &live, || day(1))?)?;
        Ok(())
    }

    #[test]
    fn a_new_day_resets_spent_but_not_held_and_never_runs_backwards() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (store, _) = stores(temp.path())?;
        store.configure(OWNER, None, policy(tokens(100)), day(0))?;
        let (first, second, third) = (
            request("a", "first", 60),
            request("a", "second", 40),
            request("b", "third", 70),
        );
        let (s1, s2, s3) = (
            sit(&store, &first)?,
            sit(&store, &second)?,
            sit(&store, &third)?,
        );
        let done = granted(store.reserve(OWNER, &s1, &first, || day(0))?)?;
        let held = granted(store.reserve(OWNER, &s2, &second, || day(0))?)?;
        store.settle(&done, used(60))?;
        assert_eq!(spent(&store, day(0))?.tokens, 60);

        assert!(waits(
            &store.reserve(OWNER, &s3, &third, || day(24))?,
            BudgetWait::PoolBusy
        ));
        assert_eq!(spent(&store, day(24))?, BudgetSpent::default());
        store.settle(&held, used(40))?;
        assert_eq!(spent(&store, day(24))?.tokens, 40);
        // An earlier clock neither resets nor returns to the earlier day.
        assert_eq!(spent(&store, day(0))?.tokens, 40);
        assert!(waits(
            &store.reserve(OWNER, &s3, &third, || day(0))?,
            BudgetWait::PoolSpent
        ));
        Ok(())
    }

    #[test]
    fn an_unchanged_poll_does_not_replace_the_document() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (store, _) = stores(temp.path())?;
        store.configure(OWNER, None, policy(slots(1)), day(0))?;
        let (one, two) = (request("a", "one", 1), request("b", "two", 1));
        let (s1, s2) = (sit(&store, &one)?, sit(&store, &two)?);
        granted(store.reserve(OWNER, &s1, &one, || day(0))?)?;
        store.reserve(OWNER, &s2, &two, || day(0))?;
        let path = temp.path().join("pool-owner.json");
        let before = std::fs::read(&path)?;
        let modified = std::fs::metadata(&path)?.modified()?;
        store.reserve(OWNER, &s2, &two, || day(1))?;
        assert_eq!(std::fs::read(&path)?, before);
        assert_eq!(std::fs::metadata(&path)?.modified()?, modified);
        Ok(())
    }

    #[test]
    fn only_the_expected_revision_can_change_the_policy() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (store, other) = stores(temp.path())?;
        assert!(store.policy(OWNER)?.is_none());
        store.configure(OWNER, None, policy(tokens(100)), day(0))?;
        let next = |revision| OwnerBudgetPolicy {
            revision,
            ..policy(tokens(200))
        };
        for (expected, revision) in [(None, 1), (Some(2), 3), (Some(1), 3), (Some(1), 1)] {
            assert!(matches!(
                other.configure(OWNER, expected, next(revision), day(0)),
                Err(BudgetError::PolicyChanged)
            ));
        }
        let job = request("a", "job", 60);
        let seat = sit(&store, &job)?;
        let lease = granted(store.reserve(OWNER, &seat, &job, || day(0))?)?;
        other.configure(OWNER, Some(1), next(2), day(0))?;
        let snapshot = store.snapshot(OWNER, day(0))?.ok_or("no pool")?;
        assert_eq!(snapshot.policy, next(2));
        assert_eq!(snapshot.held, vec![(lease, false)]);
        Ok(())
    }

    #[test]
    fn damaged_state_never_looks_unconfigured() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (store, _) = stores(temp.path())?;
        store.configure(OWNER, None, policy(tokens(100)), day(0))?;
        std::fs::write(temp.path().join("pool-owner.json"), b"{\"version\":1}")?;
        let job = request("a", "job", 1);
        let seat = sit(&store, &job)?;
        for _ in 0..2 {
            assert!(matches!(store.policy(OWNER), Err(BudgetError::Damaged)));
            assert!(matches!(
                store.reserve(OWNER, &seat, &job, || day(0)),
                Err(BudgetError::Damaged)
            ));
            assert!(matches!(
                store.configure(OWNER, None, policy(tokens(1)), day(0)),
                Err(BudgetError::Damaged)
            ));
        }
        Ok(())
    }

    #[test]
    fn unknown_maxima_and_invalid_policies_are_refused() -> TestResult {
        let temp = tempfile::tempdir()?;
        let (store, _) = stores(temp.path())?;
        let unbounded = BudgetRequest {
            tokens: None,
            ..request("a", "job", 0)
        };
        assert!(matches!(
            store.check(OWNER, &unbounded),
            Err(BudgetError::NotConfigured)
        ));
        let invalid = [
            OwnerBudgetPolicy {
                revision: 0,
                ..policy(tokens(1))
            },
            OwnerBudgetPolicy {
                zone: "Nowhere/Nothing".into(),
                ..policy(tokens(1))
            },
            OwnerBudgetPolicy {
                foreground_reserve: tokens(2),
                ..policy(tokens(1))
            },
            OwnerBudgetPolicy {
                foreground_reserve: slots(1),
                ..policy(tokens(1))
            },
            policy(BudgetLimits {
                cost_micro_usd: Some(1),
                ..BudgetLimits::default()
            }),
        ];
        for policy in invalid {
            assert!(matches!(
                store.configure(OWNER, None, policy, day(0)),
                Err(BudgetError::InvalidPolicy)
            ));
        }
        store.configure(OWNER, None, policy(tokens(100)), day(0))?;
        let seat = sit(&store, &unbounded)?;
        assert!(matches!(
            store.check(OWNER, &unbounded),
            Err(BudgetError::Unbounded)
        ));
        assert!(matches!(
            store.reserve(OWNER, &seat, &unbounded, || day(0)),
            Err(BudgetError::Unbounded)
        ));
        assert!(matches!(
            store.reserve(OWNER, &seat, &request("a", "other", 1), || day(0)),
            Err(BudgetError::InvalidRequest)
        ));
        Ok(())
    }
}
