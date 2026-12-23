//! Daily use of one instance and the reservations of its running background
//! work. A reservation is saved before anything starts. It is charged in full
//! unless its own process measures less, so a crash never frees any budget.
//!
//! The process of a reservation holds a seat, a file lock which disappears
//! with it. Lock order: the ledger, then a seat without waiting. Nothing here
//! waits for a budget.

use std::{
    borrow::Cow,
    fmt,
    fs::File,
    io,
    os::fd::AsFd as _,
    path::{Path, PathBuf},
};

use harw_fsutil::open_dir_at;
use harw_job_store::owner_budget::BudgetLimits;
use harw_ops::workbench::agenda::{MAX_ACTIVE, MAX_WEB_PER_DAY};
use harw_protocol::uia::{
    AssistantBackgroundMode, AssistantBudgetResource as Resource, AssistantInstanceKey,
    AssistantPolicyBudget, AssistantPolicyLimitSource as LimitSource, AssistantPolicyStatus,
    AssistantPolicyUsage,
};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaPolicy, PersonalUiaRecord, PolicyScope},
};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize};

use super::{
    current,
    storage::{self, Journal, Writer},
    unavailable,
};
use crate::{
    personal_uia_budget::{PoolTerms, pool_terms},
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::load_profile,
};

const MAX_ID_BYTES: usize = 256;
const COUNT: usize = 6;
const TOKENS: usize = 1;
const COST: usize = 2;
/// Position of each daily resource in a stored row. Never reorder it.
const DAILY: [Resource; COUNT] = [
    Resource::ModelCalls,
    Resource::Tokens,
    Resource::CostMicroUsd,
    Resource::WallSeconds,
    Resource::WebRequests,
    Resource::Wakes,
];
const TOKENS_PER_PRICE: u128 = 1_000_000;

/// The most a start can use. Unknown is never zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bound {
    Known(u64),
    Unknown,
}

impl Default for Bound {
    fn default() -> Self {
        Self::Known(0)
    }
}

/// Largest possible use of one start. The default needs nothing.
#[derive(Clone, Copy, Default)]
pub(crate) struct Demand {
    pub(crate) model_calls: Bound,
    pub(crate) tokens: Bound,
    /// Unknown is derived from known tokens and the price of the owner pool.
    pub(crate) cost_micro_usd: Bound,
    pub(crate) wall_seconds: Bound,
    pub(crate) web_requests: Bound,
    pub(crate) wakes: Bound,
}

/// Measured use. None was not measured and keeps the reserved amount.
#[derive(Clone, Copy, Default)]
pub(crate) struct Usage {
    pub(crate) model_calls: Option<u64>,
    pub(crate) tokens: Option<u64>,
    pub(crate) cost_micro_usd: Option<u64>,
    pub(crate) wall_seconds: Option<u64>,
    pub(crate) web_requests: Option<u64>,
    pub(crate) wakes: Option<u64>,
}

/// What a start needs from the policy besides its budget.
#[derive(Clone, Copy)]
pub(crate) enum Want<'a> {
    /// A check or an opening. It belongs to no project or work session.
    Observe,
    Work(PolicyScope<'a>),
    /// A reply to the owner. It is no background work, so neither the mode,
    /// the lists, a pause nor the limit for parallel work applies.
    Converse,
}

/// Why nothing was reserved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Another start holds the budget or its ledger.
    Busy,
    /// Used up until the next local day.
    Spent,
    Paused,
    /// Larger than a whole limit.
    NeverFits,
    /// A cost limit needs the price of the owner pool.
    PriceUnknown,
    Scope,
    Mode,
    Unreadable,
}

impl Refusal {
    /// Whether the same start can succeed later without another setting.
    /// A pause also ends without a change to the settings themselves.
    pub(crate) fn waits(self) -> bool {
        matches!(self, Self::Busy | Self::Spent | Self::Paused)
    }

    /// The later variant explains more. `Busy` never hides `NeverFits`.
    fn worse(self, other: Option<Self>) -> Self {
        match other {
            Some(other) if other as u8 > self as u8 => other,
            _ => self,
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Busy => "the assistant budget is in use",
            Self::Spent => "the assistant budget of this day is used up",
            Self::Paused => "the assistant's background work is paused",
            Self::NeverFits => "the work is larger than the assistant budget allows",
            Self::PriceUnknown => "price unknown, so the assistant cost limit cannot be checked",
            Self::Scope => "the assistant policy does not cover this project or session",
            Self::Mode => "the assistant policy does not allow this background work",
            Self::Unreadable => "the assistant policy is unreadable",
        })
    }
}

#[must_use]
pub(crate) enum Decision {
    /// No policy is stored. Nothing was read further, locked or created.
    Unmetered,
    Waiting(Refusal),
    Granted(Reservation),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    seat: u8,
    granted_at: Timestamp,
    reserved: [u64; COUNT],
    /// Reserved without a known maximum.
    unmeasured: [bool; COUNT],
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    revision: u64,
    /// Local day of `spent`. It only moves forward.
    day: Date,
    spent: [u64; COUNT],
    unmeasured: [bool; COUNT],
    open: Vec<Entry>,
}

impl Journal for Ledger {
    const PURPOSE: &'static str = "assistant-policy-budget";
    const FILE: &'static str = "assistant-policy-budget-v1.sealed";
    const LOCK: &'static str = ".assistant-policy-budget.lock";

    fn valid(&self) -> bool {
        self.revision > 0
            && self.open.len() <= MAX_ACTIVE
            && self.open.iter().enumerate().all(|(i, row)| {
                usize::from(row.seat) < MAX_ACTIVE
                    && (1..=MAX_ID_BYTES).contains(&row.id.len())
                    && !self.open[..i]
                        .iter()
                        .any(|other| other.id == row.id || other.seat == row.seat)
            })
    }
}

impl Ledger {
    fn new(day: Date) -> Self {
        Self {
            revision: 0,
            day,
            spent: [0; COUNT],
            unmeasured: [false; COUNT],
            open: Vec::new(),
        }
    }

    /// An earlier clock never frees the budget. Open entries stay reserved.
    fn roll(&mut self, today: Date) {
        if today > self.day {
            self.day = today;
            self.spent = [0; COUNT];
            self.unmeasured = [false; COUNT];
        }
    }

    fn held(&self, index: usize) -> u64 {
        self.open
            .iter()
            .fold(0, |sum, row| sum.saturating_add(row.reserved[index]))
    }

    /// Unknown use charges the whole reservation.
    fn charge(&mut self, row: &Entry, used: [Option<u64>; COUNT]) {
        for (index, used) in used.into_iter().enumerate() {
            let reserved = row.reserved[index];
            if used.is_none() && (reserved > 0 || row.unmeasured[index]) {
                self.unmeasured[index] = true;
            }
            self.spent[index] = self.spent[index].saturating_add(used.unwrap_or(reserved));
        }
    }

    /// Charge every entry of a process which is gone. The answer is whether
    /// there was one, which the caller must save.
    fn close_abandoned(&mut self, dir: &File) -> Result<bool, HostError> {
        let before = self.open.len();
        for row in std::mem::take(&mut self.open) {
            if abandoned(dir, &row)? {
                self.charge(&row, [None; COUNT]);
            } else {
                self.open.push(row);
            }
        }
        Ok(self.open.len() < before)
    }

    fn advance(&mut self) -> Result<(), HostError> {
        self.revision = self.revision.checked_add(1).ok_or_else(unavailable)?;
        Ok(())
    }
}

fn seat_name(seat: u8) -> String {
    format!(".assistant-policy-seat-{seat}")
}

/// An entry whose seat is free belongs to a process which is gone.
fn abandoned(dir: &File, row: &Entry) -> Result<bool, HostError> {
    storage::try_exclusive(&storage::open_lock(dir, &seat_name(row.seat))?)
}

fn limit(budget: &AssistantPolicyBudget, resource: Resource) -> Option<u64> {
    match resource {
        Resource::ModelCalls => budget.model_calls.map(u64::from),
        Resource::Tokens => budget.tokens,
        Resource::CostMicroUsd => budget.cost_micro_usd,
        Resource::WallSeconds => budget.wall_seconds,
        Resource::WebRequests => budget.web_requests.map(u64::from),
        Resource::Wakes => budget.wakes.map(u64::from),
        Resource::Concurrent => budget.concurrent.map(u64::from),
    }
}

/// Rounded up, like the owner pool.
pub(crate) fn price_of(tokens: u64, per_mtok: u64) -> u64 {
    let cost = u128::from(tokens)
        .saturating_mul(u128::from(per_mtok))
        .div_ceil(TOKENS_PER_PRICE);
    u64::try_from(cost).unwrap_or(u64::MAX)
}

/// The amount to reserve and whether its real maximum is unknown.
fn fit(
    bound: Bound,
    limit: Option<u64>,
    spent: u64,
    held: u64,
) -> Result<(u64, bool), Refusal> {
    let Some(limit) = limit else {
        return Ok(match bound {
            Bound::Known(amount) => (amount, false),
            Bound::Unknown => (0, true),
        });
    };
    let today = limit.saturating_sub(spent);
    let free = today.saturating_sub(held);
    // Work without a known maximum takes everything that is left.
    let least = match bound {
        Bound::Known(0) => return Ok((0, false)),
        Bound::Known(amount) => amount,
        Bound::Unknown => 1,
    };
    if least > limit {
        Err(Refusal::NeverFits)
    } else if least > today {
        Err(Refusal::Spent)
    } else if least > free {
        Err(Refusal::Busy)
    } else {
        Ok(match bound {
            Bound::Known(amount) => (amount, false),
            Bound::Unknown => (free, true),
        })
    }
}

/// Whether the policy itself admits this start, before any budget.
fn admits(policy: &PersonalUiaPolicy, want: Want<'_>) -> Result<(), Refusal> {
    let need = match want {
        Want::Observe => AssistantBackgroundMode::Observe,
        Want::Work(_) => AssistantBackgroundMode::ApprovedWork,
        Want::Converse => return Ok(()),
    };
    let resumed = PersonalUiaPolicy {
        paused: false,
        ..policy.clone()
    };
    if !resumed.runs(need) {
        return Err(Refusal::Mode);
    }
    if let Want::Work(scope) = want
        && !policy.covers(scope)
    {
        return Err(Refusal::Scope);
    }
    if policy.paused {
        return Err(Refusal::Paused);
    }
    Ok(())
}

type Amounts = ([u64; COUNT], [bool; COUNT]);

fn judge(
    budget: &AssistantPolicyBudget,
    ledger: &Ledger,
    price: Option<u64>,
    demand: &Demand,
    want: Want<'_>,
) -> Result<Amounts, Refusal> {
    let mut worst = None;
    let mut reserved = [0; COUNT];
    let mut unmeasured = [false; COUNT];
    let mut bounds = [
        demand.model_calls,
        demand.tokens,
        demand.cost_micro_usd,
        demand.wall_seconds,
        demand.web_requests,
        demand.wakes,
    ];
    if bounds[COST] == Bound::Unknown {
        match (price, bounds[TOKENS]) {
            (Some(price), Bound::Known(tokens)) => {
                bounds[COST] = Bound::Known(price_of(tokens, price));
            }
            (None, _) if budget.cost_micro_usd.is_some() => worst = Some(Refusal::PriceUnknown),
            _ => {}
        }
    }
    for (index, resource) in DAILY.into_iter().enumerate() {
        let spent = ledger.spent[index];
        match fit(
            bounds[index],
            limit(budget, resource),
            spent,
            ledger.held(index),
        ) {
            Ok((amount, unknown)) => (reserved[index], unmeasured[index]) = (amount, unknown),
            Err(refusal) => worst = Some(refusal.worse(worst)),
        }
    }
    let running = ledger.open.len();
    let concurrent = match want {
        Want::Converse => None,
        Want::Observe | Want::Work(_) => budget.concurrent,
    };
    let concurrent = concurrent.map_or(MAX_ACTIVE, usize::from);
    if concurrent == 0 {
        worst = Some(Refusal::NeverFits.worse(worst));
    } else if running >= concurrent.min(MAX_ACTIVE) {
        worst = Some(Refusal::Busy.worse(worst));
    }
    worst.map_or(Ok((reserved, unmeasured)), Err)
}

enum Held<'a> {
    Own(Box<PersonalUiaCatalog>),
    Live(&'a PersonalUiaCatalog),
}

struct Configured<'a> {
    remote_dir: PathBuf,
    dir: File,
    catalog: Held<'a>,
    record: Cow<'a, PersonalUiaRecord>,
}

/// Budget of one instance. The policy is read again for every question, so
/// a wait sees each change of the owner.
pub(crate) struct Budget<'a>(Option<Configured<'a>>);

/// Limits and use for a view, never permission to start.
pub(crate) struct Standing {
    pub(crate) rows: Vec<AssistantPolicyUsage>,
    pub(crate) zone: String,
    pub(crate) resets_at: Timestamp,
}

impl Budget<'static> {
    /// Find the instance by its key. Only a missing store means that nothing
    /// was ever configured. Every other gap is an error.
    pub(crate) fn open(remote_dir: &Path, key: &AssistantInstanceKey) -> Result<Self, HostError> {
        let path = remote_dir.join(STORE);
        match path.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self(None)),
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        let remote = open_private(remote_dir)?;
        let state = open_private(&path)?;
        let slot = load_profile(&remote)?.slot(key).ok_or_else(unavailable)?;
        let dir = slot.open_root(&state, key)?;
        let catalog = open_dir_at(state.as_fd(), Path::new("catalog"))?;
        let catalog = PersonalUiaCatalog::from_directory(catalog)?;
        let record = catalog.read(key)?.ok_or_else(unavailable)?;
        Ok(Self(Some(Configured {
            remote_dir: remote_dir.to_owned(),
            dir,
            catalog: Held::Own(Box::new(catalog)),
            record: Cow::Owned(record),
        })))
    }
}

impl<'a> Budget<'a> {
    /// For a caller which already holds the instance and its catalog.
    pub(crate) fn of(
        remote_dir: &Path,
        dir: &File,
        catalog: &'a PersonalUiaCatalog,
        record: &'a PersonalUiaRecord,
    ) -> Result<Self, HostError> {
        Ok(Self(Some(Configured {
            remote_dir: remote_dir.to_owned(),
            dir: dir.try_clone()?,
            catalog: Held::Live(catalog),
            record: Cow::Borrowed(record),
        })))
    }

    /// Whether the owner set a policy, readable or not.
    pub(crate) fn has_policy(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|own| own.effective().status != AssistantPolicyStatus::Default)
    }

    /// Ask without a lock and without a reservation.
    pub(crate) fn check(&self, demand: &Demand, want: Want<'_>) -> Result<(), Refusal> {
        let Some(own) = &self.0 else {
            return Ok(());
        };
        let Some(policy) = own.stored()? else {
            return Ok(());
        };
        admits(&policy, want)?;
        let terms = own.terms().map_err(|_| Refusal::Unreadable)?;
        let (_, zone) = zone(terms.as_ref(), policy.zone.as_deref());
        let ledger = own.ledger(&zone).map_err(|_| Refusal::Unreadable)?;
        let price = terms.and_then(|terms| terms.price);
        judge(&policy.settings.budget, &ledger, price, demand, want).map(|_| ())
    }

    /// Ask once and save the reservation before the answer. `id` stays the
    /// same for the same start across polls and restarts.
    ///
    /// # Errors
    /// After an error nothing may start. The entry of an uncertain write is
    /// charged later.
    pub(crate) fn reserve(
        &self,
        id: &str,
        demand: &Demand,
        want: Want<'_>,
    ) -> Result<Decision, HostError> {
        let Some(own) = &self.0 else {
            return Ok(Decision::Unmetered);
        };
        match own.stored() {
            Ok(None) => return Ok(Decision::Unmetered),
            Ok(Some(_)) => {}
            Err(refusal) => return Ok(Decision::Waiting(refusal)),
        }
        let key = &own.record.instance;
        let writer = match Writer::begin::<Ledger>(&own.dir, key) {
            Ok(writer) => writer,
            Err(HostError::Busy(_)) => return Ok(Decision::Waiting(Refusal::Busy)),
            Err(error) => return Err(error),
        };
        // The owner may have changed the policy before this lock.
        let policy = match own.stored() {
            Ok(policy) => policy.ok_or_else(unavailable)?,
            Err(refusal) => return Ok(Decision::Waiting(refusal)),
        };
        if let Err(refusal) = admits(&policy, want) {
            return Ok(Decision::Waiting(refusal));
        }
        let terms = own.terms()?;
        let (_, zone) = zone(terms.as_ref(), policy.zone.as_deref());
        let mut ledger = own.reclaimed(&writer, &zone)?;
        if ledger.open.iter().any(|row| row.id == id) {
            // Another process runs this start.
            return Ok(Decision::Waiting(Refusal::Busy));
        }
        let price = terms.and_then(|terms| terms.price);
        let (reserved, unmeasured) =
            match judge(&policy.settings.budget, &ledger, price, demand, want) {
                Ok(amounts) => amounts,
                Err(refusal) => return Ok(Decision::Waiting(refusal)),
            };
        let Some((seat, lock)) = free_seat(&own.dir, &ledger.open)? else {
            return Ok(Decision::Waiting(Refusal::Busy));
        };
        let granted_at = Timestamp::now();
        ledger.open.push(Entry {
            id: id.to_owned(),
            seat,
            granted_at,
            reserved,
            unmeasured,
        });
        ledger.advance()?;
        writer.save(&ledger, || true)?;
        Ok(Decision::Granted(Reservation {
            dir: own.dir.try_clone()?,
            key: key.clone(),
            zone,
            id: id.to_owned(),
            seat,
            granted_at,
            _lock: lock,
        }))
    }

    /// Charge what processes which are gone still hold. A start which waits
    /// for [`Self::check`] needs this, because it never reaches a reservation.
    /// A ledger in use is left to the next round.
    pub(crate) fn reclaim(&self) -> Result<(), HostError> {
        let Some(own) = &self.0 else {
            return Ok(());
        };
        let key = &own.record.instance;
        // Look without the lock first, so a wait never delays a settlement.
        let open = match own.stored() {
            Ok(Some(_)) => {
                storage::read::<Ledger>(&own.dir, key)?.map_or_else(Vec::new, |ledger| ledger.open)
            }
            _ => return Ok(()),
        };
        let mut gone = false;
        for row in &open {
            gone |= abandoned(&own.dir, row)?;
        }
        if !gone {
            return Ok(());
        }
        let writer = match Writer::begin::<Ledger>(&own.dir, key) {
            Ok(writer) => writer,
            Err(HostError::Busy(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        let Ok(Some(policy)) = own.stored() else {
            return Ok(());
        };
        let terms = own.terms()?;
        let (_, zone) = zone(terms.as_ref(), policy.zone.as_deref());
        own.reclaimed(&writer, &zone).map(|_| ())
    }

    /// `None` for a store which was never configured.
    pub(crate) fn standing(&self, now: Timestamp) -> Result<Option<Standing>, HostError> {
        let Some(own) = &self.0 else {
            return Ok(None);
        };
        let stored = own.effective().stored;
        let terms = own.terms()?;
        let (name, zone) = zone(
            terms.as_ref(),
            stored.as_ref().and_then(|policy| policy.zone.as_deref()),
        );
        let mut ledger = storage::read::<Ledger>(&own.dir, &own.record.instance)?;
        if let Some(ledger) = &mut ledger {
            ledger.roll(now.to_zoned(zone.clone()).date());
        }
        let budget = stored.map(|policy| policy.settings.budget);
        let resets_at = now
            .to_zoned(zone)
            .tomorrow()
            .and_then(|day| day.start_of_day())
            .map_err(|_| unavailable())?
            .timestamp();
        Ok(Some(Standing {
            rows: usage_rows(
                &budget.unwrap_or_default(),
                terms.and_then(|terms| terms.quota),
                ledger.as_ref(),
            ),
            zone: name,
            resets_at,
        }))
    }
}

impl Configured<'_> {
    fn effective(&self) -> super::EffectivePolicy {
        let catalog = match &self.catalog {
            Held::Own(catalog) => &**catalog,
            Held::Live(catalog) => catalog,
        };
        current(catalog, &self.record)
    }

    fn stored(&self) -> Result<Option<PersonalUiaPolicy>, Refusal> {
        let policy = self.effective();
        if policy.status == AssistantPolicyStatus::Unreadable {
            return Err(Refusal::Unreadable);
        }
        Ok(policy.stored)
    }

    fn terms(&self) -> Result<Option<PoolTerms>, HostError> {
        pool_terms(&self.remote_dir, &self.record.instance).map_err(HostError::Storage)
    }

    fn ledger(&self, zone: &TimeZone) -> Result<Ledger, HostError> {
        let today = Timestamp::now().to_zoned(zone.clone()).date();
        let mut ledger = storage::read::<Ledger>(&self.dir, &self.record.instance)?
            .unwrap_or_else(|| Ledger::new(today));
        ledger.roll(today);
        Ok(ledger)
    }

    /// The ledger of today without entries of processes which are gone. This
    /// is saved at once, because a refused start saves nothing else and the
    /// same entry would be charged again on every later day.
    fn reclaimed(&self, writer: &Writer<'_>, zone: &TimeZone) -> Result<Ledger, HostError> {
        let mut ledger = self.ledger(zone)?;
        if ledger.close_abandoned(&self.dir)? {
            ledger.advance()?;
            writer.save(&ledger, || true)?;
        }
        Ok(ledger)
    }
}

/// The shared pool decides the day if there is one, so both change together.
fn zone(terms: Option<&PoolTerms>, stored: Option<&str>) -> (String, TimeZone) {
    let known = |name: &str| Some((name.to_owned(), TimeZone::get(name).ok()?));
    terms
        .and_then(|terms| known(&terms.zone))
        .or_else(|| stored.and_then(known))
        .or_else(|| TimeZone::system().iana_name().and_then(known))
        .unwrap_or_else(|| ("UTC".to_owned(), TimeZone::UTC))
}

fn free_seat(dir: &File, open: &[Entry]) -> Result<Option<(u8, File)>, HostError> {
    for seat in (0..MAX_ACTIVE).filter_map(|seat| u8::try_from(seat).ok()) {
        if open.iter().any(|row| row.seat == seat) {
            continue;
        }
        let name = seat_name(seat);
        let lock = storage::open_lock(dir, &name)?;
        if storage::try_exclusive(&lock)? {
            storage::same_lock(dir, &name, &lock)?;
            return Ok(Some((seat, lock)));
        }
    }
    Ok(None)
}

fn usage_rows(
    budget: &AssistantPolicyBudget,
    quota: Option<BudgetLimits>,
    ledger: Option<&Ledger>,
) -> Vec<AssistantPolicyUsage> {
    let quota = quota.unwrap_or_default();
    let row = |resource: Resource, used: Option<u64>, reserved: Option<u64>| {
        let built_in = match resource {
            Resource::WebRequests => u64::try_from(MAX_WEB_PER_DAY).ok(),
            Resource::Concurrent => u64::try_from(MAX_ACTIVE).ok(),
            _ => None,
        };
        let pool = match resource {
            Resource::Tokens => quota.tokens,
            Resource::CostMicroUsd => quota.cost_micro_usd,
            Resource::WallSeconds => quota.wall_secs,
            Resource::Concurrent => quota.concurrency.map(u64::from),
            _ => None,
        };
        let lowest = [
            (limit(budget, resource), LimitSource::Policy),
            (built_in, LimitSource::BuiltIn),
            (pool, LimitSource::OwnerPool),
        ]
        .into_iter()
        .filter_map(|(limit, source)| Some((limit?, source)))
        .min_by_key(|(limit, _)| *limit);
        AssistantPolicyUsage {
            resource,
            limit: lowest.map(|(limit, _)| limit),
            limit_source: lowest.map(|(_, source)| source),
            used,
            reserved,
        }
    };
    let mut rows: Vec<_> = DAILY
        .into_iter()
        .enumerate()
        .map(|(index, resource)| {
            let used = ledger.and_then(|ledger| {
                (!ledger.unmeasured[index]).then_some(ledger.spent[index])
            });
            row(resource, used, ledger.map(|ledger| ledger.held(index)))
        })
        .collect();
    let running = ledger.and_then(|ledger| u64::try_from(ledger.open.len()).ok());
    rows.push(row(Resource::Concurrent, running, None));
    rows
}

/// One saved reservation. It has no time limit, so it can also cover a whole
/// foreground turn with its answer and every summary call of that turn, once
/// such turns are metered. Dropping it without a settlement charges all of it.
#[must_use]
pub(crate) struct Reservation {
    dir: File,
    key: AssistantInstanceKey,
    zone: TimeZone,
    id: String,
    seat: u8,
    granted_at: Timestamp,
    _lock: File,
}

impl Reservation {
    /// Charge the measured use on the current day.
    pub(crate) fn settle(self, used: Usage) {
        self.close(Some([
            used.model_calls,
            used.tokens,
            used.cost_micro_usd,
            used.wall_seconds,
            used.web_requests,
            used.wakes,
        ]));
    }

    /// Only for a start which never happened.
    pub(crate) fn release(self) {
        self.close(None);
    }

    fn close(self, used: Option<[Option<u64>; COUNT]>) {
        let close = || -> Result<(), HostError> {
            let writer = Writer::begin::<Ledger>(&self.dir, &self.key)?;
            let mut ledger =
                storage::read::<Ledger>(&self.dir, &self.key)?.ok_or_else(unavailable)?;
            ledger.roll(Timestamp::now().to_zoned(self.zone.clone()).date());
            let index = ledger
                .open
                .iter()
                .position(|row| {
                    row.id == self.id
                        && row.seat == self.seat
                        && row.granted_at == self.granted_at
                })
                .ok_or_else(unavailable)?;
            let row = ledger.open.remove(index);
            if let Some(used) = used {
                ledger.charge(&row, used);
            }
            ledger.advance()?;
            writer.save(&ledger, || true)
        };
        if let Err(error) = close() {
            // The next reservation, or a start which waits for one, finds the
            // free seat and charges all of it.
            tracing::warn!(%error, "could not settle an assistant policy budget");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use harw_protocol::uia::AssistantInstanceId;

    use super::*;
    use crate::personal_uia_policy::tests::{TestResult, instance, store_policy};

    fn known(tokens: u64) -> Demand {
        Demand {
            tokens: Bound::Known(tokens),
            cost_micro_usd: Bound::Unknown,
            ..Demand::default()
        }
    }

    fn ledger(tokens_spent: u64) -> Ledger {
        let mut ledger = Ledger::new(Date::constant(2026, 5, 4));
        ledger.revision = 1;
        ledger.spent[TOKENS] = tokens_spent;
        ledger
    }

    fn limited(tokens: u64) -> AssistantPolicyBudget {
        AssistantPolicyBudget {
            tokens: Some(tokens),
            ..AssistantPolicyBudget::default()
        }
    }

    fn granted(decision: Decision) -> TestResult<Reservation> {
        match decision {
            Decision::Granted(reservation) => Ok(reservation),
            Decision::Waiting(refusal) => Err(refusal.to_string().into()),
            Decision::Unmetered => Err("unmetered".into()),
        }
    }

    #[test]
    fn a_known_and_an_unknown_maximum_fit_only_into_what_is_left() {
        let judge = |budget: &AssistantPolicyBudget, ledger: &Ledger, demand: &Demand| {
            judge(budget, ledger, None, demand, Want::Observe)
                .map(|(reserved, _)| reserved[TOKENS])
        };
        assert_eq!(judge(&limited(10), &ledger(4), &known(6)), Ok(6));
        assert_eq!(
            judge(&limited(10), &ledger(4), &known(7)),
            Err(Refusal::Spent)
        );
        assert_eq!(
            judge(&limited(10), &ledger(0), &known(11)),
            Err(Refusal::NeverFits)
        );
        let unknown = Demand {
            tokens: Bound::Unknown,
            ..Demand::default()
        };
        assert_eq!(judge(&limited(10), &ledger(4), &unknown), Ok(6));
        assert_eq!(
            judge(&limited(10), &ledger(10), &unknown),
            Err(Refusal::Spent)
        );
        assert_eq!(
            judge(&limited(0), &ledger(0), &unknown),
            Err(Refusal::NeverFits)
        );
        // Nothing to measure needs nothing, also from an empty limit.
        assert_eq!(judge(&limited(0), &ledger(0), &Demand::default()), Ok(0));
    }

    #[test]
    fn a_cost_limit_needs_a_price() {
        let budget = AssistantPolicyBudget {
            cost_micro_usd: Some(100),
            ..AssistantPolicyBudget::default()
        };
        let cost = |price, tokens| {
            judge(&budget, &ledger(0), price, &known(tokens), Want::Observe)
                .map(|(reserved, _)| reserved[COST])
        };
        assert_eq!(cost(None, 10), Err(Refusal::PriceUnknown));
        // Rounded up: 3 tokens at 0.5 micro dollars each.
        assert_eq!(cost(Some(500_000), 3), Ok(2));
        assert_eq!(cost(Some(500_000), 1000), Err(Refusal::NeverFits));
    }

    #[test]
    fn unknown_use_charges_the_whole_reservation_and_stays_unknown() {
        let row = Entry {
            id: "work".into(),
            seat: 0,
            granted_at: Timestamp::UNIX_EPOCH,
            reserved: [2, 50, 0, 90, 0, 1],
            unmeasured: [true, false, true, false, false, false],
        };
        let mut book = ledger(5);
        book.charge(&row, [None, Some(20), None, Some(30), None, Some(1)]);
        assert_eq!(book.spent, [2, 25, 0, 30, 0, 1]);
        assert_eq!(book.unmeasured, [true, false, true, false, false, false]);
    }

    #[test]
    fn the_day_only_moves_forward_and_keeps_open_entries() -> TestResult {
        let mut book = ledger(9);
        book.open.push(Entry {
            id: "work".into(),
            seat: 0,
            granted_at: Timestamp::UNIX_EPOCH,
            reserved: [0, 3, 0, 0, 0, 0],
            unmeasured: [false; COUNT],
        });
        book.roll(Date::constant(2026, 5, 3));
        assert_eq!((book.spent[TOKENS], book.held(TOKENS)), (9, 3));
        book.roll(Date::constant(2026, 5, 5));
        assert_eq!((book.spent[TOKENS], book.held(TOKENS)), (0, 3));
        // The local day of the owner decides, not the UTC day.
        let late: Timestamp = "2026-05-04T22:30:00Z".parse()?;
        let berlin = TimeZone::get("Europe/Berlin")?;
        assert_eq!(late.to_zoned(berlin).date(), Date::constant(2026, 5, 5));
        Ok(())
    }

    #[test]
    fn a_view_names_the_lowest_limit_once_and_never_calls_unknown_zero() {
        let quota = BudgetLimits {
            tokens: Some(5),
            ..BudgetLimits::default()
        };
        let mut book = ledger(4);
        book.unmeasured[COST] = true;
        let rows = usage_rows(&limited(10), Some(quota), Some(&book));
        assert_eq!(rows.len(), COUNT + 1);
        let row = |resource| rows.iter().find(|row| row.resource == resource);
        let tokens = row(Resource::Tokens).map(|row| (row.limit, row.limit_source, row.used));
        assert_eq!(
            tokens,
            Some((Some(5), Some(LimitSource::OwnerPool), Some(4)))
        );
        assert_eq!(
            row(Resource::CostMicroUsd).map(|row| (row.limit, row.used)),
            Some((None, None))
        );
        assert_eq!(
            row(Resource::WebRequests).and_then(|row| row.limit_source),
            Some(LimitSource::BuiltIn)
        );
        // Without any record every use is unknown.
        assert!(
            usage_rows(&limited(10), None, None)
                .iter()
                .all(|row| row.used.is_none() && row.limit.is_some() == row.limit_source.is_some())
        );
    }

    #[test]
    fn a_reservation_is_saved_first_charged_once_and_survives_its_process() -> TestResult {
        let (root, remote, record) = instance()?;
        store_policy(&remote, &record, |policy| {
            policy.settings.budget.tokens = Some(100);
            policy.settings.budget.concurrent = Some(1);
            policy.zone = Some("UTC".into());
        })?;
        let budget = Budget::open(&remote, &record.instance)?;
        let dir = open_private(&remote.join(STORE))?;
        let work = Want::Work(PolicyScope::default());
        let read = || storage::read::<Ledger>(&dir, &record.instance);
        assert!(read()?.is_none());

        let first = granted(budget.reserve("one", &known(60), work)?)?;
        let saved = read()?.ok_or("not saved")?;
        assert_eq!((saved.open.len(), saved.held(TOKENS)), (1, 60));
        assert!(matches!(
            budget.reserve("two", &known(10), work)?,
            Decision::Waiting(Refusal::Busy)
        ));
        first.settle(Usage {
            tokens: Some(20),
            ..Usage::default()
        });
        assert_eq!(read()?.ok_or("not settled")?.spent[TOKENS], 20);

        granted(budget.reserve("two", &known(10), work)?)?.release();
        let released = read()?.ok_or("not released")?;
        assert_eq!((released.spent[TOKENS], released.open.len()), (20, 0));

        // A process which is gone keeps its entry until the next reservation.
        drop(granted(budget.reserve("three", &known(50), work)?)?);
        assert_eq!(read()?.ok_or("missing entry")?.open.len(), 1);
        granted(budget.reserve("four", &known(30), work)?)?.release();
        assert_eq!(read()?.ok_or("not charged")?.spent[TOKENS], 70);
        assert!(matches!(
            budget.reserve("five", &known(40), work)?,
            Decision::Waiting(Refusal::Spent)
        ));
        assert_eq!(read()?.ok_or("lost")?.spent[TOKENS], 70);
        drop(root);
        Ok(())
    }

    #[test]
    fn a_dead_entry_is_charged_once_even_if_the_next_start_is_refused() -> TestResult {
        let (_root, remote, record) = instance()?;
        store_policy(&remote, &record, |policy| {
            policy.settings.budget.tokens = Some(100);
            policy.zone = Some("UTC".into());
        })?;
        let budget = Budget::open(&remote, &record.instance)?;
        let dir = open_private(&remote.join(STORE))?;
        let key = &record.instance;
        let read = || storage::read::<Ledger>(&dir, key);
        let whole = Demand {
            tokens: Bound::Unknown,
            ..Demand::default()
        };
        drop(granted(budget.reserve("one", &whole, Want::Observe)?)?);
        assert!(matches!(
            budget.reserve("two", &whole, Want::Observe)?,
            Decision::Waiting(Refusal::Spent)
        ));
        let mut book = read()?.ok_or("no ledger")?;
        assert_eq!((book.open.len(), book.spent[TOKENS]), (0, 100));

        // The next day starts empty.
        book.day = book.day.yesterday()?;
        Writer::begin::<Ledger>(&dir, key)?.save(&book, || true)?;
        granted(budget.reserve("two", &whole, Want::Observe)?)?.release();
        Ok(())
    }

    #[test]
    fn a_waiting_start_reclaims_only_what_a_dead_process_holds() -> TestResult {
        let (_root, remote, record) = instance()?;
        let budget = Budget::open(&remote, &record.instance)?;
        budget.reclaim()?;
        let dir = open_private(&remote.join(STORE))?;
        let read = || storage::read::<Ledger>(&dir, &record.instance);
        assert!(read()?.is_none());
        store_policy(&remote, &record, |policy| {
            policy.settings.budget.concurrent = Some(1);
        })?;
        let running = granted(budget.reserve("one", &known(5), Want::Observe)?)?;
        let saved = read()?.ok_or("no ledger")?.revision;
        budget.reclaim()?;
        assert_eq!(read()?.ok_or("no ledger")?.revision, saved);
        assert_eq!(budget.check(&known(5), Want::Observe), Err(Refusal::Busy));

        drop(running);
        assert_eq!(budget.check(&known(5), Want::Observe), Err(Refusal::Busy));
        budget.reclaim()?;
        assert_eq!(budget.check(&known(5), Want::Observe), Ok(()));
        assert_eq!(read()?.ok_or("no ledger")?.spent[TOKENS], 5);
        Ok(())
    }

    #[test]
    fn a_reply_only_knows_the_daily_limits() -> TestResult {
        let (_root, remote, record) = instance()?;
        store_policy(&remote, &record, |policy| {
            policy.paused = true;
            policy.settings.background = AssistantBackgroundMode::Off;
            policy.settings.projects = Some(Vec::new());
            policy.settings.budget.concurrent = Some(0);
            policy.settings.budget.tokens = Some(10);
        })?;
        let budget = Budget::open(&remote, &record.instance)?;
        granted(budget.reserve("chat", &known(10), Want::Converse)?)?.settle(Usage {
            tokens: Some(10),
            ..Usage::default()
        });
        assert_eq!(budget.check(&known(1), Want::Converse), Err(Refusal::Spent));
        Ok(())
    }

    #[test]
    fn without_a_policy_nothing_is_created_and_a_damaged_store_is_an_error() -> TestResult {
        let empty = tempfile::tempdir()?;
        std::fs::set_permissions(empty.path(), std::fs::Permissions::from_mode(0o700))?;
        let (_root, remote, record) = instance()?;
        let never = Budget::open(empty.path(), &record.instance)?;
        assert!(!never.has_policy());
        assert!(matches!(
            never.reserve("one", &known(1), Want::Observe)?,
            Decision::Unmetered
        ));
        assert_eq!(std::fs::read_dir(empty.path())?.count(), 0);

        let store = remote.join(STORE);
        let before = std::fs::read_dir(&store)?.count();
        let budget = Budget::open(&remote, &record.instance)?;
        assert!(!budget.has_policy());
        assert_eq!(budget.check(&known(1), Want::Observe), Ok(()));
        assert!(matches!(
            budget.reserve("one", &known(1), Want::Observe)?,
            Decision::Unmetered
        ));
        assert_eq!(std::fs::read_dir(&store)?.count(), before);

        let mut foreign = record.instance.clone();
        foreign.instance_id = AssistantInstanceId::parse("unknown").map_err(|_| "instance")?;
        assert!(Budget::open(&remote, &foreign).is_err());
        Ok(())
    }

    #[test]
    fn mode_scope_and_pause_are_refused_before_any_budget() -> TestResult {
        let (_root, remote, record) = instance()?;
        let budget = Budget::open(&remote, &record.instance)?;
        let work = Want::Work(PolicyScope::default());
        store_policy(&remote, &record, |policy| {
            policy.settings.background = AssistantBackgroundMode::Observe;
        })?;
        assert!(budget.has_policy());
        assert_eq!(budget.check(&known(1), work), Err(Refusal::Mode));
        assert_eq!(budget.check(&known(1), Want::Observe), Ok(()));
        store_policy(&remote, &record, |policy| {
            policy.settings.projects = Some(vec!["project-a".into()]);
        })?;
        assert_eq!(budget.check(&known(1), work), Err(Refusal::Scope));
        let own = Want::Work(PolicyScope {
            project: Some("project-a"),
            session: None,
        });
        assert_eq!(budget.check(&known(1), own), Ok(()));
        store_policy(&remote, &record, |policy| policy.paused = true)?;
        assert_eq!(budget.check(&known(1), work), Err(Refusal::Paused));
        assert!(Refusal::Paused.waits() && !Refusal::Scope.waits());
        Ok(())
    }
}
