//! Bounded source positions and exact model attempts in the owner transaction.

use std::collections::{BTreeMap, VecDeque};

use harw_dod_client::{FindingLine, FindingsCursor};
use harw_dod_dispatch::{Dispatcher, TriageJob, TriageJobId};
use harw_protocol::dod as wire;
use harw_session_store::dod_verdict::VerdictRef;
use harw_types::{ContentDigest, FindingId};
use serde::{Deserialize, Serialize};

pub(super) const MAX_PENDING: usize = 512;
const MAX_INSTANCES: usize = 64;
const MAX_RECENT_TERMINAL: usize = 128;
const MAX_GAPS: usize = 64;

/// Why the owner stopped following the source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatcherStop {
    /// The owner state could not be saved or read back.
    StateNotDurable,
    /// A model run ended without a known outcome.
    RunUnsettled,
    /// The export or its health report was refused or could not be read.
    SourceRefused,
}

/// What the dispatcher does now. A recorded gap does not change it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatcherState {
    Following,
    /// No recent complete read. `None` means none since this start.
    WaitingForSource {
        since_unix: Option<i64>,
    },
    Stopped {
        reason: DispatcherStop,
        since_unix: Option<i64>,
    },
}

/// The current state together with the newest recorded gap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatcherFollow {
    pub state: DispatcherState,
    /// Historic once its `closed_unix` is set.
    pub gap: Option<DispatcherGap>,
    pub gaps_total: u64,
    pub skipped_lines_total: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    MissingRows,
    UnreadableLine,
    LegacyCoverage,
    /// An older state knew of a gap but no longer of its cause.
    Unrecorded,
}

impl GapReason {
    /// The detail of the journal row.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingRows => "cursor-gap",
            Self::UnreadableLine => "unreadable-line",
            Self::LegacyCoverage => "legacy-terminal-coverage",
            Self::Unrecorded => "unrecorded-gap",
        }
    }
}

/// A loss between two source positions. It stays recorded after it is historic.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatcherGap {
    /// `None`: an older state did not record when.
    pub at_unix: Option<i64>,
    pub reason: GapReason,
    /// Lines skipped because they cannot be read or carry no position.
    pub skipped_lines: u64,
    /// Positions between `after` and `before` that were never admitted.
    /// `None` is unknown, not zero.
    pub missing_rows: Option<u64>,
    pub after: Option<FindingsCursor>,
    pub before: Option<FindingsCursor>,
    /// Last row that must end before the gap is historic. `None` while the
    /// owner is still catching up.
    pub(super) through: Option<FindingsCursor>,
    pub closed_unix: Option<i64>,
}

/// What one capture shows about the rows directly after the owner's cursor.
pub(super) struct Loss<'a> {
    pub reason: GapReason,
    pub lines: u64,
    pub before: Option<&'a FindingsCursor>,
    pub missing: Option<u64>,
    /// Rows are missing, not only a line that cannot be read.
    pub lost: bool,
}

/// The newest recorded gaps, with totals that outlive evicted ones.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Gaps {
    rows: VecDeque<DispatcherGap>,
    recorded: u64,
    skipped_lines: u64,
}

impl Gaps {
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.recorded == 0 && self.skipped_lines == 0
    }

    pub fn open(&self) -> bool {
        self.rows.iter().any(|row| row.closed_unix.is_none())
    }

    pub fn latest(&self) -> Option<&DispatcherGap> {
        self.rows.back()
    }

    pub fn recorded(&self) -> u64 {
        self.recorded
    }

    pub fn skipped_lines(&self) -> u64 {
        self.skipped_lines
    }

    pub fn valid(&self) -> bool {
        self.rows.len() <= MAX_GAPS
            && self.rows.iter().all(|row| {
                [&row.after, &row.before, &row.through]
                    .into_iter()
                    .flatten()
                    .all(|at| at.seq != 0 && harw_dod_dispatch::is_uuid_v4(&at.instance))
            })
    }

    fn push(&mut self, row: DispatcherGap) {
        if self.rows.len() == MAX_GAPS {
            self.rows.pop_front();
        }
        self.recorded = self.recorded.saturating_add(1);
        self.skipped_lines = self.skipped_lines.saturating_add(row.skipped_lines);
        self.rows.push_back(row);
    }

    /// Record a loss after a position. Returns whether anything changed and
    /// whether the gap is new.
    ///
    /// The position before a gap identifies it, so repeated polls, restarts and
    /// a rotated export find the same row again. A legacy coverage gap says
    /// nothing about the source, so it never stands for a loss there.
    pub fn note(
        &mut self,
        now: i64,
        after: Option<&FindingsCursor>,
        loss: &Loss<'_>,
    ) -> (bool, bool) {
        let legacy = loss.reason == GapReason::LegacyCoverage;
        let Some(row) = self.rows.iter_mut().rev().find(|row| {
            row.after.as_ref() == after && (row.reason == GapReason::LegacyCoverage) == legacy
        }) else {
            self.push(DispatcherGap {
                at_unix: Some(now),
                reason: loss.reason,
                skipped_lines: loss.lines,
                missing_rows: loss.missing,
                after: after.cloned(),
                before: loss.before.cloned(),
                through: None,
                closed_unix: None,
            });
            return (true, true);
        };
        let grown = loss.lines.saturating_sub(row.skipped_lines);
        let reached = row.before.is_none() && loss.before.is_some();
        row.skipped_lines = row.skipped_lines.saturating_add(grown);
        self.skipped_lines = self.skipped_lines.saturating_add(grown);
        if grown != 0 && row.reason == GapReason::MissingRows {
            row.reason = GapReason::UnreadableLine;
        }
        if reached {
            row.before = loss.before.cloned();
            row.missing_rows = row.missing_rows.or(loss.missing);
        }
        if grown != 0 || (reached && loss.lost) {
            row.through = None;
            row.closed_unix = None;
        }
        (grown != 0 || reached, false)
    }

    /// The first row after the newest gap was admitted without a further loss.
    pub fn reach(
        &mut self,
        after: Option<&FindingsCursor>,
        before: &FindingsCursor,
        missing: Option<u64>,
    ) {
        if let Some(row) = self.rows.back_mut().filter(|row| {
            row.reason != GapReason::LegacyCoverage
                && row.before.is_none()
                && row.after.as_ref() == after
        }) {
            row.before = Some(before.clone());
            row.missing_rows = row.missing_rows.or(missing);
        }
    }

    /// Take over a gap of an older state, which recorded no positions.
    pub fn restore(&mut self, at_unix: Option<i64>, reason: GapReason) {
        self.push(DispatcherGap {
            at_unix,
            reason,
            skipped_lines: 0,
            missing_rows: None,
            after: None,
            before: None,
            through: None,
            closed_unix: None,
        });
    }

    /// Close every gap whose later rows have all ended. Only a capture read to
    /// its end fixes which rows these are.
    ///
    /// Pending rows leave only from the front, so a row that is gone ended
    /// together with everything before it. Without an open gap the terminal
    /// prefix continues behind the recorded loss.
    pub fn settle(&mut self, now: i64, caught_up: bool, progress: &mut Progress) -> bool {
        let last = progress.pending.back().map(|row| &row.position);
        let mut changed = false;
        for gap in self.rows.iter_mut().filter(|gap| gap.closed_unix.is_none()) {
            if gap.through.is_none() {
                if !caught_up {
                    continue;
                }
                gap.through = last.cloned();
                changed = true;
            }
            if gap
                .through
                .as_ref()
                .is_none_or(|at| !progress.pending.iter().any(|row| row.position == *at))
            {
                gap.closed_unix = Some(now);
                changed = true;
            }
        }
        if !self.open() {
            changed |= progress.lift_fence();
        }
        changed
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Progress {
    pub committed: Option<FindingsCursor>,
    fenced_instance: Option<String>,
    seen: VecDeque<FindingsCursor>,
    pub pending: VecDeque<Pending>,
    pub attempts: BTreeMap<TriageJobId, Attempt>,
    pub recent_terminal: VecDeque<Terminal>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    pub position: FindingsCursor,
    pub line: FindingLine,
    #[serde(default)]
    pub gap_before: bool,
    pub job: Option<TriageJobId>,
    pub disposition: Option<Disposition>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Terminal {
    pub position: FindingsCursor,
    pub finding: FindingId,
    pub digest: Option<String>,
    pub disposition: Disposition,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Disposition {
    Notice,
    Dropped,
    Withdrawn,
    Failed,
    Verdict(VerdictRef),
    Grouped {
        representative: FindingId,
        reference: Option<VerdictRef>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Attempt {
    pub id: ContentDigest,
    pub finding: FindingId,
    pub digest: ContentDigest,
    pub count: u8,
    pub until_unix: i64,
}

pub(super) fn wire_cursor(cursor: &FindingsCursor) -> wire::FeedCursor {
    wire::FeedCursor {
        instance: cursor.instance.clone(),
        sequence: cursor.seq,
    }
}

impl Terminal {
    pub fn view(&self) -> wire::TerminalRow {
        use wire::TerminalDisposition as View;
        let reference = |reference: VerdictRef| wire::TerminalVerdictRef {
            sequence: reference.seq,
            verdict_digest: reference.verdict_digest.to_string(),
        };
        let disposition = match &self.disposition {
            Disposition::Notice => View::Notice,
            Disposition::Dropped => View::Dropped,
            Disposition::Withdrawn => View::Withdrawn,
            Disposition::Failed => View::Failed,
            Disposition::Verdict(verdict) => View::Verdict {
                reference: reference(*verdict),
            },
            Disposition::Grouped {
                representative,
                reference: verdict,
            } => View::Grouped {
                representative: representative.to_string(),
                reference: verdict.map(reference),
            },
        };
        wire::TerminalRow {
            position: wire_cursor(&self.position),
            finding_id: self.finding.to_string(),
            record_digest: self.digest.clone(),
            disposition,
        }
    }
}

impl Progress {
    /// Whether nothing is recorded. Every field is named, so that a new one
    /// needs a decision here.
    pub fn is_empty(&self) -> bool {
        let Self {
            committed,
            fenced_instance,
            seen,
            pending,
            attempts,
            recent_terminal,
        } = self;
        committed.is_none()
            && fenced_instance.is_none()
            && seen.is_empty()
            && pending.is_empty()
            && attempts.is_empty()
            && recent_terminal.is_empty()
    }

    pub fn valid(&self) -> bool {
        let position_valid =
            |row: &FindingsCursor| row.seq != 0 && harw_dod_dispatch::is_uuid_v4(&row.instance);
        let mut instances = std::collections::BTreeSet::new();
        let mut positions = std::collections::HashSet::new();
        self.seen.len() <= MAX_INSTANCES
            && self.pending.len() <= MAX_PENDING
            && self.attempts.len() <= MAX_PENDING
            && self.recent_terminal.len() <= MAX_RECENT_TERMINAL
            && self
                .recent_terminal
                .iter()
                .all(|row| position_valid(&row.position))
            && self.recent_terminal.back().is_none_or(|row| {
                self.fenced_instance.as_deref() == Some(row.position.instance.as_str())
                    || self.committed.as_ref() == Some(&row.position)
            })
            && self.fenced_instance.as_ref().is_none_or(|instance| {
                harw_dod_dispatch::is_uuid_v4(instance)
                    && self
                        .recent_terminal
                        .back()
                        .is_some_and(|row| row.position.instance == *instance)
            })
            && self.committed.as_ref().is_none_or(position_valid)
            && self
                .seen
                .iter()
                .all(|row| position_valid(row) && instances.insert(&row.instance))
            && self.attempts.iter().all(|(id, attempt)| {
                let expected = attempt.digest.to_string();
                (1..=2).contains(&attempt.count)
                    && attempt.until_unix > 0
                    && self.pending.iter().any(|row| {
                        row.job == Some(*id)
                            && row.disposition.is_none()
                            && row.line.finding_id == attempt.finding
                            && row.line.record_digest.as_deref() == Some(expected.as_str())
                    })
            })
            && self.pending.iter().all(|row| {
                position_valid(&row.position)
                    && FindingsCursor::of(&row.line).as_ref() == Some(&row.position)
                    && positions.insert(&row.position)
            })
    }

    pub fn seen(&self, position: &FindingsCursor) -> bool {
        self.seen
            .iter()
            .any(|row| row.instance == position.instance && row.seq >= position.seq)
    }

    pub fn retired_instance(
        &self,
        position: &FindingsCursor,
        latest: Option<&FindingsCursor>,
    ) -> bool {
        latest.is_some_and(|latest| latest.instance != position.instance)
            && self
                .seen
                .iter()
                .any(|known| known.instance == position.instance)
    }

    pub fn matches_host(&self, host: &harw_types::HostId) -> bool {
        self.pending.iter().all(|row| row.line.host == *host)
    }

    /// Advance an instance's high water mark without allowing a rollback.
    pub fn observe(&mut self, position: &FindingsCursor) -> bool {
        if let Some(index) = self
            .seen
            .iter()
            .position(|row| row.instance == position.instance)
        {
            if self
                .seen
                .get(index)
                .is_some_and(|row| row.seq >= position.seq)
            {
                return false;
            }
            self.seen.remove(index);
        }
        if self.seen.len() == MAX_INSTANCES {
            self.seen.pop_front();
        }
        self.seen.push_back(position.clone());
        true
    }

    pub fn enqueue(&mut self, position: FindingsCursor, line: FindingLine, gap_before: bool) {
        self.pending.push_back(Pending {
            position,
            line,
            gap_before,
            job: None,
            disposition: None,
        });
    }

    pub fn mark(&mut self, finding_id: &str, disposition: Disposition) {
        if let Some(row) = self
            .pending
            .iter_mut()
            .find(|row| row.disposition.is_none() && row.line.finding_id.as_str() == finding_id)
        {
            row.disposition = Some(disposition);
        }
    }

    pub fn complete_prefix(&mut self) {
        while self
            .pending
            .front()
            .is_some_and(|row| row.disposition.is_some())
        {
            let Some(row) = self.pending.pop_front() else {
                break;
            };
            let Some(disposition) = row.disposition else {
                break;
            };
            if row.gap_before {
                self.fenced_instance = Some(row.position.instance.clone());
            } else if self
                .fenced_instance
                .as_ref()
                .is_some_and(|instance| *instance != row.position.instance)
            {
                // A verified sequence-one restart establishes its own prefix.
                self.fenced_instance = None;
            }
            if self.fenced_instance.is_none() {
                self.committed = Some(row.position.clone());
            }
            if self.recent_terminal.len() == MAX_RECENT_TERMINAL {
                self.recent_terminal.pop_front();
            }
            self.recent_terminal.push_back(Terminal {
                position: row.position,
                finding: row.line.finding_id,
                digest: row.line.record_digest,
                disposition,
            });
        }
    }

    /// Whether a missing position holds back the terminal prefix.
    pub fn fenced(&self) -> bool {
        self.fenced_instance.is_some()
    }

    /// Continue the terminal prefix at the newest ended row.
    fn lift_fence(&mut self) -> bool {
        if self.fenced_instance.take().is_none() {
            return false;
        }
        if let Some(row) = self.recent_terminal.back() {
            self.committed = Some(row.position.clone());
        }
        true
    }

    pub fn link_retained(&mut self, dispatcher: &Dispatcher) {
        for row in &mut self.pending {
            if row.disposition.is_some() {
                continue;
            }
            let id = row.line.finding_id.as_str();
            let job = row
                .line
                .record_digest
                .as_deref()
                .and_then(|digest| dispatcher.job_for_member(id, digest));
            if job.is_none() && !dispatcher.has_question(id) {
                row.disposition = Some(if row.job.is_some() {
                    Disposition::Dropped
                } else {
                    Disposition::Notice
                });
            }
            row.job = job;
        }
    }

    pub fn representative(&self, job: &TriageJob) -> Option<&FindingLine> {
        self.pending
            .iter()
            .find(|row| {
                row.disposition.is_none()
                    && row.job == Some(job.job_id())
                    && row.line.finding_id.as_str() == job.finding_id()
                    && row.line.record_digest.as_deref() == Some(job.record_digest())
            })
            .map(|row| &row.line)
    }

    pub fn finish(
        &mut self,
        job: TriageJobId,
        representative: &FindingId,
        verdict: Option<VerdictRef>,
    ) {
        self.attempts.remove(&job);
        for row in self
            .pending
            .iter_mut()
            .filter(|row| row.job == Some(job) && row.disposition.is_none())
        {
            row.disposition = Some(if row.line.finding_id == *representative {
                verdict.map_or(Disposition::Failed, Disposition::Verdict)
            } else {
                Disposition::Grouped {
                    representative: representative.clone(),
                    reference: verdict,
                }
            });
        }
        self.complete_prefix();
    }
}
