//! What a granted `orient` or `recommend` duty does by itself inside the
//! gateway: the same work as the owner's command, at most once per revision of
//! an incident and only for findings from the grant on. Every run keeps to the
//! limits of the assignment.
//!
//! An owner device can also order work on one finding. Its visit only stores
//! the order, and the gateway carries it out here with the same command.
//!
//! What was begun is noted in a private file before it begins. An interrupted
//! step stays unknown and is never repeated. Nothing here answers, isolates,
//! signs or changes a target.

use std::{cell::Cell, cmp::Reverse, fs::File, num::NonZeroU64, path::Path, sync::Arc};

use harw_protocol::{
    dod::{FeedCursor, FindingRow, Snapshot, incident::IncidentRecord},
    uia::{
        AssistantBackgroundMode, AssistantDefenseEvidence, AssistantDefenseWork,
        AssistantDefenseWorkKind as Kind, AssistantDefenseWorkState as Progress,
        AssistantInstanceRef,
    },
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, ImpactSeverity};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    ANALYSIS_SECS, Action, AssignedReader, Assignment, Charge, DodAssistantArgs, DodEvidenceAction,
    DodOccurrence, DodReview, DodReviewerAction, Duty, Grant, Locked, Result, Session, assessment,
    delegation::{
        Finder, STORE_ATTEMPTS, STORE_PAUSE, VERIFICATIONS, covers, duty_grant, row_digest, stored,
        unchanged,
    },
    digest, now,
    processor::Outcome,
    state::{Principal, files},
    valid_rule, with_locked,
};
use crate::{
    cli::DodEvidenceSelector, personal_uia_grant::Target, personal_uia_policy,
    personal_uia_provision::open_private,
};

const VERSION: u8 = 1;
const MAX_ENTRIES: usize = 64;
/// As many as one page of findings can show.
const MAX_SEEN: usize = 64;
/// Only for a step that certainly did not begin.
const MAX_TRIES: u8 = 3;
/// What the processor reserves for one assessment. It charges it itself.
const RUN_TOKENS: u32 = 4096;
const RUN_SECS: i64 = 15;

const MAX_ORDERS: usize = 8;
/// How long an order waits for the limits of the assignment.
const ORDER_SECS: i64 = 15 * 60;
/// Longer than any of the commands, which start a review but do not await it.
const ORDER_RUN_SECS: i64 = 2 * 60;
/// Like the default of the command.
const RETAIN_DAYS: u16 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    NotWanted,
    /// Begun. Without an end its outcome is unknown.
    Reserved,
    Done,
    NotStarted,
    Unknown,
}

/// The work on one incident, valid for its finding revision and all earlier
/// ones.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    incident: ContentDigest,
    finding: u64,
    /// Observation time of its newest finding.
    newest_unix: i64,
    orient: Step,
    recommend: Step,
    started_unix: i64,
    tries: u8,
}

/// Work which an owner device has confirmed. It holds only for the assignment
/// and the grant under which it was confirmed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Order {
    /// The confirmation.
    id: ContentDigest,
    work: AssistantDefenseWork,
    /// The rule of the finding.
    rule: String,
    assignment: NonZeroU64,
    under: NonZeroU64,
    asked_unix: i64,
    until_unix: i64,
    state: Progress,
}

impl Order {
    fn valid(&self) -> bool {
        self.work.valid()
            && valid_rule(&self.rule)
            && self.asked_unix > 0
            && self.until_unix > self.asked_unix
    }

    /// The same kind of work on the same finding, whatever revision was shown.
    fn same(&self, work: &AssistantDefenseWork) -> bool {
        let work = AssistantDefenseWork {
            expected: self.work.expected,
            ..work.clone()
        };
        work == self.work
    }

    fn open(&self, at: i64) -> bool {
        matches!(self.shown(at), Progress::Queued | Progress::Running)
    }

    /// An order that nobody carried out in time never began. Without an end
    /// in time the outcome of a running one is unknown.
    fn shown(&self, at: i64) -> Progress {
        match self.state {
            Progress::Queued if at >= self.until_unix => Progress::NotStarted,
            Progress::Running if at >= self.until_unix.saturating_add(ORDER_RUN_SECS) => {
                Progress::Unknown
            }
            state => state,
        }
    }

    /// Whether the exact assignment and grant still allow it.
    fn current(&self, a: &Assignment, at: i64) -> bool {
        a.revision == self.assignment
            && allowing(a, &self.work.kind, &self.rule, at)
                .is_some_and(|grant| grant.revision == self.under)
    }

    fn occurrence(&self) -> DodOccurrence {
        DodOccurrence {
            finding_id: self.work.finding_id.clone(),
            sentinel: self.work.sentinel.clone(),
            sequence: self.work.sequence,
            record_digest: self.work.record_digest.clone(),
        }
    }
}

/// The live grant, only while it covers this kind of work on a rule of the
/// assignment. A second review has no duty of its own. It is a further look at
/// what orienting and recommending are about, so it needs one of them.
fn allowing<'a>(a: &'a Assignment, kind: &Kind, rule: &str, at: i64) -> Option<&'a Grant> {
    let duty = |duty| duty_grant(a, duty, at);
    let grant = match kind {
        // Without a processor there is nobody to assess it.
        Kind::Assess {} => duty(Duty::Orient).filter(|_| a.processor().is_some()),
        Kind::Recommend {} => duty(Duty::Recommend),
        // The analysis job knows only the leading rule.
        Kind::Analyze {} => duty(Duty::Analyze).filter(|_| a.principal.rule == rule),
        Kind::Collect { .. } => duty(Duty::Custody),
        Kind::SecondReview { .. } => duty(Duty::Orient).or_else(|| duty(Duty::Recommend)),
    };
    grant.filter(|_| a.covers_rule(rule))
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    version: u8,
    revision: u64,
    owner: ContentDigest,
    /// The grant revision which `since_unix` belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    under: Option<NonZeroU64>,
    /// Only findings observed from here on.
    since_unix: i64,
    /// Findings of the page which need nothing more.
    seen: Vec<ContentDigest>,
    entries: Vec<Entry>,
    /// Earlier findings begin nothing, because their mark is gone.
    floor_unix: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    orders: Vec<Order>,
}

fn damaged() -> HostError {
    HostError::Storage(
        "Der Speicher der eigenen Arbeit dieser Zuweisung ist nicht sicher lesbar. Es beginnt keine Arbeit."
            .into(),
    )
}

/// The assistant, device and enrollment behind the entries.
fn owner(principal: &Principal) -> Result<ContentDigest> {
    digest(&(
        "harw.dod.work.v1",
        &principal.assistant.key,
        &principal.device,
        principal.membership,
    ))
}

fn file_name(principal: &Principal) -> Result<String> {
    Ok(format!("dod-work-{}.json", principal.id()?))
}

fn distinct<T: PartialEq>(rows: &[T]) -> bool {
    rows.iter()
        .enumerate()
        .all(|(index, row)| !rows[..index].contains(row))
}

impl Ledger {
    fn empty(owner: ContentDigest) -> Self {
        Self {
            version: VERSION,
            revision: 0,
            owner,
            under: None,
            since_unix: 0,
            seen: Vec::new(),
            entries: Vec::new(),
            floor_unix: 0,
            orders: Vec::new(),
        }
    }

    fn valid(&self) -> bool {
        let incidents: Vec<_> = self.entries.iter().map(|row| row.incident).collect();
        let orders: Vec<_> = self.orders.iter().map(|row| row.id).collect();
        self.version == VERSION
            && self.revision > 0
            && self.since_unix >= 0
            && self.floor_unix >= 0
            && self.seen.len() <= MAX_SEEN
            && distinct(&self.seen)
            && self.entries.len() <= MAX_ENTRIES
            && distinct(&incidents)
            && self.entries.iter().all(|row| {
                row.finding > 0 && row.started_unix > 0 && (1..=MAX_TRIES).contains(&row.tries)
            })
            && self.orders.len() <= MAX_ORDERS
            && distinct(&orders)
            && self.orders.iter().all(Order::valid)
    }

    /// The entries of this assistant and device. Those of another one count
    /// as none, and only a new entry replaces them.
    fn read(locked: &Locked<'_>) -> Result<Self> {
        Self::load(locked.remote, &locked.principal)
    }

    fn load(remote: &File, principal: &Principal) -> Result<Self> {
        let own = owner(principal)?;
        let Some(stored) = files::load::<Self>(remote, &file_name(principal)?)? else {
            return Ok(Self::empty(own));
        };
        if !stored.valid() {
            return Err(damaged());
        }
        Ok(if stored.owner == own {
            stored
        } else {
            Self {
                revision: stored.revision,
                ..Self::empty(own)
            }
        })
    }

    /// Replaces exactly the entries which were read. Asks `authorized` once
    /// more directly before the file is replaced.
    fn replace(
        &self,
        locked: &Locked<'_>,
        mut next: Self,
        authorized: impl FnOnce() -> bool,
    ) -> Result<()> {
        let name = file_name(&locked.principal)?;
        let _lock = files::exclusive(locked.remote, &name)?;
        if Self::read(locked)? != *self {
            return Err(HostError::Busy(
                "Die Arbeit dieser Zuweisung hat sich geändert.".into(),
            ));
        }
        next.revision = self.revision.checked_add(1).ok_or_else(damaged)?;
        if !next.valid() {
            return Err(damaged());
        }
        let allowed = Cell::new(true);
        let saved = files::save_checked(locked.remote, &name, &next, || {
            allowed.set(authorized());
            allowed.get()
        });
        if allowed.get() {
            saved
        } else {
            Err(HostError::Revoked)
        }
    }

    /// Whether an order still has to be carried out or closed.
    fn waiting(&self) -> bool {
        self.orders
            .iter()
            .any(|row| matches!(row.state, Progress::Queued | Progress::Running))
    }

    /// A closed order makes room only once its confirmation has long ended, so
    /// that the same request can never begin it again.
    fn trim(&mut self, at: i64) {
        self.orders
            .retain(|row| row.until_unix > at || row.state == Progress::Running);
    }

    /// Entries of this incident and of those it took over.
    fn of<'l>(&'l self, record: &'l IncidentRecord) -> impl Iterator<Item = &'l Entry> {
        self.entries
            .iter()
            .filter(|row| row.incident == record.id || record.absorbed.contains(&row.incident))
    }

    /// Whether this revision already had its work, whatever became of it.
    fn settled(&self, record: &IncidentRecord) -> bool {
        self.of(record)
            .any(|row| row.finding >= record.facts.finding)
    }

    /// The steps of exactly this revision which certainly did not begin and
    /// may be tried again now. A time in the future is a changed clock.
    fn due(&self, record: &IncidentRecord, cadence_secs: u32, at: i64) -> Option<Tasks> {
        let row = self.entries.iter().find(|row| {
            row.incident == record.id
                && row.finding == record.facts.finding
                && row.tries < MAX_TRIES
                && at
                    .checked_sub(row.started_unix)
                    .is_some_and(|age| age >= i64::from(cadence_secs))
        })?;
        let tasks = Tasks {
            orient: row.orient == Step::NotStarted,
            recommend: row.recommend == Step::NotStarted,
        };
        tasks.any().then_some(tasks)
    }

    /// Whether this finding is an old one which its full incident had dropped.
    /// Entering it again moved the revision, but there is nothing new.
    fn reentered(&self, record: &IncidentRecord, row: &FindingRow) -> bool {
        record.omitted_occurrences > 0
            && self
                .of(record)
                .any(|entry| row.observed_unix <= entry.newest_unix)
    }

    /// Notes these findings as covered, as long as the page shows them.
    fn cover(&mut self, page: &Snapshot, covered: &[ContentDigest]) {
        let mut seen = Vec::new();
        // The latest rows are at the end.
        for shown in page.findings.iter().rev().filter_map(row_digest) {
            if seen.len() < MAX_SEEN
                && !seen.contains(&shown)
                && (self.seen.contains(&shown) || covered.contains(&shown))
            {
                seen.push(shown);
            }
        }
        self.seen = seen;
    }

    /// Marks the steps before they begin. The oldest mark gives way only
    /// together with every finding that it could still stand for.
    fn mark(&mut self, record: &IncidentRecord, row: &FindingRow, tasks: Tasks, at: i64) {
        let step = |wanted, before: Step| if wanted { Step::Reserved } else { before };
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.incident == record.id && entry.finding == record.facts.finding)
        {
            entry.orient = step(tasks.orient, entry.orient);
            entry.recommend = step(tasks.recommend, entry.recommend);
            entry.started_unix = at;
            entry.tries = entry.tries.saturating_add(1);
            return;
        }
        let newest_unix = record
            .occurrences
            .iter()
            .map(|occurrence| occurrence.observed_unix)
            .chain(self.of(record).map(|entry| entry.newest_unix))
            .fold(row.observed_unix, i64::max);
        self.entries.retain(|entry| entry.incident != record.id);
        while self.entries.len() >= MAX_ENTRIES {
            let Some((index, newest)) = self
                .entries
                .iter()
                .enumerate()
                .map(|(index, entry)| (index, entry.newest_unix))
                .min_by_key(|(_, newest)| *newest)
            else {
                break;
            };
            self.entries.remove(index);
            self.floor_unix = self.floor_unix.max(newest.saturating_add(1));
        }
        self.entries.push(Entry {
            incident: record.id,
            finding: record.facts.finding,
            newest_unix,
            orient: step(tasks.orient, Step::NotWanted),
            recommend: step(tasks.recommend, Step::NotWanted),
            started_unix: at,
            tries: 1,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tasks {
    orient: bool,
    recommend: bool,
}

impl Tasks {
    fn any(self) -> bool {
        self.orient || self.recommend
    }

    fn and(self, other: Self) -> Self {
        Self {
            orient: self.orient && other.orient,
            recommend: self.recommend && other.recommend,
        }
    }

    /// The duty under which the finding is looked up.
    fn duty(self) -> Duty {
        if self.orient {
            Duty::Orient
        } else {
            Duty::Recommend
        }
    }
}

/// What a live grant with stored limits lets the assistant do by itself. An
/// assessment also needs the processor which the owner chose.
fn wants(a: &Assignment, at: i64) -> Option<(Tasks, &Grant)> {
    let orient = duty_grant(a, Duty::Orient, at).filter(|_| a.processor().is_some());
    let recommend = duty_grant(a, Duty::Recommend, at);
    let tasks = Tasks {
        orient: orient.is_some(),
        recommend: recommend.is_some(),
    };
    Some((tasks, orient.or(recommend)?))
}

/// Whether the limits of the assignment leave room for this work now. A
/// refusal only means later.
fn fits(locked: &Locked<'_>, a: &Assignment, orient: bool, at: i64) -> Result<bool> {
    let tokens = match &a.terms {
        Some(terms) if orient => terms.policy.max_tokens.min(RUN_TOKENS),
        Some(_) => 0,
        None => return Ok(false),
    };
    let run = Charge::Run {
        tokens,
        until: at.saturating_add(RUN_SECS),
    };
    roomy(locked, &run, at)
}

fn roomy(locked: &Locked<'_>, run: &Charge, at: i64) -> Result<bool> {
    match locked.room(run, at) {
        Ok(()) => Ok(true),
        Err(HostError::Denied(_) | HostError::Revoked) => Ok(false),
        Err(error) => Err(error),
    }
}

/// What of this work the limits leave room for now. Used tokens never come
/// back, so without them the assessment stops, but not the recommendation.
fn affordable(locked: &Locked<'_>, a: &Assignment, wanted: Tasks, at: i64) -> Result<Tasks> {
    Ok(Tasks {
        orient: wanted.orient && fits(locked, a, true, at)?,
        recommend: wanted.recommend && fits(locked, a, false, at)?,
    })
}

/// Whether the stored assignment still carries the grant of `revision`.
fn granted(locked: &Locked<'_>, a: &Assignment, revision: NonZeroU64) -> bool {
    wants(a, now()).is_some_and(|(_, grant)| grant.revision == revision) && unchanged(locked)
}

/// Whether to look at the findings at all. The first look at a grant only
/// notes its start, so that no earlier finding begins anything.
fn begin(locked: &Locked<'_>) -> Result<bool> {
    let at = now();
    let a = locked.current.current(&locked.principal)?;
    let Some((wanted, grant)) = wants(a, at) else {
        return Ok(false);
    };
    let before = Ledger::read(locked)?;
    if before.under == Some(grant.revision) {
        return Ok(affordable(locked, a, wanted, at)?.any());
    }
    let next = Ledger {
        under: Some(grant.revision),
        since_unix: at,
        ..before.clone()
    };
    before.replace(locked, next, || granted(locked, a, grant.revision))?;
    Ok(false)
}

/// Work on one finding which is already marked as begun.
#[derive(Debug)]
struct Job {
    incident: ContentDigest,
    finding: u64,
    started_unix: i64,
    /// The rule of the finding, not the leading one of the assignment.
    rule: String,
    occurrence: DodOccurrence,
    tasks: Tasks,
}

/// The verified incident of one row for this duty. None skips the row.
type Confirm<'c> =
    &'c mut dyn FnMut(&mut Locked<'_>, &FindingRow, Duty) -> Result<Option<IncidentRecord>>;

/// Marks the gravest open finding before anything begins. None begins nothing.
fn reserve(
    locked: &mut Locked<'_>,
    snapshot: &Snapshot,
    records: &[IncidentRecord],
    confirm: Confirm<'_>,
) -> Result<Option<Job>> {
    let at = now();
    let a = locked.current.current(&locked.principal)?.clone();
    let (Some((wanted, grant)), Some(terms)) = (wants(&a, at), &a.terms) else {
        return Ok(None);
    };
    let cadence = terms.policy.cadence_secs;
    let before = Ledger::read(locked)?;
    if before.under != Some(grant.revision) {
        return Ok(None);
    }
    // Nothing is marked, a later pass finds the same findings again.
    let wanted = affordable(locked, &a, wanted, at)?;
    if !wanted.any() {
        return Ok(None);
    }
    let since = before.since_unix.max(before.floor_unix);
    let mut rows: Vec<_> = snapshot
        .findings
        .iter()
        .filter(|row| row.observed_unix >= since && covers(&a, row))
        .filter_map(|row| {
            let severity: ImpactSeverity = row.severity.parse().ok()?;
            let rank = (severity, row.observed_unix, row.sequence?);
            Some((rank, row_digest(row)?, row))
        })
        .collect();
    rows.sort_unstable_by_key(|(rank, ..)| Reverse(*rank));
    let mut next = before.clone();
    let mut covered = Vec::new();
    let mut job = None;
    for (_, digest, row) in rows {
        let fresh = !before.seen.contains(&digest);
        let known = stored(records, row);
        let again = known
            .and_then(|record| before.due(record, cadence, at))
            .is_some_and(|open| open.and(wanted).any());
        if !again && (!fresh || known.is_some_and(|record| before.settled(record))) {
            if fresh {
                covered.push(digest);
            }
            continue;
        }
        // The verified record decides, the finding can have joined another.
        let Some(record) = confirm(locked, row, wanted.duty())? else {
            continue;
        };
        let tasks = match before.due(&record, cadence, at) {
            Some(open) => open.and(wanted),
            None if !fresh => continue,
            None if before.settled(&record) || before.reentered(&record, row) => {
                covered.push(digest);
                continue;
            }
            None => wanted,
        };
        if !tasks.any() {
            continue;
        }
        let Some(occurrence) = occurrence(row) else {
            continue;
        };
        next.mark(&record, row, tasks, at);
        covered.push(digest);
        covered.extend(record.occurrences.iter().map(|known| known.record_digest));
        job = Some(Job {
            incident: record.id,
            finding: record.facts.finding,
            started_unix: at,
            rule: row.rule.clone(),
            occurrence,
            tasks,
        });
        break;
    }
    if !covered.is_empty() {
        next.cover(snapshot, &covered);
    }
    if next != before {
        before.replace(locked, next, || granted(locked, &a, grant.revision))?;
    }
    Ok(job)
}

fn occurrence(row: &FindingRow) -> Option<DodOccurrence> {
    Some(DodOccurrence {
        finding_id: row.id.clone(),
        sentinel: row.instance.clone()?,
        sequence: row.sequence?,
        record_digest: row.record_digest.clone()?,
    })
}

/// Stores what became of exactly this work.
fn close(locked: &Locked<'_>, job: &Job, orient: Step, recommend: Step) -> Result<()> {
    let before = Ledger::read(locked)?;
    let mut next = before.clone();
    let Some(entry) = next.entries.iter_mut().find(|entry| {
        entry.incident == job.incident
            && entry.finding == job.finding
            && entry.started_unix == job.started_unix
    }) else {
        return Ok(());
    };
    for (step, end) in [
        (&mut entry.orient, orient),
        (&mut entry.recommend, recommend),
    ] {
        if *step == Step::Reserved {
            *step = end;
        }
    }
    if next == before {
        return Ok(());
    }
    before.replace(locked, next, || true)
}

/// The state of exactly this confirmed work, or of the same work that is still
/// open. None allows new work.
pub(super) fn known(
    locked: &Locked<'_>,
    work: &AssistantDefenseWork,
    review: Option<ContentDigest>,
    at: i64,
) -> Result<Option<Progress>> {
    let ledger = Ledger::read(locked)?;
    let same: Vec<_> = ledger.orders.iter().filter(|row| row.same(work)).collect();
    Ok(same
        .iter()
        .find(|row| Some(row.id) == review)
        .or_else(|| same.iter().find(|row| row.open(at)))
        .map(|row| row.shown(at)))
}

/// The order for this work on a finding of the page. None is a refusal, also
/// if there is no room for one more.
pub(super) fn order(
    locked: &Locked<'_>,
    page: &Snapshot,
    work: &AssistantDefenseWork,
    review: ContentDigest,
    at: i64,
) -> Result<Option<Order>> {
    let a = locked.current.current(&locked.principal)?;
    let row = page.findings.iter().find(|row| {
        row.id == work.finding_id
            && row.instance.as_ref() == Some(&work.sentinel)
            && row.sequence == Some(work.sequence)
            && row.record_digest.as_ref() == Some(&work.record_digest)
            && covers(a, row)
    });
    let Some(row) = row else {
        return Ok(None);
    };
    let Some(grant) = allowing(a, &work.kind, &row.rule, at) else {
        return Ok(None);
    };
    let mut ledger = Ledger::read(locked)?;
    ledger.trim(at);
    if ledger.orders.len() >= MAX_ORDERS {
        return Ok(None);
    }
    let order = Order {
        id: review,
        work: work.clone(),
        rule: row.rule.clone(),
        assignment: a.revision,
        under: grant.revision,
        asked_unix: at,
        until_unix: at.saturating_add(ORDER_SECS),
        state: Progress::Queued,
    };
    Ok(order.valid().then_some(order))
}

/// Stores a confirmed order. It begins nothing here, because the caller holds
/// the guards of its visit.
pub(super) fn store(
    locked: &Locked<'_>,
    order: &Order,
    authorized: impl FnOnce() -> bool,
) -> Result<()> {
    let a = locked.current.current(&locked.principal)?;
    let before = Ledger::read(locked)?;
    let mut next = before.clone();
    next.trim(now());
    if next.orders.len() >= MAX_ORDERS {
        return Err(HostError::Busy(
            "Für diese Zuweisung warten bereits zu viele Aufträge.".into(),
        ));
    }
    next.orders.push(order.clone());
    before.replace(locked, next, || {
        authorized() && order.current(a, now()) && unchanged(locked)
    })
}

/// Whether the limits leave room for an order now. Collecting and starting a
/// second review keep their own limits, as with the command.
fn affords(locked: &Locked<'_>, a: &Assignment, kind: &Kind, at: i64) -> Result<bool> {
    match kind {
        Kind::Assess {} => fits(locked, a, true, at),
        Kind::Recommend {} => fits(locked, a, false, at),
        Kind::Analyze {} => {
            let run = Charge::Run {
                tokens: 0,
                until: at.saturating_add(ANALYSIS_SECS),
            };
            roomy(locked, &run, at)
        }
        Kind::Collect { .. } | Kind::SecondReview { .. } => Ok(true),
    }
}

/// Marks the oldest possible order as running before anything begins. The
/// caller is the only worker, so an order that is still running has lost its
/// own and stays unknown.
fn take(locked: &Locked<'_>) -> Result<Option<Order>> {
    let at = now();
    let a = locked.current.current(&locked.principal)?;
    let before = Ledger::read(locked)?;
    if !before.waiting() {
        return Ok(None);
    }
    let mut next = before.clone();
    let mut taken = None;
    next.orders.sort_by_key(|row| row.asked_unix);
    for row in &mut next.orders {
        row.state = match row.state {
            Progress::Running => Progress::Unknown,
            Progress::Queued if at >= row.until_unix => Progress::NotStarted,
            Progress::Queued if !row.current(a, at) => Progress::Refused,
            Progress::Queued if taken.is_none() && affords(locked, a, &row.work.kind, at)? => {
                Progress::Running
            }
            state => state,
        };
        if row.state == Progress::Running {
            taken = Some(row.clone());
        }
    }
    if next != before {
        before.replace(locked, next, || {
            taken.as_ref().is_none_or(|row| row.current(a, now())) && unchanged(locked)
        })?;
    }
    Ok(taken)
}

fn waiting(remote: &File, principal: &Principal) -> bool {
    Ledger::load(remote, principal).is_ok_and(|ledger| ledger.waiting())
}

/// Stores what became of exactly this order.
fn finish(locked: &Locked<'_>, order: &Order, state: Progress) -> Result<()> {
    let before = Ledger::read(locked)?;
    let mut next = before.clone();
    let Some(row) = next
        .orders
        .iter_mut()
        .find(|row| row.id == order.id && row.state == Progress::Running)
    else {
        return Ok(());
    };
    row.state = state;
    before.replace(locked, next, || true)
}

impl From<Step> for Progress {
    fn from(step: Step) -> Self {
        match step {
            Step::Done => Self::Done,
            Step::NotStarted | Step::NotWanted => Self::NotStarted,
            Step::Reserved | Step::Unknown => Self::Unknown,
        }
    }
}

/// One pass over the assignments of one assistant and device, inside the
/// gateway. It holds no lock while a model answers and must not start inside
/// an entered runtime.
pub(crate) struct Working<'a> {
    pub(crate) target: Arc<Target>,
    pub(crate) home: &'a Path,
    /// Reads the current findings anew, because a step can outlast a page.
    pub(crate) page: &'a dyn Fn() -> Result<Snapshot>,
}

impl Working<'_> {
    /// Whether a live grant asks for such work or an order waits. It reads
    /// only local grants and orders, never a finding.
    pub(crate) fn wanted(
        directory: &File,
        reader: &AssignedReader<'_>,
        instance: &AssistantInstanceRef,
    ) -> Result<bool> {
        let at = now();
        for assignment in Principal::assigned(directory, reader.member)? {
            if !assignment.serves(instance) {
                continue;
            }
            let principal = assignment.rebind(reader.record, reader.member, reader.epoch)?;
            if assignment.principal == principal
                && (wants(&assignment, at).is_some() || waiting(directory, &principal))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// One order or one incident per assignment. A failure of one assignment
    /// does not stop the others.
    pub(crate) fn run(&self) -> Result<()> {
        let target = self.target.as_ref();
        // A paused assistant and one with an unreadable policy do nothing.
        let active =
            target.with_current_work_directory_at_live_epoch(|_, catalog, record, _| {
                let policy = personal_uia_policy::current(catalog, record);
                Ok(policy.runs(AssistantBackgroundMode::Observe))
            })?;
        if !active {
            return Ok(());
        }
        let at = now();
        let directory = open_private(target.remote_dir())?;
        let own = &target.record().instance;
        let mut done = Ok(());
        for a in Principal::assigned(&directory, target.member())? {
            if a.principal.assistant.key == *own
                && (wants(&a, at).is_some() || waiting(&directory, &a.principal))
            {
                done = done.and(self.advance(&a.principal.rule));
            }
        }
        done
    }

    fn advance(&self, rule: &str) -> Result<()> {
        let target = self.target.as_ref();
        let (order, open) = with_locked(target, rule, |locked| {
            target.require_new_work()?;
            let order = take(&locked)?;
            let open = order.is_none() && begin(&locked)?;
            Ok((order, open))
        })?;
        if let Some(order) = order {
            let state = self.carry_out(rule, &order);
            return self.settle(rule, |locked| finish(locked, &order, state));
        }
        if !open {
            return Ok(());
        }
        // Outside of every lock, reading can wait for another process.
        let snapshot = (self.page)()?;
        if snapshot.findings.is_empty() {
            return Ok(());
        }
        let mut finder = Finder {
            snapshot: &snapshot,
            frame: None,
            left: VERIFICATIONS,
        };
        let job = with_locked(target, rule, |mut locked| {
            target.require_new_work()?;
            let records = assessment::recorded(&locked)?;
            reserve(
                &mut locked,
                &snapshot,
                &records,
                &mut |locked, row, duty| finder.incident(locked, row, duty),
            )
        })?;
        match job {
            Some(job) => self.perform(rule, &job),
            None => Ok(()),
        }
    }

    /// Does marked work once. If its end cannot be stored, it stays reserved,
    /// which is unknown and never repeated.
    fn perform(&self, rule: &str, job: &Job) -> Result<()> {
        let (orient, charged) = if job.tasks.orient {
            self.orient(&job.rule, &job.occurrence)
        } else {
            (Step::NotWanted, false)
        };
        let recommend = if job.tasks.recommend {
            self.recommend(rule, &job.rule, &job.occurrence, charged)
        } else {
            Step::NotWanted
        };
        self.settle(rule, |locked| close(locked, job, orient, recommend))
    }

    /// Stores an end. A short change of the file is waited for.
    fn settle(&self, rule: &str, store: impl Fn(&Locked<'_>) -> Result<()>) -> Result<()> {
        let store = || with_locked(&self.target, rule, |locked| store(&locked));
        for _ in 1..STORE_ATTEMPTS {
            match store() {
                Err(HostError::Busy(_) | HostError::Revoked) => std::thread::sleep(STORE_PAUSE),
                result => return result,
            }
        }
        store()
    }

    /// Also whether the processor has certainly charged a run for it.
    fn orient(&self, rule: &str, occurrence: &DodOccurrence) -> (Step, bool) {
        let action = Action::Orient(occurrence.clone());
        match self.advise(rule, action, occurrence) {
            Some(Ok(Some(outcome))) => match outcome {
                Outcome::Assessed(_) => (Step::Done, true),
                Outcome::Local {
                    sent: Some(false), ..
                } => (Step::NotStarted, false),
                Outcome::Local { .. } => (Step::Unknown, true),
            },
            Some(_) => (Step::Unknown, false),
            None => (Step::NotStarted, false),
        }
    }

    /// Belongs to the run of the assessment. Without one it takes its own,
    /// under the leading rule of the assignment.
    fn recommend(
        &self,
        leading: &str,
        rule: &str,
        occurrence: &DodOccurrence,
        charged: bool,
    ) -> Step {
        if !charged && self.charge(leading).is_err() {
            return Step::NotStarted;
        }
        let action = Action::Recommend(occurrence.clone());
        match self.advise(rule, action, occurrence) {
            Some(Ok(_)) => Step::Done,
            Some(Err(_)) => Step::Unknown,
            None => Step::NotStarted,
        }
    }

    /// Exactly the command of the owner. Its confirmation was the order, so the
    /// preview is confirmed unseen and only if nothing changes in between.
    fn carry_out(&self, leading: &str, order: &Order) -> Progress {
        let (rule, occurrence) = (order.rule.as_str(), order.occurrence());
        match &order.work.kind {
            Kind::Assess {} => self.orient(rule, &occurrence).0.into(),
            Kind::Recommend {} => self.recommend(leading, rule, &occurrence, false).into(),
            Kind::Analyze {} => self.confirmed(rule, |review| Action::Analyze {
                occurrence: occurrence.clone(),
                review,
            }),
            Kind::Collect { evidence } => self.confirmed(rule, |review| Action::Evidence {
                action: DodEvidenceAction::Collect {
                    occurrence: occurrence.clone(),
                    selector: DodEvidenceSelector {
                        finding_record: *evidence == AssistantDefenseEvidence::FindingRecord,
                        defense_audit: *evidence == AssistantDefenseEvidence::DefenseAudit,
                        unit: None,
                        file: None,
                    },
                    since: None,
                    until: None,
                    retain_days: RETAIN_DAYS,
                    review,
                },
            }),
            Kind::SecondReview {
                reviewer,
                max_tokens,
                wall_secs,
            } => {
                let incident = match self.incident(leading, order) {
                    Ok(Some(incident)) => incident.to_string(),
                    Ok(None) => return Progress::Refused,
                    Err(_) => return Progress::NotStarted,
                };
                self.confirmed(rule, |review| Action::Review {
                    action: DodReviewerAction::Authorize {
                        incident: incident.clone(),
                        reviewer: reviewer.as_str().to_owned(),
                        fields: Vec::new(),
                        include_conclusion: false,
                        max_tokens: *max_tokens,
                        wall_secs: *wall_secs,
                        expires_at: None,
                        review,
                    },
                })
            }
        }
    }

    /// The stored incident of an ordered finding.
    fn incident(&self, leading: &str, order: &Order) -> Result<Option<ContentDigest>> {
        with_locked(&self.target, leading, |locked| {
            let Ok(digest) = order.work.record_digest.parse::<ContentDigest>() else {
                return Ok(None);
            };
            let position = FeedCursor {
                instance: order.work.sentinel.clone(),
                sequence: order.work.sequence,
            };
            Ok(assessment::recorded(&locked)?
                .iter()
                .find(|record| record.occurrence(&position, digest).is_some())
                .map(|record| record.id))
        })
    }

    /// Preview and confirmation of one command. Only an error of the second
    /// step can come after its effect.
    fn confirmed(&self, rule: &str, action: impl Fn(DodReview) -> Action) -> Progress {
        let args = |confirm| self.args(rule, action(DodReview { confirm }));
        let preview = args(None);
        let shown = self.session(&preview).and_then(|session| session.execute());
        let shown = match shown {
            Ok(shown) => shown,
            Err(HostError::Busy(_)) => return Progress::NotStarted,
            Err(_) => return Progress::Refused,
        };
        let Some(token) = shown["confirm"].as_str() else {
            return Progress::Refused;
        };
        let confirmed = args(Some(token.to_owned()));
        let Ok(session) = self.session(&confirmed) else {
            return Progress::NotStarted;
        };
        session
            .execute()
            .map_or(Progress::Unknown, |out| ended(&out))
    }

    fn session<'s>(&'s self, args: &'s DodAssistantArgs) -> Result<Session<'s>> {
        let home = self.home.to_owned();
        Session::gateway(args, home, Arc::clone(&self.target), self.page)
    }

    /// A run without a model call.
    fn charge(&self, rule: &str) -> Result<()> {
        with_locked(&self.target, rule, |locked| {
            let at = now();
            let run = Charge::Run {
                tokens: 0,
                until: at.saturating_add(RUN_SECS),
            };
            locked.charge(&run, at)
        })
    }

    fn args(&self, rule: &str, action: Action) -> DodAssistantArgs {
        DodAssistantArgs {
            owner_device: self.target.member().device.as_str().to_owned(),
            instance: self
                .target
                .record()
                .instance
                .instance_id
                .as_str()
                .to_owned(),
            rule: rule.to_owned(),
            action,
        }
    }

    /// None if it certainly did not begin. An error leaves that open.
    fn advise(
        &self,
        rule: &str,
        action: Action,
        occurrence: &DodOccurrence,
    ) -> Option<Result<Option<Outcome>>> {
        let args = self.args(rule, action);
        let session = self.session(&args).ok()?;
        let (state, frame, evidence) = session.acquire(occurrence).ok()?;
        Some(
            session
                .advise(&state, frame, &evidence)
                .map(|(_, outcome)| outcome),
        )
    }
}

/// Only a second review names a start that failed or that nobody can prove.
fn ended(out: &Value) -> Progress {
    match out["review"]["state"].as_str() {
        Some("not_started") => Progress::NotStarted,
        Some("unknown") => Progress::Unknown,
        _ => Progress::Done,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use harw_protocol::uia::AssistantDefenseProcessor;
    use tempfile::TempDir;

    use super::*;
    use crate::personal_uia_defense::{
        containment::tests::record,
        state::{self, fixture, unlimited},
    };

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const BOTH: [Duty; 2] = [Duty::Orient, Duty::Recommend];
    const ALL: Tasks = Tasks {
        orient: true,
        recommend: true,
    };

    fn locked(directory: &File) -> TestResult<Locked<'_>> {
        let principal = fixture::principal("assistant-a", "exec")?;
        let name = principal.slot()?;
        let current = state::read(directory, &name)?;
        let rule = principal.rule.clone();
        Ok(Locked::at(directory, principal, current, name, rule))
    }

    fn grant(directory: &File, duties: &[Duty]) -> TestResult {
        let locked = locked(directory)?;
        let next = locked
            .current
            .granted(&locked.principal, duties, unlimited(), now())?;
        Ok(locked.store(&next)?)
    }

    /// A stored assignment with a processor and exactly these duties.
    fn assigned(limits: bool, duties: &[Duty]) -> TestResult<(TempDir, File)> {
        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let directory = open_private(root.path())?;
        let mut terms = fixture::terms(&["exec"], &[])?;
        terms.processor = Some(AssistantDefenseProcessor {
            route: "provider".into(),
            model: "model".into(),
            destination: "https://models.example".into(),
            revision: NonZeroU64::MIN,
        });
        let principal = fixture::principal("assistant-a", "exec")?;
        fixture::put(&directory, &principal, limits.then_some(terms), unlimited())?;
        grant(&directory, duties)?;
        Ok((root, directory))
    }

    fn read(directory: &File) -> TestResult<Ledger> {
        Ok(Ledger::read(&locked(directory)?)?)
    }

    fn change(directory: &File, change: impl FnOnce(&mut Ledger)) -> TestResult {
        let locked = locked(directory)?;
        let before = Ledger::read(&locked)?;
        let mut next = before.clone();
        change(&mut next);
        Ok(before.replace(&locked, next, || true)?)
    }

    /// The first look at the grant, as if it had been long ago.
    fn opened(directory: &File) -> TestResult {
        assert!(!begin(&locked(directory)?)?);
        change(directory, |ledger| ledger.since_unix = 1)
    }

    /// The page which shows every finding that `record` holds.
    fn page(record: &IncidentRecord) -> Snapshot {
        let mut page = Snapshot::no_assignments();
        page.findings = record
            .occurrences
            .iter()
            .map(|occurrence| FindingRow {
                id: occurrence.finding_id.to_string(),
                rule: "exec".into(),
                severity: occurrence.severity.to_string(),
                observed_unix: occurrence.observed_unix,
                summary: String::new(),
                instance: Some(occurrence.position.instance.clone()),
                sequence: Some(occurrence.position.sequence),
                scope_obfuscated: false,
                basis: None,
                sensor: None,
                record_digest: Some(occurrence.record_digest.to_string()),
                containment: None,
                attribution: None,
                origin: None,
            })
            .collect();
        page
    }

    /// The incident after this many findings, one second apart.
    fn revised(findings: u64) -> TestResult<IncidentRecord> {
        let mut record = record()?;
        for later in 1..findings {
            let mut occurrence = record.occurrences[0].clone();
            occurrence.record_digest = ContentDigest::of(format!("record-{later}").as_bytes());
            occurrence.position.sequence += later;
            occurrence.observed_unix += i64::try_from(later)?;
            record.occurrences.push(occurrence);
        }
        record.facts.finding = findings;
        Ok(record)
    }

    fn pass(directory: &File, record: &IncidentRecord) -> TestResult<Option<Job>> {
        let mut locked = locked(directory)?;
        let records = [record.clone()];
        Ok(reserve(
            &mut locked,
            &page(record),
            &records,
            &mut |_, _, _| Ok(Some(record.clone())),
        )?)
    }

    fn closed(directory: &File, job: &Job, orient: Step, recommend: Step) -> TestResult {
        Ok(close(&locked(directory)?, job, orient, recommend)?)
    }

    #[test]
    fn the_first_look_at_a_grant_only_notes_its_start() -> TestResult {
        let (_root, directory) = assigned(true, &BOTH)?;
        let record = record()?;
        assert!(pass(&directory, &record)?.is_none());
        assert_eq!(read(&directory)?.revision, 0);

        assert!(!begin(&locked(&directory)?)?);
        let first = read(&directory)?;
        assert!(first.under.is_some() && first.since_unix > 50);
        assert!(begin(&locked(&directory)?)?);
        assert!(read(&directory)? == first);
        // The finding is older than the grant.
        assert!(pass(&directory, &record)?.is_none());
        assert!(read(&directory)?.entries.is_empty());

        // A later grant starts anew, but keeps every mark.
        change(&directory, |ledger| ledger.since_unix = 1)?;
        assert!(pass(&directory, &record)?.is_some());
        grant(&directory, &BOTH)?;
        assert!(pass(&directory, &revised(2)?)?.is_none());
        assert!(!begin(&locked(&directory)?)?);
        let renewed = read(&directory)?;
        assert!(renewed.under != first.under && renewed.since_unix > 50);
        assert_eq!(renewed.entries.len(), 1);
        Ok(())
    }

    #[test]
    fn one_revision_begins_once_and_an_interrupted_one_never_again() -> TestResult {
        let (_root, directory) = assigned(true, &BOTH)?;
        opened(&directory)?;
        let job = pass(&directory, &revised(1)?)?.ok_or("job")?;
        assert_eq!(job.tasks, ALL);
        assert_eq!((job.rule.as_str(), job.occurrence.sequence), ("exec", 7));

        // Nothing came back, as after a restart.
        change(&directory, |ledger| ledger.entries[0].started_unix = 1)?;
        assert!(pass(&directory, &revised(1)?)?.is_none());
        assert_eq!(read(&directory)?.entries[0].orient, Step::Reserved);

        // The new finding is the one to look at.
        let job = pass(&directory, &revised(2)?)?.ok_or("later")?;
        assert_eq!(job.occurrence.sequence, 8);
        closed(&directory, &job, Step::Done, Step::Unknown)?;
        change(&directory, |ledger| ledger.entries[0].started_unix = 1)?;
        assert!(pass(&directory, &revised(2)?)?.is_none());

        // An incident which took over this one keeps its mark.
        let mut joined = revised(2)?;
        joined.absorbed.push(joined.id);
        joined.id = ContentDigest::of(b"joined");
        change(&directory, |ledger| ledger.seen.clear())?;
        assert!(pass(&directory, &joined)?.is_none());
        Ok(())
    }

    #[test]
    fn without_a_duty_limits_or_room_nothing_is_marked() -> TestResult {
        let record = record()?;
        for (limits, duties) in [(true, &[Duty::Diagnose][..]), (false, &BOTH[..])] {
            let (_root, directory) = assigned(limits, duties)?;
            assert!(!begin(&locked(&directory)?)?);
            assert!(pass(&directory, &record)?.is_none());
            assert_eq!(read(&directory)?.revision, 0);
        }

        let (_root, directory) = assigned(true, &BOTH)?;
        opened(&directory)?;
        let before = read(&directory)?;
        let at = now();
        let run = Charge::Run {
            tokens: 1,
            until: at + 1,
        };
        locked(&directory)?.charge(&run, at)?;
        assert!(!begin(&locked(&directory)?)?);
        assert!(pass(&directory, &record)?.is_none());
        assert!(read(&directory)? == before);
        Ok(())
    }

    #[test]
    fn used_up_tokens_end_the_assessments_but_not_the_recommendations() -> TestResult {
        for (duties, left) in [(&BOTH[..], true), (&[Duty::Orient][..], false)] {
            let (_root, directory) = assigned(true, duties)?;
            opened(&directory)?;
            let before = read(&directory)?;
            // Long ago, so that only the tokens are missing.
            let at = now() - 10_000;
            let run = Charge::Run {
                tokens: 1,
                until: at + 1,
            };
            locked(&directory)?.charge(&run, at)?;
            assert_eq!(begin(&locked(&directory)?)?, left);

            let record = record()?;
            let mut looked = 0;
            let job = reserve(
                &mut locked(&directory)?,
                &page(&record),
                std::slice::from_ref(&record),
                &mut |_, _, duty| {
                    looked += 1;
                    assert_eq!(duty, Duty::Recommend);
                    Ok(Some(record.clone()))
                },
            )?;
            assert_eq!((job.is_some(), looked), (left, usize::from(left)));
            if let Some(job) = job {
                assert!(!job.tasks.orient && job.tasks.recommend);
                let entry = read(&directory)?.entries.remove(0);
                assert_eq!(
                    (entry.orient, entry.recommend),
                    (Step::NotWanted, Step::Reserved)
                );
            } else {
                assert!(read(&directory)? == before);
            }
        }
        Ok(())
    }

    #[test]
    fn a_missing_processor_leaves_only_the_recommendation() -> TestResult {
        let (_root, directory) = assigned(true, &BOTH)?;
        let mut a = {
            let locked = locked(&directory)?;
            locked.current.current(&locked.principal)?.clone()
        };
        assert_eq!(wants(&a, now()).ok_or("wants")?.0, ALL);
        a.terms.as_mut().ok_or("terms")?.processor = None;
        let (tasks, _) = wants(&a, now()).ok_or("wants")?;
        assert!(!tasks.orient && tasks.recommend);
        assert_eq!(tasks.duty(), Duty::Recommend);
        Ok(())
    }

    #[test]
    fn only_a_step_that_never_began_is_tried_again_and_not_for_ever() -> TestResult {
        let (_root, directory) = assigned(true, &BOTH)?;
        opened(&directory)?;
        let record = record()?;
        for tried in 1..=MAX_TRIES {
            let job = pass(&directory, &record)?.ok_or("job")?;
            assert_eq!(job.tasks.orient, tried == 1);
            assert_eq!(read(&directory)?.entries[0].tries, tried);
            // The fate of the assessment is unknown, so it stays as it is.
            closed(&directory, &job, Step::Unknown, Step::NotStarted)?;
            assert!(pass(&directory, &record)?.is_none(), "before the cadence");
            change(&directory, |ledger| ledger.entries[0].started_unix = 1)?;
        }
        assert!(pass(&directory, &record)?.is_none());
        let entry = read(&directory)?.entries.remove(0);
        assert_eq!(
            (entry.orient, entry.recommend),
            (Step::Unknown, Step::NotStarted)
        );
        Ok(())
    }

    #[test]
    fn a_damaged_file_starts_nothing_and_a_foreign_one_counts_as_none() -> TestResult {
        let (root, directory) = assigned(true, &BOTH)?;
        opened(&directory)?;
        let record = record()?;
        assert!(pass(&directory, &record)?.is_some());
        let before = read(&directory)?;
        change(&directory, |ledger| {
            ledger.owner = ContentDigest::of(b"other");
        })?;
        let foreign = read(&directory)?;
        assert!(foreign.entries.is_empty() && foreign.under.is_none());
        assert_eq!(foreign.owner, before.owner);

        let path = root.path().join(file_name(&locked(&directory)?.principal)?);
        for text in ["", "{}", "{\"version\":1}"] {
            std::fs::write(&path, text)?;
            assert!(begin(&locked(&directory)?).is_err());
            assert!(pass(&directory, &record).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_dropped_mark_takes_its_findings_with_it() -> TestResult {
        let (_root, directory) = assigned(true, &BOTH)?;
        opened(&directory)?;
        let old = record()?;
        assert!(pass(&directory, &old)?.is_some());
        let row = page(&old).findings.remove(0);
        change(&directory, |ledger| {
            for index in 0..MAX_ENTRIES {
                let mut other = old.clone();
                other.id = ContentDigest::of(format!("incident-{index}").as_bytes());
                other.occurrences[0].observed_unix = 100;
                ledger.mark(&other, &row, ALL, 1);
            }
            ledger.seen.clear();
        })?;
        let ledger = read(&directory)?;
        assert_eq!(ledger.entries.len(), MAX_ENTRIES);
        assert!(!ledger.settled(&old) && ledger.floor_unix == 51);
        assert!(pass(&directory, &old)?.is_none());
        Ok(())
    }

    fn asked(kind: Kind) -> AssistantDefenseWork {
        AssistantDefenseWork {
            id: "ab".repeat(32),
            expected: NonZeroU64::MIN,
            finding_id: "919e0f2a-e61c-4330-b937-2ff06d707dce".into(),
            sentinel: "0b4dac99-8300-42da-bb65-c44740a638d4".into(),
            sequence: 7,
            record_digest: ContentDigest::of(b"record").to_string(),
            kind,
        }
    }

    /// Orders this work like a confirmed request. False is a refusal.
    fn ordered(
        directory: &File,
        work: &AssistantDefenseWork,
        review: ContentDigest,
    ) -> TestResult<bool> {
        let locked = locked(directory)?;
        let Some(order) = order(&locked, &page(&record()?), work, review, now())? else {
            return Ok(false);
        };
        store(&locked, &order, || true)?;
        Ok(true)
    }

    fn state(
        directory: &File,
        work: &AssistantDefenseWork,
        review: Option<ContentDigest>,
    ) -> TestResult<Option<Progress>> {
        Ok(known(&locked(directory)?, work, review, now())?)
    }

    #[test]
    fn an_order_needs_exactly_its_duty_and_a_covered_finding() -> TestResult {
        let second = || -> TestResult<Kind> {
            Ok(Kind::SecondReview {
                reviewer: harw_protocol::uia::AssistantInstanceId::parse("assistant-b")?,
                max_tokens: 2048,
                wall_secs: 10,
            })
        };
        let collect = Kind::Collect {
            evidence: AssistantDefenseEvidence::FindingRecord,
        };
        let id = ContentDigest::of(b"review");
        for (kind, duties) in [
            (Kind::Assess {}, vec![Duty::Orient]),
            (Kind::Recommend {}, vec![Duty::Recommend]),
            (Kind::Analyze {}, vec![Duty::Analyze]),
            (collect, vec![Duty::Custody]),
            (second()?, vec![Duty::Orient, Duty::Recommend]),
        ] {
            let work = asked(kind);
            for duty in [
                Duty::Orient,
                Duty::Recommend,
                Duty::Analyze,
                Duty::Custody,
                Duty::Correlate,
                Duty::Recover,
            ] {
                let (_root, directory) = assigned(true, &[duty])?;
                assert_eq!(ordered(&directory, &work, id)?, duties.contains(&duty));
            }
        }
        let (_root, directory) = assigned(true, &[Duty::Orient])?;
        let mut other = asked(Kind::Assess {});
        other.sequence = 8;
        assert!(!ordered(&directory, &other, id)?);
        other.sequence = 7;
        other.record_digest = ContentDigest::of(b"other").to_string();
        assert!(!ordered(&directory, &other, id)?);
        assert!(read(&directory)?.orders.is_empty());
        Ok(())
    }

    #[test]
    fn an_order_begins_once_and_a_lost_one_stays_unknown() -> TestResult {
        let (_root, directory) = assigned(true, &[Duty::Orient])?;
        let id = ContentDigest::of(b"review");
        let work = asked(Kind::Assess {});
        assert_eq!(state(&directory, &work, Some(id))?, None);
        assert!(ordered(&directory, &work, id)?);
        assert_eq!(state(&directory, &work, None)?, Some(Progress::Queued));
        let mut later = work.clone();
        later.expected = fixture::revision(9)?;
        assert_eq!(state(&directory, &later, None)?, Some(Progress::Queued));
        assert_eq!(state(&directory, &asked(Kind::Recommend {}), None)?, None);

        let taken = take(&locked(&directory)?)?.ok_or("order")?;
        assert_eq!(state(&directory, &work, None)?, Some(Progress::Running));
        finish(&locked(&directory)?, &taken, Progress::Done)?;
        // The same request learns the end, a new question may begin anew.
        assert_eq!(state(&directory, &work, Some(id))?, Some(Progress::Done));
        assert_eq!(state(&directory, &work, None)?, None);
        assert!(take(&locked(&directory)?)?.is_none());

        let next = ContentDigest::of(b"next");
        assert!(ordered(&directory, &work, next)?);
        assert!(take(&locked(&directory)?)?.is_some());
        assert!(take(&locked(&directory)?)?.is_none());
        assert_eq!(
            state(&directory, &work, Some(next))?,
            Some(Progress::Unknown)
        );
        Ok(())
    }

    #[test]
    fn an_order_waits_for_the_limits_and_ends_with_its_grant() -> TestResult {
        let (_root, directory) = assigned(true, &[Duty::Orient])?;
        let id = ContentDigest::of(b"review");
        let work = asked(Kind::Assess {});
        assert!(ordered(&directory, &work, id)?);
        let at = now();
        let run = Charge::Run {
            tokens: 1,
            until: at + 1,
        };
        locked(&directory)?.charge(&run, at)?;
        assert!(take(&locked(&directory)?)?.is_none());
        assert_eq!(state(&directory, &work, None)?, Some(Progress::Queued));

        grant(&directory, &[Duty::Orient])?;
        assert!(take(&locked(&directory)?)?.is_none());
        assert_eq!(state(&directory, &work, Some(id))?, Some(Progress::Refused));

        let late = ContentDigest::of(b"late");
        assert!(ordered(&directory, &work, late)?);
        change(&directory, |ledger| {
            for row in &mut ledger.orders {
                (row.asked_unix, row.until_unix) = (1, 2);
            }
        })?;
        assert_eq!(
            state(&directory, &work, Some(late))?,
            Some(Progress::NotStarted)
        );
        assert!(take(&locked(&directory)?)?.is_none());
        assert_eq!(read(&directory)?.orders.len(), 2);
        // Only ended orders make room.
        for index in 0..MAX_ORDERS {
            let id = ContentDigest::of(format!("order-{index}").as_bytes());
            assert!(ordered(&directory, &work, id)?);
        }
        assert!(!ordered(&directory, &work, ContentDigest::of(b"full"))?);
        Ok(())
    }

    #[test]
    fn only_a_second_review_can_end_without_a_known_start() {
        let out = |state: &str| serde_json::json!({"review": {"state": state}});
        assert_eq!(ended(&out("not_started")), Progress::NotStarted);
        assert_eq!(ended(&out("unknown")), Progress::Unknown);
        assert_eq!(ended(&out("started")), Progress::Done);
        assert_eq!(ended(&serde_json::json!({})), Progress::Done);
    }
}
