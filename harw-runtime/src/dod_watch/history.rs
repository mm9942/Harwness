//! The owner's own readable history of every security report, file `history.v1`.
//!
//! An entry is a dispatcher group, else one repeated activity, else a single
//! report. It holds the projected origin of its gravest report, never the raw
//! export line. Only the source worker writes, with a position of its own in
//! the export. A crash between saving the dispatcher and this file therefore
//! loses nothing and counts nothing twice, and recording continues while the
//! dispatcher is stopped.
//!
//! This is display data. It never feeds the dispatcher, an answer or a grant,
//! and a failure here never reaches them. The private incident store of the
//! assistants (`incident`) is something else.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use harw_dod_client::findings::VerifiedExportTail;
use harw_dod_client::{FindingLine, FindingsCursor, HistoryLimits, lines_after, read_retained};
use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath, rename_noreplace_at};
use harw_protocol::dod as wire;
use harw_types::{FindingId, ImpactSeverity};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{Activity, DodSystemSource, Namespace, invalid, origin, snapshot::bounded};

const FILE: &str = "history.v1";
/// The one name a damaged file is moved to. It is never overwritten.
const DAMAGED: &str = "history.v1.damaged";
const FORMAT: u32 = 1;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_ENTRIES: usize = 512;
/// Finding ids kept per entry. A page shows the newest of them.
const MAX_KNOWN_FINDINGS: usize = 64;
const MAX_INSTANCES: usize = 64;
/// One encoded page with its origins.
const MAX_PAGE: usize = 128 * 1024;
/// How much of the retained export is read, the size the Sentinel ships with.
const MAX_READ: u64 = 32 * 1024 * 1024;
const MAX_LINES: usize = 16_384;
const ORIGIN_KEY: &str = ",\"origin\":";

/// A dispatcher group. The number alone repeats in another journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    epoch: String,
    incident: u64,
}

/// The last dispatcher journal row taken into account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalMark {
    epoch: String,
    sequence: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Details {
    rule: String,
    severity: ImpactSeverity,
    summary: String,
    origin: wire::FindingOrigin,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    /// Rank at creation. The public id is built from it.
    opened: u64,
    /// Rank of the newest report. Entries are ordered by it.
    rank: u64,
    /// Never together with `activity`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<Group>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activity: Option<Activity>,
    /// Absent when the report itself is no longer stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    details: Option<Details>,
    first_unix: i64,
    last_unix: i64,
    reports: u64,
    /// Newest last, without duplicates.
    findings: VecDeque<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outcome: Option<wire::IncidentOutcome>,
}

/// The stored document.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Book {
    format: u32,
    /// New for every new book, so ids and cursors of an earlier one never match.
    epoch: String,
    /// Last issued rank.
    head: u64,
    /// The retained export was read once.
    filled: bool,
    /// The last recorded row of every sentinel instance, newest last.
    positions: VecDeque<FindingsCursor>,
    /// Unreadable lines behind the newest position that are already counted.
    trailing: Option<u64>,
    unreadable: u64,
    journal: Option<JournalMark>,
    /// Ascending rank.
    entries: Vec<Entry>,
}

/// One report on its way into the book.
struct Report {
    id: String,
    position: Option<FindingsCursor>,
    activity: Option<Activity>,
    details: Option<Details>,
    unix: i64,
}

impl Report {
    /// The wire accepts no time before 1970, whatever the clock said.
    fn of(line: &FindingLine, users: &origin::Users) -> Self {
        Self {
            id: line.finding_id.as_str().to_owned(),
            position: FindingsCursor::of(line),
            activity: Activity::of(line),
            details: Some(Details {
                rule: bounded(&line.rule_id, wire::MAX_LABEL_BYTES),
                severity: line.severity,
                summary: bounded(&line.summary, wire::MAX_SUMMARY_BYTES),
                origin: origin::of(line, true, users),
            }),
            unix: line.observed_at.unix_timestamp().max(1),
        }
    }
}

/// What a capture holds behind the newest recorded position.
struct Behind {
    lines: Vec<FindingLine>,
    /// Unreadable lines that were not counted before.
    unreadable: u64,
    trailing: u64,
}

/// Committed rows of the dispatcher journal, copied before the export is read.
pub(super) struct Journal {
    pub epoch: String,
    pub rows: Vec<wire::DispatchEventRow>,
}

/// Newest recorded position and last row of a capture that does not reach it.
type Search = (Option<FindingsCursor>, Option<FindingsCursor>);

pub(super) struct History {
    book: Book,
    /// The stored file was read, or its name is free.
    opened: bool,
    /// The book on disk is the current one.
    saved: bool,
    /// The current storage failure is already in the log.
    failing: bool,
    /// The last read of the retained export that did not close a gap.
    searched: Option<Search>,
}

/// Whether `position` is new. It is then the newest one.
fn observe(positions: &mut VecDeque<FindingsCursor>, position: FindingsCursor) -> bool {
    if positions
        .iter()
        .any(|known| known.instance == position.instance && known.seq >= position.seq)
    {
        return false;
    }
    positions.retain(|known| known.instance != position.instance);
    if positions.len() == MAX_INSTANCES {
        positions.pop_front();
    }
    positions.push_back(position);
    true
}

/// The graver of two reports, on a tie the newer one.
fn graver(older: Option<Details>, newer: Option<Details>) -> Option<Details> {
    match (older, newer) {
        (Some(older), Some(newer)) if older.severity > newer.severity => Some(older),
        (older, newer) => newer.or(older),
    }
}

fn trim(findings: &mut VecDeque<String>) {
    let surplus = findings.len().saturating_sub(MAX_KNOWN_FINDINGS);
    findings.drain(..surplus);
}

/// Take `other` into the group of `kept`.
fn join(kept: Entry, other: Entry) -> Entry {
    let opened = kept.opened;
    let group = kept.group.clone();
    let first_unix = if kept.opened < other.opened {
        kept.first_unix
    } else {
        other.first_unix
    };
    let (older, newer) = if kept.rank < other.rank {
        (kept, other)
    } else {
        (other, kept)
    };
    let mut findings = older.findings;
    for id in newer.findings {
        findings.retain(|known| *known != id);
        findings.push_back(id);
    }
    trim(&mut findings);
    Entry {
        opened,
        rank: newer.rank,
        group,
        activity: None,
        details: graver(older.details, newer.details),
        first_unix,
        last_unix: newer.last_unix,
        reports: older.reports.saturating_add(newer.reports),
        findings,
        outcome: newer.outcome.or(older.outcome),
    }
}

/// The routing result a journal row reports, if it reports one.
fn outcome(row: &wire::DispatchEventRow) -> Option<wire::IncidentOutcome> {
    use wire::{DispatchEventKind as Kind, IncidentOutcome as Outcome};
    let detail = row.detail.as_deref().unwrap_or_default();
    match row.kind {
        Kind::Dropped => Some(Outcome::Dropped),
        Kind::Starved => Some(Outcome::Starved),
        Kind::QuestionWithdrawn => Some(Outcome::Withdrawn),
        Kind::AnswerSaved => Some(Outcome::Answered),
        Kind::Notice if row.job_id.is_none() => {
            // This row only comments on an answer that has a row of its own.
            (!detail.starts_with("normal-treatment-after-")).then_some(Outcome::Notice)
        }
        Kind::Notice => match detail {
            "triage-running" => None,
            "triage-verdict" | "triage-verdict-recovered" => Some(Outcome::Verdict),
            _ => Some(Outcome::Failed),
        },
        Kind::Queued
        | Kind::QuestionOpened
        | Kind::Merged
        | Kind::Grouped
        | Kind::Unattributed
        | Kind::SourceGap => None,
    }
}

impl Book {
    fn new() -> Self {
        Self {
            format: FORMAT,
            epoch: FindingId::new().to_string(),
            head: 0,
            filled: false,
            positions: VecDeque::new(),
            trailing: None,
            unreadable: 0,
            journal: None,
            entries: Vec::new(),
        }
    }

    /// Whether a stored book can be used. Its entries must also be accepted by
    /// the wire, or a single one would later cost the whole security read.
    fn valid(&self) -> bool {
        use harw_dod_dispatch::is_uuid_v4;
        let mut opened = BTreeSet::new();
        let mut groups = BTreeSet::new();
        let mut activities = BTreeSet::new();
        let mut instances = BTreeSet::new();
        self.format == FORMAT
            && is_uuid_v4(&self.epoch)
            && self.head <= u64::MAX - 1_000_000
            && self
                .journal
                .as_ref()
                .is_none_or(|mark| is_uuid_v4(&mark.epoch))
            && self.positions.len() <= MAX_INSTANCES
            && self.positions.iter().all(|position| {
                position.seq != 0
                    && is_uuid_v4(&position.instance)
                    && instances.insert(&position.instance)
            })
            && self.entries.len() <= MAX_ENTRIES
            && self
                .entries
                .windows(2)
                .all(|pair| pair[0].rank < pair[1].rank)
            && self
                .entries
                .last()
                .is_none_or(|entry| entry.rank <= self.head)
            && self.entries.iter().all(|entry| {
                (1..=entry.rank).contains(&entry.opened)
                    && opened.insert(entry.opened)
                    && (entry.group.is_none() || entry.activity.is_none())
                    && entry.group.as_ref().is_none_or(|group| {
                        group.incident != 0
                            && is_uuid_v4(&group.epoch)
                            && groups.insert((&group.epoch, group.incident))
                    })
                    && entry
                        .activity
                        .as_ref()
                        .is_none_or(|activity| activity.valid() && activities.insert(activity))
                    && !entry.findings.is_empty()
                    && entry.findings.len() <= MAX_KNOWN_FINDINGS
                    && entry.findings.len() as u64 <= entry.reports
                    && entry
                        .findings
                        .iter()
                        .all(|id| harw_dod_client::is_finding_id(id))
            })
            && self.entries.chunks(wire::MAX_HISTORY_ROWS).all(|chunk| {
                let page = wire::HistoryPage {
                    rows: chunk.iter().map(|entry| self.row(entry, true)).collect(),
                    next_before: None,
                    cursor_lost: false,
                    total: chunk.len() as u64,
                    oldest_unix: None,
                    unreadable_lines: self.unreadable,
                    complete: true,
                };
                wire::Snapshot {
                    history: Some(page),
                    ..wire::Snapshot::no_assignments()
                }
                .validate()
                .is_ok()
            })
    }

    /// Encode in at most `max` bytes. The oldest entries leave first.
    fn encode(&mut self, max: usize) -> io::Result<Vec<u8>> {
        loop {
            let bytes = serde_json::to_vec(&*self).map_err(|_| invalid())?;
            let mut excess = bytes.len().saturating_sub(max);
            if excess == 0 {
                return Ok(bytes);
            }
            if self.entries.is_empty() {
                return Err(invalid());
            }
            let surplus = self
                .entries
                .iter()
                .take_while(|entry| {
                    let over = excess != 0;
                    excess = excess.saturating_sub(encoded(*entry));
                    over
                })
                .count();
            self.entries.drain(..surplus);
        }
    }

    /// Journal rows behind the mark, or all rows of another journal. No rows
    /// when the journal ends before the mark, as after a restored copy.
    fn unapplied<'a>(&self, journal: Option<&'a Journal>) -> &'a [wire::DispatchEventRow] {
        let Some(journal) = journal else {
            return &[];
        };
        let applied = self
            .journal
            .as_ref()
            .filter(|mark| mark.epoch == journal.epoch)
            .map_or(0, |mark| mark.sequence);
        let start = journal.rows.partition_point(|row| row.sequence <= applied);
        &journal.rows[start..]
    }

    /// The group that unapplied journal rows name for a finding, the first one
    /// if there are several.
    fn groups<'a>(&self, journal: Option<&'a Journal>) -> HashMap<&'a str, Group> {
        let mut groups = HashMap::new();
        let Some(journal) = journal else {
            return groups;
        };
        for row in self.unapplied(Some(journal)) {
            if let Some((id, group)) = grouping(&journal.epoch, row) {
                groups.entry(id).or_insert(group);
            }
        }
        groups
    }

    /// Split the retained export into what is not recorded yet. A journal row
    /// whose line is gone still proves that there was a report. It is older
    /// than every retained line and comes first.
    fn compare(
        &self,
        lines: Vec<FindingLine>,
        journal: Option<&Journal>,
    ) -> (Vec<Report>, Vec<FindingLine>) {
        let found = self.positions.back().and_then(|newest| {
            lines
                .iter()
                .rposition(|line| FindingsCursor::of(line).as_ref() == Some(newest))
        });
        let gone = if !self.filled || found.is_none() || self.foreign(journal) {
            let mut known: HashSet<&str> = lines
                .iter()
                .map(|line| line.finding_id.as_str())
                .chain(
                    self.entries
                        .iter()
                        .flat_map(|entry| entry.findings.iter().map(String::as_str)),
                )
                .collect();
            self.unapplied(journal)
                .iter()
                .filter_map(|row| {
                    let id = row.finding_id.as_deref()?;
                    known.insert(id).then(|| Report {
                        id: id.to_owned(),
                        position: None,
                        activity: None,
                        details: None,
                        unix: row.at_unix.max(1),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        // A line without a position cannot be recognised again later.
        let first = !self.filled;
        let mut positions = self.positions.clone();
        let fresh = lines
            .into_iter()
            .skip(found.map_or(0, |at| at.saturating_add(1)))
            .filter(|line| match FindingsCursor::of(line) {
                Some(position) => observe(&mut positions, position),
                None => first,
            })
            .collect();
        (gone, fresh)
    }

    /// Whether `journal` is not the one that was applied last.
    fn foreign(&self, journal: Option<&Journal>) -> bool {
        journal.is_some_and(|journal| {
            self.journal
                .as_ref()
                .is_none_or(|mark| mark.epoch != journal.epoch)
        })
    }

    /// Whether a capture holds a position that is not recorded yet.
    fn lacks(&self, capture: &VerifiedExportTail) -> bool {
        let mut positions = self.positions.clone();
        capture
            .tail
            .lines
            .iter()
            .filter_map(FindingsCursor::of)
            .any(|position| observe(&mut positions, position))
    }

    /// The rows of a capture behind the newest position, and the unreadable
    /// lines among and after them.
    fn behind(&self, capture: VerifiedExportTail) -> Behind {
        let VerifiedExportTail { tail, damaged, .. } = capture;
        let total = tail.lines.len();
        let since = lines_after(tail, self.positions.back());
        // The rows after the cursor are always the end of the capture.
        let start = total.saturating_sub(since.lines.len());
        let mut marks: Vec<usize> = damaged.into_iter().filter(|at| *at >= start).collect();
        let mut positions = self.positions.clone();
        let mut lines = Vec::new();
        // Behind the last new row, where the next capture continues.
        let mut end = start;
        for (index, line) in (start..).zip(since.lines) {
            let Some(position) = FindingsCursor::of(&line) else {
                marks.push(index);
                continue;
            };
            if observe(&mut positions, position) {
                end = index.saturating_add(1);
                lines.push(line);
            }
        }
        let unreadable = match self.trailing {
            Some(counted) if !since.gap => (marks.len() as u64).saturating_sub(counted),
            _ => 0,
        };
        Behind {
            lines,
            unreadable,
            trailing: marks.iter().filter(|at| **at >= end).count() as u64,
        }
    }

    fn take(&mut self, reports: Vec<Report>, groups: &HashMap<&str, Group>) {
        for report in reports {
            if let Some(position) = report.position.clone() {
                observe(&mut self.positions, position);
            }
            let group = groups.get(report.id.as_str()).cloned();
            self.add(report, group);
        }
    }

    /// Record one report. It moves its entry to the end.
    fn add(&mut self, report: Report, group: Option<Group>) {
        let Report {
            id,
            activity,
            details,
            unix,
            ..
        } = report;
        self.head = self.head.saturating_add(1);
        let known = if group.is_some() {
            self.entries.iter().position(|entry| entry.group == group)
        } else {
            activity
                .as_ref()
                .and_then(|activity| {
                    self.entries
                        .iter()
                        .position(|entry| entry.activity.as_ref() == Some(activity))
                })
                .or_else(|| {
                    self.entries.iter().position(|entry| {
                        entry.group.is_none()
                            && entry.activity.is_none()
                            && entry.findings.contains(&id)
                    })
                })
        };
        let mut entry = match known {
            Some(at) => self.entries.remove(at),
            None => Entry {
                opened: self.head,
                rank: self.head,
                group,
                activity: None,
                details: None,
                first_unix: unix,
                last_unix: unix,
                reports: 0,
                findings: VecDeque::new(),
                outcome: None,
            },
        };
        // A group has released its activity. The next ungrouped report of that
        // activity opens an entry of its own.
        if entry.group.is_none() {
            entry.activity = activity;
        }
        entry.rank = self.head;
        entry.last_unix = unix;
        entry.reports = entry.reports.saturating_add(1);
        if !entry.findings.contains(&id) {
            entry.findings.push_back(id);
            trim(&mut entry.findings);
        }
        entry.details = graver(entry.details, details);
        self.entries.push(entry);
        if self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
    }

    /// The newest entry that holds a finding.
    fn holder(&self, id: &str) -> Option<usize> {
        self.entries
            .iter()
            .rposition(|entry| entry.findings.iter().any(|known| known == id))
    }

    /// Put the entry of a finding into a group. Two groups are never merged.
    fn enter(&mut self, id: &str, group: Group) {
        let Some(at) = self
            .holder(id)
            .filter(|at| self.entries[*at].group.is_none())
        else {
            return;
        };
        let entry = self.entries.remove(at);
        let kept = self
            .entries
            .iter()
            .position(|entry| entry.group.as_ref() == Some(&group));
        let entry = match kept {
            Some(kept) => join(self.entries.remove(kept), entry),
            None => Entry {
                group: Some(group),
                activity: None,
                ..entry
            },
        };
        let at = self.entries.partition_point(|row| row.rank < entry.rank);
        self.entries.insert(at, entry);
    }

    /// Apply the journal rows behind the mark. Returns whether the book changed.
    fn apply(&mut self, journal: &Journal) -> bool {
        let mark = JournalMark {
            epoch: journal.epoch.clone(),
            sequence: journal.rows.last().map_or(0, |row| row.sequence),
        };
        if self.journal.as_ref() == Some(&mark) {
            return false;
        }
        for row in self.unapplied(Some(journal)) {
            if let Some((id, group)) = grouping(&journal.epoch, row) {
                self.enter(id, group);
            } else if let Some(outcome) = outcome(row)
                && let Some(at) = row.finding_id.as_deref().and_then(|id| self.holder(id))
            {
                self.entries[at].outcome = Some(outcome);
            }
        }
        self.journal = Some(mark);
        true
    }

    fn cursor(&self, rank: u64) -> Option<wire::HistoryCursor> {
        wire::HistoryCursor::try_from(format!("{}.{rank}", self.epoch)).ok()
    }

    /// How many entries are older than a cursor. `None` when it was not issued
    /// for this book or nothing older is left.
    fn older(&self, cursor: &wire::HistoryCursor) -> Option<usize> {
        let (_, rank) = cursor.as_str().rsplit_once('.')?;
        let rank = rank.parse::<u64>().ok()?;
        if rank > self.head || self.cursor(rank).as_ref() != Some(cursor) {
            return None;
        }
        let older = self.entries.partition_point(|entry| entry.rank < rank);
        (older != 0).then_some(older)
    }

    fn row(&self, entry: &Entry, include_origin: bool) -> wire::IncidentEntry {
        let details = entry.details.as_ref();
        let hidden = entry
            .findings
            .len()
            .saturating_sub(wire::MAX_ENTRY_FINDINGS);
        wire::IncidentEntry {
            id: format!("{}.{}", self.epoch, entry.opened),
            kind: if entry.group.is_some() {
                wire::IncidentKind::Group
            } else if entry.reports > 1 {
                wire::IncidentKind::Repeated
            } else {
                wire::IncidentKind::Single
            },
            incident_id: entry.group.as_ref().map(|group| group.incident),
            rule: details.map(|details| details.rule.clone()),
            severity: details.map(|details| details.severity.to_string()),
            summary: details.map(|details| details.summary.clone()),
            first_unix: entry.first_unix,
            last_unix: entry.last_unix,
            reports: entry.reports,
            findings: entry.findings.iter().skip(hidden).cloned().collect(),
            outcome: entry.outcome,
            origin: details
                .filter(|_| include_origin)
                .map(|details| details.origin.clone()),
        }
    }
}

/// The finding and the group a `Grouped` row connects.
fn grouping<'a>(epoch: &str, row: &'a wire::DispatchEventRow) -> Option<(&'a str, Group)> {
    if row.kind != wire::DispatchEventKind::Grouped {
        return None;
    }
    Some((
        row.finding_id.as_deref()?,
        Group {
            epoch: epoch.to_owned(),
            incident: row.incident_id.filter(|incident| *incident != 0)?,
        },
    ))
}

impl History {
    /// An empty history. Nothing is read before the first [`follow`].
    pub(super) fn new() -> Self {
        Self {
            book: Book::new(),
            opened: false,
            saved: false,
            failing: false,
            searched: None,
        }
    }

    /// The search that a capture without the newest position calls for. While no
    /// position is recorded, every capture that may not hold the whole export
    /// calls for one, because `lines_after` then never reports a gap.
    fn missing(&self, capture: &VerifiedExportTail) -> Option<Search> {
        let newest = self.book.positions.back();
        let since = lines_after(capture.tail.clone(), newest);
        let cut = newest.is_none() && since.truncated;
        (since.gap || cut).then(|| {
            let head = capture.tail.lines.iter().rev().find_map(FindingsCursor::of);
            (newest.cloned(), head)
        })
    }

    /// Whether the capture alone is not enough. A gap that the retained export
    /// did not close is not searched again until something moves.
    fn needs_export(&self, capture: &VerifiedExportTail, journal: Option<&Journal>) -> bool {
        !self.book.filled
            || self.book.foreign(journal)
            || self
                .missing(capture)
                .is_some_and(|search| self.searched.as_ref() != Some(&search))
    }

    /// Whether a capture taken after the retained export was read may be
    /// recorded. If new rows pushed the newest position out of it, recording the
    /// rest would hide those before it for good. The next round then reads the
    /// retained export again.
    fn continues(&mut self, capture: &VerifiedExportTail) -> bool {
        self.searched = self.missing(capture);
        if self.searched.is_some() && self.book.lacks(capture) {
            self.searched = None;
            return false;
        }
        true
    }
}

/// `None` when the lock is poisoned. The history then has no page and does not
/// advance. Nothing else is affected.
fn lock(shared: &Mutex<History>) -> Option<MutexGuard<'_, History>> {
    shared.lock().ok()
}

/// Bring the history up to date with the export and the dispatcher journal, and
/// save it if it changed. Only the source worker calls this, so the book does
/// not change between two locks. The lock is never held while the export is read
/// or the file is written.
///
/// `journal` must have been copied before this call. The export then holds
/// every report that the journal names, unless it was rotated away.
pub(super) fn follow(
    shared: &Mutex<History>,
    ns: &Namespace,
    source: &DodSystemSource,
    journal: Option<Journal>,
    now: OffsetDateTime,
) {
    // Before the export, so that a refused source still leaves a readable page.
    let _ = open(shared, ns);
    let _ = record(shared, source, journal.as_ref(), now);
    let _ = save(shared, ns);
}

fn open(shared: &Mutex<History>, ns: &Namespace) -> Option<()> {
    let opened = lock(shared)?.opened;
    if opened {
        return Some(());
    }
    let stored = load(ns);
    let mut history = lock(shared)?;
    match stored {
        Ok(book) => {
            history.opened = true;
            history.failing = false;
            if let Some(book) = book {
                history.book = book;
                history.saved = true;
                history.searched = None;
            }
        }
        // Whatever holds the name is left alone. The book stays in memory.
        Err(_) => {
            if !std::mem::replace(&mut history.failing, true) {
                tracing::warn!("DoD history could not be opened");
            }
        }
    }
    Some(())
}

/// The stored book, or `None` when the name is free. A damaged file is moved
/// aside once. If that name is taken, both files stay as they are.
fn load(ns: &Namespace) -> io::Result<Option<Book>> {
    ns.confirm()?;
    let root = ns.root.as_fd();
    let file = match open_beneath(root, Path::new(FILE), OpenMode::read_only()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(invalid());
    }
    if let Some(book) = read_book(&file)? {
        // A previous atomic rename may have returned an uncertain directory sync.
        file.sync_all()?;
        ns.root.sync_all()?;
        return Ok(Some(book));
    }
    rename_noreplace_at(root, Path::new(FILE), root, Path::new(DAMAGED))?;
    tracing::warn!("damaged DoD history was set aside");
    ns.root.sync_all()?;
    Ok(None)
}

/// `None` for bytes that are no valid book.
fn read_book(file: &File) -> io::Result<Option<Book>> {
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Ok(None);
    }
    Ok(serde_json::from_slice::<Book>(&bytes)
        .ok()
        .filter(Book::valid))
}

/// A stable capture. An absent export is an empty one.
fn capture(source: &DodSystemSource, now: OffsetDateTime) -> Option<VerifiedExportTail> {
    let capture = source.tail(now).ok()?.unwrap_or_default();
    (!capture.unstable).then_some(capture)
}

/// `None` as soon as a read fails. What was recorded until then stays, and the
/// next round continues from there.
fn record(
    shared: &Mutex<History>,
    source: &DodSystemSource,
    journal: Option<&Journal>,
    now: OffsetDateTime,
) -> Option<()> {
    let mut current = Some(capture(source, now)?);
    let due = current
        .as_ref()
        .is_some_and(|current| lock(shared).is_some_and(|h| h.needs_export(current, journal)));
    if due {
        fill(shared, source, journal, now)?;
        // Rows can have arrived since. Without a usable capture they wait.
        current = capture(source, now);
        let mut history = lock(shared)?;
        history.searched = None;
        current = current.filter(|current| history.continues(current));
    }
    if let Some(current) = current {
        advance(shared, current, journal)?;
    }
    if let Some(journal) = journal {
        let mut history = lock(shared)?;
        if history.book.apply(journal) {
            history.saved = false;
        }
    }
    Some(())
}

/// Record what the whole retained export holds beyond the book.
fn fill(
    shared: &Mutex<History>,
    source: &DodSystemSource,
    journal: Option<&Journal>,
    now: OffsetDateTime,
) -> Option<()> {
    let limits = HistoryLimits {
        host: source.export_host().clone(),
        now,
        max_bytes: MAX_READ,
        max_lines: MAX_LINES,
    };
    let retained = read_retained(source.verified_export(), limits).ok()?;
    let (gone, lines, groups) = {
        let history = lock(shared)?;
        let (gone, lines) = history.book.compare(retained.lines, journal);
        (gone, lines, history.book.groups(journal))
    };
    let reports = project(&lines);
    let mut history = lock(shared)?;
    history.saved = false;
    let book = &mut history.book;
    book.take(gone, &groups);
    book.take(reports, &groups);
    // The same damaged line can be read several times. It counts once.
    book.unreadable = book.unreadable.max(retained.unreadable_lines);
    book.trailing = None;
    book.filled = true;
    let (entries, unreadable) = (book.entries.len(), book.unreadable);
    drop(history);
    tracing::info!(
        entries,
        unreadable,
        complete = retained.complete,
        "DoD history read the retained export"
    );
    Some(())
}

/// Record the new rows of a capture.
fn advance(
    shared: &Mutex<History>,
    current: VerifiedExportTail,
    journal: Option<&Journal>,
) -> Option<()> {
    let (behind, groups) = {
        let history = lock(shared)?;
        (history.book.behind(current), history.book.groups(journal))
    };
    let reports = project(&behind.lines);
    let mut history = lock(shared)?;
    if reports.is_empty()
        && behind.unreadable == 0
        && history.book.trailing == Some(behind.trailing)
    {
        return Some(());
    }
    history.saved = false;
    let book = &mut history.book;
    book.take(reports, &groups);
    book.unreadable = book.unreadable.saturating_add(behind.unreadable);
    book.trailing = Some(behind.trailing);
    Some(())
}

/// Account names are only read when there is something to name.
fn project(lines: &[FindingLine]) -> Vec<Report> {
    if lines.is_empty() {
        return Vec::new();
    }
    let users = origin::Users::load();
    lines.iter().map(|line| Report::of(line, &users)).collect()
}

/// Write a changed book. A failure is repeated by the next round.
fn save(shared: &Mutex<History>, ns: &Namespace) -> Option<()> {
    let bytes = {
        let mut history = lock(shared)?;
        if !history.opened || history.saved {
            return Some(());
        }
        history.book.encode(MAX_BYTES)
    };
    let written = bytes.and_then(|bytes| ns.save_bytes(FILE, &bytes));
    let mut history = lock(shared)?;
    history.saved = written.is_ok();
    let logged = std::mem::replace(&mut history.failing, written.is_err());
    if written.is_err() && !logged {
        tracing::warn!("DoD history could not be saved");
    }
    Some(())
}

/// One page, newest first, with the cursor of every row.
pub(super) fn page(
    shared: &Mutex<History>,
    request: &wire::HistoryRequest,
    include_origin: bool,
) -> Option<(wire::HistoryPage, Vec<wire::HistoryCursor>)> {
    let history = lock(shared)?;
    let book = &history.book;
    let older = match &request.before {
        Some(cursor) => book.older(cursor),
        None => Some(book.entries.len()),
    };
    let end = older.unwrap_or(book.entries.len());
    let shown = || {
        book.entries[..end]
            .iter()
            .rev()
            .take(wire::MAX_HISTORY_ROWS)
    };
    let positions = shown()
        .map(|entry| book.cursor(entry.rank))
        .collect::<Option<Vec<_>>>()?;
    let mut page = wire::HistoryPage {
        rows: shown()
            .map(|entry| book.row(entry, include_origin))
            .collect(),
        next_before: positions.last().filter(|_| positions.len() < end).cloned(),
        cursor_lost: older.is_none(),
        total: book.entries.len() as u64,
        oldest_unix: book.entries.iter().map(|entry| entry.first_unix).min(),
        unreadable_lines: book.unreadable,
        complete: history.opened && book.filled && history.saved,
    };
    drop(history);
    drop_origins(&mut page, MAX_PAGE);
    shorten(&mut page, &positions, MAX_PAGE);
    Some((page, positions))
}

/// Encoded size. A value that cannot be encoded counts as too large.
pub(super) fn encoded<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

/// Leave out origins, the oldest first, until the page fits.
pub(super) fn drop_origins(page: &mut wire::HistoryPage, max: usize) {
    let mut total = encoded(&*page);
    for row in page.rows.iter_mut().rev() {
        if total <= max {
            break;
        }
        if let Some(origin) = row.origin.take() {
            total = total.saturating_sub(encoded(&origin).saturating_add(ORIGIN_KEY.len()));
        }
    }
}

/// Leave the oldest rows to the next page until this one fits. One row always
/// stays, because an empty page would look like the end of the history.
pub(super) fn shorten(page: &mut wire::HistoryPage, positions: &[wire::HistoryCursor], max: usize) {
    while page.rows.len() > 1 && encoded(&*page) > max {
        page.rows.pop();
        page.next_before = positions.get(page.rows.len() - 1).cloned();
    }
}

#[cfg(test)]
mod tests;
