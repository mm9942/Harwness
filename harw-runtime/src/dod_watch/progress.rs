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
