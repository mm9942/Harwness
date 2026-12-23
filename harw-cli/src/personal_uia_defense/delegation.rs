//! What a granted `correlate` or `diagnose` duty does by itself. The first
//! links an incident to what the owner's own device did on this gateway. The
//! second reads the sources which the owner allowed beforehand, at most once
//! per revision of an incident. Both are off by default, separate, and end
//! with their grant.
//!
//! Links and results live in their own private file, so they change neither
//! the assignment nor the incident record. Nothing here is a chat, a command
//! or its output, and nothing here answers, enforces or widens a right. What
//! goes beyond the permission becomes a proposal to the owner.

use std::{
    cell::Cell, cmp::Reverse, collections::BTreeMap, fs::File, num::NonZeroU64, time::Duration,
};

use harw_ops::dod_assignment::{CurrentDodReadGrant, DodFinding, DodReadDuty, valid_rule};
use harw_protocol::{
    dod::{
        self, ApplicationActivity as Activity, ApplicationEvent as Event, ApplicationWindow,
        FeedCursor, FindingRow, Snapshot, incident::IncidentRecord,
    },
    uia::{AssistantBackgroundMode, AssistantInstanceRef},
};
use harw_runtime::dod_watch::DodSystemSource;
use harw_session_host::HostError;
use harw_types::{ContentDigest, ImpactSeverity};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::{
    AssignedReader, Assignment, Charge, DodCheckAction, DodOccurrence, DodReview, Duty, Evidence,
    Frame, Grant, Locked, Result, Session, WINDOW_SECS, assessment, confirms, denied, digest,
    exact_incident, expiry, horizon, now, show_end,
    state::{self, Principal, files},
    with_locked,
};
use crate::{
    personal_uia_grant::Target, personal_uia_policy, personal_uia_provision::open_private,
    personal_uia_workbench::Refused,
};

const VERSION: u8 = 1;
const MAX_CHECKS: usize = 16;
const MAX_LINKS: usize = 32;
const MAX_PROPOSALS: usize = 16;
const MAX_DONE: usize = 64;
/// As many as one page of findings can show.
const MAX_SEEN: usize = 64;
/// One stored result. A larger one is only named.
const MAX_RESULT_BYTES: usize = 3 * 1024;
/// Results give way before the file reaches the limit of its directory.
const MAX_LEDGER_BYTES: usize = 60 * 1024;

const MAX_SOURCES: u8 = 4;
const MAX_QUERIES: u32 = 12;
const MIN_SECS: u16 = 20;
const MAX_SECS: u16 = 90;
const MAX_BUDGET: u16 = 24;
/// For the start and the end of a check, beyond its own time.
const MARGIN_SECS: i64 = 15;
const DAY_SECS: i64 = 24 * 60 * 60;

/// Findings read from the export for each of the two duties in one call.
pub(super) const VERIFICATIONS: usize = 4;
/// Bounds how long a finished check waits for a short change of the file.
pub(super) const STORE_ATTEMPTS: u32 = 5;
pub(super) const STORE_PAUSE: Duration = Duration::from_millis(100);

/// What the assistant found out about the next step. It takes none itself.
const RECORDING: &str = "owner_may_approve_one_recording";

/// The sources of one exact permission in the workbench. Every change of that
/// permission has a new revision, so these numbers never name another source.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckTarget {
    pub permission: NonZeroU64,
    /// Positions in that permission, starting with 1.
    pub sources: Vec<u8>,
}

impl CheckTarget {
    fn valid(&self) -> bool {
        !self.sources.is_empty()
            && self
                .sources
                .iter()
                .all(|row| (1..=MAX_SOURCES).contains(row))
            && distinct(&self.sources)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CheckOperation {
    Session,
    Status,
    Progress,
}

/// What the owner allowed beforehand. It only narrows the permission in the
/// workbench, which is still asked before every single read.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DiagnosticDelegation {
    pub target: CheckTarget,
    pub operations: Vec<CheckOperation>,
    /// Single reads of one check.
    pub max_queries: u32,
    pub max_secs: u16,
    /// Checks within 24 hours.
    pub budget: u16,
    /// The recording itself still needs its own unused approval.
    pub capture: bool,
    /// Leave a proposal when a check would go beyond this.
    pub escalate: bool,
    /// Only findings observed from here on.
    pub since_unix: i64,
    pub expires_unix: i64,
    /// Assignment and grant revision it was given under.
    pub assignment: NonZeroU64,
    pub under: NonZeroU64,
}

fn distinct<T: PartialEq>(rows: &[T]) -> bool {
    rows.iter()
        .enumerate()
        .all(|(index, row)| !rows[..index].contains(row))
}

impl DiagnosticDelegation {
    fn valid(&self) -> bool {
        self.target.valid()
            && !self.operations.is_empty()
            && distinct(&self.operations)
            && (1..=MAX_QUERIES).contains(&self.max_queries)
            && (MIN_SECS..=MAX_SECS).contains(&self.max_secs)
            && (1..=MAX_BUDGET).contains(&self.budget)
            && self.since_unix > 0
            && self.expires_unix > self.since_unix
            && self.under > self.assignment
    }

    pub fn reads(&self, operation: CheckOperation) -> bool {
        self.operations.contains(&operation)
    }

    fn limits(&self) -> CheckLimits {
        CheckLimits {
            permission: self.target.permission,
            sources: self
                .target
                .sources
                .iter()
                .filter_map(|row| usize::from(*row).checked_sub(1))
                .collect(),
            session: self.reads(CheckOperation::Session),
            status: self.reads(CheckOperation::Status),
            progress: self.reads(CheckOperation::Progress),
            max_queries: self.max_queries,
            max_secs: self.max_secs,
            capture: self.capture,
        }
    }

    fn view(&self) -> Value {
        let mut view = json!(self);
        show_end(&mut view, "expires_unix", self.expires_unix);
        view
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckState {
    /// Started. It stays like this after a crash and is never repeated.
    Reserved,
    Complete,
    /// At least one source or the recording failed.
    Partial,
    NotAllowed,
    Budget,
    Busy,
    Unknown,
    /// The permission ended while it ran. There is no result.
    Withdrawn,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckEntry {
    id: ContentDigest,
    incident: ContentDigest,
    /// Finding revision of the incident at the start.
    finding: u64,
    /// What it read. The result numbers these sources in this order.
    target: CheckTarget,
    started_unix: i64,
    /// Without an end by then the outcome is unknown.
    until_unix: i64,
    state: CheckState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    /// There was a result, but no room for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    omitted: bool,
}

impl CheckEntry {
    fn valid(&self) -> bool {
        self.finding > 0
            && self.target.valid()
            && self.started_unix > 0
            && self.until_unix > self.started_unix
            && self.observed_unix.is_none_or(|at| at > 0)
            && self.result.as_ref().is_none_or(|result| {
                matches!(self.state, CheckState::Complete | CheckState::Partial)
                    && !self.omitted
                    && small(result)
            })
    }

    fn shown(&self, at: i64) -> dod::AssignedCheckState {
        use dod::AssignedCheckState as Shown;
        match self.state {
            CheckState::Reserved if at < self.until_unix => Shown::Running,
            CheckState::Reserved | CheckState::Unknown => Shown::OutcomeUnknown,
            CheckState::Complete => Shown::Complete,
            CheckState::Partial => Shown::Partial,
            CheckState::NotAllowed => Shown::NotAllowed,
            CheckState::Budget => Shown::BudgetUsed,
            CheckState::Busy => Shown::PermissionBusy,
            CheckState::Withdrawn => Shown::Withdrawn,
        }
    }

    fn view(&self, at: i64) -> Value {
        json!({
            "id":self.id, "incident":self.incident, "finding_revision":self.finding,
            "permission_revision":self.target.permission,
            "permission_sources":self.target.sources,
            "started_unix":self.started_unix, "state":self.shown(at),
            "observed_unix":self.observed_unix, "result":self.result,
            "result_not_kept":self.omitted, "automatic_retry":false,
        })
    }
}

fn small(result: &Value) -> bool {
    serde_json::to_vec(result).is_ok_and(|bytes| bytes.len() <= MAX_RESULT_BYTES)
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Certainty {
    /// The observation names exactly this finding.
    Exact,
    /// The same terminal or chat as an exact one. The cause stays open.
    Uncertain,
}

/// The aliases hold only for one start of the gateway. They are needed to
/// follow a terminal later. Only their short form is shown, which the list of
/// activities uses as well.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkEntry {
    incident: ContentDigest,
    /// The finding it belongs to, or that of the observation it follows.
    record: ContentDigest,
    host_epoch: u64,
    sequence: u64,
    observed_unix: i64,
    event: Event,
    activity: Activity,
    certainty: Certainty,
    /// Earlier observations were lost.
    incomplete: bool,
    /// Assignment revision whose rules and sensors covered the finding.
    assignment: NonZeroU64,
}

impl LinkEntry {
    fn position(&self) -> (u64, u64) {
        (self.host_epoch, self.sequence)
    }

    fn valid(&self) -> bool {
        self.host_epoch > 0
            && self.sequence > 0
            && self.observed_unix > 0
            && match (self.certainty, self.activity) {
                (_, Activity::Terminal { .. })
                | (Certainty::Exact, Activity::Work { .. })
                | (Certainty::Uncertain, Activity::Session { .. }) => true,
                (_, Activity::Peer | Activity::Session { .. } | Activity::Work { .. }) => false,
            }
    }

    fn view(&self) -> Value {
        let kind = match self.activity {
            Activity::Peer => "device",
            Activity::Session { .. } => "session",
            Activity::Terminal { .. } => "terminal",
            Activity::Work { .. } => "work",
        };
        let mut view = json!({
            "incident":self.incident, "kind":kind, "event":self.event,
            "observed_unix":self.observed_unix, "certainty":self.certainty,
            "incomplete":self.incomplete,
        });
        if self.certainty == Certainty::Uncertain {
            view["cause"] = json!("unconfirmed");
        }
        if let Some((_, alias)) = self.alias() {
            view["reference"] = json!(short(alias));
        }
        view
    }

    /// The chat, terminal or work itself. A device is no such place.
    fn alias(&self) -> Option<(dod::AssignedLinkKind, ContentDigest)> {
        use dod::AssignedLinkKind as Kind;
        match self.activity {
            Activity::Peer => None,
            Activity::Session { session } => Some((Kind::Session, session)),
            Activity::Terminal { terminal, .. } => Some((Kind::Terminal, terminal)),
            Activity::Work { work, .. } => Some((Kind::Work, work)),
        }
    }

    /// `live` is the running start of the gateway. The alias of an earlier one
    /// cannot be resolved any more.
    fn assigned(&self, live: NonZeroU64) -> Option<dod::AssignedLink> {
        let (kind, alias) = self.alias()?;
        Some(dod::AssignedLink {
            kind,
            reference: short(alias),
            event: self.event,
            observed_unix: self.observed_unix,
            certain: self.certainty == Certainty::Exact,
            incomplete: self.incomplete,
            current: self.host_epoch == live.get(),
        })
    }
}

fn short(alias: ContentDigest) -> String {
    alias
        .to_string()
        .chars()
        .take(dod::WORK_REFERENCE_CHARS)
        .collect()
}

/// Why a check would go beyond the permission.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Beyond {
    PermissionChanged,
    BudgetUsed,
    RunsUsed,
    RecordingNeeded,
}

/// For the owner to decide. It starts and grants nothing.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposalEntry {
    incident: ContentDigest,
    finding: u64,
    reason: Beyond,
    created_unix: i64,
}

impl ProposalEntry {
    fn view(&self) -> Value {
        let next_step = match self.reason {
            Beyond::PermissionChanged => "harw uia notebook diagnose requester show",
            Beyond::BudgetUsed => "harw dod assistant checks allow",
            Beyond::RunsUsed => "harw dod assistant assign",
            Beyond::RecordingNeeded => "harw uia notebook diagnose requester approve-capture",
        };
        json!({
            "incident":self.incident, "finding_revision":self.finding, "reason":self.reason,
            "created_unix":self.created_unix, "next_step":next_step, "authority_changed":false,
        })
    }
}

/// The highest checked revision of one incident. It outlives the entry of the
/// check, so that no eviction can start the same check again.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Done {
    incident: ContentDigest,
    finding: u64,
    /// Observation time of its newest finding.
    newest_unix: i64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    version: u8,
    revision: u64,
    owner: ContentDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delegation: Option<DiagnosticDelegation>,
    checks: Vec<CheckEntry>,
    links: Vec<LinkEntry>,
    proposals: Vec<ProposalEntry>,
    done: Vec<Done>,
    /// Findings of the page which a check already covered. An incident keeps
    /// only some of its findings, and entering an old one again is not new.
    seen: Vec<ContentDigest>,
    /// Start times of the last 24 hours.
    starts: Vec<i64>,
    /// Earlier findings are never checked, because their mark is gone.
    floor_unix: i64,
    /// The confirmation of an owner device behind the present permission or
    /// its withdrawal. It answers a lost reply until the next change of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied: Option<ContentDigest>,
}

fn damaged() -> HostError {
    HostError::Storage(
        "Der Speicher der Prüfungen dieser Zuweisung ist nicht sicher lesbar. Es beginnt keine Prüfung."
            .into(),
    )
}

/// The assistant, device and enrollment behind the entries.
fn owner(locked: &Locked<'_>) -> Result<ContentDigest> {
    let principal = &locked.principal;
    digest(&(
        "harw.dod.checks.v1",
        &principal.assistant.key,
        &principal.device,
        principal.membership,
    ))
}

fn file_name(locked: &Locked<'_>) -> Result<String> {
    Ok(format!("dod-checks-{}.json", locked.principal.id()?))
}

impl Ledger {
    fn empty(owner: ContentDigest) -> Self {
        Self {
            version: VERSION,
            revision: 0,
            owner,
            delegation: None,
            checks: Vec::new(),
            links: Vec::new(),
            proposals: Vec::new(),
            done: Vec::new(),
            seen: Vec::new(),
            starts: Vec::new(),
            floor_unix: 0,
            applied: None,
        }
    }

    fn valid(&self) -> bool {
        let unique = |same: &dyn Fn(usize, usize) -> bool, len: usize| {
            (0..len).all(|index| !(0..index).any(|other| same(index, other)))
        };
        let (checks, links) = (&self.checks, &self.links);
        let (proposals, done) = (&self.proposals, &self.done);
        self.version == VERSION
            && self.revision > 0
            && self.floor_unix >= 0
            && self
                .delegation
                .as_ref()
                .is_none_or(DiagnosticDelegation::valid)
            && checks.len() <= MAX_CHECKS
            && checks.iter().all(CheckEntry::valid)
            && unique(&|a, b| checks[a].id == checks[b].id, checks.len())
            && links.len() <= MAX_LINKS
            && links.iter().all(LinkEntry::valid)
            && unique(
                &|a, b| {
                    links[a].position() == links[b].position() && links[a].record == links[b].record
                },
                links.len(),
            )
            && proposals.len() <= MAX_PROPOSALS
            && proposals
                .iter()
                .all(|row| row.finding > 0 && row.created_unix > 0)
            && unique(
                &|a, b| {
                    proposals[a].incident == proposals[b].incident
                        && proposals[a].finding == proposals[b].finding
                        && proposals[a].reason == proposals[b].reason
                },
                proposals.len(),
            )
            && done.len() <= MAX_DONE
            && done.iter().all(|row| row.finding > 0)
            && unique(&|a, b| done[a].incident == done[b].incident, done.len())
            && self.seen.len() <= MAX_SEEN
            && distinct(&self.seen)
            && self.starts.len() <= usize::from(MAX_BUDGET)
            && self.starts.iter().all(|at| *at > 0)
    }

    /// The entries of this assistant and device. Those of another one count
    /// as none, and only a new entry replaces them.
    fn read(locked: &Locked<'_>) -> Result<Self> {
        let own = owner(locked)?;
        let Some(stored) = files::load::<Self>(locked.remote, &file_name(locked)?)? else {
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

    /// The oldest results give way until the file fits.
    fn fit(&mut self) -> Result<()> {
        while serde_json::to_vec(self).map_err(|_| damaged())?.len() > MAX_LEDGER_BYTES {
            let entry = self
                .checks
                .iter_mut()
                .filter(|entry| entry.result.is_some())
                .min_by_key(|entry| entry.started_unix)
                .ok_or_else(damaged)?;
            entry.result = None;
            entry.omitted = true;
        }
        Ok(())
    }

    /// Checks which count now. A start in the future is a changed clock and
    /// still counts.
    fn started(&self, at: i64) -> usize {
        self.starts
            .iter()
            .filter(|start| **start > at.saturating_sub(DAY_SECS))
            .count()
    }

    /// Whether this revision of the incident already had its check, whatever
    /// became of it.
    fn settled(&self, record: &IncidentRecord) -> bool {
        self.done
            .iter()
            .any(|row| row.incident == record.id && row.finding >= record.facts.finding)
    }

    /// Whether this finding is an old one which its full incident had dropped.
    /// Entering it again moved the revision, but there is nothing new.
    fn reentered(&self, record: &IncidentRecord, row: &FindingRow) -> bool {
        record.omitted_occurrences > 0
            && self
                .newest(record)
                .is_some_and(|newest| row.observed_unix <= newest)
    }

    /// Time of the newest finding that a check of this incident, or of one
    /// it took over, stands for.
    fn newest(&self, record: &IncidentRecord) -> Option<i64> {
        self.done
            .iter()
            .filter(|row| row.incident == record.id || record.absorbed.contains(&row.incident))
            .map(|row| row.newest_unix)
            .max()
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

    fn proposed(&self, record: &IncidentRecord, reason: Beyond) -> bool {
        self.proposals.iter().any(|row| {
            row.incident == record.id && row.finding == record.facts.finding && row.reason == reason
        })
    }

    /// At most one proposal for the same reason and revision.
    fn propose(&mut self, incident: ContentDigest, finding: u64, reason: Beyond, at: i64) {
        if self
            .proposals
            .iter()
            .any(|row| row.incident == incident && row.finding == finding && row.reason == reason)
        {
            return;
        }
        if self.proposals.len() >= MAX_PROPOSALS {
            self.proposals.remove(0);
        }
        self.proposals.push(ProposalEntry {
            incident,
            finding,
            reason,
            created_unix: at,
        });
    }

    /// Marks one revision for good. The oldest mark gives way only together
    /// with every finding that it could still stand for.
    fn mark(&mut self, record: &IncidentRecord, newest_unix: i64) {
        self.done.retain(|row| row.incident != record.id);
        while self.done.len() >= MAX_DONE {
            let Some((index, newest)) = self
                .done
                .iter()
                .enumerate()
                .map(|(index, row)| (index, row.newest_unix))
                .min_by_key(|(_, newest)| *newest)
            else {
                break;
            };
            self.done.remove(index);
            self.floor_unix = self.floor_unix.max(newest.saturating_add(1));
        }
        self.done.push(Done {
            incident: record.id,
            finding: record.facts.finding,
            newest_unix,
        });
    }

    /// Room for one more check. A running one is never dropped. One without
    /// an end in time has an unknown outcome and is kept as such.
    fn make_room(&mut self, at: i64) -> bool {
        for entry in &mut self.checks {
            if entry.state == CheckState::Reserved && entry.until_unix <= at {
                entry.state = CheckState::Unknown;
            }
        }
        while self.checks.len() >= MAX_CHECKS {
            let Some(index) = self
                .checks
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.state != CheckState::Reserved)
                .min_by_key(|(_, entry)| entry.started_unix)
                .map(|(index, _)| index)
            else {
                return false;
            };
            self.checks.remove(index);
        }
        self.starts
            .retain(|start| *start > at.saturating_sub(DAY_SECS));
        self.starts.len() < usize::from(MAX_BUDGET)
    }

    /// Whether a full list has already dropped this place or an older one.
    fn outlived(&self, position: (u64, u64)) -> bool {
        self.links.len() >= MAX_LINKS
            && self
                .links
                .first()
                .is_some_and(|first| position <= first.position())
    }

    fn linked(&self, position: (u64, u64), record: ContentDigest) -> bool {
        self.links.iter().any(|row| {
            row.position() == position && row.record == record && row.certainty == Certainty::Exact
        })
    }

    /// Adds an observation once. An exact one takes the place of a guess.
    fn link(&mut self, entry: LinkEntry) {
        let position = entry.position();
        match entry.certainty {
            Certainty::Exact if self.linked(position, entry.record) => return,
            Certainty::Exact => self
                .links
                .retain(|row| row.position() != position || row.certainty == Certainty::Exact),
            Certainty::Uncertain if self.links.iter().any(|row| row.position() == position) => {
                return;
            }
            Certainty::Uncertain => {}
        }
        if self.outlived(position) {
            return;
        }
        self.links.push(entry);
        self.links.sort_by_key(LinkEntry::position);
        if self.links.len() > MAX_LINKS {
            self.links.remove(0);
        }
    }
}

/// The file, held for one change of exactly the entries which were read.
struct Held {
    name: String,
    before: u64,
    _lock: File,
}

impl Held {
    fn take(locked: &Locked<'_>, read: &Ledger) -> Result<Self> {
        let name = file_name(locked)?;
        let lock = files::exclusive(locked.remote, &name)?;
        if Ledger::read(locked)? != *read {
            return Err(HostError::Busy("Prüfungen haben sich geändert.".into()));
        }
        Ok(Self {
            name,
            before: read.revision,
            _lock: lock,
        })
    }

    /// Asks `authorized` directly before the file is replaced.
    fn save(
        self,
        locked: &Locked<'_>,
        mut next: Ledger,
        authorized: impl FnOnce() -> bool,
    ) -> Result<()> {
        next.revision = self.before.checked_add(1).ok_or_else(damaged)?;
        next.fit()?;
        if !next.valid() {
            return Err(damaged());
        }
        let allowed = Cell::new(true);
        let saved = files::save_checked(locked.remote, &self.name, &next, || {
            allowed.set(authorized());
            allowed.get()
        });
        if allowed.get() {
            saved
        } else {
            Err(HostError::Revoked)
        }
    }
}

/// The live grant, only while it includes this duty.
pub(super) fn duty_grant(a: &Assignment, duty: Duty, at: i64) -> Option<&Grant> {
    let grant = a.grant.as_ref()?;
    (a.terms.is_some() && a.live(at) && at < grant.expires_unix && grant.has(duty)).then_some(grant)
}

/// The permission, only under the exact assignment and grant it was given
/// for. Every later change of one of them ends it.
fn effective<'l>(ledger: &'l Ledger, a: &Assignment, at: i64) -> Option<&'l DiagnosticDelegation> {
    let grant = duty_grant(a, Duty::Diagnose, at)?;
    ledger.delegation.as_ref().filter(|row| {
        row.assignment == a.revision && row.under == grant.revision && at < row.expires_unix
    })
}

/// Another process can change the assignment while its catalog is held here.
pub(super) fn unchanged(locked: &Locked<'_>) -> bool {
    locked
        .principal
        .slot()
        .and_then(|name| state::read(locked.remote, &name))
        .is_ok_and(|stored| stored == locked.current)
}

/// Cheap first look at a row of the page. It can only exclude one here, the
/// verified record decides later and must name the same sensor.
pub(super) fn covers(a: &Assignment, row: &FindingRow) -> bool {
    valid_rule(&row.rule)
        && a.covers(&DodFinding {
            rule: &row.rule,
            sensor: row.sensor.as_deref(),
        })
}

pub(super) fn row_digest(row: &FindingRow) -> Option<ContentDigest> {
    row.record_digest.as_ref()?.parse().ok()
}

/// The live grant to learn. Unlike the other duties it needs no stored terms.
pub(super) fn learning(a: &Assignment, at: i64) -> Option<&Grant> {
    a.grant
        .as_ref()
        .filter(|grant| a.live(at) && at < grant.expires_unix && grant.has(Duty::Learn))
}

/// The verified form of one finding for exactly this duty. None skips a row
/// which is not confirmed, not covered or not permitted.
pub(super) fn verified(
    locked: &Locked<'_>,
    frame: &Frame,
    row: &FindingRow,
    duty: Duty,
) -> Result<Option<Evidence>> {
    let a = locked.current.current(&locked.principal)?;
    let (live, read) = match duty {
        Duty::Learn => (learning(a, now()), DodReadDuty::Orient),
        _ => (duty_grant(a, duty, now()), DodReadDuty::Monitor),
    };
    let Some(grant) = live.filter(|_| covers(a, row)) else {
        return Ok(None);
    };
    let (Some(sentinel), Some(sequence), Some(record_digest)) =
        (&row.instance, row.sequence, &row.record_digest)
    else {
        return Ok(None);
    };
    let occurrence = DodOccurrence {
        finding_id: row.id.clone(),
        sentinel: sentinel.clone(),
        sequence,
        record_digest: record_digest.clone(),
    };
    let Ok(incident) = exact_incident(&occurrence) else {
        return Ok(None);
    };
    let expires_at =
        OffsetDateTime::from_unix_timestamp(grant.expires_unix).map_err(|_| HostError::Revoked)?;
    let observation = a.policy_for(read, &row.rule)?.read_incident(
        incident,
        frame.source.verified_export(),
        OffsetDateTime::now_utc,
        |scope| {
            frame.revalidate(&a.source).ok()?;
            Some(CurrentDodReadGrant {
                scope: scope.clone(),
                export_identity: a.source.identity,
                expires_at,
            })
        },
    );
    let Ok(observation) = observation else {
        return Ok(None);
    };
    // Only the verified record names the sensor of this finding.
    let finding = DodFinding {
        rule: &observation.rule,
        sensor: observation.sensor.as_deref(),
    };
    if a.authorize_duty(&locked.principal, Some(duty), &finding, now())
        .is_err()
    {
        return Ok(None);
    }
    Ok(Evidence::project(frame, observation).ok())
}

/// Turns a row of the page into its stored incident. It opens the export only
/// when a row is asked for.
pub(super) struct Finder<'a> {
    pub snapshot: &'a Snapshot,
    pub frame: Option<Frame>,
    pub left: usize,
}

impl Finder<'_> {
    pub fn incident(
        &mut self,
        locked: &mut Locked<'_>,
        row: &FindingRow,
        duty: Duty,
    ) -> Result<Option<IncidentRecord>> {
        let Some(left) = self.left.checked_sub(1) else {
            return Ok(None);
        };
        self.left = left;
        if self.frame.is_none() {
            self.frame = Some(Frame {
                source: DodSystemSource::open().map_err(|_| HostError::Revoked)?,
                snapshot: self.snapshot.clone(),
            });
        }
        let frame = self.frame.as_ref().ok_or(HostError::Revoked)?;
        // The incident names the rule of the finding, not the leading one.
        locked.rule.clone_from(&row.rule);
        let Some(evidence) = verified(locked, frame, row, duty)? else {
            return Ok(None);
        };
        let known = assessment::recorded(locked)?.into_iter().find(|record| {
            record
                .occurrence(&evidence.position, evidence.record)
                .is_some()
        });
        match known {
            Some(record) => Ok(Some(record)),
            None => assessment::entered(locked, frame, &evidence).map(Some),
        }
    }
}

/// The verified incident of one row. None skips the row.
type Confirm<'c> =
    &'c mut dyn FnMut(&mut Locked<'_>, &FindingRow) -> Result<Option<IncidentRecord>>;

/// What can happen to the same terminal or chat after an exact observation.
/// The identity is certain then, the cause is not.
fn follows(first: Activity, later: Activity, event: Event) -> bool {
    match (first, later) {
        (Activity::Terminal { .. }, Activity::Terminal { .. }) => {
            first == later
                && matches!(
                    event,
                    Event::TerminalExited
                        | Event::TerminalLost
                        | Event::TerminalRevoked
                        | Event::TerminalCloseAccepted
                        | Event::TerminalDetached
                )
        }
        (Activity::Work { session: own, .. }, Activity::Session { session }) => {
            own == session
                && matches!(
                    event,
                    Event::ToolResultWithheld | Event::ToolRefused | Event::SandboxRefused
                )
        }
        _ => false,
    }
}

/// Links what this device did to the incidents of covered findings. Only an
/// exact finding digest or an alias shared with such a link counts, never a
/// time, a name or the device alone.
fn correlate(
    locked: &mut Locked<'_>,
    snapshot: &Snapshot,
    window: &ApplicationWindow,
    confirm: Confirm<'_>,
) -> Result<()> {
    let a = locked.current.current(&locked.principal)?.clone();
    if duty_grant(&a, Duty::Correlate, now()).is_none() {
        return Ok(());
    }
    let before = Ledger::read(locked)?;
    let mut next = before.clone();
    let incomplete = window.dropped > 0;
    let mut incidents: BTreeMap<String, Option<ContentDigest>> = BTreeMap::new();
    for row in window.rows.iter().rev() {
        let Some((activity, record)) = row
            .binding
            .and_then(|binding| Some((binding.activity, binding.record?)))
        else {
            continue;
        };
        let position = (window.host_epoch, row.sequence);
        if !matches!(activity, Activity::Terminal { .. } | Activity::Work { .. })
            || before.linked(position, record)
            || before.outlived(position)
        {
            continue;
        }
        let name = record.to_string();
        let incident = match incidents.get(&name) {
            Some(known) => *known,
            None => {
                let mut rows = snapshot
                    .findings
                    .iter()
                    .filter(|row| row.record_digest.as_ref() == Some(&name));
                let found = match (rows.next(), rows.next()) {
                    (Some(row), None) if covers(&a, row) => {
                        confirm(locked, row)?.map(|record| record.id)
                    }
                    _ => None,
                };
                incidents.insert(name, found);
                found
            }
        };
        let Some(incident) = incident else {
            continue;
        };
        next.link(LinkEntry {
            incident,
            record,
            host_epoch: window.host_epoch,
            sequence: row.sequence,
            observed_unix: row.observed_unix,
            event: row.event,
            activity,
            certainty: Certainty::Exact,
            incomplete,
            assignment: a.revision,
        });
    }
    for row in &window.rows {
        let Some(binding) = row.binding else {
            continue;
        };
        // A link of earlier terms can stem from a sensor these do not cover.
        let anchor = next.links.iter().rev().find(|link| {
            link.certainty == Certainty::Exact
                && link.host_epoch == window.host_epoch
                && link.assignment == a.revision
                && link.sequence < row.sequence
                && follows(link.activity, binding.activity, row.event)
        });
        if let Some(anchor) = anchor {
            let entry = LinkEntry {
                sequence: row.sequence,
                observed_unix: row.observed_unix,
                event: row.event,
                activity: binding.activity,
                certainty: Certainty::Uncertain,
                incomplete,
                ..anchor.clone()
            };
            next.link(entry);
        }
    }
    if next == before {
        return Ok(());
    }
    Held::take(locked, &before)?.save(locked, next, || {
        duty_grant(&a, Duty::Correlate, now()).is_some() && unchanged(locked)
    })
}

/// A check whose place, runs and mark are used up already.
struct Order {
    id: ContentDigest,
    delegation: DiagnosticDelegation,
}

enum Room {
    Free,
    /// Nothing is wrong, a later call can try again.
    Later,
    Used(Beyond),
}

fn until(delegation: &DiagnosticDelegation, at: i64) -> i64 {
    at.saturating_add(i64::from(delegation.max_secs))
        .saturating_add(MARGIN_SECS)
}

fn room(
    locked: &Locked<'_>,
    ledger: &Ledger,
    delegation: &DiagnosticDelegation,
    grant: &Grant,
    at: i64,
) -> Result<Room> {
    if ledger.started(at) >= usize::from(delegation.budget) {
        return Ok(Room::Used(Beyond::BudgetUsed));
    }
    let until = until(delegation, at);
    if until > grant.expires_unix.min(delegation.expires_unix) {
        return Ok(Room::Later);
    }
    match locked.room(&Charge::Run { tokens: 0, until }, at) {
        Ok(()) => Ok(Room::Free),
        Err(HostError::Denied(_)) => {
            let usage = locked.usage(at)?;
            let used = usage["runs"]
                .as_u64()
                .zip(usage["max_runs"].as_u64())
                .is_some_and(|(runs, limit)| runs >= limit);
            Ok(if used {
                Room::Used(Beyond::RunsUsed)
            } else {
                Room::Later
            })
        }
        Err(error) => Err(error),
    }
}

/// Uses up everything of the next check before it is sent. None starts none.
fn reserve(
    locked: &mut Locked<'_>,
    snapshot: &Snapshot,
    confirm: Confirm<'_>,
) -> Result<Option<Order>> {
    let at = now();
    let a = locked.current.current(&locked.principal)?.clone();
    let mut before = Ledger::read(locked)?;
    let (Some(delegation), Some(grant)) = (
        effective(&before, &a, at).cloned(),
        duty_grant(&a, Duty::Diagnose, at),
    ) else {
        return Ok(None);
    };
    let since = delegation.since_unix.max(before.floor_unix);
    let mut rows: Vec<_> = snapshot
        .findings
        .iter()
        .filter(|row| row.observed_unix >= since && covers(&a, row))
        .filter(|row| row_digest(row).is_some_and(|digest| !before.seen.contains(&digest)))
        .filter_map(|row| {
            let severity: ImpactSeverity = row.severity.parse().ok()?;
            Some(((severity, row.observed_unix, row.sequence?), row))
        })
        .collect();
    if rows.is_empty() {
        return Ok(None);
    }
    rows.sort_unstable_by_key(|(rank, _)| Reverse(*rank));
    let beyond = match room(locked, &before, &delegation, grant, at)? {
        Room::Free => None,
        Room::Used(reason) if delegation.escalate => Some(reason),
        Room::Used(_) | Room::Later => return Ok(None),
    };
    let records = assessment::recorded(locked)?;
    for (_, row) in rows {
        let known = stored(&records, row);
        if known.is_some_and(|record| before.settled(record)) {
            continue;
        }
        if let Some(reason) = beyond
            && known.is_some_and(|record| before.proposed(record, reason))
        {
            return Ok(None);
        }
        let Some(record) = confirm(locked, row)? else {
            continue;
        };
        // The finding can have joined an incident that is already checked.
        if before.settled(&record) {
            continue;
        }
        if before.reentered(&record, row) {
            before = pass_over(locked, &a, &before, snapshot, &record, row)?;
            continue;
        }
        if let Some(reason) = beyond {
            if !before.proposed(&record, reason) {
                let mut next = before.clone();
                next.propose(record.id, record.facts.finding, reason, at);
                Held::take(locked, &before)?.save(locked, next, || {
                    effective(&before, &a, now()).is_some() && unchanged(locked)
                })?;
            }
            return Ok(None);
        }
        return start(locked, &a, &before, delegation, snapshot, &record, row);
    }
    Ok(None)
}

pub(super) fn stored<'r>(
    records: &'r [IncidentRecord],
    row: &FindingRow,
) -> Option<&'r IncidentRecord> {
    let digest = row_digest(row)?;
    let position = FeedCursor {
        instance: row.instance.clone()?,
        sequence: row.sequence?,
    };
    records
        .iter()
        .find(|record| record.occurrence(&position, digest).is_some())
}

/// Notes a finding which its incident had dropped and the look at it has just
/// entered again. It uses up nothing and starts nothing.
fn pass_over(
    locked: &Locked<'_>,
    a: &Assignment,
    before: &Ledger,
    snapshot: &Snapshot,
    record: &IncidentRecord,
    row: &FindingRow,
) -> Result<Ledger> {
    let mut next = before.clone();
    next.cover(snapshot, row_digest(row).as_slice());
    // A later finding that is still open must keep its own check.
    if let Some(newest) = before.newest(record)
        && record
            .occurrences
            .iter()
            .all(|occurrence| occurrence.observed_unix <= newest)
    {
        next.mark(record, newest);
    }
    Held::take(locked, before)?.save(locked, next, || {
        effective(before, a, now()).is_some() && unchanged(locked)
    })?;
    Ledger::read(locked)
}

/// Charges the run, then stores the entry. Both stay used up, whatever
/// happens afterwards.
fn start(
    locked: &Locked<'_>,
    a: &Assignment,
    before: &Ledger,
    delegation: DiagnosticDelegation,
    snapshot: &Snapshot,
    record: &IncidentRecord,
    row: &FindingRow,
) -> Result<Option<Order>> {
    let held = Held::take(locked, before)?;
    let started_unix = now();
    let until_unix = until(&delegation, started_unix);
    let mut next = before.clone();
    if until_unix > delegation.expires_unix || !next.make_room(started_unix) {
        return Ok(None);
    }
    let id = digest(&(
        "harw.dod.check.v1",
        &held.name,
        before.revision,
        record.id,
        record.facts.finding,
        started_unix,
    ))?;
    next.checks.push(CheckEntry {
        id,
        incident: record.id,
        finding: record.facts.finding,
        target: delegation.target.clone(),
        started_unix,
        until_unix,
        state: CheckState::Reserved,
        observed_unix: None,
        result: None,
        omitted: false,
    });
    next.starts.push(started_unix);
    let newest = record
        .occurrences
        .iter()
        .map(|occurrence| occurrence.observed_unix)
        .fold(row.observed_unix, i64::max);
    next.mark(record, newest);
    let covered: Vec<_> = record
        .occurrences
        .iter()
        .map(|occurrence| occurrence.record_digest)
        .chain(row_digest(row))
        .collect();
    next.cover(snapshot, &covered);
    let run = Charge::Run {
        tokens: 0,
        until: until_unix,
    };
    match locked.charge(&run, started_unix) {
        Ok(()) => {}
        Err(HostError::Denied(_)) => return Ok(None),
        Err(error) => return Err(error),
    }
    held.save(locked, next, || {
        effective(before, a, now()).is_some() && unchanged(locked)
    })?;
    Ok(Some(Order { id, delegation }))
}

/// Stores what became of a check. Its permission is asked once more, and a
/// result which it no longer covers is dropped.
fn settle(
    locked: &Locked<'_>,
    order: &Order,
    outcome: &std::result::Result<Checked, Refused>,
) -> Result<()> {
    let before = Ledger::read(locked)?;
    let mut next = before.clone();
    let Some(entry) = next
        .checks
        .iter_mut()
        .find(|entry| entry.id == order.id && entry.state == CheckState::Reserved)
    else {
        return Ok(());
    };
    let at = now();
    let current = || {
        locked
            .current
            .current(&locked.principal)
            .ok()
            .and_then(|a| effective(&before, a, now()))
            .is_some_and(|row| *row == order.delegation)
            && unchanged(locked)
    };
    let allowed = current();
    let mut reason = None;
    entry.state = if !allowed {
        CheckState::Withdrawn
    } else if at > entry.until_unix {
        CheckState::Unknown
    } else {
        match outcome {
            Ok(checked) => {
                entry.observed_unix = (entry.started_unix..=at)
                    .contains(&checked.observed_unix)
                    .then_some(checked.observed_unix);
                entry.omitted = !small(&checked.result);
                entry.result = (!entry.omitted).then(|| checked.result.clone());
                if checked.result["next_check"] == RECORDING {
                    reason = Some(Beyond::RecordingNeeded);
                }
                if checked.partial {
                    CheckState::Partial
                } else {
                    CheckState::Complete
                }
            }
            Err(Refused::NotAllowed) => {
                reason = Some(Beyond::PermissionChanged);
                CheckState::NotAllowed
            }
            Err(Refused::Budget) => {
                reason = Some(Beyond::BudgetUsed);
                CheckState::Budget
            }
            Err(Refused::Busy) => CheckState::Busy,
            Err(Refused::Unknown) => CheckState::Unknown,
        }
    };
    let (incident, finding) = (entry.incident, entry.finding);
    if let Some(reason) = reason.filter(|_| order.delegation.escalate) {
        next.propose(incident, finding, reason, at);
    }
    Held::take(locked, &before)?.save(locked, next, || !allowed || current())
}

/// The bounds of one check. The gateway applies them to the permission in the
/// workbench, which they can only narrow.
pub(crate) struct CheckLimits {
    /// Exactly this revision of the permission.
    pub(crate) permission: NonZeroU64,
    /// Positions in it, starting with 0.
    pub(crate) sources: Vec<usize>,
    pub(crate) session: bool,
    pub(crate) status: bool,
    pub(crate) progress: bool,
    /// Single reads of this check together.
    pub(crate) max_queries: u32,
    pub(crate) max_secs: u16,
    /// A recording may be used if its own approval is still unused.
    pub(crate) capture: bool,
}

/// What one check returned. `result` is the closed report without a host, a
/// session or an error text.
pub(crate) struct Checked {
    pub(crate) partial: bool,
    pub(crate) observed_unix: i64,
    pub(crate) result: Value,
}

/// One pass over the assignments of one assistant and device, inside the
/// gateway. It holds no lock while a check runs.
pub(crate) struct Following<'a> {
    pub(crate) target: &'a Target,
    pub(crate) snapshot: &'a Snapshot,
    /// None if this gateway cannot observe it. That is unknown, not empty.
    pub(crate) activity: &'a dyn Fn() -> Option<ApplicationWindow>,
    /// Reads once and never repeats by itself.
    pub(crate) check: &'a dyn Fn(&CheckLimits) -> std::result::Result<Checked, Refused>,
}

impl Following<'_> {
    /// Whether a live grant includes one of the two duties. It reads only
    /// local grants, never a finding.
    pub(crate) fn wanted(
        directory: &File,
        reader: &AssignedReader<'_>,
        instance: &AssistantInstanceRef,
    ) -> Result<bool> {
        let at = now();
        for assignment in Principal::assigned(directory, reader.member)? {
            if !assignment.serves(instance)
                || (duty_grant(&assignment, Duty::Correlate, at).is_none()
                    && duty_grant(&assignment, Duty::Diagnose, at).is_none())
            {
                continue;
            }
            let principal = assignment.rebind(reader.record, reader.member, reader.epoch)?;
            if assignment.principal == principal {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Links first, then at most one check. A failure of one assignment or
    /// duty does not stop the others.
    pub(crate) fn run(&self) -> Result<()> {
        // A paused assistant and one with an unreadable policy do nothing.
        let active =
            self.target
                .with_current_work_directory_at_live_epoch(|_, catalog, record, _| {
                    let policy = personal_uia_policy::current(catalog, record);
                    Ok(policy.runs(AssistantBackgroundMode::Observe))
                })?;
        if !active {
            return Ok(());
        }
        let at = now();
        let directory = open_private(self.target.remote_dir())?;
        let own = &self.target.record().instance;
        let assigned: Vec<_> = Principal::assigned(&directory, self.target.member())?
            .into_iter()
            .filter(|a| a.principal.assistant.key == *own)
            .collect();
        let with = |duty: Duty| {
            assigned
                .iter()
                .filter(move |a| duty_grant(a, duty, at).is_some())
                .map(|a| a.principal.rule.as_str())
        };
        let mut finder = Finder {
            snapshot: self.snapshot,
            frame: None,
            left: VERIFICATIONS,
        };
        let mut done = Ok(());
        if with(Duty::Correlate).next().is_some()
            && let Some(window) = (self.activity)()
        {
            for rule in with(Duty::Correlate) {
                done = done.and(with_locked(self.target, rule, |mut locked| {
                    correlate(&mut locked, self.snapshot, &window, &mut |locked, row| {
                        finder.incident(locked, row, Duty::Correlate)
                    })
                }));
            }
        }
        finder.left = VERIFICATIONS;
        for rule in with(Duty::Diagnose) {
            let order = with_locked(self.target, rule, |mut locked| {
                reserve(&mut locked, self.snapshot, &mut |locked, row| {
                    finder.incident(locked, row, Duty::Diagnose)
                })
            });
            match order {
                Ok(None) => {}
                Ok(Some(order)) => return done.and(self.perform(rule, &order)),
                Err(error) => done = done.and(Err(error)),
            }
        }
        done
    }

    /// Sends one reserved check. If its end cannot be stored, it stays
    /// reserved, which is shown as unknown and never repeated.
    fn perform(&self, rule: &str, order: &Order) -> Result<()> {
        let outcome = (self.check)(&order.delegation.limits());
        let store = || with_locked(self.target, rule, |locked| settle(&locked, order, &outcome));
        for _ in 1..STORE_ATTEMPTS {
            match store() {
                // The next look also finds a permission that has just ended.
                Err(HostError::Busy(_) | HostError::Revoked) => std::thread::sleep(STORE_PAUSE),
                result => return result,
            }
        }
        store()
    }
}

pub(super) fn run(session: &Session<'_>, action: &DodCheckAction) -> Result<Value> {
    session.locked(|locked| match action {
        DodCheckAction::Allow { review, .. } => allow(&locked, action, review),
        DodCheckAction::Show => Ok(show(&locked)),
        DodCheckAction::Withdraw(review) => withdraw(&locked, review),
    })
}

/// The permission which the owner asks for, within the grant.
fn requested(a: &Assignment, action: &DodCheckAction, at: i64) -> Result<DiagnosticDelegation> {
    let DodCheckAction::Allow {
        permission,
        sources,
        inspect_session,
        status,
        progress,
        max_queries,
        max_secs,
        budget,
        capture,
        no_escalate,
        expires_at,
        review: _,
    } = action
    else {
        return Err(HostError::Revoked);
    };
    let grant = duty_grant(a, Duty::Diagnose, at).ok_or_else(|| {
        denied("Selbst begonnene Prüfungen benötigen ein gültiges Leserecht mit --diagnose.")
    })?;
    let operations: Vec<_> = [
        (*inspect_session, CheckOperation::Session),
        (*status, CheckOperation::Status),
        (*progress, CheckOperation::Progress),
    ]
    .into_iter()
    .filter_map(|(chosen, operation)| chosen.then_some(operation))
    .collect();
    if operations.is_empty() {
        return Err(denied(
            "Mindestens --status, --progress oder --inspect-session angeben.",
        ));
    }
    let expires_unix = match expires_at {
        Some(value) => expiry(value, at)?,
        None => grant.expires_unix,
    };
    if expires_unix > grant.expires_unix {
        return Err(denied(
            "Die Prüferlaubnis endet spätestens mit dem Leserecht der Zuweisung.",
        ));
    }
    let wanted = DiagnosticDelegation {
        target: CheckTarget {
            permission: *permission,
            sources: sources.clone(),
        },
        operations,
        max_queries: *max_queries,
        max_secs: *max_secs,
        budget: *budget,
        capture: *capture,
        escalate: !no_escalate,
        since_unix: at,
        expires_unix,
        assignment: a.revision,
        under: grant.revision,
    };
    if !wanted.valid() {
        return Err(denied(
            "Quellen dürfen nur einmal vorkommen, und alle Grenzen müssen im erlaubten Bereich liegen.",
        ));
    }
    Ok(wanted)
}

fn allow(locked: &Locked<'_>, action: &DodCheckAction, review: &DodReview) -> Result<Value> {
    let at = now();
    let a = locked.current.current(&locked.principal)?;
    let wanted = requested(a, action, at)?;
    let before = Ledger::read(locked)?;
    // The start is set by the confirmation, so it is not part of the review.
    let reviewed = DiagnosticDelegation {
        since_unix: 0,
        ..wanted.clone()
    };
    let token = |slot: i64| {
        digest(&(
            "harw.dod.checks-review.v1",
            slot,
            "allow_checks",
            &locked.principal,
            &locked.current,
            before.revision,
            &reviewed,
        ))
    };
    let mut details = reviewed.view();
    details["since_unix"] = json!("confirmation");
    let mut out = json!({
        "action":"allow_checks", "principal":locked.principal, "details":details,
        "replaces":before.delegation.as_ref().map(DiagnosticDelegation::view),
        "capture_needs_separate_approval":true, "permission_checked":"before_every_read",
        "automatic_retry":false, "changes_target":false, "defense_authority":false,
    });
    let Some(confirm) = &review.confirm else {
        out["state"] = json!("preview");
        out["confirm"] = json!(token(at.div_euclid(WINDOW_SECS))?);
        out["confirm_until_unix"] = json!(horizon(at));
        return Ok(out);
    };
    if !confirms(confirm, at, token)? {
        return Err(denied("Die DoD-Vorschau ist nicht mehr aktuell."));
    }
    let mut next = before.clone();
    next.delegation = Some(wanted);
    next.applied = None;
    let checked = next.clone();
    Held::take(locked, &before)?.save(locked, next, || {
        effective(&checked, a, now()).is_some() && unchanged(locked)
    })?;
    out["state"] = json!("committed");
    Ok(out)
}

/// Works without a live grant. It takes back only the permission.
fn withdraw(locked: &Locked<'_>, review: &DodReview) -> Result<Value> {
    let at = now();
    let before = Ledger::read(locked)?;
    let Some(delegation) = &before.delegation else {
        return Ok(json!({"state":"not_allowed"}));
    };
    let token = |slot: i64| {
        digest(&(
            "harw.dod.checks-review.v1",
            slot,
            "withdraw_checks",
            &locked.principal,
            before.revision,
            delegation,
        ))
    };
    let mut out = json!({
        "action":"withdraw_checks", "details":delegation.view(),
        "running_check":"stops_or_its_result_is_dropped", "stored_results_kept":true,
        "defense_authority":false,
    });
    let Some(confirm) = &review.confirm else {
        out["state"] = json!("preview");
        out["confirm"] = json!(token(at.div_euclid(WINDOW_SECS))?);
        out["confirm_until_unix"] = json!(horizon(at));
        return Ok(out);
    };
    if !confirms(confirm, at, token)? {
        return Err(denied("Die DoD-Vorschau ist nicht mehr aktuell."));
    }
    let mut next = before.clone();
    next.delegation = None;
    next.applied = None;
    Held::take(locked, &before)?.save(locked, next, || true)?;
    out["state"] = json!("committed");
    Ok(out)
}

/// One change of the permission by an owner device. It holds the entries it
/// was prepared from, so that only exactly these can be replaced.
pub(super) struct Change {
    before: Ledger,
    next: Ledger,
}

impl Change {
    /// The present permission, to which the review of the device is bound. The
    /// revision of the file also moves with every check.
    pub fn replaced(&self) -> Result<Option<ContentDigest>> {
        self.before.delegation.as_ref().map(digest).transpose()
    }

    /// What it would allow. None for a withdrawal.
    pub fn allowed(&self) -> Option<&DiagnosticDelegation> {
        self.next.delegation.as_ref()
    }

    /// The same bounds as the workbench knows them.
    pub fn limits(&self) -> Option<CheckLimits> {
        self.allowed().map(DiagnosticDelegation::limits)
    }

    /// Whether exactly this is allowed already. The start alone is no change.
    pub fn idle(&self, a: &Assignment, at: i64) -> bool {
        let Some(wanted) = self.allowed() else {
            return self.before.delegation.is_none();
        };
        effective(&self.before, a, at).is_some_and(|present| {
            *present
                == DiagnosticDelegation {
                    since_unix: present.since_unix,
                    ..wanted.clone()
                }
        })
    }

    pub fn confirmed(mut self, review: ContentDigest) -> Self {
        self.next.applied = Some(review);
        self
    }
}

/// The permission which an owner device asks for, prepared like `allow`.
pub(super) fn allowing(locked: &Locked<'_>, action: &DodCheckAction) -> Result<Change> {
    let a = locked.current.current(&locked.principal)?;
    let wanted = requested(a, action, now())?;
    let before = Ledger::read(locked)?;
    let mut next = before.clone();
    next.delegation = Some(wanted);
    next.applied = None;
    Ok(Change { before, next })
}

pub(super) enum Withdrawal {
    /// The stored permission belongs to another device or enrollment.
    Foreign,
    Nothing,
    Ready(Box<Change>),
}

/// Works without a live grant, like `withdraw`.
pub(super) fn withdrawing(locked: &Locked<'_>) -> Result<Withdrawal> {
    let stored = files::load::<Ledger>(locked.remote, &file_name(locked)?)?;
    let own = owner(locked)?;
    if stored.is_some_and(|stored| stored.owner != own && stored.delegation.is_some()) {
        return Ok(Withdrawal::Foreign);
    }
    let before = Ledger::read(locked)?;
    if before.delegation.is_none() {
        return Ok(Withdrawal::Nothing);
    }
    let mut next = before.clone();
    next.delegation = None;
    next.applied = None;
    Ok(Withdrawal::Ready(Box::new(Change { before, next })))
}

/// Whether this confirmation of an owner device stands behind the present
/// permission or its withdrawal.
pub(super) fn replayed(locked: &Locked<'_>, review: ContentDigest) -> Result<bool> {
    Ok(Ledger::read(locked)?.applied == Some(review))
}

/// Stores a prepared change if nothing else changed the file meanwhile. A
/// permission also needs the exact assignment it was prepared for.
pub(super) fn store(
    locked: &Locked<'_>,
    change: &Change,
    authorized: impl FnOnce() -> bool,
) -> Result<()> {
    let next = change.next.clone();
    Held::take(locked, &change.before)?.save(locked, next, || {
        authorized()
            && (change.allowed().is_none()
                || (locked
                    .current
                    .current(&locked.principal)
                    .is_ok_and(|a| effective(&change.next, a, now()).is_some())
                    && unchanged(locked)))
    })
}

/// What an owner device sees of the permission, never a check or its result.
pub(super) struct Shown {
    pub delegation: Option<DiagnosticDelegation>,
    /// Whether the delegation still counts.
    pub effective: bool,
    pub started: usize,
}

/// An unreadable file is an error, not an absent permission.
pub(super) fn shown(locked: &Locked<'_>) -> Result<Shown> {
    let ledger = Ledger::read(locked)?;
    let at = now();
    let a = locked.current.current(&locked.principal).ok();
    Ok(Shown {
        effective: a.is_some_and(|a| effective(&ledger, a, at).is_some()),
        started: ledger.started(at),
        delegation: ledger.delegation,
    })
}

fn unknown() -> Value {
    json!({"state":"unknown"})
}

/// Without an entry it stays open whether there was anything to observe.
fn linked<'e>(rows: impl Iterator<Item = &'e LinkEntry>) -> Value {
    let rows: Vec<_> = rows.map(LinkEntry::view).collect();
    if rows.is_empty() {
        unknown()
    } else {
        json!(rows)
    }
}

fn described(locked: &Locked<'_>, ledger: &Ledger, at: i64) -> Value {
    let a = locked.current.current(&locked.principal).ok();
    let granted = |duty| a.is_some_and(|a| duty_grant(a, duty, at).is_some());
    let state = if ledger.delegation.is_none() {
        "not_allowed"
    } else if a.is_some_and(|a| effective(ledger, a, at).is_some()) {
        "allowed"
    } else {
        "ended"
    };
    json!({
        "state":state, "correlate_granted":granted(Duty::Correlate),
        "diagnose_granted":granted(Duty::Diagnose),
        "permission":ledger.delegation.as_ref().map(DiagnosticDelegation::view),
        "checks_last_24_hours":ledger.started(at),
    })
}

/// The short form for the status of the assignment.
pub(super) fn status(locked: &Locked<'_>) -> Value {
    Ledger::read(locked).map_or_else(|_| unknown(), |ledger| described(locked, &ledger, now()))
}

fn show(locked: &Locked<'_>) -> Value {
    let Ok(ledger) = Ledger::read(locked) else {
        return unknown();
    };
    let at = now();
    let mut view = described(locked, &ledger, at);
    view["checks"] = ledger.checks.iter().map(|row| row.view(at)).collect();
    view["links"] = linked(ledger.links.iter());
    view["check_proposals"] = ledger.proposals.iter().map(ProposalEntry::view).collect();
    view["defense_authority"] = json!(false);
    view
}

/// Adds what is stored about one incident, only while its duty is granted.
/// Without the record or the file it is unknown, never an empty list.
pub(super) fn attach(view: &mut Value, locked: &Locked<'_>, record: Option<&IncidentRecord>) {
    let at = now();
    let Ok(a) = locked.current.current(&locked.principal) else {
        return;
    };
    let links = duty_grant(a, Duty::Correlate, at).is_some();
    let checks = duty_grant(a, Duty::Diagnose, at).is_some();
    if !links && !checks {
        return;
    }
    let stored = record.and_then(|record| Some((record, Ledger::read(locked).ok()?)));
    let Some((record, ledger)) = stored else {
        if links {
            view["links"] = unknown();
        }
        if checks {
            view["checks"] = unknown();
            view["check_proposals"] = unknown();
        }
        return;
    };
    let own = |id: &ContentDigest| *id == record.id || record.absorbed.contains(id);
    if links {
        view["links"] = linked(ledger.links.iter().filter(|row| own(&row.incident)));
    }
    if checks {
        view["checks"] = ledger
            .checks
            .iter()
            .filter(|row| own(&row.incident))
            .map(|row| row.view(at))
            .collect();
        view["check_proposals"] = ledger
            .proposals
            .iter()
            .filter(|row| own(&row.incident))
            .map(ProposalEntry::view)
            .collect();
    }
}

/// The same as references for the reader of the assignment, without a result,
/// a source or an id. A duty that is not granted, an unreadable file and an
/// empty list stay apart.
pub(super) fn assigned(
    locked: &Locked<'_>,
    record: &IncidentRecord,
) -> (dod::AssignedLinks, dod::AssignedChecks) {
    let at = now();
    let a = locked.current.current(&locked.principal).ok();
    let granted = |duty| a.is_some_and(|a| duty_grant(a, duty, at).is_some());
    let (links, checks) = (granted(Duty::Correlate), granted(Duty::Diagnose));
    let ledger = (links || checks)
        .then(|| Ledger::read(locked).ok())
        .flatten();
    let own = |id: &ContentDigest| *id == record.id || record.absorbed.contains(id);
    let links = match &ledger {
        _ if !links => dod::AssignedLinks::NotGranted,
        None => dod::AssignedLinks::Unreadable,
        Some(ledger) => {
            let mut rows: Vec<_> = ledger
                .links
                .iter()
                .rev()
                .filter(|row| own(&row.incident))
                .filter_map(|row| row.assigned(locked.live))
                .collect();
            let omitted = left_out(rows.len(), dod::MAX_WORK_LINKS);
            rows.truncate(dod::MAX_WORK_LINKS);
            if rows.is_empty() {
                dod::AssignedLinks::NoneObserved
            } else {
                dod::AssignedLinks::Linked { rows, omitted }
            }
        }
    };
    let checks = match &ledger {
        _ if !checks => dod::AssignedChecks::NotGranted,
        None => dod::AssignedChecks::Unreadable,
        Some(ledger) => {
            let mut rows: Vec<_> = ledger
                .checks
                .iter()
                .filter(|row| own(&row.incident))
                .map(|row| dod::AssignedCheck {
                    state: row.shown(at),
                    started_unix: row.started_unix,
                    observed_unix: row.observed_unix,
                    recording_proposed: ledger.proposals.iter().any(|proposal| {
                        proposal.incident == row.incident
                            && proposal.finding == row.finding
                            && proposal.reason == Beyond::RecordingNeeded
                    }),
                })
                .collect();
            rows.sort_by_key(|row| Reverse(row.started_unix));
            let omitted = left_out(rows.len(), dod::MAX_WORK_CHECKS);
            rows.truncate(dod::MAX_WORK_CHECKS);
            if rows.is_empty() {
                dod::AssignedChecks::NoneStored
            } else {
                dod::AssignedChecks::Stored { rows, omitted }
            }
        }
    };
    (links, checks)
}

/// How many of `count` rows a limit leaves out.
pub(super) fn left_out(count: usize, limit: usize) -> u32 {
    u32::try_from(count.saturating_sub(limit)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod reference_tests {
    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn a_link_names_its_place_shortly_and_only_the_running_gateway_is_current() -> TestResult {
        let alias = ContentDigest::of(b"terminal");
        let entry = LinkEntry {
            incident: ContentDigest::of(b"incident"),
            record: ContentDigest::of(b"record"),
            host_epoch: 3,
            sequence: 1,
            observed_unix: 50,
            event: Event::TerminalOpened,
            activity: Activity::Terminal {
                terminal: alias,
                generation: 1,
            },
            certainty: Certainty::Exact,
            incomplete: false,
            assignment: NonZeroU64::MIN,
        };
        let live = |epoch| NonZeroU64::new(epoch).ok_or("epoch");
        let shown = entry.assigned(live(3)?).ok_or("link")?;
        assert_eq!(shown.kind, dod::AssignedLinkKind::Terminal);
        assert_eq!(shown.reference, alias.to_string()[..12]);
        assert!(shown.certain && shown.current);
        assert_eq!(entry.view()["reference"], json!(shown.reference));
        assert!(!entry.assigned(live(4)?).ok_or("link")?.current);
        let device = LinkEntry {
            activity: Activity::Peer,
            ..entry
        };
        assert!(device.assigned(live(3)?).is_none());
        Ok(())
    }
}

#[cfg(test)]
mod device_tests {
    use std::os::unix::fs::PermissionsExt as _;

    use tempfile::TempDir;

    use super::*;
    use crate::personal_uia_defense::state::{fixture, unlimited};

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn review(name: &[u8]) -> ContentDigest {
        ContentDigest::of(name)
    }

    fn action(sources: &[u8]) -> DodCheckAction {
        DodCheckAction::Allow {
            permission: NonZeroU64::MIN,
            sources: sources.to_vec(),
            inspect_session: false,
            status: true,
            progress: false,
            max_queries: 4,
            max_secs: 45,
            budget: 3,
            capture: false,
            no_escalate: false,
            expires_at: None,
            review: DodReview { confirm: None },
        }
    }

    fn assigned(duties: &[Duty]) -> TestResult<(TempDir, File)> {
        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let directory = open_private(root.path())?;
        let principal = fixture::principal("assistant-a", "exec")?;
        let terms = fixture::terms(&["exec"], &[])?;
        fixture::put(&directory, &principal, Some(terms), unlimited())?;
        let locked = locked(&directory)?;
        let next = locked
            .current
            .granted(&principal, duties, unlimited(), now())?;
        locked.store(&next)?;
        Ok((root, directory))
    }

    fn locked(directory: &File) -> TestResult<Locked<'_>> {
        let principal = fixture::principal("assistant-a", "exec")?;
        let name = principal.slot()?;
        let current = state::read(directory, &name)?;
        let rule = principal.rule.clone();
        Ok(Locked::at(directory, principal, current, name, rule))
    }

    #[test]
    fn a_device_allows_and_withdraws_and_its_reply_can_be_repeated() -> TestResult {
        let (_root, directory) = assigned(&[Duty::Diagnose])?;
        let locked = locked(&directory)?;
        assert!(shown(&locked)?.delegation.is_none());
        assert!(matches!(withdrawing(&locked)?, Withdrawal::Nothing));

        let change = allowing(&locked, &action(&[2, 1]))?;
        let a = locked.current.current(&locked.principal)?;
        assert!(change.replaced()?.is_none() && !change.idle(a, now()));
        assert_eq!(change.limits().ok_or("limits")?.sources, [1, 0]);
        // Refused directly before the file is replaced.
        assert!(store(&locked, &change, || false).is_err());
        assert!(shown(&locked)?.delegation.is_none());
        let change = change.confirmed(review(b"allow"));
        store(&locked, &change, || true)?;
        let present = shown(&locked)?;
        assert!(present.effective && present.started == 0);
        assert!(replayed(&locked, review(b"allow"))?);
        assert!(!replayed(&locked, review(b"other"))?);
        // The same preparation cannot be stored over a later change.
        assert!(store(&locked, &change, || true).is_err());

        let again = allowing(&locked, &action(&[2, 1]))?;
        assert!(again.idle(a, now()) && again.replaced()?.is_some());
        assert!(!allowing(&locked, &action(&[1]))?.idle(a, now()));

        let Withdrawal::Ready(change) = withdrawing(&locked)? else {
            return Err("withdrawal".into());
        };
        store(&locked, &change.confirmed(review(b"withdraw")), || true)?;
        assert!(shown(&locked)?.delegation.is_none());
        assert!(replayed(&locked, review(b"withdraw"))?);
        assert!(!replayed(&locked, review(b"allow"))?);
        Ok(())
    }

    #[test]
    fn a_background_change_keeps_the_review_and_the_command_ends_it() -> TestResult {
        let (_root, directory) = assigned(&[Duty::Diagnose])?;
        let locked = locked(&directory)?;
        let change = allowing(&locked, &action(&[1]))?.confirmed(review(b"allow"));
        store(&locked, &change, || true)?;
        let replaced = allowing(&locked, &action(&[2]))?.replaced()?;
        let before = Ledger::read(&locked)?;
        let mut next = before.clone();
        next.starts.push(now());
        Held::take(&locked, &before)?.save(&locked, next, || true)?;
        assert_eq!(allowing(&locked, &action(&[2]))?.replaced()?, replaced);
        assert!(replayed(&locked, review(b"allow"))?);

        let preview = allow(&locked, &action(&[2]), &DodReview { confirm: None })?;
        let confirm = preview["confirm"].as_str().map(str::to_owned);
        allow(&locked, &action(&[2]), &DodReview { confirm })?;
        assert!(!replayed(&locked, review(b"allow"))?);

        let Withdrawal::Ready(change) = withdrawing(&locked)? else {
            return Err("withdrawal".into());
        };
        store(&locked, &change.confirmed(review(b"withdraw")), || true)?;
        let change = allowing(&locked, &action(&[1]))?.confirmed(review(b"later"));
        store(&locked, &change, || true)?;
        let preview = withdraw(&locked, &DodReview { confirm: None })?;
        let confirm = preview["confirm"].as_str().map(str::to_owned);
        withdraw(&locked, &DodReview { confirm })?;
        assert!(Ledger::read(&locked)?.applied.is_none());
        Ok(())
    }

    #[test]
    fn entries_without_a_device_review_keep_their_bytes() -> TestResult {
        let mut ledger = Ledger::empty(review(b"owner"));
        ledger.revision = 1;
        let text = serde_json::to_string(&ledger)?;
        assert!(!text.contains("applied"));
        assert!(serde_json::from_str::<Ledger>(&text)? == ledger);
        ledger.applied = Some(review(b"review"));
        let text = serde_json::to_string(&ledger)?;
        assert!(serde_json::from_str::<Ledger>(&text)? == ledger);
        Ok(())
    }

    #[test]
    fn a_withdrawal_needs_no_grant_and_leaves_another_device_alone() -> TestResult {
        let (_root, directory) = assigned(&[Duty::Diagnose])?;
        let first = locked(&directory)?;
        let change = allowing(&first, &action(&[1]))?;
        store(&first, &change, || true)?;
        first.store(&first.current.revoked(&first.principal)?)?;
        let ended = locked(&directory)?;
        assert!(allowing(&ended, &action(&[1])).is_err());
        let present = shown(&ended)?;
        assert!(present.delegation.is_some() && !present.effective);
        assert!(matches!(withdrawing(&ended)?, Withdrawal::Ready(_)));

        let mut other = locked(&directory)?;
        other.principal.device = harw_types::DeviceId::try_from_str("another")?;
        assert!(matches!(withdrawing(&other)?, Withdrawal::Foreign));
        assert!(shown(&ended)?.delegation.is_some());
        Ok(())
    }

    #[test]
    fn a_changed_assignment_stops_a_prepared_permission() -> TestResult {
        let (_root, directory) = assigned(&[Duty::Diagnose])?;
        let locked = locked(&directory)?;
        let change = allowing(&locked, &action(&[1]))?;
        locked.store(&locked.current.revised()?)?;
        assert!(store(&locked, &change, || true).is_err());
        assert!(Ledger::read(&locked)?.delegation.is_none());
        Ok(())
    }

    #[test]
    fn learning_needs_no_stored_terms_and_no_other_duty_does_that() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let end = now() + 600;
        let state = fixture::assigned(&principal, None, end)?;
        let state = state.granted(&principal, &[Duty::Learn, Duty::Orient], end, now())?;
        let a = state.current(&principal)?;
        assert!(learning(a, now()).is_some() && learning(a, end).is_none());
        assert!(duty_grant(a, Duty::Learn, now()).is_none());
        assert!(duty_grant(a, Duty::Orient, now()).is_none());
        let revoked = state.revoked(&principal)?;
        assert!(learning(revoked.current(&principal)?, now()).is_none());
        Ok(())
    }
}
