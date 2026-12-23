//! Bounded, transport-neutral mobile security snapshot. No Warden keys,
//! execution methods, or model authority. The server owns identity/grants.
use harw_types::dod_health::SCHEMA_V1;
use serde::{Deserialize, Serialize};

pub const MAX_SENSORS: usize = 64;
pub const MAX_FINDINGS: usize = 64;
pub const MAX_VERDICTS: usize = 16;
pub const MAX_LABEL_BYTES: usize = 256;
pub const MAX_SUMMARY_BYTES: usize = 1024;
pub const WIRE_MINOR: u32 = 5;

/// Host-local service evidence. These records are never kernel observations,
/// findings, candidate actions, or proof of a command's execution.
pub const MAX_APPLICATION_EVENTS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplicationEvent {
    DeviceAdmitted,
    DeviceRefused,
    DeviceRevoked,
    DevicePolicyInvalidated,
    TerminalOpened,
    TerminalOpenReplayed,
    TerminalAttached,
    TerminalDetached,
    TerminalCloseAccepted,
    TerminalExited,
    TerminalRevoked,
    TerminalLost,
    TerminalControlRefused,
    TerminalChannelEnded,
    CommandAdmitted,
    CommandRefused,
    CommandReceiptOnly,
    CommandUnavailable,
    ToolAdmitted,
    ToolRefused,
    ToolResultWithheld,
    SandboxRefused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationObservation {
    pub sequence: u64,
    pub observed_unix: i64,
    pub event: ApplicationEvent,
    /// Negotiated only for a local Unix operator. Older readers see no field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<ApplicationBinding>,
}

mod application;
pub use application::{ApplicationActivity, ApplicationBinding};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationWindow {
    pub host_epoch: u64,
    /// Saturating total of evictions and observations lost before enqueue.
    pub dropped: u64,
    pub rows: Vec<ApplicationObservation>,
}

impl ApplicationWindow {
    fn valid(&self, as_of_unix: i64) -> bool {
        self.host_epoch > 0
            && self.rows.len() <= MAX_APPLICATION_EVENTS
            && self
                .rows
                .first()
                .is_none_or(|first| first.sequence <= self.dropped.saturating_add(1))
            && self.rows.iter().all(|row| {
                row.sequence > 0 && row.observed_unix > 0 && row.observed_unix <= as_of_unix
            })
            && self.rows.windows(2).all(|pair| {
                matches!(pair, [left, right]
                if left.sequence.checked_add(1) == Some(right.sequence))
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportSource {
    System,
    Unverified,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadState {
    Readable,
    Missing,
    Unreadable,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensorState {
    Bound,
    Retrying,
    Degraded,
    /// The hardware does not exist on the reported machine. Not a fault.
    NotPresent,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WardenState {
    Enabled,
    Disabled,
    #[serde(other)]
    Unknown,
}

/// No caller-supplied path, tenant, device or node selector.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRequest {
    /// A negotiated, read-only overview contains only granted assignments
    /// and matching typed coordinates. No ordinary findings or answer rights.
    #[serde(default, skip_serializing_if = "is_false")]
    pub assignments_only: bool,
    /// Read the bounded model verdict page on demand, not on every poll.
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_verdicts: bool,
    /// Older model verdicts before an exact sequence and verified record digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict_before: Option<VerdictCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed: Option<FeedRequest>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_inbox: bool,
    /// Add the separately negotiated details of assigned incidents.
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_assigned_details: bool,
    /// Owner-journal replay, not a Sentinel cursor. Zero means before the first event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_after: Option<DispatchJournalCursor>,
    /// Continue the current question view after this occurrence revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_after: Option<DodQuestionCursor>,
    /// Look up this exact retained request for the admitted answer actor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_request_id: Option<String>,
    /// Attach the known origin to findings and history entries. Together with
    /// `history` this needs the separately negotiated `DOD_HISTORY_V1`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_origin: bool,
    /// Read one page of the server's own history of older incidents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<HistoryRequest>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedCursor {
    pub instance: String,
    pub sequence: u64,
}

impl FeedCursor {
    #[must_use]
    pub fn valid(&self) -> bool {
        let bytes = self.instance.as_bytes();
        self.sequence > 0
            && bytes.len() == 36
            && bytes[14] == b'4'
            && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
            && bytes.iter().enumerate().all(|(i, v)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    *v == b'-'
                } else {
                    v.is_ascii_digit() || matches!(*v, b'a'..=b'f')
                }
            })
    }
}

/// A first request with no cursor reads from the oldest retained position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedRequest {
    pub after: Option<FeedCursor>,
}

/// Replay from the durable Sentinel export; not the dispatcher journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedPage {
    pub gap: bool,
    pub more: bool,
    pub next: Option<FeedCursor>,
    /// Oldest first, at most MAX_FINDINGS.
    pub rows: Vec<FindingRow>,
}

impl SnapshotRequest {
    pub fn validate(&self) -> Result<(), crate::PortError> {
        if self.assignments_only && *self != Self::assigned() && *self != Self::assigned_details() {
            return Err(crate::PortError::Protocol(
                "invalid DoD assignment query".into(),
            ));
        }
        if self.include_assigned_details
            && (!self.include_inbox || self.receipt_request_id.is_some())
        {
            return Err(crate::PortError::Protocol(
                "invalid DoD assignment detail query".into(),
            ));
        }
        if self
            .verdict_before
            .as_ref()
            .is_some_and(|cursor| !self.include_verdicts || !cursor.valid())
        {
            return Err(crate::PortError::Protocol(
                "invalid DoD verdict cursor".into(),
            ));
        }
        if self
            .feed
            .as_ref()
            .and_then(|feed| feed.after.as_ref())
            .is_some_and(|cursor| !cursor.valid())
        {
            return Err(crate::PortError::Protocol("invalid DoD feed cursor".into()));
        }
        if self
            .journal_after
            .as_ref()
            .is_some_and(|cursor| !self.include_inbox || !cursor.valid())
        {
            return Err(crate::PortError::Protocol(
                "invalid DoD journal cursor".into(),
            ));
        }
        if self
            .question_after
            .as_ref()
            .is_some_and(|cursor| !self.include_inbox || !cursor.valid())
            || self
                .receipt_request_id
                .as_deref()
                .is_some_and(|id| !self.include_inbox || !uuid_v4(id))
        {
            return Err(crate::PortError::Protocol(
                "invalid DoD question or receipt query".into(),
            ));
        }
        if self.receipt_request_id.is_some() && (self.include_origin || self.history.is_some()) {
            return Err(crate::PortError::Protocol(
                "invalid DoD history query".into(),
            ));
        }
        Ok(())
    }
}

/// A page position in one owner epoch's set of open questions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DodQuestionCursor {
    pub owner_epoch: String,
    pub revision: u64,
}

impl DodQuestionCursor {
    #[must_use]
    pub fn valid(&self) -> bool {
        uuid_v4(&self.owner_epoch) && self.revision != 0
    }
}

pub const MAX_QUESTIONS: usize = 64;
pub const MAX_RECEIPTS: usize = 256;
pub const MAX_RECENT_ANSWERS: usize = 16;
pub const MAX_DISPATCH_HISTORY: usize = 256;
pub const MAX_RECENT_DISPATCH: usize = 64;

/// The occurrence fence belongs to one persistent dispatcher owner.
/// It is not a Warden authorization or evidence supplied by a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionTicket {
    pub owner_epoch: String,
    pub finding_id: String,
    pub record_digest: String,
    pub revision: u64,
}

fn uuid_v4(s: &str) -> bool {
    FeedCursor {
        instance: s.to_owned(),
        sequence: 1,
    }
    .valid()
}

fn digest_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

impl QuestionTicket {
    #[must_use]
    pub fn valid(&self) -> bool {
        uuid_v4(&self.owner_epoch)
            && uuid_v4(&self.finding_id)
            && digest_hex(&self.record_digest)
            && self.revision > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageAnswer {
    AllowCurrent,
    TreatAsLow,
    TreatNormally,
}

/// Read-only projection of O9 questions, not a generic approval object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionRow {
    pub ticket: QuestionTicket,
    pub severity: String,
    pub sensor: String,
    pub uid: Option<u32>,
    pub cgroup_kid: Option<u64>,
    pub asked_unix: i64,
    pub expires_unix: i64,
}

/// Durable routing history; never an enforcement outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchEventKind {
    Notice,
    Queued,
    QuestionOpened,
    QuestionWithdrawn,
    Dropped,
    Starved,
    Grouped,
    Merged,
    AnswerSaved,
    Unattributed,
    SourceGap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchEventRow {
    pub sequence: u64,
    pub at_unix: i64,
    pub kind: DispatchEventKind,
    pub finding_id: Option<String>,
    pub job_id: Option<u64>,
    pub related_job_id: Option<u64>,
    pub incident_id: Option<u64>,
    pub detail: Option<String>,
    pub severity: Option<String>,
}

impl DispatchEventRow {
    pub fn valid(&self) -> bool {
        let label = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        };
        if self.sequence == 0
            || self.finding_id.as_ref().is_some_and(|id| !uuid_v4(id))
            || self.job_id == Some(0)
            || self.related_job_id == Some(0)
            || self.incident_id == Some(0)
            || self.detail.as_ref().is_some_and(|s| !label(s))
            || self
                .severity
                .as_deref()
                .is_some_and(|s| !matches!(s, "info" | "low" | "medium" | "high" | "critical"))
        {
            return false;
        }
        match self.kind {
            DispatchEventKind::Queued => self.job_id.is_some() && self.detail.is_some(),
            DispatchEventKind::Merged => {
                self.job_id.is_some()
                    && self.related_job_id.is_some()
                    && self.job_id != self.related_job_id
            }
            DispatchEventKind::Grouped => self.incident_id.is_some() && self.finding_id.is_some(),
            DispatchEventKind::Notice => self.severity.is_some() && self.detail.is_some(),
            DispatchEventKind::QuestionOpened
            | DispatchEventKind::QuestionWithdrawn
            | DispatchEventKind::AnswerSaved => self.finding_id.is_some(),
            DispatchEventKind::Dropped | DispatchEventKind::Starved => self.detail.is_some(),
            DispatchEventKind::Unattributed | DispatchEventKind::SourceGap => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchJournalCursor {
    pub owner_epoch: String,
    pub sequence: u64,
}
impl DispatchJournalCursor {
    pub fn valid(&self) -> bool {
        uuid_v4(&self.owner_epoch)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchJournalPage {
    /// Retained window only, not a complete audit trail.
    pub retained_total: u32,
    pub head_sequence: u64,
    pub next_sequence: u64,
    /// Cursor did not belong to the retained history; returned a recent reset page.
    pub gap: bool,
    pub more: bool,
    pub rows: Vec<DispatchEventRow>,
}

impl DispatchJournalPage {
    pub fn valid(&self) -> bool {
        let retained = u64::from(self.retained_total);
        let oldest = self
            .head_sequence
            .saturating_sub(retained)
            .saturating_add(1);
        self.retained_total as usize <= MAX_DISPATCH_HISTORY
            && self.rows.len() <= MAX_RECENT_DISPATCH
            && self.rows.len() <= self.retained_total as usize
            && self.head_sequence >= retained
            && (retained != 0 || self.head_sequence == 0)
            && self.next_sequence <= self.head_sequence
            && self.more == (self.next_sequence < self.head_sequence)
            && (!self.more || !self.rows.is_empty())
            && (!self.gap || !self.more)
            && self.rows.first().is_none_or(|row| row.sequence >= oldest)
            && self
                .rows
                .last()
                .map_or(self.next_sequence == self.head_sequence, |row| {
                    row.sequence == self.next_sequence
                })
            && self.rows.iter().all(DispatchEventRow::valid)
            && self
                .rows
                .windows(2)
                .all(|pair| pair[0].sequence.checked_add(1) == Some(pair[1].sequence))
    }
}

/// A durable source-position disposition from the owner's terminal prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalRow {
    pub position: FeedCursor,
    pub finding_id: String,
    pub record_digest: Option<String>,
    pub disposition: TerminalDisposition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum TerminalDisposition {
    Notice,
    Dropped,
    Withdrawn,
    Failed,
    Verdict {
        reference: TerminalVerdictRef,
    },
    Grouped {
        representative: String,
        reference: Option<TerminalVerdictRef>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalVerdictRef {
    pub sequence: u64,
    pub verdict_digest: String,
}

impl TerminalRow {
    fn valid(&self) -> bool {
        let reference_valid = |reference: &TerminalVerdictRef| {
            reference.sequence > 0 && digest_hex(&reference.verdict_digest)
        };
        let disposition_valid = match &self.disposition {
            TerminalDisposition::Verdict { reference } => {
                self.record_digest.is_some() && reference_valid(reference)
            }
            TerminalDisposition::Grouped {
                representative,
                reference,
            } => {
                uuid_v4(representative)
                    && representative != &self.finding_id
                    && reference.as_ref().is_none_or(reference_valid)
            }
            _ => true,
        };
        self.position.valid()
            && !self.finding_id.is_empty()
            && self.finding_id.len() <= MAX_LABEL_BYTES
            && self.record_digest.as_deref().is_none_or(digest_hex)
            && disposition_valid
    }
}

/// Honest owner status: queued work is not a running model or a verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxPage {
    pub owner_epoch: String,
    pub source_current: bool,
    pub coverage_gap: bool,
    pub skipped_unattributed: u64,
    /// Active incident groups plus ungrouped work and unanswered questions.
    /// A partial journal or stale owner cannot establish this count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_incidents: Option<u32>,
    pub queued: u32,
    pub in_flight: u32,
    pub pending_total: u32,
    pub as_of_unix: i64,
    pub questions: Vec<QuestionRow>,
    #[serde(default)]
    pub recent_answers: Vec<AnswerReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal: Option<DispatchJournalPage>,
    /// Revision of the last row when another page remains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_next: Option<DodQuestionCursor>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub question_gap: bool,
    /// Exact match for the authenticated actor's requested receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<AnswerReceipt>,
    /// Opaque identifier of the currently authorized exact answer scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_scope: Option<String>,
    /// Contiguous terminal source position, independent of routing and journal cursors.
    /// The prefix stops at an open gap and continues behind it once the gap is
    /// historic. The gap itself stays visible in [`Snapshot::dispatcher`]. Until
    /// then exact retained outcomes may be newer than this prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_committed: Option<FeedCursor>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terminal: Vec<TerminalRow>,
}

impl InboxPage {
    pub fn validate(&self) -> Result<(), crate::PortError> {
        let invalid = || crate::PortError::Protocol("invalid DoD inbox".into());
        if !uuid_v4(&self.owner_epoch)
            || self.questions.len() > MAX_QUESTIONS
            || self.open_incidents.is_some_and(|open| {
                !self.source_current
                    || self.coverage_gap
                    || self.skipped_unattributed != 0
                    || u64::from(open)
                        > u64::from(self.queued)
                            + u64::from(self.in_flight)
                            + u64::from(self.pending_total)
            })
            || self.pending_total > 256
            || self.pending_total < self.questions.len() as u32
            || (!self.source_current && !self.questions.is_empty())
        {
            return Err(invalid());
        }
        if self.recent_answers.len() > MAX_RECENT_ANSWERS
            || self.recent_answers.iter().any(|receipt| {
                receipt.validate().is_err()
                    || receipt.request.ticket.owner_epoch != self.owner_epoch
            })
        {
            return Err(invalid());
        }
        if self.journal.as_ref().is_some_and(|page| !page.valid()) {
            return Err(invalid());
        }
        if self
            .answer_scope
            .as_deref()
            .is_some_and(|scope| !digest_hex(scope))
            || self
                .terminal_committed
                .as_ref()
                .is_some_and(|cursor| !cursor.valid())
            || self.terminal.len() > MAX_RECENT_DISPATCH
            || self.terminal.iter().any(|row| !row.valid())
            || (!self.coverage_gap
                && self
                    .terminal
                    .last()
                    .is_some_and(|row| self.terminal_committed.as_ref() != Some(&row.position)))
        {
            return Err(invalid());
        }
        if self.question_next.as_ref().is_some_and(|next| {
            !next.valid()
                || next.owner_epoch != self.owner_epoch
                || self
                    .questions
                    .last()
                    .is_none_or(|row| row.ticket.revision != next.revision)
        }) || self.receipt.as_ref().is_some_and(|receipt| {
            receipt.validate().is_err() || receipt.request.ticket.owner_epoch != self.owner_epoch
        }) {
            return Err(invalid());
        }
        let mut previous_revision = 0;
        for row in &self.questions {
            if !row.ticket.valid()
                || row.ticket.owner_epoch != self.owner_epoch
                || row.ticket.revision <= previous_revision
                || row.asked_unix > self.as_of_unix
                || row.expires_unix < self.as_of_unix
                || !matches!(
                    row.severity.as_str(),
                    "info" | "low" | "medium" | "high" | "critical"
                )
                || row.sensor.is_empty()
                || row.sensor.len() > 64
                || !row
                    .sensor
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err(invalid());
            }
            previous_revision = row.ticket.revision;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerRequest {
    pub request_id: String,
    pub ticket: QuestionTicket,
    pub answer: TriageAnswer,
}

impl AnswerRequest {
    pub fn validate(&self) -> Result<(), crate::PortError> {
        if !uuid_v4(&self.request_id) || !self.ticket.valid() {
            return Err(crate::PortError::Protocol("invalid DoD answer".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerDisposition {
    SkippedCurrentTriage,
    TriageQueued,
    TriageNotQueued,
}

/// A durable receipt for an operator's triage-routing answer only.
/// It does not claim that a model ran or any defense was executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerReceipt {
    pub request: AnswerRequest,
    pub accepted_unix: i64,
    pub disposition: AnswerDisposition,
}

impl AnswerReceipt {
    pub fn validate(&self) -> Result<(), crate::PortError> {
        self.request.validate()?;
        let valid = match self.request.answer {
            TriageAnswer::AllowCurrent | TriageAnswer::TreatAsLow => {
                self.disposition == AnswerDisposition::SkippedCurrentTriage
            }
            TriageAnswer::TreatNormally => {
                self.disposition != AnswerDisposition::SkippedCurrentTriage
            }
        };
        if !valid {
            return Err(crate::PortError::Protocol(
                "invalid DoD answer receipt".into(),
            ));
        }
        Ok(())
    }
}

/// Read-only model annotation, never a human approval or defense result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictRow {
    pub sequence: u64,
    pub finding_id: String,
    pub record_digest: String,
    pub verdict_digest: String,
    pub classification: String,
    pub severity: String,
    pub suggested_response: Option<String>,
    pub rationale: String,
    pub model: Option<String>,
    pub created_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictPage {
    pub state: ReadState,
    /// None when chain verification failed. Counts only retained records.
    pub retained_total: Option<u64>,
    pub rows: Vec<VerdictRow>,
    /// The exact oldest displayed record, when older retained rows exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<VerdictCursor>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_lost: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerdictCursor {
    pub sequence: u64,
    pub verdict_digest: String,
}

impl VerdictCursor {
    fn valid(&self) -> bool {
        self.sequence > 0 && digest_hex(&self.verdict_digest)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SensorRow {
    pub id: String,
    pub state: SensorState,
    pub last_ok_unix: Option<i64>,
    pub readings: u64,
    pub errors: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub readings_reported: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub errors_reported: bool,
    pub reason: Option<String>,
    /// Absent when the producer or host predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<SensorDetail>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeCounters {
    pub connected: u64,
    pub events: u64,
    pub dropped: u64,
    pub rejected: u64,
    pub decode_errors: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported: Option<ProbeCounterPresence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeCounterPresence {
    pub connected: bool,
    pub events: bool,
    pub dropped: bool,
    pub rejected: bool,
    pub decode_errors: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageState {
    Available,
    Fresh,
    NotDetected,
    Disabled,
    Missing,
    Unsupported,
    Degraded,
    Stale,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandlockState {
    FullyEnforced,
    PartiallyEnforced,
    NotEnforced,
    Failed,
    #[serde(other)]
    Unknown,
}

/// Producer-reported collection coverage and Sentinel sandbox state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthCoverage {
    pub filesystem: CoverageState,
    pub advisory_db: CoverageState,
    pub docker_cgroupfs: CoverageState,
    pub ipc_listener: CoverageState,
    pub landlock: LandlockState,
    pub landlock_requested_abi: Option<u32>,
    pub landlock_effective_abi: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingBasis {
    Observed,
    Correlated,
    Inferred,
    #[serde(other)]
    Unknown,
}

/// Live cgroup observation and optional recent rule readback. The target
/// digest commits to the source boot, absolute scope and kernel id. This
/// gives no assurance about IPC, files, inherited handles or traffic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveContainment {
    pub target_digest: String,
    pub observed_unix: i64,
    pub freeze_requested: Option<bool>,
    pub kernel_frozen: Option<bool>,
    /// Marker presence only. Neither its presence nor absence settles
    /// ownership of the freeze bit or the result of a release request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warden_marker_present: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warden_hold_checked_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warden_thaw_at_unix: Option<i64>,
    pub network_observed_unix: Option<i64>,
    pub network_generation: Option<u32>,
    pub network_ingress: Option<bool>,
    pub network_egress: Option<bool>,
}

/// Maximum interval between a live observation and the host snapshot.
pub const MAX_CONTAINMENT_AGE_SECS: u64 = 30;

impl LiveContainment {
    fn valid(&self, finding: &FindingRow, as_of: i64) -> bool {
        let current = |time| {
            (finding.observed_unix..=as_of).contains(&time)
                && time >= 0
                && as_of.abs_diff(time) <= MAX_CONTAINMENT_AGE_SECS
        };
        let has_rule = self.network_ingress.is_some() || self.network_egress.is_some();
        digest_hex(&self.target_digest)
            && !finding.scope_obfuscated
            && finding.record_digest.is_some()
            && finding.instance.is_some()
            && finding.sensor.is_some()
            && uuid_v4(&finding.id)
            && current(self.observed_unix)
            && match (self.warden_hold_checked_unix, self.warden_thaw_at_unix) {
                (Some(checked), Some(deadline)) => {
                    self.warden_marker_present == Some(true)
                        && self.freeze_requested == Some(true)
                        && current(checked)
                        && checked <= self.observed_unix
                        && as_of.abs_diff(checked) <= harw_types::dod_audit::MAX_TIMED_HOLD_AGE_SECS
                        && deadline > as_of
                }
                (None, None) => true,
                _ => false,
            }
            && self.network_generation.is_some() == has_rule
            && self.network_observed_unix.is_some() == has_rule
            && self
                .network_observed_unix
                .is_none_or(|time| current(time) && time <= self.observed_unix)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingRow {
    pub id: String,
    pub rule: String,
    pub severity: String,
    pub observed_unix: i64,
    pub summary: String,
    /// Export cursor position when the producer supports it.
    pub instance: Option<String>,
    pub sequence: Option<u64>,
    #[serde(default)]
    pub scope_obfuscated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<FindingBasis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub containment: Option<LiveContainment>,
    /// Absent when the host did not check it. A checked but unknown
    /// attribution is present with empty fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<FindingAttribution>,
    /// Absent unless requested, and on older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<FindingOrigin>,
}

mod assigned;
mod attribution;
pub mod containment_plan;
mod dispatcher;
mod history;
pub mod incident;
mod origin;
mod overview;
mod sensor;
mod severity;
mod wake;
pub use assigned::{
    AssignedAnalysis, AssignedAssessment, AssignedAssessmentState, AssignedCandidate,
    AssignedCandidateState, AssignedCheck, AssignedCheckState, AssignedChecks, AssignedEvidence,
    AssignedIncident, AssignedIncidentDetail, AssignedLink, AssignedLinkKind, AssignedLinks,
    AssignedOperation, AssignedPlan, AssignedPreserved, AssignedPrior, AssignedRecovery,
    AssignedReference, AssignedReview, AssignedWork, AssignmentAdvice, CandidateProgress,
    MAX_ASSIGNED_INCIDENTS, MAX_ASSIGNED_REVIEWS, MAX_DETAIL_EVIDENCE, MAX_PRIOR_DECISIONS,
    MAX_PRIOR_PREFERENCES, MAX_WORK_CHECKS, MAX_WORK_EVIDENCE, MAX_WORK_LINKS, PriorDecision,
    ReviewedPreference, WORK_REFERENCE_CHARS,
};
pub use attribution::{FindingAttribution, FindingCgroup, FindingProcess};
pub use dispatcher::{
    DispatcherGap, DispatcherGapReason, DispatcherState, DispatcherStop, DispatcherView,
};
pub use history::{
    HistoryCursor, HistoryPage, HistoryRequest, IncidentEntry, IncidentKind, IncidentOutcome,
    MAX_ENTRY_FINDINGS, MAX_HISTORY_CURSOR_BYTES, MAX_HISTORY_ROWS,
};
pub use origin::{
    FindingOrigin, MAX_ORIGIN_FACTS, OriginCertainty, OriginFact, OriginKind, OriginReason,
};
pub use overview::{
    MAX_OVERVIEW_PEERS, OverviewReply, OverviewRequest, OverviewScope, OverviewSummary,
};
pub use sensor::{
    MAX_CAPABILITY_BYTES, MAX_SENSOR_HISTORY, SensorDetail, SensorFamily, SensorProvenance,
    SensorTransition,
};
pub use severity::SeverityCounts;
pub use wake::{MAX_WAKE_MESSAGE_BYTES, MAX_WAKE_TTL_SECS, WakeReply, WakeRequest};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Current incident guidance. Never grants answer or enforcement authority.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<AssignedIncident>,
    /// Read-only context of these assignments. An unreadable entry is left out.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "assigned::readable"
    )]
    pub assigned_details: Vec<AssignedIncidentDetail>,
    pub as_of_unix: i64,
    pub source: ExportSource,
    pub installed: bool,
    pub warden: WardenState,
    pub health: ReadState,
    /// Exact producer schema when the host identified it. Absent on older
    /// endpoints and when no valid producer header was available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_schema_version: Option<u32>,
    pub health_written_unix: Option<i64>,
    pub health_stale: Option<bool>,
    pub sensors: Vec<SensorRow>,
    /// Expected Sentinel rows from the configured roster before polling.
    /// Unavailable on stale, incomplete and unverified exports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sensors: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub sensors_truncated: bool,
    pub probes: Option<ProbeCounters>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<HealthCoverage>,
    pub findings_state: ReadState,
    /// False for truncated/rotated tails or a bounded recent page.
    pub findings_complete: bool,
    /// Exact retained rows when the verified, stable export was fully read.
    /// This can exceed the recent page. Truncation leaves the count unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings_retained_total: Option<u64>,
    /// Distribution at the same stable read as the retained total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings_retained_severity: Option<SeverityCounts>,
    /// Separate, volatile application observations from the local Unix host.
    /// Absence means unavailable. Remote snapshots never include this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application: Option<ApplicationWindow>,
    /// Historical Escalator outcomes from the independent verified export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defense_audit: Option<harw_types::dod_audit::DefenseAudit>,
    /// An installed export could not be opened or verified.
    #[serde(default, skip_serializing_if = "is_false")]
    pub defense_audit_unreadable: bool,
    /// A descriptor-verified empty export, independently of Sentinel health.
    #[serde(default, skip_serializing_if = "is_false")]
    pub verified_empty: bool,
    /// Gateway owner's current read-only status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_status: Option<String>,
    /// What the dispatcher does now and its newest gap. Absent on older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatcher: Option<DispatcherView>,
    pub findings: Vec<FindingRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdicts: Option<VerdictPage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_head: Option<FeedCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed: Option<FeedPage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox: Option<InboxPage>,
    /// One requested page of older incidents. Absent on older hosts and when
    /// the owner keeps no history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<HistoryPage>,
}

/// Availability and recency of the independent journal projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefenseAuditState {
    Missing,
    Invalid,
    Stale,
    Verified,
}

impl Snapshot {
    /// Assess recency against the caller's observation window. Older audit
    /// history remains visible because the publisher writes on journal activity.
    #[must_use]
    pub fn defense_audit_state(&self, max_age: std::time::Duration) -> DefenseAuditState {
        if self.defense_audit_unreadable {
            return DefenseAuditState::Invalid;
        }
        let Some(audit) = &self.defense_audit else {
            return DefenseAuditState::Missing;
        };
        if !audit.validate_at(self.as_of_unix) {
            return DefenseAuditState::Invalid;
        }
        let age_secs = self.as_of_unix.abs_diff(audit.written_unix);
        if std::time::Duration::from_secs(age_secs) > max_age {
            DefenseAuditState::Stale
        } else {
            DefenseAuditState::Verified
        }
    }

    /// Check bounds and state consistency at both ends of the wire.
    pub fn validate(&self) -> Result<(), crate::PortError> {
        if !assigned::valid(self)
            || (self.defense_audit_unreadable && self.defense_audit.is_some())
            || self.application.as_ref().is_some_and(|window| {
                !window.valid(self.as_of_unix) || !application::valid_links(window, self)
            })
            || self
                .defense_audit
                .as_ref()
                .is_some_and(|audit| !audit.validate_at(self.as_of_unix))
            || self
                .owner_status
                .as_deref()
                .is_some_and(|status| !label(status))
            || self.dispatcher.as_ref().is_some_and(|view| !view.valid())
            || self.history.as_ref().is_some_and(|page| !page.valid())
            || !self.valid_health()
            || !self.valid_findings()
            || self.verdicts.as_ref().is_some_and(|page| !page.valid())
        {
            return Err(crate::PortError::Protocol("invalid DoD snapshot".into()));
        }
        if let Some(inbox) = &self.inbox {
            if inbox.open_incidents.is_some() && self.source != ExportSource::System {
                return Err(crate::PortError::Protocol(
                    "unverified DoD incident count".into(),
                ));
            }
            inbox.validate()?;
        }
        Ok(())
    }

    /// Validate the page against the exact cursor the caller supplied.
    pub fn validate_replay(&self, request: Option<&FeedRequest>) -> Result<(), crate::PortError> {
        let Some(page) = &self.feed else {
            return Ok(());
        };
        let invalid = || crate::PortError::Protocol("invalid DoD feed continuation".into());
        let after = request.ok_or_else(invalid)?.after.as_ref();
        let Some(first) = page.rows.first() else {
            return if page.next.as_ref() == after
                && !page.more
                && (page.gap || self.feed_head.as_ref() == after)
            {
                Ok(())
            } else {
                Err(invalid())
            };
        };
        if page.next.as_ref() == after || (page.more && page.next == self.feed_head) {
            return Err(invalid());
        }
        if !page.gap
            && match after {
                Some(after) if first.instance.as_deref() == Some(after.instance.as_str()) => {
                    after.sequence.checked_add(1) != first.sequence
                }
                _ => first.sequence != Some(1),
            }
        {
            return Err(invalid());
        }
        if !page.gap && !page.more && page.next != self.feed_head {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn validate_verdict_page(
        &self,
        before: Option<&VerdictCursor>,
    ) -> Result<(), crate::PortError> {
        if self.verdicts.as_ref().is_some_and(|page| {
            (page.cursor_lost && before.is_none())
                || before.is_some_and(|cursor| {
                    page.rows
                        .last()
                        .is_some_and(|row| row.sequence >= cursor.sequence)
                })
        }) {
            return Err(crate::PortError::Protocol(
                "invalid DoD verdict continuation".into(),
            ));
        }
        Ok(())
    }

    fn valid_health(&self) -> bool {
        if let Some(ids) = &self.expected_sensors
            && (self.source != ExportSource::System
                || self.health_schema_version != Some(SCHEMA_V1)
                || self.health_stale != Some(false)
                || !self.health_written_unix.is_some_and(|at| {
                    at > 0
                        && at <= self.as_of_unix
                        && self.as_of_unix.abs_diff(at)
                            <= harw_types::dod_health::MAX_HEALTH_AGE_SECS
                })
                || self.sensors_truncated
                || !harw_types::dod_health::valid_sensor_inventory(ids)
                || self
                    .sensors
                    .iter()
                    .any(|row| ids.binary_search(&row.id).is_err()))
        {
            return false;
        }
        let version_matches_state = match self.health_schema_version {
            None => true,
            Some(0) => false,
            Some(SCHEMA_V1) => self.health == ReadState::Readable,
            Some(_) => matches!(self.health, ReadState::Unreadable | ReadState::Unknown),
        };
        if !version_matches_state {
            return false;
        }
        let attributes_present = self.health_written_unix.is_some() && self.health_stale.is_some();
        if self.health != ReadState::Readable {
            return self.sensors.is_empty()
                && !self.sensors_truncated
                && self.probes.is_none()
                && self.coverage.is_none()
                && self.health_written_unix.is_none()
                && self.health_stale.is_none();
        }
        let mut sensors = std::collections::BTreeSet::new();
        attributes_present
            && (self.coverage.is_none() || self.source == ExportSource::System)
            && self.sensors.len() <= MAX_SENSORS
            && self.sensors.iter().all(|row| {
                label(&row.id)
                    && sensors.insert(&row.id)
                    && row
                        .reason
                        .as_ref()
                        .is_none_or(|reason| reason.len() <= MAX_LABEL_BYTES)
                    && row
                        .detail
                        .as_ref()
                        .is_none_or(|detail| detail.valid(self.source == ExportSource::System))
            })
    }

    fn valid_findings(&self) -> bool {
        let readable = self.findings_state == ReadState::Readable;
        let verified = self.source == ExportSource::System;
        if self.findings_retained_severity.is_some_and(|counts| {
            self.findings_retained_total.is_none()
                || counts.total() != self.findings_retained_total
                || !counts.covers(&self.findings)
        }) {
            return false;
        }
        if self.findings_retained_total.is_some_and(|total| {
            !verified
                || !readable
                || total.min(MAX_FINDINGS as u64) != self.findings.len() as u64
                || self.findings_complete != (total <= MAX_FINDINGS as u64)
        }) {
            return false;
        }
        if !readable && (!self.findings.is_empty() || self.findings_complete) {
            return false;
        }
        if self.verified_empty
            && (!verified
                || self.findings_state == ReadState::Unreadable
                || self.feed_head.is_some()
                || !self.findings.is_empty()
                || self.feed.as_ref().is_some_and(|page| !page.rows.is_empty()))
        {
            return false;
        }
        if (self.feed_head.is_some() || self.feed.is_some()) && (!verified || !readable) {
            return false;
        }
        let valid_observation = |row: &FindingRow| {
            row.containment.as_ref().is_none_or(|sample| {
                verified
                    && self.health_schema_version == Some(SCHEMA_V1)
                    && self.health_stale == Some(false)
                    && self
                        .health_written_unix
                        .is_some_and(|at| at <= self.as_of_unix)
                    && sample.valid(row, self.as_of_unix)
            })
        };
        self.feed_head.as_ref().is_none_or(FeedCursor::valid)
            && self
                .feed
                .as_ref()
                .is_none_or(|page| page.valid() && page.rows.iter().all(valid_observation))
            && self.findings.len() <= MAX_FINDINGS
            && self.findings.iter().all(|row| {
                row.valid()
                    && valid_observation(row)
                    && (verified
                        || (row.basis.is_none()
                            && row.sensor.is_none()
                            && row.record_digest.is_none()
                            && row.attribution.is_none()
                            && row
                                .origin
                                .as_ref()
                                .is_none_or(FindingOrigin::claims_nothing)))
            })
    }
}

fn label(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_LABEL_BYTES && !text.chars().any(char::is_control)
}

impl FindingRow {
    fn valid(&self) -> bool {
        label(&self.id)
            && label(&self.rule)
            && label(&self.severity)
            && self.summary.len() <= MAX_SUMMARY_BYTES
            && self.sensor.as_deref().is_none_or(label)
            && self.record_digest.as_deref().is_none_or(digest_hex)
            && self
                .attribution
                .as_ref()
                .is_none_or(|known| known.valid(self.scope_obfuscated))
            && self.origin.as_ref().is_none_or(FindingOrigin::valid)
            && match (&self.instance, self.sequence) {
                (Some(instance), Some(sequence)) => FeedCursor {
                    instance: instance.clone(),
                    sequence,
                }
                .valid(),
                (None, None) => true,
                _ => false,
            }
    }
}

impl FeedPage {
    fn valid(&self) -> bool {
        if self.rows.len() > MAX_FINDINGS
            || (self.more && self.rows.is_empty())
            || !self.next.as_ref().is_none_or(FeedCursor::valid)
        {
            return false;
        }
        if let Some(last) = self.rows.last() {
            if self.next.as_ref().is_none_or(|next| {
                last.instance.as_deref() != Some(next.instance.as_str())
                    || last.sequence != Some(next.sequence)
            }) {
                return false;
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        if !self.rows.iter().all(|row| {
            row.valid()
                && row.instance.is_some()
                && seen.insert((row.instance.as_deref(), row.sequence))
        }) {
            return false;
        }
        self.gap || self.rows.windows(2).all(|pair| follow(&pair[0], &pair[1]))
    }
}

fn follow(first: &FindingRow, second: &FindingRow) -> bool {
    if first.instance == second.instance {
        first.sequence.and_then(|seq| seq.checked_add(1)) == second.sequence
    } else {
        second.sequence == Some(1)
    }
}

impl VerdictPage {
    fn valid(&self) -> bool {
        if self.state != ReadState::Readable {
            return self.retained_total.is_none()
                && self.rows.is_empty()
                && self.next_before.is_none()
                && !self.cursor_lost;
        }
        if self.rows.len() > MAX_VERDICTS
            || self
                .retained_total
                .is_none_or(|n| n < self.rows.len() as u64)
            || (self.cursor_lost && (!self.rows.is_empty() || self.next_before.is_some()))
            || self.next_before.as_ref().is_some_and(|cursor| {
                !cursor.valid()
                    || self.rows.first().is_none_or(|row| {
                        row.sequence != cursor.sequence
                            || row.verdict_digest != cursor.verdict_digest
                    })
            })
        {
            return false;
        }
        let mut previous = 0;
        self.rows.iter().all(|row| {
            let ordered = row.sequence > previous;
            previous = row.sequence;
            ordered
                && label(&row.finding_id)
                && digest_hex(&row.record_digest)
                && digest_hex(&row.verdict_digest)
                && label(&row.classification)
                && label(&row.severity)
                && row.rationale.len() <= MAX_SUMMARY_BYTES
                && row.suggested_response.as_deref().is_none_or(label)
                && row
                    .model
                    .as_ref()
                    .is_none_or(|model| model.len() <= MAX_LABEL_BYTES)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod assignments;
    mod detail;

    fn empty() -> Snapshot {
        Snapshot {
            as_of_unix: 1,
            source: ExportSource::Unknown,
            installed: false,
            warden: WardenState::Unknown,
            health: ReadState::Missing,
            health_schema_version: None,
            assignments: Vec::new(),
            assigned_details: Vec::new(),
            health_written_unix: None,
            health_stale: None,
            sensors: Vec::new(),
            expected_sensors: None,
            sensors_truncated: false,
            probes: None,
            coverage: None,
            findings_state: ReadState::Missing,
            findings_complete: false,
            findings_retained_total: None,
            findings_retained_severity: None,
            application: None,
            defense_audit: None,
            defense_audit_unreadable: false,
            verified_empty: false,
            owner_status: None,
            dispatcher: None,
            findings: Vec::new(),
            verdicts: None,
            feed_head: None,
            feed: None,
            inbox: None,
            history: None,
        }
    }

    #[test]
    fn inventory_requires_a_current_verified_complete_header() -> Result<(), crate::PortError> {
        let mut snapshot = empty();
        snapshot.expected_sensors = Some(vec!["cpu-0".to_owned()]);
        assert!(snapshot.validate().is_err());
        snapshot.health = ReadState::Readable;
        snapshot.health_schema_version = Some(SCHEMA_V1);
        snapshot.health_written_unix = Some(1);
        snapshot.health_stale = Some(false);
        assert!(snapshot.validate().is_err());
        snapshot.source = ExportSource::System;
        snapshot.validate()?;
        let captured = snapshot.as_of_unix;
        snapshot.as_of_unix = 122;
        assert!(snapshot.validate().is_err());
        snapshot.as_of_unix = captured;
        snapshot.health_stale = Some(true);
        assert!(snapshot.validate().is_err());
        snapshot.health_stale = Some(false);
        snapshot.sensors_truncated = true;
        assert!(snapshot.validate().is_err());
        Ok(())
    }

    #[test]
    fn application_rows_are_closed_ordered_bounded_and_independent() -> Result<(), crate::PortError>
    {
        let row = |sequence| ApplicationObservation {
            sequence,
            observed_unix: 1,
            event: ApplicationEvent::TerminalOpened,
            binding: None,
        };
        let mut snapshot = empty();
        snapshot.application = Some(ApplicationWindow {
            host_epoch: 9,
            dropped: 1,
            rows: vec![row(2), row(3)],
        });
        snapshot.validate()?;
        for rows in [
            vec![row(0)],
            vec![row(3)],
            vec![row(2), row(2)],
            vec![row(1), row(3)],
            vec![ApplicationObservation {
                observed_unix: 2,
                ..row(1)
            }],
            (1..=65).map(row).collect(),
        ] {
            snapshot.application = Some(ApplicationWindow {
                host_epoch: 9,
                dropped: 1,
                rows,
            });
            assert!(snapshot.validate().is_err());
        }
        assert!(
            serde_json::from_str::<ApplicationObservation>(
                r#"{"sequence":1,"observed_unix":1,"event":"terminal_opened","argv":[]}"#,
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn live_projection_keeps_dimensions_independent_and_rejects_stale_or_unverified_data()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut snapshot = empty();
        snapshot.source = ExportSource::System;
        snapshot.health = ReadState::Readable;
        snapshot.health_schema_version = Some(SCHEMA_V1);
        snapshot.health_written_unix = Some(49);
        snapshot.health_stale = Some(false);
        snapshot.findings_state = ReadState::Readable;
        snapshot.as_of_unix = 50;
        snapshot.findings_complete = true;
        snapshot.findings_retained_total = Some(1);
        let sample = LiveContainment {
            target_digest: "cd".repeat(32),
            observed_unix: 49,
            freeze_requested: Some(true),
            kernel_frozen: Some(false),
            warden_marker_present: None,
            network_observed_unix: Some(20),
            warden_hold_checked_unix: None,
            warden_thaw_at_unix: None,
            network_generation: Some(4),
            network_ingress: Some(true),
            network_egress: None,
        };
        snapshot.findings.push(FindingRow {
            id: "919e0f2a-e61c-4330-b937-2ff06d707dce".into(),
            instance: Some("0b4dac99-8300-42da-bb65-c44740a638d4".into()),
            sequence: Some(1),
            sensor: Some("exec".into()),
            rule: "exec".into(),
            severity: "high".into(),
            summary: "evidence".into(),
            observed_unix: 1,
            scope_obfuscated: false,
            basis: Some(FindingBasis::Observed),
            record_digest: Some("ab".repeat(32)),
            containment: Some(sample),
            attribution: None,
            origin: None,
        });
        snapshot.validate()?;
        assert_eq!(
            serde_json::from_slice::<Snapshot>(&serde_json::to_vec(&snapshot)?)?,
            snapshot
        );
        for mutation in 0..8 {
            let mut changed = snapshot.clone();
            let row = changed.findings.first_mut().ok_or("missing finding")?;
            let live = row.containment.as_mut().ok_or("missing observation")?;
            match mutation {
                0 => changed.source = ExportSource::Unverified,
                1 => changed.health_stale = Some(true),
                2 => changed.findings_retained_total = Some(2),
                3 => row.scope_obfuscated = true,
                4 => live.observed_unix = 51,
                5 => live.network_observed_unix = Some(19),
                6 => live.network_generation = None,
                _ => live.target_digest = String::new(),
            }
            assert!(changed.validate().is_err());
        }
        Ok(())
    }

    #[test]
    fn health_schema_is_optional_for_legacy_snapshots() -> Result<(), Box<dyn std::error::Error>> {
        let mut readable = empty();
        readable.health = ReadState::Readable;
        readable.health_written_unix = Some(1);
        readable.health_stale = Some(false);
        let legacy = serde_json::to_value(&readable)?;
        assert!(legacy.get("health_schema_version").is_none());
        assert_eq!(
            serde_json::from_value::<Snapshot>(legacy.clone())?,
            readable
        );
        readable.validate()?;

        readable.health_schema_version = Some(SCHEMA_V1);
        let mut current = serde_json::to_value(&readable)?;
        assert_eq!(current["health_schema_version"], SCHEMA_V1);
        readable.validate()?;
        if let Some(fields) = current.as_object_mut() {
            fields.remove("health_schema_version");
        }
        assert_eq!(current, legacy);
        Ok(())
    }

    #[test]
    fn future_health_schema_does_not_authorize_health_evidence()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut snapshot = empty();
        snapshot.health_schema_version = Some(2);
        snapshot.health = ReadState::Unreadable;
        snapshot.source = ExportSource::System;
        snapshot.findings_state = ReadState::Readable;
        snapshot.findings_complete = true;
        snapshot.verified_empty = true;
        snapshot.validate()?;
        let decoded: Snapshot = serde_json::from_value(serde_json::to_value(&snapshot)?)?;
        assert_eq!(decoded.health_schema_version, Some(2));
        assert!(decoded.verified_empty);
        snapshot.health_written_unix = Some(1);
        snapshot.health_stale = Some(false);
        assert!(snapshot.validate().is_err());
        snapshot.health = ReadState::Readable;
        assert!(snapshot.validate().is_err());
        snapshot.health_schema_version = Some(0);
        assert!(snapshot.validate().is_err());
        Ok(())
    }

    #[test]
    fn defense_audit_absence_and_refusal_remain_distinct_on_the_wire() {
        let age = std::time::Duration::from_secs(30);
        let mut snapshot = empty();
        assert_eq!(
            snapshot.defense_audit_state(age),
            DefenseAuditState::Missing
        );
        snapshot.defense_audit_unreadable = true;
        assert!(snapshot.validate().is_ok());
        assert_eq!(
            snapshot.defense_audit_state(age),
            DefenseAuditState::Invalid
        );
        snapshot.defense_audit = Some(harw_types::dod_audit::DefenseAudit::capture(
            1,
            false,
            Vec::new(),
        ));
        assert!(snapshot.validate().is_err());
    }

    #[test]
    fn partial_audit_age_uses_publication_and_keeps_the_recorded_outcome() {
        use harw_types::dod_audit::{DefenseAction, DefenseAudit, DefenseAuditRow, DefenseOutcome};

        let mut snapshot = empty();
        let age = std::time::Duration::from_secs(30);
        let row = DefenseAuditRow {
            record_digest: harw_types::ContentDigest::of(b"synthetic finding"),
            issued_unix: 1,
            action: DefenseAction::Freeze,
            outcome: DefenseOutcome::RecordedExecution,
        };
        let report = DefenseAudit::capture(5, true, vec![row]);
        snapshot.defense_audit = Some(report.clone());
        snapshot.as_of_unix = 35;
        assert!(snapshot.validate().is_ok());
        assert_eq!(
            snapshot.defense_audit_state(age),
            DefenseAuditState::Verified
        );
        snapshot.as_of_unix = 36;
        assert_eq!(snapshot.defense_audit_state(age), DefenseAuditState::Stale);
        assert!(report.truncated);
        assert_eq!(snapshot.defense_audit, Some(report));
    }

    #[test]
    fn defense_audit_rejects_an_observation_of_the_opposite_action() {
        use harw_types::dod_audit::{DefenseAction, DefenseAudit, DefenseAuditRow, DefenseOutcome};

        let mut snapshot = empty();
        let age = std::time::Duration::from_secs(30);
        for (action, outcome) in [
            (DefenseAction::Freeze, DefenseOutcome::ObservedThawed),
            (DefenseAction::Thaw, DefenseOutcome::ObservedFrozen),
        ] {
            let row = DefenseAuditRow {
                record_digest: harw_types::ContentDigest::of(b"synthetic finding"),
                issued_unix: 1,
                action,
                outcome,
            };
            snapshot.defense_audit = Some(DefenseAudit::capture(1, false, vec![row]));
            assert_eq!(
                snapshot.defense_audit_state(age),
                DefenseAuditState::Invalid
            );
            assert!(snapshot.validate().is_err());
        }
    }

    #[test]
    fn unavailable_is_not_an_empty_verified_success() {
        let mut snapshot = empty();
        assert!(snapshot.validate().is_ok());
        snapshot.findings_complete = true;
        assert!(snapshot.validate().is_err());
        snapshot.findings_complete = false;
        snapshot.health_stale = Some(false);
        assert!(snapshot.validate().is_err());
    }

    #[test]
    fn answer_ticket_and_request_are_strict() {
        let ticket = QuestionTicket {
            owner_epoch: "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b".into(),
            finding_id: "a1b2c3d4-e5f6-4a7b-9c8d-0e1f2a3b4c5d".into(),
            record_digest: "ab".repeat(32),
            revision: 1,
        };
        let request = AnswerRequest {
            request_id: ticket.finding_id.clone(),
            ticket,
            answer: TriageAnswer::TreatNormally,
        };
        assert!(request.validate().is_ok());
        let mut changed = request.clone();
        changed.ticket.revision = 0;
        assert!(changed.validate().is_err());
        let receipt = AnswerReceipt {
            request,
            accepted_unix: 1,
            disposition: AnswerDisposition::SkippedCurrentTriage,
        };
        assert!(receipt.validate().is_err());
    }

    #[test]
    fn question_paging_and_exact_receipt_queries_require_inbox() {
        let selector = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b".to_owned();
        let mut request = SnapshotRequest {
            question_after: Some(DodQuestionCursor {
                owner_epoch: selector.clone(),
                revision: 1,
            }),
            receipt_request_id: Some(selector),
            ..SnapshotRequest::default()
        };
        assert!(request.validate().is_err());
        request.include_inbox = true;
        assert!(request.validate().is_ok());
        if let Some(cursor) = &mut request.question_after {
            cursor.revision = 0;
        }
        assert!(request.validate().is_err());
    }

    #[test]
    fn replay_cannot_skip_a_contiguous_boundary_or_advertise_a_repeated_cursor() {
        let pos = |sequence| FeedCursor {
            instance: "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b".into(),
            sequence,
        };
        let row = |position: FeedCursor| FindingRow {
            id: "finding".into(),
            rule: "rule".into(),
            severity: "low".into(),
            observed_unix: 1,
            summary: "evidence".into(),
            instance: Some(position.instance),
            sequence: Some(position.sequence),
            scope_obfuscated: false,
            basis: None,
            sensor: None,
            record_digest: None,
            containment: None,
            attribution: None,
            origin: None,
        };
        let request = FeedRequest {
            after: Some(pos(4)),
        };
        let mut snapshot = empty();
        snapshot.feed_head = Some(pos(7));
        snapshot.feed = Some(FeedPage {
            gap: false,
            more: true,
            next: Some(pos(5)),
            rows: vec![row(pos(5))],
        });
        assert!(snapshot.validate_replay(Some(&request)).is_ok());
        let page = snapshot.feed.as_mut().unwrap();
        page.rows = vec![row(pos(6))];
        page.next = Some(pos(6));
        assert!(snapshot.validate_replay(Some(&request)).is_err());
        let page = snapshot.feed.as_mut().unwrap();
        page.gap = true;
        assert!(snapshot.validate_replay(Some(&request)).is_ok());
        snapshot.feed.as_mut().unwrap().next = Some(pos(4));
        assert!(snapshot.validate_replay(Some(&request)).is_err());
    }

    #[test]
    fn journal_cursor_requires_inbox_and_exact_epoch() {
        let mut request = SnapshotRequest {
            journal_after: Some(DispatchJournalCursor {
                owner_epoch: "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b".into(),
                sequence: 0,
            }),
            ..SnapshotRequest::default()
        };
        assert!(request.validate().is_err());
        request.include_inbox = true;
        assert!(request.validate().is_ok());
        if let Some(cursor) = &mut request.journal_after {
            cursor.owner_epoch = "other".into();
        }
        assert!(request.validate().is_err());
    }

    #[test]
    fn journal_pages_reject_skips_and_invalid_claims() {
        let row = |sequence| DispatchEventRow {
            sequence,
            at_unix: 1,
            kind: DispatchEventKind::SourceGap,
            finding_id: None,
            job_id: None,
            related_job_id: None,
            incident_id: None,
            detail: Some("cursor-gap".into()),
            severity: None,
        };
        let mut page = DispatchJournalPage {
            retained_total: 3,
            head_sequence: 3,
            next_sequence: 2,
            gap: false,
            more: true,
            rows: vec![row(1), row(2)],
        };
        assert!(page.valid());
        page.rows[0].sequence = 2;
        assert!(!page.valid());
        page.rows[0].sequence = 1;
        page.gap = true;
        assert!(!page.valid());
        page.gap = false;
        page.more = false;
        assert!(!page.valid());
    }

    #[test]
    fn request_cannot_select_another_tenant() {
        assert!(serde_json::from_str::<SnapshotRequest>(r#"{"tenant":"other"}"#).is_err());
        assert!(serde_json::from_str::<SnapshotRequest>("{}").is_ok());
        assert_eq!(
            serde_json::to_value(SnapshotRequest::default()).ok(),
            Some(serde_json::json!({}))
        );
    }
}
