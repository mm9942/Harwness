//! Mobile DoD projection and separately granted exact operator answers.
//! No generic command, local fallback, or privileged execution path.
use crate::{MobileCore, MobileDodSeverityCounts, MobileError};
use harw_protocol::{dod, session_wire::features};

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodSensor {
    pub id: String,
    pub state: String,
    pub last_ok_unix: Option<i64>,
    pub readings: Option<u64>,
    pub errors: Option<u64>,
    pub reason: Option<String>,
    /// None when the connected host does not report it.
    #[uniffi(default = None)]
    pub detail: Option<MobileDodSensorDetail>,
}

/// One change of a sensor's health at the Sentinel.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodSensorTransition {
    pub at_unix: i64,
    pub state: String,
    pub reason: Option<String>,
}

/// What the Sentinel knows about a sensor. None in any field is unknown,
/// never zero or "no". Family and provenance are stable keys, not UI text.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodSensorDetail {
    pub family: Option<String>,
    pub capability: Option<String>,
    pub configured: Option<bool>,
    pub provenance: Option<String>,
    pub last_poll_unix: Option<i64>,
    pub dropped: Option<u64>,
    /// Newest health changes, oldest first. Not a sampled time series.
    pub history: Option<Vec<MobileDodSensorTransition>>,
}

impl From<dod::SensorDetail> for MobileDodSensorDetail {
    fn from(detail: dod::SensorDetail) -> Self {
        Self {
            family: detail.family.map(|family| sensor_family(family).into()),
            capability: detail.capability,
            configured: detail.configured,
            provenance: detail
                .provenance
                .map(|source| sensor_provenance(source).into()),
            last_poll_unix: detail.last_poll_unix,
            dropped: detail.dropped,
            history: detail.history.map(|rows| {
                rows.into_iter()
                    .map(|row| MobileDodSensorTransition {
                        at_unix: row.at_unix,
                        state: sensor_state(row.state).into(),
                        reason: row.reason,
                    })
                    .collect()
            }),
        }
    }
}

/// Server-verified attribution of a finding at its observation. None in a
/// field is an explicit unknown. A uid of zero is root.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodFindingAttribution {
    pub uid: Option<u32>,
    pub pid: Option<u32>,
    pub command: Option<String>,
    pub cgroup_kid: Option<u64>,
    /// Commitment to boot, scope and kernel id. The path is not disclosed.
    pub cgroup_digest: Option<String>,
    /// Process start in nanoseconds since boot. None is unknown.
    #[uniffi(default = None)]
    pub start_boottime_ns: Option<u64>,
}

impl From<dod::FindingAttribution> for MobileDodFindingAttribution {
    fn from(known: dod::FindingAttribution) -> Self {
        let (pid, command, start_boottime_ns) =
            known.process.map_or((None, None, None), |process| {
                (Some(process.pid), process.comm, process.start_boottime_ns)
            });
        let (cgroup_kid, cgroup_digest) = known
            .cgroup
            .map(|cgroup| (cgroup.kernel_id, cgroup.target_digest))
            .unzip();
        Self {
            uid: known.uid,
            pid,
            command,
            cgroup_kid,
            cgroup_digest,
            start_boottime_ns,
        }
    }
}

/// Read-only, independently timed observations. Missing rule or freezer
/// evidence is unknown. A defense journal entry cannot populate this record.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodContainment {
    pub target_digest: String,
    pub observed_unix: i64,
    pub freeze_requested: Option<bool>,
    pub kernel_frozen: Option<bool>,
    pub warden_marker_present: Option<bool>,
    pub warden_hold_checked_unix: Option<i64>,
    pub warden_thaw_at_unix: Option<i64>,
    pub network_observed_unix: Option<i64>,
    pub network_generation: Option<u32>,
    pub network_ingress: Option<bool>,
    pub network_egress: Option<bool>,
}

impl From<dod::LiveContainment> for MobileDodContainment {
    fn from(sample: dod::LiveContainment) -> Self {
        Self {
            target_digest: sample.target_digest,
            observed_unix: sample.observed_unix,
            freeze_requested: sample.freeze_requested,
            kernel_frozen: sample.kernel_frozen,
            warden_marker_present: sample.warden_marker_present,
            warden_hold_checked_unix: sample.warden_hold_checked_unix,
            warden_thaw_at_unix: sample.warden_thaw_at_unix,
            network_observed_unix: sample.network_observed_unix,
            network_generation: sample.network_generation,
            network_ingress: sample.network_ingress,
            network_egress: sample.network_egress,
        }
    }
}

/// One fact about where a report comes from. Kind, certainty and reason are
/// stable keys, not UI text.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodOriginFact {
    pub kind: String,
    /// Untrusted plain text. None exactly when the certainty is "unknown", and
    /// then `reason` says why.
    pub value: Option<String>,
    pub certainty: String,
    pub reason: Option<String>,
}

/// What the server established about the source of a report. None in a total
/// is unknown, never zero.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodOrigin {
    pub facts: Vec<MobileDodOriginFact>,
    pub first_seen_unix: Option<i64>,
    pub occurrences: Option<u64>,
}

impl From<dod::FindingOrigin> for MobileDodOrigin {
    fn from(origin: dod::FindingOrigin) -> Self {
        Self {
            facts: origin
                .facts
                .into_iter()
                .map(|fact| MobileDodOriginFact {
                    kind: origin_kind(fact.kind).into(),
                    value: fact.value,
                    certainty: origin_certainty(fact.certainty).into(),
                    reason: fact.reason.map(|reason| origin_reason(reason).into()),
                })
                .collect(),
            first_seen_unix: origin.first_seen_unix,
            occurrences: origin.occurrences,
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodFinding {
    pub id: String,
    pub rule: String,
    pub severity: String,
    pub observed_unix: i64,
    pub summary: String,
    pub instance: Option<String>,
    pub sequence: Option<u64>,
    pub scope_obfuscated: bool,
    pub basis: Option<String>,
    pub sensor: Option<String>,
    pub record_digest: Option<String>,
    #[uniffi(default = None)]
    pub containment: Option<MobileDodContainment>,
    /// None when the host did not check it, for example on an older or
    /// unverified source. Present with empty fields when it is unknown.
    #[uniffi(default = None)]
    pub attribution: Option<MobileDodFindingAttribution>,
    /// None when an older host does not report it, or when it was left out to
    /// keep the answer small. `attribution` still applies then.
    #[uniffi(default = None)]
    pub origin: Option<MobileDodOrigin>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodProbeCounters {
    pub connected: Option<u64>,
    pub events: Option<u64>,
    pub dropped: Option<u64>,
    pub rejected: Option<u64>,
    pub decode_errors: Option<u64>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodHealthCoverage {
    pub filesystem: String,
    pub advisory_db: String,
    pub docker_cgroupfs: String,
    pub ipc_listener: String,
    pub landlock: String,
    pub requested_abi: Option<u32>,
    pub effective_abi: Option<u32>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodVerdict {
    pub sequence: u64,
    pub finding_id: String,
    pub classification: String,
    pub severity: String,
    pub suggested_response: Option<String>,
    pub rationale: String,
    pub model: Option<String>,
    pub created_unix: i64,
    pub record_digest: String,
    pub verdict_digest: String,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodVerdictPage {
    pub state: String,
    pub retained_total: Option<u64>,
    pub rows: Vec<MobileDodVerdict>,
    pub next_before: Option<MobileDodVerdictCursor>,
    pub cursor_lost: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodVerdictCursor {
    pub sequence: u64,
    pub verdict_digest: String,
}

/// Opaque position issued by the server. It is only returned unchanged.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodHistoryCursor {
    pub position: String,
}

/// None reads the newest page.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodHistoryRequest {
    pub before: Option<MobileDodHistoryCursor>,
}

/// One entry of the server's own history. Kind and outcome are stable keys,
/// not UI text. Only the kind "group" is an incident of the dispatcher.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodIncidentEntry {
    pub id: String,
    pub kind: String,
    /// Number of the dispatcher group.
    pub incident_id: Option<u64>,
    /// None, like severity and summary, when the report is no longer stored.
    pub rule: Option<String>,
    pub severity: Option<String>,
    pub summary: Option<String>,
    pub first_unix: i64,
    pub last_unix: i64,
    /// Counts every report. `findings` can name fewer of them.
    pub reports: u64,
    pub findings: Vec<String>,
    /// None when nothing was recorded.
    pub outcome: Option<String>,
    pub origin: Option<MobileDodOrigin>,
}

impl From<dod::IncidentEntry> for MobileDodIncidentEntry {
    fn from(entry: dod::IncidentEntry) -> Self {
        Self {
            id: entry.id,
            kind: incident_kind(entry.kind).into(),
            incident_id: entry.incident_id,
            rule: entry.rule,
            severity: entry.severity,
            summary: entry.summary,
            first_unix: entry.first_unix,
            last_unix: entry.last_unix,
            reports: entry.reports,
            findings: entry.findings,
            outcome: entry
                .outcome
                .map(|outcome| incident_outcome(outcome).into()),
            origin: entry.origin.map(Into::into),
        }
    }
}

/// One page of older incidents, newest first.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodHistoryPage {
    pub rows: Vec<MobileDodIncidentEntry>,
    /// Continues with older entries. None on the oldest page.
    pub next_before: Option<MobileDodHistoryCursor>,
    /// The requested position is gone. This is the newest page instead.
    pub cursor_lost: bool,
    /// Entries the server keeps now, not every report there ever was.
    pub total: u64,
    pub oldest_unix: Option<i64>,
    /// Damaged lines that were skipped.
    pub unreadable_lines: u64,
    /// False while the history is still being filled or could not be saved.
    pub complete: bool,
}

impl From<dod::HistoryPage> for MobileDodHistoryPage {
    fn from(page: dod::HistoryPage) -> Self {
        Self {
            rows: page.rows.into_iter().map(Into::into).collect(),
            next_before: page.next_before.map(|cursor| MobileDodHistoryCursor {
                position: cursor.as_str().to_owned(),
            }),
            cursor_lost: page.cursor_lost,
            total: page.total,
            oldest_unix: page.oldest_unix,
            unreadable_lines: page.unreadable_lines,
            complete: page.complete,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodCursor {
    pub instance: String,
    pub sequence: u64,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodFeedRequest {
    pub after: Option<MobileDodCursor>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodFeedPage {
    pub gap: bool,
    pub more: bool,
    pub next: Option<MobileDodCursor>,
    pub rows: Vec<MobileDodFinding>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodTicket {
    pub owner_epoch: String,
    pub finding_id: String,
    pub record_digest: String,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodAnswer {
    AllowCurrent,
    TreatAsLow,
    TreatNormally,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodDisposition {
    SkippedCurrentTriage,
    TriageQueued,
    TriageNotQueued,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodAnswerRequest {
    pub request_id: String,
    pub ticket: MobileDodTicket,
    pub answer: MobileDodAnswer,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodAnswerReceipt {
    pub request: MobileDodAnswerRequest,
    pub accepted_unix: i64,
    pub disposition: MobileDodDisposition,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodQuestion {
    pub ticket: MobileDodTicket,
    pub severity: String,
    pub sensor: String,
    pub uid: Option<u32>,
    pub cgroup_kid: Option<u64>,
    pub asked_unix: i64,
    pub expires_unix: i64,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodDispatchEvent {
    pub sequence: u64,
    pub at_unix: i64,
    pub kind: String,
    pub finding_id: Option<String>,
    pub job_id: Option<u64>,
    pub related_job_id: Option<u64>,
    pub incident_id: Option<u64>,
    pub detail: Option<String>,
    pub severity: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodJournalCursor {
    pub owner_epoch: String,
    pub sequence: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodQuestionCursor {
    pub owner_epoch: String,
    pub revision: u64,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodQuery {
    pub include_verdicts: bool,
    pub feed: Option<MobileDodFeedRequest>,
    pub include_inbox: bool,
    pub journal_after: Option<MobileDodJournalCursor>,
    pub question_after: Option<MobileDodQuestionCursor>,
    #[uniffi(default = None)]
    pub verdict_before: Option<MobileDodVerdictCursor>,
    /// Ignored when the server does not support it.
    #[uniffi(default = None)]
    pub history: Option<MobileDodHistoryRequest>,
    /// Ignored without the inbox or when the server does not support it.
    #[uniffi(default = true)]
    pub include_assigned_details: bool,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodJournal {
    pub retained_total: u32,
    pub head_sequence: u64,
    pub next_sequence: u64,
    pub gap: bool,
    pub more: bool,
    pub rows: Vec<MobileDodDispatchEvent>,
}

impl From<dod::DispatchJournalPage> for MobileDodJournal {
    fn from(v: dod::DispatchJournalPage) -> Self {
        Self {
            retained_total: v.retained_total,
            head_sequence: v.head_sequence,
            next_sequence: v.next_sequence,
            gap: v.gap,
            more: v.more,
            rows: v
                .rows
                .into_iter()
                .map(|row| MobileDodDispatchEvent {
                    sequence: row.sequence,
                    at_unix: row.at_unix,
                    kind: match row.kind {
                        dod::DispatchEventKind::Notice => "notice",
                        dod::DispatchEventKind::Queued => "queued",
                        dod::DispatchEventKind::QuestionOpened => "question-opened",
                        dod::DispatchEventKind::QuestionWithdrawn => "question-withdrawn",
                        dod::DispatchEventKind::Dropped => "dropped",
                        dod::DispatchEventKind::Starved => "starved",
                        dod::DispatchEventKind::Grouped => "grouped",
                        dod::DispatchEventKind::Merged => "merged",
                        dod::DispatchEventKind::AnswerSaved => "answer-saved",
                        dod::DispatchEventKind::Unattributed => "unattributed",
                        dod::DispatchEventKind::SourceGap => "source-gap",
                    }
                    .into(),
                    finding_id: row.finding_id,
                    job_id: row.job_id,
                    related_job_id: row.related_job_id,
                    incident_id: row.incident_id,
                    detail: row.detail,
                    severity: row.severity,
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodInbox {
    pub owner_epoch: String,
    pub source_current: bool,
    pub coverage_gap: bool,
    pub skipped_unattributed: u64,
    pub queued: u32,
    pub in_flight: u32,
    pub pending_total: u32,
    pub as_of_unix: i64,
    pub questions: Vec<MobileDodQuestion>,
    pub recent_answers: Vec<MobileDodAnswerReceipt>,
    pub journal: Option<MobileDodJournal>,
    pub question_next: Option<MobileDodQuestionCursor>,
    pub question_gap: bool,
    pub receipt: Option<MobileDodAnswerReceipt>,
    pub answer_scope: Option<String>,
    pub terminal_committed: Option<MobileDodCursor>,
    pub terminal: Vec<MobileDodTerminalRow>,
    #[uniffi(default = None)]
    pub open_incidents: Option<u32>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodTerminalRow {
    pub position: MobileDodCursor,
    pub finding_id: String,
    pub record_digest: Option<String>,
    pub state: String,
    pub representative: Option<String>,
    pub verdict_sequence: Option<u64>,
    pub verdict_digest: Option<String>,
}

impl From<dod::TerminalRow> for MobileDodTerminalRow {
    fn from(row: dod::TerminalRow) -> Self {
        use dod::TerminalDisposition;
        let (state, representative, reference) = match row.disposition {
            TerminalDisposition::Notice => ("notice", None, None),
            TerminalDisposition::Dropped => ("dropped", None, None),
            TerminalDisposition::Withdrawn => ("withdrawn", None, None),
            TerminalDisposition::Failed => ("failed", None, None),
            TerminalDisposition::Verdict { reference } => ("verdict", None, Some(reference)),
            TerminalDisposition::Grouped {
                representative,
                reference,
            } => ("grouped", Some(representative), reference),
        };
        Self {
            position: cursor(row.position),
            finding_id: row.finding_id,
            record_digest: row.record_digest,
            state: state.into(),
            representative,
            verdict_sequence: reference.as_ref().map(|reference| reference.sequence),
            verdict_digest: reference.map(|reference| reference.verdict_digest),
        }
    }
}

impl From<dod::QuestionTicket> for MobileDodTicket {
    fn from(v: dod::QuestionTicket) -> Self {
        Self {
            owner_epoch: v.owner_epoch,
            finding_id: v.finding_id,
            record_digest: v.record_digest,
            revision: v.revision,
        }
    }
}

impl From<MobileDodAnswerRequest> for dod::AnswerRequest {
    fn from(v: MobileDodAnswerRequest) -> Self {
        Self {
            request_id: v.request_id,
            ticket: dod::QuestionTicket {
                owner_epoch: v.ticket.owner_epoch,
                finding_id: v.ticket.finding_id,
                record_digest: v.ticket.record_digest,
                revision: v.ticket.revision,
            },
            answer: match v.answer {
                MobileDodAnswer::AllowCurrent => dod::TriageAnswer::AllowCurrent,
                MobileDodAnswer::TreatAsLow => dod::TriageAnswer::TreatAsLow,
                MobileDodAnswer::TreatNormally => dod::TriageAnswer::TreatNormally,
            },
        }
    }
}

impl From<dod::TriageAnswer> for MobileDodAnswer {
    fn from(answer: dod::TriageAnswer) -> Self {
        match answer {
            dod::TriageAnswer::AllowCurrent => Self::AllowCurrent,
            dod::TriageAnswer::TreatAsLow => Self::TreatAsLow,
            dod::TriageAnswer::TreatNormally => Self::TreatNormally,
        }
    }
}

impl From<dod::AnswerReceipt> for MobileDodAnswerReceipt {
    fn from(v: dod::AnswerReceipt) -> Self {
        Self {
            request: MobileDodAnswerRequest {
                request_id: v.request.request_id,
                ticket: v.request.ticket.into(),
                answer: v.request.answer.into(),
            },
            accepted_unix: v.accepted_unix,
            disposition: match v.disposition {
                dod::AnswerDisposition::SkippedCurrentTriage => {
                    MobileDodDisposition::SkippedCurrentTriage
                }
                dod::AnswerDisposition::TriageQueued => MobileDodDisposition::TriageQueued,
                dod::AnswerDisposition::TriageNotQueued => MobileDodDisposition::TriageNotQueued,
            },
        }
    }
}

impl From<dod::InboxPage> for MobileDodInbox {
    fn from(v: dod::InboxPage) -> Self {
        Self {
            owner_epoch: v.owner_epoch,
            source_current: v.source_current,
            coverage_gap: v.coverage_gap,
            skipped_unattributed: v.skipped_unattributed,
            queued: v.queued,
            in_flight: v.in_flight,
            pending_total: v.pending_total,
            open_incidents: v.open_incidents,
            as_of_unix: v.as_of_unix,
            questions: v
                .questions
                .into_iter()
                .map(|q| MobileDodQuestion {
                    ticket: q.ticket.into(),
                    severity: q.severity,
                    sensor: q.sensor,
                    uid: q.uid,
                    cgroup_kid: q.cgroup_kid,
                    asked_unix: q.asked_unix,
                    expires_unix: q.expires_unix,
                })
                .collect(),
            recent_answers: v.recent_answers.into_iter().map(Into::into).collect(),
            journal: v.journal.map(Into::into),
            question_next: v.question_next.map(|cursor| MobileDodQuestionCursor {
                owner_epoch: cursor.owner_epoch,
                revision: cursor.revision,
            }),
            question_gap: v.question_gap,
            receipt: v.receipt.map(Into::into),
            answer_scope: v.answer_scope,
            terminal_committed: v.terminal_committed.map(cursor),
            terminal: v.terminal.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodDefenseAuditState {
    Missing,
    Invalid,
    Stale,
    Verified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodDefenseAction {
    Freeze,
    Thaw,
    IsolateNetwork,
    LiftIsolation,
    KillProcessTree,
}

impl From<harw_types::dod_audit::DefenseAction> for MobileDodDefenseAction {
    fn from(action: harw_types::dod_audit::DefenseAction) -> Self {
        use harw_types::dod_audit::DefenseAction as Action;
        match action {
            Action::Freeze => Self::Freeze,
            Action::Thaw => Self::Thaw,
            Action::IsolateNetwork => Self::IsolateNetwork,
            Action::LiftIsolation => Self::LiftIsolation,
            Action::KillProcessTree => Self::KillProcessTree,
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodDefenseAudit {
    pub written_unix: i64,
    pub truncated: bool,
    pub rows: Vec<MobileDodDefenseAuditRow>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodDefenseAuditRow {
    pub record_digest: String,
    pub issued_unix: i64,
    pub action: MobileDodDefenseAction,
    pub outcome: MobileDodDefenseOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodDefenseOutcome {
    Denied,
    ObservedFrozen,
    ObservedThawed,
    RecordedExecution,
    RecordedFailure,
    NoEffect,
    Unresolved,
    RetiredUnresolved,
    ObservedIsolated,
    ObservedIsolationLifted,
    ObservedProcessesGone,
}

impl From<harw_types::dod_audit::DefenseOutcome> for MobileDodDefenseOutcome {
    fn from(outcome: harw_types::dod_audit::DefenseOutcome) -> Self {
        use harw_types::dod_audit::DefenseOutcome as Outcome;
        match outcome {
            Outcome::Denied => Self::Denied,
            Outcome::ObservedFrozen => Self::ObservedFrozen,
            Outcome::ObservedThawed => Self::ObservedThawed,
            Outcome::RecordedExecution => Self::RecordedExecution,
            Outcome::RecordedFailure => Self::RecordedFailure,
            Outcome::NoEffect => Self::NoEffect,
            Outcome::Unresolved => Self::Unresolved,
            Outcome::RetiredUnresolved => Self::RetiredUnresolved,
            Outcome::ObservedIsolated => Self::ObservedIsolated,
            Outcome::ObservedIsolationLifted => Self::ObservedIsolationLifted,
            Outcome::ObservedProcessesGone => Self::ObservedProcessesGone,
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodAssignedIncident {
    pub finding_id: String,
    pub record_digest: String,
    pub rule: String,
    pub assistant_instance: String,
    pub assistant_name: String,
    pub source: String,
    pub coordinator_epoch: u64,
    pub sentinel: String,
    pub sequence: u64,
    pub assignment_revision: u64,
    pub grant_revision: u64,
    pub expires_unix: i64,
    pub advice: MobileDodAssignmentAdvice,
    pub ticket: Option<MobileDodTicket>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodAssignmentAdvice {
    MonitorOnly,
    ReviewCoverage,
    InspectControls,
    AwaitingOwner,
}

impl From<dod::AssignedIncident> for MobileDodAssignedIncident {
    fn from(row: dod::AssignedIncident) -> Self {
        use dod::AssignmentAdvice as Advice;
        Self {
            finding_id: row.finding_id,
            record_digest: row.record_digest,
            rule: row.rule,
            assistant_instance: row.assistant_instance,
            assistant_name: row.assistant_name,
            source: row.source,
            coordinator_epoch: row.coordinator_epoch,
            sentinel: row.sentinel,
            sequence: row.sequence,
            assignment_revision: row.assignment_revision,
            grant_revision: row.grant_revision,
            expires_unix: row.expires_unix,
            advice: match row.advice {
                Advice::MonitorOnly => MobileDodAssignmentAdvice::MonitorOnly,
                Advice::ReviewCoverage => MobileDodAssignmentAdvice::ReviewCoverage,
                Advice::InspectControls => MobileDodAssignmentAdvice::InspectControls,
                Advice::AwaitingOwner => MobileDodAssignmentAdvice::AwaitingOwner,
            },
            ticket: row.ticket.map(Into::into),
        }
    }
}

/// Context beside one assignment: the stored recommendation, its evidence and
/// past decisions. Read-only and never an answer, an approval or a
/// preselection.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodAssignmentDetail {
    pub sentinel: String,
    pub sequence: u64,
    /// When the server checked this, equal to the time of the snapshot.
    pub observed_unix: i64,
    pub candidate: MobileDodCandidateState,
    pub supporting: Vec<MobileDodEvidence>,
    pub contradicting: Vec<MobileDodEvidence>,
    /// Operator answers are not visible to this reader and are left out of
    /// both lists. An empty list is then unknown, not zero.
    pub answers_withheld: bool,
    /// Current gaps. Empty means that no gap is known.
    pub coverage: Vec<MobileDodUncertainty>,
    pub prior: MobileDodPrior,
    /// The current containment plan. None when none is stored, current or
    /// released, and on an older server.
    #[uniffi(default = None)]
    pub containment: Option<MobileDodContainmentPlan>,
    /// Second opinions, oldest first. They change nothing.
    #[uniffi(default = [])]
    pub reviews: Vec<MobileDodReview>,
    /// What the assistant has stored about the incident. None on an older
    /// server, which is unknown and not nothing.
    #[uniffi(default = None)]
    pub work: Option<MobileDodAssignedWork>,
}

/// An unreadable record is not an empty one.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodCandidateState {
    NotGranted,
    Unreadable,
    NoneStored,
    Stored { candidate: MobileDodCandidate },
}

/// The stored recommendation. It has no effect by itself.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodCandidate {
    pub operation: MobileDodCandidateOperation,
    pub consequence: MobileDodConsequence,
    pub reversibility: MobileDodReversibility,
    pub approval: MobileDodRequiredApproval,
    pub uncertainty: Vec<MobileDodUncertainty>,
    pub created_unix: i64,
    pub deadline_unix: i64,
    pub progress: MobileDodCandidateProgress,
    /// Its facts or its deadline have moved on.
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodCandidateOperation {
    VerifyEvidence,
    ReconcileReceipt { action: MobileDodDefenseAction },
    Classification,
    HumanQuestion,
    EnforcementProposal { action: MobileDodDefenseAction },
}

/// One observation without its content or digest.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodEvidence {
    pub source: MobileDodEvidenceSource,
    /// None is an unknown time.
    pub observed_unix: Option<i64>,
    pub incomplete: bool,
    /// Only the stored recommendation relied on it. The current read does not
    /// confirm it.
    pub stale: bool,
}

/// Past decisions of the owner in comparable cases. Context only.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodPrior {
    NotGranted,
    NotComparable,
    Compared {
        decisions: Vec<MobileDodPriorDecision>,
        /// Comparable decisions beyond the limit.
        omitted: u32,
        preferences: Vec<MobileDodPreference>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodPriorDecision {
    pub answer: MobileDodAnswer,
    pub decided_unix: i64,
    pub pinned: bool,
}

/// Completed is not yet verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodCandidateProgress {
    Open,
    Underway,
    Completed,
    Verified,
    Failed,
    Uncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodConsequence {
    NoTargetChange,
    TriageRoutingOnly,
    PausesProcesses,
    ResumesProcesses,
    BlocksNetwork,
    RestoresNetwork,
    EndsProcesses,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodReversibility {
    NotApplicable,
    Reversible,
    Irreversible,
}

/// What the recommendation still needs. Never the approval itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodRequiredApproval {
    OwnerReview,
    OperatorAnswer,
    SignedOperatorAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodUncertainty {
    SourceGap,
    SensorUnbound,
    CoverageIncomplete,
    IndirectBasis,
    TargetUnknown,
    ReceiptUnresolved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodEvidenceSource {
    FindingRecord,
    SensorCoverage,
    LiveContainment,
    DefenseReceipt,
    TriageVerdict,
    OperatorAnswer,
    PreservedSnapshot,
    IsolatedAnalysis,
}

/// How the owner wants a case explained. None of these names an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodPreference {
    EvidenceFirst,
    SummaryFirst,
    ExplainImpact,
    ExplainUncertainty,
}

/// The containment plan without its target. It only proposes: nothing here
/// approves or starts a step.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodContainmentPlan {
    /// None is an unknown kind.
    pub target_class: Option<MobileDodTargetClass>,
    /// Empty means that none is known only while the class is known.
    pub protected_targets: Vec<MobileDodProtectedTarget>,
    /// None is unknown, not zero.
    pub tasks: Option<u64>,
    /// Always all ten. One that the server left out is unknown.
    pub protections: Vec<MobileDodProtection>,
    pub steps: Vec<MobileDodPlanStep>,
    pub deadline_unix: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodProtection {
    pub kind: MobileDodProtectionKind,
    pub state: MobileDodProtectionState,
    /// Only with `NotApplied`. A partly applied limit is never applied.
    pub partial: bool,
    /// None is an unknown time.
    pub observed_unix: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodPlanStep {
    pub action: MobileDodDefenseAction,
    pub state: MobileDodPlanStepState,
}

/// A second opinion without its free texts.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodReview {
    pub author: String,
    pub outcome: MobileDodReviewOutcome,
    pub reading: MobileDodReviewReading,
    /// The author knew the first assessment.
    pub conclusion_included: bool,
    /// The facts have moved on since.
    pub stale: bool,
    pub created_unix: i64,
}

/// What the target is. An unknown one is None.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodTargetClass {
    /// The own group of one job.
    JobCgroup,
    /// One service, application or container.
    ServiceGroup,
    /// Holds several of them.
    SharedGroup,
    Unsupported,
}

/// Something a measure would hit and that must keep running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodProtectedTarget {
    DefenseService,
    SystemService,
    Init,
    UserManager,
    UserSession,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodProtectionKind {
    FreezeRequested,
    KernelFrozen,
    WardenMarker,
    NetworkIngress,
    NetworkEgress,
    Filesystem,
    Ipc,
    Devices,
    InheritedHandles,
    PriorSideEffects,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodProtectionState {
    Applied,
    NotApplied,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodPlanStepState {
    /// Ready for the independent human path, not approved.
    AwaitingApproval,
    /// Only from a readback.
    Applied,
    /// An earlier step is not applied.
    Waiting,
    /// The outcome of an earlier action is not settled.
    Uncertain,
    Blocked {
        reason: MobileDodStepBlock,
    },
}

/// Why a step is not possible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodStepBlock {
    TargetUnknown,
    UnsupportedTarget,
    SharedTarget,
    ProtectedTarget,
    EvidenceIncomplete,
    ControlUnknown,
}

/// Compared with the first assessment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodReviewOutcome {
    Agrees,
    Disagrees,
    Unresolved,
    NotCompared,
}

/// How the author reads the evidence. Never a verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodReviewReading {
    Harmful,
    NotHarmful,
    Unresolved,
}

/// What the assistant has stored about one incident. Each part follows its own
/// duty. None of them is a verdict or starts anything.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodAssignedWork {
    pub assessment: MobileDodAssessmentState,
    pub links: MobileDodLinks,
    pub checks: MobileDodChecks,
    pub evidence: MobileDodPreserved,
    pub analysis: MobileDodAnalysis,
    pub recovery: MobileDodRecovery,
}

/// An unreadable assessment is not a missing one.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodAssessmentState {
    NotGranted,
    Unreadable,
    NoneStored,
    Stored {
        assessment: MobileDodStoredAssessment,
    },
}

/// The latest answer of the chosen model. It stays unconfirmed.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodStoredAssessment {
    pub leaning: MobileDodLeaning,
    pub hypotheses: Vec<MobileDodHypothesis>,
    pub counterevidence: Vec<MobileDodEvidenceSource>,
    pub uncertainty: Vec<MobileDodUncertainty>,
    pub questions: Vec<MobileDodAssessmentQuestion>,
    pub model: String,
    pub created_unix: i64,
    /// The facts of the incident have moved on.
    pub stale: bool,
}

/// One possible explanation with the kinds of evidence behind it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodHypothesis {
    pub kind: MobileDodHypothesisKind,
    pub supporting: Vec<MobileDodEvidenceSource>,
    pub contradicting: Vec<MobileDodEvidenceSource>,
}

/// What this device did on the gateway around the finding.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodLinks {
    NotGranted,
    Unreadable,
    /// No entry. Whether there was anything to observe is unknown.
    NoneObserved,
    Linked {
        /// Newest first.
        rows: Vec<MobileDodLink>,
        omitted: u32,
    },
}

/// One linked activity without its title or content.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodLink {
    pub kind: MobileDodLinkKind,
    /// Short alias, not a locator.
    pub reference: String,
    pub event: MobileDodLinkEvent,
    pub observed_unix: i64,
    /// False leaves the connection to the finding open.
    pub certain: bool,
    /// Earlier observations were lost.
    pub incomplete: bool,
    /// False for an alias of an earlier start, which names nothing any more.
    pub current: bool,
}

/// Results of the read-only checks.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodChecks {
    NotGranted,
    Unreadable,
    NoneStored,
    Stored {
        /// Newest first.
        rows: Vec<MobileDodCheck>,
        omitted: u32,
    },
}

/// One check without what it read.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodCheck {
    pub state: MobileDodCheckState,
    pub started_unix: i64,
    /// None is an unknown time.
    pub observed_unix: Option<i64>,
    /// The assistant proposes one recording. It needs its own approval.
    pub recording_proposed: bool,
}

/// Preserved evidence without its content or digest.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodWorkEvidence {
    /// None is an unknown time.
    pub observed_unix: Option<i64>,
    pub incomplete: bool,
}

/// Snapshots in the sealed evidence store.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodPreserved {
    NotGranted,
    Unreadable,
    NoneStored,
    Stored {
        /// Newest first.
        rows: Vec<MobileDodWorkEvidence>,
        omitted: u32,
    },
}

/// How far the isolated analysis is.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodAnalysis {
    NotGranted,
    Unreadable,
    NoneStored,
    Reserved,
    Submitted,
    Finished {
        /// Whether a checked report exists. None is unknown.
        succeeded: Option<bool>,
        reference: Option<MobileDodWorkEvidence>,
    },
}

/// Size and progress of the recovery plan without its steps.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodRecoveryPlan {
    pub revision: u64,
    pub steps: u32,
    pub done: u32,
    pub blockers: u32,
}

/// The stored recovery plan. It approves no step.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodRecovery {
    NotGranted,
    Unreadable,
    NoPlan,
    Planned {
        plan: MobileDodRecoveryPlan,
    },
    Recovered {
        plan: MobileDodRecoveryPlan,
    },
    /// Something changed after the last verification.
    Reopened {
        plan: MobileDodRecoveryPlan,
    },
}

/// How the model leans. Unconfirmed and never a verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodLeaning {
    LikelyHarmful,
    LikelyLegitimate,
    Inconclusive,
}

/// A possible explanation, never a confirmed one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodHypothesisKind {
    HarmfulActivity,
    LegitimateActivity,
    IncompleteObservation,
}

/// A fixed question for the owner. It is shown and not answered here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodAssessmentQuestion {
    ActivityExpected,
    RecentChangeApproved,
    TargetOwnerKnown,
    SensorCoverageRestored,
    ReceiptReconciled,
    SimilarFindingsElsewhere,
}

/// What a linked activity belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodLinkKind {
    Session,
    Terminal,
    Work,
}

/// What the gateway noted. Admitted is accepted, not carried out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodLinkEvent {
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

/// How far a read-only check came.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodCheckState {
    Running,
    Complete,
    Partial,
    NotAllowed,
    BudgetUsed,
    PermissionBusy,
    Withdrawn,
    OutcomeUnknown,
}

/// Every protection in wire order.
const PROTECTIONS: [dod::incident::ContainmentDimension; 10] = {
    use dod::incident::ContainmentDimension as Wire;
    [
        Wire::FreezeRequested,
        Wire::KernelFrozen,
        Wire::WardenMarker,
        Wire::NetworkIngress,
        Wire::NetworkEgress,
        Wire::Filesystem,
        Wire::Ipc,
        Wire::Devices,
        Wire::InheritedHandles,
        Wire::PriorSideEffects,
    ]
};

impl From<dod::AssignedIncidentDetail> for MobileDodAssignmentDetail {
    fn from(detail: dod::AssignedIncidentDetail) -> Self {
        let evidence = detail.evidence;
        Self {
            sentinel: detail.incident.instance,
            sequence: detail.incident.sequence,
            observed_unix: detail.observed_unix,
            candidate: detail.candidate.into(),
            supporting: evidence.supporting.into_iter().map(Into::into).collect(),
            contradicting: evidence.contradicting.into_iter().map(Into::into).collect(),
            answers_withheld: evidence.answers_withheld,
            coverage: detail.coverage.into_iter().map(Into::into).collect(),
            prior: detail.prior.into(),
            containment: detail.containment.map(Into::into),
            reviews: detail.reviews.into_iter().map(Into::into).collect(),
            work: detail.work.map(|work| (*work).into()),
        }
    }
}

impl From<dod::AssignedCandidateState> for MobileDodCandidateState {
    fn from(state: dod::AssignedCandidateState) -> Self {
        match state {
            dod::AssignedCandidateState::NotGranted => Self::NotGranted,
            dod::AssignedCandidateState::Unreadable => Self::Unreadable,
            dod::AssignedCandidateState::NoneStored => Self::NoneStored,
            dod::AssignedCandidateState::Stored(candidate) => Self::Stored {
                candidate: (*candidate).into(),
            },
        }
    }
}

impl From<dod::AssignedCandidate> for MobileDodCandidate {
    fn from(candidate: dod::AssignedCandidate) -> Self {
        Self {
            operation: candidate.operation.into(),
            consequence: candidate.consequence.into(),
            reversibility: candidate.reversibility.into(),
            approval: candidate.approval.into(),
            uncertainty: candidate.uncertainty.into_iter().map(Into::into).collect(),
            created_unix: candidate.created_unix,
            deadline_unix: candidate.deadline_unix,
            progress: candidate.progress.into(),
            stale: candidate.stale,
        }
    }
}

impl From<dod::AssignedOperation> for MobileDodCandidateOperation {
    fn from(operation: dod::AssignedOperation) -> Self {
        match operation {
            dod::AssignedOperation::VerifyEvidence => Self::VerifyEvidence,
            dod::AssignedOperation::ReconcileReceipt { action } => Self::ReconcileReceipt {
                action: action.into(),
            },
            dod::AssignedOperation::Classification => Self::Classification,
            dod::AssignedOperation::HumanQuestion => Self::HumanQuestion,
            dod::AssignedOperation::EnforcementProposal { action } => Self::EnforcementProposal {
                action: action.into(),
            },
        }
    }
}

impl From<dod::AssignedReference> for MobileDodEvidence {
    fn from(row: dod::AssignedReference) -> Self {
        Self {
            source: row.reference.source.into(),
            observed_unix: row.reference.observed_unix,
            incomplete: row.reference.incomplete,
            stale: row.stale,
        }
    }
}

impl From<dod::AssignedPrior> for MobileDodPrior {
    fn from(prior: dod::AssignedPrior) -> Self {
        match prior {
            dod::AssignedPrior::NotGranted => Self::NotGranted,
            dod::AssignedPrior::NotComparable => Self::NotComparable,
            dod::AssignedPrior::Compared {
                decisions,
                omitted,
                preferences,
            } => Self::Compared {
                decisions: decisions
                    .into_iter()
                    .map(|row| MobileDodPriorDecision {
                        answer: row.answer.into(),
                        decided_unix: row.decided_unix,
                        pinned: row.pinned,
                    })
                    .collect(),
                omitted,
                preferences: preferences.into_iter().map(Into::into).collect(),
            },
        }
    }
}

impl From<dod::CandidateProgress> for MobileDodCandidateProgress {
    fn from(progress: dod::CandidateProgress) -> Self {
        use dod::CandidateProgress as Wire;
        match progress {
            Wire::Open => Self::Open,
            Wire::Underway => Self::Underway,
            Wire::Completed => Self::Completed,
            Wire::Verified => Self::Verified,
            Wire::Failed => Self::Failed,
            Wire::Uncertain => Self::Uncertain,
        }
    }
}

impl From<dod::incident::Consequence> for MobileDodConsequence {
    fn from(consequence: dod::incident::Consequence) -> Self {
        use dod::incident::Consequence as Wire;
        match consequence {
            Wire::NoTargetChange => Self::NoTargetChange,
            Wire::TriageRoutingOnly => Self::TriageRoutingOnly,
            Wire::PausesProcesses => Self::PausesProcesses,
            Wire::ResumesProcesses => Self::ResumesProcesses,
            Wire::BlocksNetwork => Self::BlocksNetwork,
            Wire::RestoresNetwork => Self::RestoresNetwork,
            Wire::EndsProcesses => Self::EndsProcesses,
        }
    }
}

impl From<dod::incident::Reversibility> for MobileDodReversibility {
    fn from(reversibility: dod::incident::Reversibility) -> Self {
        use dod::incident::Reversibility as Wire;
        match reversibility {
            Wire::NotApplicable => Self::NotApplicable,
            Wire::Reversible => Self::Reversible,
            Wire::Irreversible => Self::Irreversible,
        }
    }
}

impl From<dod::incident::RequiredApproval> for MobileDodRequiredApproval {
    fn from(approval: dod::incident::RequiredApproval) -> Self {
        use dod::incident::RequiredApproval as Wire;
        match approval {
            Wire::OwnerReview => Self::OwnerReview,
            Wire::OperatorAnswer => Self::OperatorAnswer,
            Wire::SignedOperatorAction => Self::SignedOperatorAction,
        }
    }
}

impl From<dod::incident::Uncertainty> for MobileDodUncertainty {
    fn from(uncertainty: dod::incident::Uncertainty) -> Self {
        use dod::incident::Uncertainty as Wire;
        match uncertainty {
            Wire::SourceGap => Self::SourceGap,
            Wire::SensorUnbound => Self::SensorUnbound,
            Wire::CoverageIncomplete => Self::CoverageIncomplete,
            Wire::IndirectBasis => Self::IndirectBasis,
            Wire::TargetUnknown => Self::TargetUnknown,
            Wire::ReceiptUnresolved => Self::ReceiptUnresolved,
        }
    }
}

impl From<dod::incident::EvidenceSource> for MobileDodEvidenceSource {
    fn from(source: dod::incident::EvidenceSource) -> Self {
        use dod::incident::EvidenceSource as Wire;
        match source {
            Wire::FindingRecord => Self::FindingRecord,
            Wire::SensorCoverage => Self::SensorCoverage,
            Wire::LiveContainment => Self::LiveContainment,
            Wire::DefenseReceipt => Self::DefenseReceipt,
            Wire::TriageVerdict => Self::TriageVerdict,
            Wire::OperatorAnswer => Self::OperatorAnswer,
            Wire::PreservedSnapshot => Self::PreservedSnapshot,
            Wire::IsolatedAnalysis => Self::IsolatedAnalysis,
        }
    }
}

impl From<dod::containment_plan::AssignedContainment> for MobileDodContainmentPlan {
    fn from(plan: dod::containment_plan::AssignedContainment) -> Self {
        let dimensions = plan.dimensions;
        Self {
            target_class: plan.class.map(Into::into),
            protected_targets: plan.protected.into_iter().map(Into::into).collect(),
            tasks: plan.impact.tasks,
            protections: PROTECTIONS
                .into_iter()
                .map(|kind| {
                    let row = dimensions.iter().find(|row| row.dimension == kind);
                    MobileDodProtection {
                        kind: kind.into(),
                        state: row
                            .map_or(MobileDodProtectionState::Unknown, |row| row.state.into()),
                        partial: row.is_some_and(|row| row.partial),
                        observed_unix: row.and_then(|row| row.observed_unix),
                    }
                })
                .collect(),
            steps: plan
                .steps
                .into_iter()
                .map(|step| MobileDodPlanStep {
                    action: step.action.into(),
                    state: step.status.into(),
                })
                .collect(),
            deadline_unix: plan.deadline_unix,
        }
    }
}

impl From<dod::AssignedReview> for MobileDodReview {
    fn from(review: dod::AssignedReview) -> Self {
        Self {
            author: review.author,
            outcome: review.outcome.into(),
            reading: review.reading.into(),
            conclusion_included: review.conclusion_included,
            stale: review.stale,
            created_unix: review.created_unix,
        }
    }
}

impl From<dod::containment_plan::TargetClass> for MobileDodTargetClass {
    fn from(class: dod::containment_plan::TargetClass) -> Self {
        use dod::containment_plan::TargetClass as Wire;
        match class {
            Wire::JobCgroup => Self::JobCgroup,
            Wire::ServiceGroup => Self::ServiceGroup,
            Wire::SharedGroup => Self::SharedGroup,
            Wire::Unsupported => Self::Unsupported,
        }
    }
}

impl From<dod::containment_plan::ProtectedTarget> for MobileDodProtectedTarget {
    fn from(target: dod::containment_plan::ProtectedTarget) -> Self {
        use dod::containment_plan::ProtectedTarget as Wire;
        match target {
            Wire::DefenseService => Self::DefenseService,
            Wire::SystemService => Self::SystemService,
            Wire::Init => Self::Init,
            Wire::UserManager => Self::UserManager,
            Wire::UserSession => Self::UserSession,
        }
    }
}

impl From<dod::incident::ContainmentDimension> for MobileDodProtectionKind {
    fn from(dimension: dod::incident::ContainmentDimension) -> Self {
        use dod::incident::ContainmentDimension as Wire;
        match dimension {
            Wire::FreezeRequested => Self::FreezeRequested,
            Wire::KernelFrozen => Self::KernelFrozen,
            Wire::WardenMarker => Self::WardenMarker,
            Wire::NetworkIngress => Self::NetworkIngress,
            Wire::NetworkEgress => Self::NetworkEgress,
            Wire::Filesystem => Self::Filesystem,
            Wire::Ipc => Self::Ipc,
            Wire::Devices => Self::Devices,
            Wire::InheritedHandles => Self::InheritedHandles,
            Wire::PriorSideEffects => Self::PriorSideEffects,
        }
    }
}

impl From<dod::incident::DimensionState> for MobileDodProtectionState {
    fn from(state: dod::incident::DimensionState) -> Self {
        use dod::incident::DimensionState as Wire;
        match state {
            Wire::Applied => Self::Applied,
            Wire::NotApplied => Self::NotApplied,
            Wire::Unknown => Self::Unknown,
        }
    }
}

impl From<dod::containment_plan::PlanStepState> for MobileDodPlanStepState {
    fn from(state: dod::containment_plan::PlanStepState) -> Self {
        use dod::containment_plan::PlanStepState as Wire;
        match state {
            Wire::AwaitingApproval => Self::AwaitingApproval,
            Wire::Applied => Self::Applied,
            Wire::Waiting => Self::Waiting,
            Wire::Uncertain => Self::Uncertain,
            Wire::Blocked { reason } => Self::Blocked {
                reason: reason.into(),
            },
        }
    }
}

impl From<dod::containment_plan::StepBlock> for MobileDodStepBlock {
    fn from(reason: dod::containment_plan::StepBlock) -> Self {
        use dod::containment_plan::StepBlock as Wire;
        match reason {
            Wire::TargetUnknown => Self::TargetUnknown,
            Wire::UnsupportedTarget => Self::UnsupportedTarget,
            Wire::SharedTarget => Self::SharedTarget,
            Wire::ProtectedTarget => Self::ProtectedTarget,
            Wire::EvidenceIncomplete => Self::EvidenceIncomplete,
            Wire::ControlUnknown => Self::ControlUnknown,
        }
    }
}

impl From<dod::incident::ReviewOutcome> for MobileDodReviewOutcome {
    fn from(outcome: dod::incident::ReviewOutcome) -> Self {
        use dod::incident::ReviewOutcome as Wire;
        match outcome {
            Wire::Agrees => Self::Agrees,
            Wire::Disagrees => Self::Disagrees,
            Wire::Unresolved => Self::Unresolved,
            Wire::NotCompared => Self::NotCompared,
        }
    }
}

impl From<dod::incident::ReviewReading> for MobileDodReviewReading {
    fn from(reading: dod::incident::ReviewReading) -> Self {
        use dod::incident::ReviewReading as Wire;
        match reading {
            Wire::Harmful => Self::Harmful,
            Wire::NotHarmful => Self::NotHarmful,
            Wire::Unresolved => Self::Unresolved,
        }
    }
}

impl From<dod::ReviewedPreference> for MobileDodPreference {
    fn from(preference: dod::ReviewedPreference) -> Self {
        use dod::ReviewedPreference as Wire;
        match preference {
            Wire::EvidenceFirst => Self::EvidenceFirst,
            Wire::SummaryFirst => Self::SummaryFirst,
            Wire::ExplainImpact => Self::ExplainImpact,
            Wire::ExplainUncertainty => Self::ExplainUncertainty,
        }
    }
}

impl From<dod::AssignedWork> for MobileDodAssignedWork {
    fn from(work: dod::AssignedWork) -> Self {
        Self {
            assessment: work.assessment.into(),
            links: work.links.into(),
            checks: work.checks.into(),
            evidence: work.evidence.into(),
            analysis: work.analysis.into(),
            recovery: work.recovery.into(),
        }
    }
}

impl From<dod::AssignedAssessmentState> for MobileDodAssessmentState {
    fn from(state: dod::AssignedAssessmentState) -> Self {
        use dod::AssignedAssessmentState as Wire;
        match state {
            Wire::NotGranted => Self::NotGranted,
            Wire::Unreadable => Self::Unreadable,
            Wire::NoneStored => Self::NoneStored,
            Wire::Stored(assessment) => Self::Stored {
                assessment: (*assessment).into(),
            },
        }
    }
}

impl From<dod::AssignedAssessment> for MobileDodStoredAssessment {
    fn from(stored: dod::AssignedAssessment) -> Self {
        let result = stored.result;
        Self {
            leaning: result.assessment.into(),
            hypotheses: result.hypotheses.into_iter().map(Into::into).collect(),
            counterevidence: result.counterevidence.into_iter().map(Into::into).collect(),
            uncertainty: result.uncertainty.into_iter().map(Into::into).collect(),
            questions: result.next_questions.into_iter().map(Into::into).collect(),
            model: stored.model,
            created_unix: stored.created_unix,
            stale: stored.stale,
        }
    }
}

impl From<dod::incident::AssessedHypothesis> for MobileDodHypothesis {
    fn from(row: dod::incident::AssessedHypothesis) -> Self {
        Self {
            kind: row.kind.into(),
            supporting: row.supporting.into_iter().map(Into::into).collect(),
            contradicting: row.contradicting.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<dod::AssignedLinks> for MobileDodLinks {
    fn from(state: dod::AssignedLinks) -> Self {
        use dod::AssignedLinks as Wire;
        match state {
            Wire::NotGranted => Self::NotGranted,
            Wire::Unreadable => Self::Unreadable,
            Wire::NoneObserved => Self::NoneObserved,
            Wire::Linked { rows, omitted } => Self::Linked {
                rows: rows.into_iter().map(Into::into).collect(),
                omitted,
            },
        }
    }
}

impl From<dod::AssignedLink> for MobileDodLink {
    fn from(link: dod::AssignedLink) -> Self {
        Self {
            kind: link.kind.into(),
            reference: link.reference,
            event: link.event.into(),
            observed_unix: link.observed_unix,
            certain: link.certain,
            incomplete: link.incomplete,
            current: link.current,
        }
    }
}

impl From<dod::AssignedChecks> for MobileDodChecks {
    fn from(state: dod::AssignedChecks) -> Self {
        use dod::AssignedChecks as Wire;
        match state {
            Wire::NotGranted => Self::NotGranted,
            Wire::Unreadable => Self::Unreadable,
            Wire::NoneStored => Self::NoneStored,
            Wire::Stored { rows, omitted } => Self::Stored {
                rows: rows.into_iter().map(Into::into).collect(),
                omitted,
            },
        }
    }
}

impl From<dod::AssignedCheck> for MobileDodCheck {
    fn from(check: dod::AssignedCheck) -> Self {
        Self {
            state: check.state.into(),
            started_unix: check.started_unix,
            observed_unix: check.observed_unix,
            recording_proposed: check.recording_proposed,
        }
    }
}

impl From<dod::incident::EvidenceRef> for MobileDodWorkEvidence {
    fn from(reference: dod::incident::EvidenceRef) -> Self {
        Self {
            observed_unix: reference.observed_unix,
            incomplete: reference.incomplete,
        }
    }
}

impl From<dod::AssignedPreserved> for MobileDodPreserved {
    fn from(state: dod::AssignedPreserved) -> Self {
        use dod::AssignedPreserved as Wire;
        match state {
            Wire::NotGranted => Self::NotGranted,
            Wire::Unreadable => Self::Unreadable,
            Wire::NoneStored => Self::NoneStored,
            Wire::Stored { rows, omitted } => Self::Stored {
                rows: rows.into_iter().map(Into::into).collect(),
                omitted,
            },
        }
    }
}

impl From<dod::AssignedAnalysis> for MobileDodAnalysis {
    fn from(state: dod::AssignedAnalysis) -> Self {
        use dod::AssignedAnalysis as Wire;
        match state {
            Wire::NotGranted => Self::NotGranted,
            Wire::Unreadable => Self::Unreadable,
            Wire::NoneStored => Self::NoneStored,
            Wire::Reserved => Self::Reserved,
            Wire::Submitted => Self::Submitted,
            Wire::Finished {
                succeeded,
                reference,
            } => Self::Finished {
                succeeded,
                reference: reference.map(Into::into),
            },
        }
    }
}

impl From<dod::AssignedPlan> for MobileDodRecoveryPlan {
    fn from(plan: dod::AssignedPlan) -> Self {
        Self {
            revision: plan.revision,
            steps: plan.steps,
            done: plan.done,
            blockers: plan.blockers,
        }
    }
}

impl From<dod::AssignedRecovery> for MobileDodRecovery {
    fn from(state: dod::AssignedRecovery) -> Self {
        use dod::AssignedRecovery as Wire;
        match state {
            Wire::NotGranted => Self::NotGranted,
            Wire::Unreadable => Self::Unreadable,
            Wire::NoPlan => Self::NoPlan,
            Wire::Planned(plan) => Self::Planned { plan: plan.into() },
            Wire::Recovered(plan) => Self::Recovered { plan: plan.into() },
            Wire::Reopened(plan) => Self::Reopened { plan: plan.into() },
        }
    }
}

impl From<dod::incident::AssessmentLeaning> for MobileDodLeaning {
    fn from(leaning: dod::incident::AssessmentLeaning) -> Self {
        use dod::incident::AssessmentLeaning as Wire;
        match leaning {
            Wire::LikelyHarmful => Self::LikelyHarmful,
            Wire::LikelyLegitimate => Self::LikelyLegitimate,
            Wire::Inconclusive => Self::Inconclusive,
        }
    }
}

impl From<dod::incident::HypothesisKind> for MobileDodHypothesisKind {
    fn from(kind: dod::incident::HypothesisKind) -> Self {
        use dod::incident::HypothesisKind as Wire;
        match kind {
            Wire::HarmfulActivity => Self::HarmfulActivity,
            Wire::LegitimateActivity => Self::LegitimateActivity,
            Wire::IncompleteObservation => Self::IncompleteObservation,
        }
    }
}

impl From<dod::incident::AssessmentQuestion> for MobileDodAssessmentQuestion {
    fn from(question: dod::incident::AssessmentQuestion) -> Self {
        use dod::incident::AssessmentQuestion as Wire;
        match question {
            Wire::ActivityExpected => Self::ActivityExpected,
            Wire::RecentChangeApproved => Self::RecentChangeApproved,
            Wire::TargetOwnerKnown => Self::TargetOwnerKnown,
            Wire::SensorCoverageRestored => Self::SensorCoverageRestored,
            Wire::ReceiptReconciled => Self::ReceiptReconciled,
            Wire::SimilarFindingsElsewhere => Self::SimilarFindingsElsewhere,
        }
    }
}

impl From<dod::AssignedLinkKind> for MobileDodLinkKind {
    fn from(kind: dod::AssignedLinkKind) -> Self {
        use dod::AssignedLinkKind as Wire;
        match kind {
            Wire::Session => Self::Session,
            Wire::Terminal => Self::Terminal,
            Wire::Work => Self::Work,
        }
    }
}

impl From<dod::ApplicationEvent> for MobileDodLinkEvent {
    fn from(event: dod::ApplicationEvent) -> Self {
        use dod::ApplicationEvent as Wire;
        match event {
            Wire::DeviceAdmitted => Self::DeviceAdmitted,
            Wire::DeviceRefused => Self::DeviceRefused,
            Wire::DeviceRevoked => Self::DeviceRevoked,
            Wire::DevicePolicyInvalidated => Self::DevicePolicyInvalidated,
            Wire::TerminalOpened => Self::TerminalOpened,
            Wire::TerminalOpenReplayed => Self::TerminalOpenReplayed,
            Wire::TerminalAttached => Self::TerminalAttached,
            Wire::TerminalDetached => Self::TerminalDetached,
            Wire::TerminalCloseAccepted => Self::TerminalCloseAccepted,
            Wire::TerminalExited => Self::TerminalExited,
            Wire::TerminalRevoked => Self::TerminalRevoked,
            Wire::TerminalLost => Self::TerminalLost,
            Wire::TerminalControlRefused => Self::TerminalControlRefused,
            Wire::TerminalChannelEnded => Self::TerminalChannelEnded,
            Wire::CommandAdmitted => Self::CommandAdmitted,
            Wire::CommandRefused => Self::CommandRefused,
            Wire::CommandReceiptOnly => Self::CommandReceiptOnly,
            Wire::CommandUnavailable => Self::CommandUnavailable,
            Wire::ToolAdmitted => Self::ToolAdmitted,
            Wire::ToolRefused => Self::ToolRefused,
            Wire::ToolResultWithheld => Self::ToolResultWithheld,
            Wire::SandboxRefused => Self::SandboxRefused,
        }
    }
}

impl From<dod::AssignedCheckState> for MobileDodCheckState {
    fn from(state: dod::AssignedCheckState) -> Self {
        use dod::AssignedCheckState as Wire;
        match state {
            Wire::Running => Self::Running,
            Wire::Complete => Self::Complete,
            Wire::Partial => Self::Partial,
            Wire::NotAllowed => Self::NotAllowed,
            Wire::BudgetUsed => Self::BudgetUsed,
            Wire::PermissionBusy => Self::PermissionBusy,
            Wire::Withdrawn => Self::Withdrawn,
            Wire::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

/// A loss between two source positions. A present `closed_unix` makes it
/// historic. The positions themselves are not carried.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodDispatcherGap {
    pub at_unix: Option<i64>,
    pub reason: String,
    pub skipped_lines: u64,
    pub missing_rows: Option<u64>,
    pub closed_unix: Option<i64>,
}

/// What the dispatcher behind the snapshot does now and its newest gap. None
/// in any field is unknown, never zero. State, stop and gap reason are stable
/// keys, not UI text.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodDispatcher {
    pub state: String,
    /// When it stopped, or the last complete read while it waits.
    pub since_unix: Option<i64>,
    pub stop: Option<String>,
    pub gap: Option<MobileDodDispatcherGap>,
    pub gaps_total: u64,
    pub skipped_lines_total: u64,
}

impl From<dod::DispatcherView> for MobileDodDispatcher {
    fn from(view: dod::DispatcherView) -> Self {
        Self {
            state: match view.state {
                dod::DispatcherState::Following => "following",
                dod::DispatcherState::WaitingForSource => "waiting_for_source",
                dod::DispatcherState::Stopped => "stopped",
                dod::DispatcherState::Unknown => "unknown",
            }
            .into(),
            since_unix: view.since_unix,
            stop: view.stop.map(|stop| {
                match stop {
                    dod::DispatcherStop::StateNotDurable => "state_not_durable",
                    dod::DispatcherStop::RunUnsettled => "run_unsettled",
                    dod::DispatcherStop::SourceRefused => "source_refused",
                    dod::DispatcherStop::Unknown => "unknown",
                }
                .into()
            }),
            gap: view.gap.map(|gap| MobileDodDispatcherGap {
                at_unix: gap.at_unix,
                reason: match gap.reason {
                    dod::DispatcherGapReason::MissingRows => "missing_rows",
                    dod::DispatcherGapReason::UnreadableLine => "unreadable_line",
                    dod::DispatcherGapReason::LegacyCoverage => "legacy_coverage",
                    dod::DispatcherGapReason::Unrecorded => "unrecorded",
                    dod::DispatcherGapReason::Unknown => "unknown",
                }
                .into(),
                skipped_lines: gap.skipped_lines,
                missing_rows: gap.missing_rows,
                closed_unix: gap.closed_unix,
            }),
            gaps_total: view.gaps_total,
            skipped_lines_total: view.skipped_lines_total,
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodSnapshot {
    pub as_of_unix: i64,
    pub source: String,
    pub installed: bool,
    pub warden: String,
    pub health: String,
    pub health_written_unix: Option<i64>,
    pub health_schema_version: Option<u32>,
    pub health_stale: Option<bool>,
    pub sensors: Vec<MobileDodSensor>,
    pub sensors_truncated: bool,
    pub probes: Option<MobileDodProbeCounters>,
    pub coverage: Option<MobileDodHealthCoverage>,
    pub findings_state: String,
    pub findings_complete: bool,
    pub findings: Vec<MobileDodFinding>,
    pub verdicts: Option<MobileDodVerdictPage>,
    pub defense_audit_state: MobileDodDefenseAuditState,
    pub defense_audit: Option<MobileDodDefenseAudit>,
    pub feed_head: Option<MobileDodCursor>,
    pub feed: Option<MobileDodFeedPage>,
    pub inbox: Option<MobileDodInbox>,
    pub verified_empty: bool,
    pub owner_status: Option<String>,
    #[uniffi(default = None)]
    pub findings_retained_total: Option<u64>,
    #[uniffi(default = None)]
    pub expected_sensors: Option<Vec<String>>,
    #[uniffi(default = None)]
    pub assignments: Option<Vec<MobileDodAssignedIncident>>,
    #[uniffi(default = None)]
    pub findings_retained_severity: Option<MobileDodSeverityCounts>,
    /// None when the connected host does not report it. It can be present
    /// without an inbox, because a stopped owner shows none.
    #[uniffi(default = None)]
    pub dispatcher: Option<MobileDodDispatcher>,
    /// None when it was not requested, the host is older or the owner keeps
    /// no history. That is not an empty history.
    #[uniffi(default = None)]
    pub history: Option<MobileDodHistoryPage>,
    /// Context of the assignments, matched by sentinel and sequence. None when
    /// this server does not offer it or it was not requested. An assignment
    /// without an entry has no released or confirmed details.
    #[uniffi(default = None)]
    pub assignment_details: Option<Vec<MobileDodAssignmentDetail>>,
}

fn read_state(state: dod::ReadState) -> String {
    match state {
        dod::ReadState::Readable => "readable",
        dod::ReadState::Missing => "missing",
        dod::ReadState::Unreadable => "unreadable",
        dod::ReadState::Unknown => "unknown",
    }
    .into()
}

impl From<dod::Snapshot> for MobileDodSnapshot {
    fn from(value: dod::Snapshot) -> Self {
        use dod::DefenseAuditState;

        // Use the same observation window as the authenticated DoD SDK view.
        let defense_audit_state =
            match value.defense_audit_state(std::time::Duration::from_secs(30)) {
                DefenseAuditState::Missing => MobileDodDefenseAuditState::Missing,
                DefenseAuditState::Invalid => MobileDodDefenseAuditState::Invalid,
                DefenseAuditState::Stale => MobileDodDefenseAuditState::Stale,
                DefenseAuditState::Verified => MobileDodDefenseAuditState::Verified,
            };
        let defense_audit = value
            .defense_audit
            .filter(|_| {
                matches!(
                    defense_audit_state,
                    MobileDodDefenseAuditState::Stale | MobileDodDefenseAuditState::Verified
                )
            })
            .map(|audit| MobileDodDefenseAudit {
                written_unix: audit.written_unix,
                truncated: audit.truncated,
                rows: audit
                    .rows
                    .into_iter()
                    .map(|row| MobileDodDefenseAuditRow {
                        record_digest: row.record_digest.to_string(),
                        issued_unix: row.issued_unix,
                        action: row.action.into(),
                        outcome: row.outcome.into(),
                    })
                    .collect(),
            });
        Self {
            defense_audit_state,
            defense_audit,
            as_of_unix: value.as_of_unix,
            source: match value.source {
                dod::ExportSource::System => "system",
                dod::ExportSource::Unverified => "unverified",
                dod::ExportSource::Unknown => "unknown",
            }
            .into(),
            installed: value.installed,
            warden: match value.warden {
                dod::WardenState::Enabled => "enabled",
                dod::WardenState::Disabled => "disabled",
                dod::WardenState::Unknown => "unknown",
            }
            .into(),
            health: read_state(value.health),
            health_written_unix: value.health_written_unix,
            health_schema_version: value.health_schema_version,
            health_stale: value.health_stale,
            sensors_truncated: value.sensors_truncated,
            sensors: value
                .sensors
                .into_iter()
                .map(|row| MobileDodSensor {
                    id: row.id,
                    state: sensor_state(row.state).into(),
                    last_ok_unix: row.last_ok_unix,
                    readings: row.readings_reported.then_some(row.readings),
                    errors: row.errors_reported.then_some(row.errors),
                    reason: row.reason,
                    detail: row.detail.map(Into::into),
                })
                .collect(),
            probes: value.probes.map(|row| MobileDodProbeCounters {
                connected: row
                    .reported
                    .filter(|known| known.connected)
                    .map(|_| row.connected),
                events: row
                    .reported
                    .filter(|known| known.events)
                    .map(|_| row.events),
                dropped: row
                    .reported
                    .filter(|known| known.dropped)
                    .map(|_| row.dropped),
                rejected: row
                    .reported
                    .filter(|known| known.rejected)
                    .map(|_| row.rejected),
                decode_errors: row
                    .reported
                    .filter(|known| known.decode_errors)
                    .map(|_| row.decode_errors),
            }),
            coverage: value.coverage.map(|coverage| MobileDodHealthCoverage {
                filesystem: coverage_state(coverage.filesystem).into(),
                advisory_db: coverage_state(coverage.advisory_db).into(),
                docker_cgroupfs: coverage_state(coverage.docker_cgroupfs).into(),
                ipc_listener: coverage_state(coverage.ipc_listener).into(),
                landlock: match coverage.landlock {
                    dod::LandlockState::FullyEnforced => "fully enforced",
                    dod::LandlockState::PartiallyEnforced => "partially enforced",
                    dod::LandlockState::NotEnforced => "not enforced",
                    dod::LandlockState::Failed => "setup failed",
                    dod::LandlockState::Unknown => "unknown",
                }
                .into(),
                requested_abi: coverage.landlock_requested_abi,
                effective_abi: coverage.landlock_effective_abi,
            }),
            findings_state: read_state(value.findings_state),
            findings_complete: value.findings_complete,
            verified_empty: value.verified_empty,
            owner_status: value.owner_status,
            dispatcher: value.dispatcher.map(Into::into),
            history: value.history.map(Into::into),
            findings_retained_total: value.findings_retained_total,
            findings_retained_severity: value.findings_retained_severity.map(Into::into),
            expected_sensors: value.expected_sensors,
            assignments: Some(value.assignments.into_iter().map(Into::into).collect()),
            // An empty list does not say whether the server offers details.
            assignment_details: Some(value.assigned_details)
                .filter(|details| !details.is_empty())
                .map(|details| details.into_iter().map(Into::into).collect()),
            findings: value.findings.into_iter().map(finding).collect(),
            inbox: value.inbox.map(Into::into),
            feed_head: value.feed_head.map(cursor),
            feed: value.feed.map(|page| MobileDodFeedPage {
                gap: page.gap,
                more: page.more,
                next: page.next.map(cursor),
                rows: page.rows.into_iter().map(finding).collect(),
            }),
            verdicts: value.verdicts.map(|page| MobileDodVerdictPage {
                state: read_state(page.state),
                retained_total: page.retained_total,
                cursor_lost: page.cursor_lost,
                next_before: page.next_before.map(|cursor| MobileDodVerdictCursor {
                    sequence: cursor.sequence,
                    verdict_digest: cursor.verdict_digest,
                }),
                rows: page
                    .rows
                    .into_iter()
                    .map(|row| MobileDodVerdict {
                        sequence: row.sequence,
                        finding_id: row.finding_id,
                        classification: row.classification,
                        severity: row.severity,
                        suggested_response: row.suggested_response,
                        rationale: row.rationale,
                        model: row.model,
                        created_unix: row.created_unix,
                        record_digest: row.record_digest,
                        verdict_digest: row.verdict_digest,
                    })
                    .collect(),
            }),
        }
    }
}

fn sensor_state(state: dod::SensorState) -> &'static str {
    match state {
        dod::SensorState::Bound => "bound",
        dod::SensorState::Retrying => "retrying",
        dod::SensorState::Degraded => "degraded",
        dod::SensorState::NotPresent => "not_present",
        dod::SensorState::Unknown => "unknown",
    }
}

fn sensor_family(family: dod::SensorFamily) -> &'static str {
    match family {
        dod::SensorFamily::Cpu => "cpu",
        dod::SensorFamily::Memory => "memory",
        dod::SensorFamily::Thermal => "thermal",
        dod::SensorFamily::Gpu => "gpu",
        dod::SensorFamily::BlockIo => "block_io",
        dod::SensorFamily::ProcessCgroup => "process_cgroup",
        dod::SensorFamily::Network => "network",
        dod::SensorFamily::Integrity => "integrity",
        dod::SensorFamily::Container => "container",
        dod::SensorFamily::Advisory => "advisory",
        dod::SensorFamily::Probe => "probe",
        dod::SensorFamily::Sandbox => "sandbox",
        dod::SensorFamily::Unknown => "unknown",
    }
}

fn sensor_provenance(source: dod::SensorProvenance) -> &'static str {
    match source {
        dod::SensorProvenance::Procfs => "procfs",
        dod::SensorProvenance::Sysfs => "sysfs",
        dod::SensorProvenance::Cgroupfs => "cgroupfs",
        dod::SensorProvenance::LocalFiles => "local_files",
        dod::SensorProvenance::ProbeIpc => "probe_ipc",
        dod::SensorProvenance::Unknown => "unknown",
    }
}

fn origin_kind(kind: dod::OriginKind) -> &'static str {
    match kind {
        dod::OriginKind::Host => "host",
        dod::OriginKind::Sensor => "sensor",
        dod::OriginKind::User => "user",
        dod::OriginKind::Process => "process",
        dod::OriginKind::Service => "service",
        dod::OriginKind::Container => "container",
        dod::OriginKind::Port => "port",
        dod::OriginKind::Protocol => "protocol",
        dod::OriginKind::BindAddress => "bind_address",
        dod::OriginKind::RemoteAddress => "remote_address",
        dod::OriginKind::Path => "path",
        dod::OriginKind::Unknown => "unknown",
    }
}

fn origin_certainty(certainty: dod::OriginCertainty) -> &'static str {
    match certainty {
        dod::OriginCertainty::Observed => "observed",
        dod::OriginCertainty::Derived => "derived",
        dod::OriginCertainty::Unknown => "unknown",
    }
}

fn origin_reason(reason: dod::OriginReason) -> &'static str {
    match reason {
        dod::OriginReason::NoPermission => "no_permission",
        dod::OriginReason::ProcessEnded => "process_ended",
        dod::OriginReason::NotReported => "not_reported",
        dod::OriginReason::SeveralSources => "several_sources",
        dod::OriginReason::Withheld => "withheld",
        dod::OriginReason::UnverifiedSource => "unverified_source",
        dod::OriginReason::Other => "other",
    }
}

fn incident_kind(kind: dod::IncidentKind) -> &'static str {
    match kind {
        dod::IncidentKind::Group => "group",
        dod::IncidentKind::Repeated => "repeated",
        dod::IncidentKind::Single => "single",
        dod::IncidentKind::Unknown => "unknown",
    }
}

fn incident_outcome(outcome: dod::IncidentOutcome) -> &'static str {
    match outcome {
        dod::IncidentOutcome::Notice => "notice",
        dod::IncidentOutcome::Dropped => "dropped",
        dod::IncidentOutcome::Starved => "starved",
        dod::IncidentOutcome::Withdrawn => "withdrawn",
        dod::IncidentOutcome::Answered => "answered",
        dod::IncidentOutcome::Failed => "failed",
        dod::IncidentOutcome::Verdict => "verdict",
        dod::IncidentOutcome::Unknown => "unknown",
    }
}

fn coverage_state(state: dod::CoverageState) -> &'static str {
    match state {
        dod::CoverageState::Available => "available",
        dod::CoverageState::Fresh => "fresh",
        dod::CoverageState::NotDetected => "not detected",
        dod::CoverageState::Disabled => "disabled",
        dod::CoverageState::Missing => "missing",
        dod::CoverageState::Unsupported => "unsupported",
        dod::CoverageState::Degraded => "degraded",
        dod::CoverageState::Stale => "stale",
        dod::CoverageState::Unknown => "unknown",
    }
}

fn cursor(row: dod::FeedCursor) -> MobileDodCursor {
    MobileDodCursor {
        instance: row.instance,
        sequence: row.sequence,
    }
}

fn finding(row: dod::FindingRow) -> MobileDodFinding {
    MobileDodFinding {
        id: row.id,
        rule: row.rule,
        severity: row.severity,
        observed_unix: row.observed_unix,
        summary: row.summary,
        instance: row.instance,
        sequence: row.sequence,
        scope_obfuscated: row.scope_obfuscated,
        basis: row.basis.map(|basis| {
            match basis {
                dod::FindingBasis::Observed => "direct observation",
                dod::FindingBasis::Correlated => "correlated observation",
                dod::FindingBasis::Inferred => "inference",
                dod::FindingBasis::Unknown => "unknown",
            }
            .into()
        }),
        sensor: row.sensor,
        record_digest: row.record_digest,
        containment: row.containment.map(Into::into),
        attribution: row.attribution.map(Into::into),
        origin: row.origin.map(Into::into),
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodRead {
    pub snapshot: MobileDodSnapshot,
    pub feed_supported: bool,
    pub answer_supported: bool,
    pub paging_supported: bool,
    /// Origins and history were negotiated with this server. A requested page
    /// can still be absent.
    #[uniffi(default = false)]
    pub history_supported: bool,
}

/// The recipient check asks for the inbox and nothing else.
fn answer_check() -> dod::SnapshotRequest {
    dod::SnapshotRequest {
        include_inbox: true,
        ..dod::SnapshotRequest::default()
    }
}

/// Builds only what this server negotiated. Everything else is left out, so
/// an older server receives exactly the request it already knows.
fn snapshot_request(
    query: MobileDodQuery,
    supports: impl Fn(&str) -> bool,
) -> Result<dod::SnapshotRequest, harw_protocol::PortError> {
    let feed_supported = supports(features::DOD_FEED_V1);
    let paging_supported = supports(features::DOD_INBOX_PAGES_V1);
    let history_supported = supports(features::DOD_HISTORY_V1);
    let include_inbox = query.include_inbox && supports(features::DOD_INBOX_V1);
    let include_assigned_details = query.include_assigned_details
        && include_inbox
        && supports(features::DOD_ASSIGNED_V1)
        && supports(features::DOD_ASSIGNED_DETAIL_V1);
    let include_verdicts = query.include_verdicts && supports(features::DOD_VERDICTS_V1);
    let history = query
        .history
        .filter(|_| history_supported)
        .map(|request| {
            request
                .before
                .map(|cursor| dod::HistoryCursor::try_from(cursor.position))
                .transpose()
                .map(|before| dod::HistoryRequest { before })
        })
        .transpose()?;
    Ok(dod::SnapshotRequest {
        assignments_only: false,
        include_verdicts,
        verdict_before: query
            .verdict_before
            .filter(|_| include_verdicts)
            .map(|cursor| dod::VerdictCursor {
                sequence: cursor.sequence,
                verdict_digest: cursor.verdict_digest,
            }),
        include_inbox,
        journal_after: query.journal_after.filter(|_| include_inbox).map(|cursor| {
            dod::DispatchJournalCursor {
                owner_epoch: cursor.owner_epoch,
                sequence: cursor.sequence,
            }
        }),
        feed: query
            .feed
            .filter(|_| feed_supported)
            .map(|request| dod::FeedRequest {
                after: request.after.map(|cursor| dod::FeedCursor {
                    instance: cursor.instance,
                    sequence: cursor.sequence,
                }),
            }),
        question_after: query
            .question_after
            .filter(|_| include_inbox && paging_supported)
            .map(|cursor| dod::DodQuestionCursor {
                owner_epoch: cursor.owner_epoch,
                revision: cursor.revision,
            }),
        // Only the separately negotiated action socket can resolve a receipt.
        receipt_request_id: None,
        include_origin: history_supported,
        history,
        include_assigned_details,
    })
}

/// Details follow their assignments. An empty list then means that they were
/// offered and none was released or confirmed.
fn keep_details(snapshot: &mut MobileDodSnapshot, requested: bool) {
    let details = snapshot.assignment_details.take().unwrap_or_default();
    snapshot.assignment_details = (requested && snapshot.assignments.is_some()).then_some(details);
}

// Re-check the recipient on the same socket as the answer or exact
// receipt lookup, including after auxiliary-route reacquisition.
async fn require_answer_actor(
    port: &dyn harw_protocol::SessionPort,
    expected_recipient: &str,
) -> Result<(), harw_protocol::PortError> {
    let snapshot = port.dod_snapshot(answer_check()).await?;
    if snapshot.source != dod::ExportSource::System
        || snapshot.health_stale != Some(false)
        || !snapshot.inbox.as_ref().is_some_and(|inbox| {
            inbox.source_current && inbox.answer_scope.as_deref() == Some(expected_recipient)
        })
    {
        return Err(harw_protocol::PortError::Denied(
            "DoD answer recipient changed or unavailable".into(),
        ));
    }
    Ok(())
}

#[uniffi::export]
impl MobileCore {
    /// Reads only the exact active authenticated DoD generation.
    pub fn dod_snapshot(
        &self,
        expected_link: u64,
        query: MobileDodQuery,
    ) -> Result<MobileDodRead, MobileError> {
        self.dod_call(expected_link, features::DOD_READ_V1, move |port, hello| {
            Box::pin(async move {
                let supports = |feature: &str| hello.features.iter().any(|name| name == feature);
                let feed_supported = supports(features::DOD_FEED_V1);
                let answer_supported = supports(features::DOD_ANSWER_V1);
                let paging_supported = supports(features::DOD_INBOX_PAGES_V1);
                let history_supported = supports(features::DOD_HISTORY_V1);
                let request = snapshot_request(query, supports)?;
                let include_inbox = request.include_inbox;
                let include_details = request.include_assigned_details;
                let mut snapshot = MobileDodSnapshot::from(port.dod_snapshot(request).await?);
                if !include_inbox
                    || !supports(features::DOD_ASSIGNED_V1)
                    || snapshot.source != "system"
                    || snapshot.health_stale != Some(false)
                    || !snapshot
                        .inbox
                        .as_ref()
                        .is_some_and(|inbox| inbox.source_current)
                {
                    snapshot.assignments = None;
                }
                keep_details(&mut snapshot, include_details);
                Ok(MobileDodRead {
                    snapshot,
                    feed_supported,
                    answer_supported,
                    paging_supported,
                    history_supported,
                })
            })
        })
    }

    /// Read the outcome of an exact saved decision, never submit it again.
    pub fn dod_answer_receipt(
        &self,
        expected_link: u64,
        expected_recipient: String,
        request: MobileDodAnswerRequest,
    ) -> Result<Option<MobileDodAnswerReceipt>, MobileError> {
        let request: dod::AnswerRequest = request.into();
        self.dod_call(
            expected_link,
            features::DOD_ANSWER_RECEIPT_V1,
            move |port, _| {
                Box::pin(async move {
                    require_answer_actor(port, &expected_recipient).await?;
                    let receipt = port.dod_answer_receipt(request.clone()).await?;
                    if receipt
                        .as_ref()
                        .is_some_and(|found| found.request != request)
                    {
                        return Err(harw_protocol::PortError::Protocol(
                            "DoD receipt mismatch".into(),
                        ));
                    }
                    Ok(receipt.map(Into::into))
                })
            },
        )
    }

    /// One exact answer; no automatic resend or generic command route.
    pub fn dod_answer(
        &self,
        expected_link: u64,
        expected_recipient: String,
        request: MobileDodAnswerRequest,
    ) -> Result<MobileDodAnswerReceipt, MobileError> {
        let request: dod::AnswerRequest = request.into();
        self.dod_call(expected_link, features::DOD_ANSWER_V1, move |port, _| {
            Box::pin(async move {
                require_answer_actor(port, &expected_recipient).await?;
                port.dod_answer(request).await
            })
        })
        .map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_and_observed_containment_are_independent() {
        let projected = MobileDodContainment::from(dod::LiveContainment {
            target_digest: "ab".repeat(32),
            observed_unix: 54,
            freeze_requested: Some(true),
            kernel_frozen: Some(false),
            warden_marker_present: None,
            warden_hold_checked_unix: None,
            warden_thaw_at_unix: None,
            network_observed_unix: Some(51),
            network_generation: Some(2),
            network_ingress: Some(false),
            network_egress: None,
        });
        assert_eq!(projected.freeze_requested, Some(true));
        assert_eq!(projected.kernel_frozen, Some(false));
        assert_eq!(projected.observed_unix, 54);
        assert_eq!(projected.network_observed_unix, Some(51));
        assert_eq!(projected.network_ingress, Some(false));
        assert_eq!(projected.network_egress, None);
    }

    #[test]
    fn sensor_detail_and_attribution_keep_unknown_apart_from_zero() {
        let sensor = |id: &str, detail: serde_json::Value| {
            serde_json::json!({
                "id": id, "state": "bound", "last_ok_unix": null,
                "readings": 0, "errors": 0, "reason": null, "detail": detail,
            })
        };
        let finding = |id: &str, attribution: serde_json::Value| {
            serde_json::json!({
                "id": id, "rule": "exec", "severity": "high", "observed_unix": 5,
                "summary": "", "instance": null, "sequence": null,
                "attribution": attribution,
            })
        };
        let known = sensor(
            "blockio-0",
            serde_json::json!({
                "family": "block_io", "capability": "read-sysfs-block",
                "configured": true, "provenance": "sysfs", "last_poll_unix": 18,
                "dropped": 0, "history": [{"at_unix": 3, "state": "bound"}],
            }),
        );
        let future = sensor("next", serde_json::json!({"family": "future"}));
        let attributed = finding(
            "known",
            serde_json::json!({
                "uid": 0, "process": {"pid": 42, "comm": "curl", "start_boottime_ns": 7},
                "cgroup": {"kernel_id": 77, "target_digest": "ab".repeat(32)},
            }),
        );
        let unknown = finding(
            "unknown",
            serde_json::json!({"uid": null, "process": null, "cgroup": null}),
        );
        let wire = serde_json::json!({
            "as_of_unix": 20, "source": "system", "installed": true,
            "warden": "unknown", "health": "readable", "health_written_unix": 19,
            "health_stale": false, "probes": null,
            "sensors": [known, future, sensor("legacy", serde_json::Value::Null)],
            "findings_state": "readable", "findings_complete": true,
            "findings": [attributed, unknown, finding("legacy", serde_json::Value::Null)],
        });
        let wire = serde_json::from_value::<dod::Snapshot>(wire).unwrap();
        let view = MobileDodSnapshot::from(wire);
        let detail = view.sensors[0].detail.as_ref().unwrap();
        assert_eq!(detail.family.as_deref(), Some("block_io"));
        assert_eq!(detail.capability.as_deref(), Some("read-sysfs-block"));
        assert_eq!(detail.configured, Some(true));
        assert_eq!(detail.provenance.as_deref(), Some("sysfs"));
        assert_eq!(detail.last_poll_unix, Some(18));
        assert_eq!(detail.dropped, Some(0));
        assert_eq!(
            detail.history,
            Some(vec![MobileDodSensorTransition {
                at_unix: 3,
                state: "bound".into(),
                reason: None,
            }])
        );
        let next = view.sensors[1].detail.as_ref().unwrap();
        assert_eq!(next.family.as_deref(), Some("unknown"));
        assert_eq!(next.dropped, None);
        assert_eq!(next.history, None);
        assert_eq!(view.sensors[2].detail, None);
        assert_eq!(
            view.findings[0].attribution,
            Some(MobileDodFindingAttribution {
                uid: Some(0),
                pid: Some(42),
                command: Some("curl".into()),
                cgroup_kid: Some(77),
                cgroup_digest: Some("ab".repeat(32)),
                start_boottime_ns: Some(7),
            })
        );
        assert_eq!(
            view.findings[1].attribution,
            Some(MobileDodFindingAttribution {
                uid: None,
                pid: None,
                command: None,
                cgroup_kid: None,
                cgroup_digest: None,
                start_boottime_ns: None,
            })
        );
        assert_eq!(view.findings[2].attribution, None);
    }

    /// The app words the neutral line itself, so state, family and reason
    /// arrive as stable keys. A newer state still reads as unknown.
    #[test]
    fn missing_hardware_reaches_the_app_as_its_own_state() {
        let state =
            |value: &str| sensor_state(serde_json::from_value(serde_json::json!(value)).unwrap());
        assert_eq!(state("not_present"), "not_present");
        assert_eq!(state("hibernating"), "unknown");
    }

    #[test]
    fn dispatcher_state_keeps_unknown_apart_from_zero_and_needs_no_inbox() {
        let view = |dispatcher: Option<serde_json::Value>| {
            let mut wire = serde_json::to_value(dod::Snapshot::no_assignments()).unwrap();
            if let Some(dispatcher) = dispatcher {
                wire["dispatcher"] = dispatcher;
            }
            MobileDodSnapshot::from(serde_json::from_value::<dod::Snapshot>(wire).unwrap())
        };
        assert_eq!(view(None).dispatcher, None);

        let stopped = view(Some(serde_json::json!({
            "state": "stopped", "since_unix": 40, "stop": "state_not_durable",
            "gap": {"at_unix": 20, "reason": "unreadable_line", "skipped_lines": 1,
                    "missing_rows": 0, "closed_unix": 30},
            "gaps_total": 2, "skipped_lines_total": 5,
        })));
        assert!(stopped.inbox.is_none());
        assert_eq!(
            stopped.dispatcher,
            Some(MobileDodDispatcher {
                state: "stopped".into(),
                since_unix: Some(40),
                stop: Some("state_not_durable".into()),
                gap: Some(MobileDodDispatcherGap {
                    at_unix: Some(20),
                    reason: "unreadable_line".into(),
                    skipped_lines: 1,
                    missing_rows: Some(0),
                    closed_unix: Some(30),
                }),
                gaps_total: 2,
                skipped_lines_total: 5,
            })
        );

        let newer = view(Some(serde_json::json!({
            "state": "resting", "stop": "moon_phase",
            "gap": {"reason": "cosmic_ray", "skipped_lines": 3},
            "gaps_total": 1, "skipped_lines_total": 3,
        })))
        .dispatcher
        .unwrap();
        assert_eq!(newer.state, "unknown");
        assert_eq!(newer.stop.as_deref(), Some("unknown"));
        assert_eq!(newer.since_unix, None);
        let gap = newer.gap.unwrap();
        assert_eq!(gap.reason, "unknown");
        assert_eq!(
            (gap.at_unix, gap.missing_rows, gap.closed_unix),
            (None, None, None)
        );
    }

    /// Every state, stop and gap reason the server knows keeps its wire name.
    #[test]
    fn dispatcher_keys_match_the_wire_names() {
        let project = |state: &str, stop: Option<&str>, reason: &str| {
            let view: dod::DispatcherView = serde_json::from_value(serde_json::json!({
                "state": state, "stop": stop,
                "gap": {"reason": reason, "skipped_lines": 0},
                "gaps_total": 1, "skipped_lines_total": 0,
            }))
            .unwrap();
            MobileDodDispatcher::from(view)
        };
        for state in ["following", "waiting_for_source", "stopped"] {
            assert_eq!(project(state, None, "missing_rows").state, state);
        }
        for stop in ["state_not_durable", "run_unsettled", "source_refused"] {
            let view = project("stopped", Some(stop), "missing_rows");
            assert_eq!(view.stop.as_deref(), Some(stop));
        }
        for reason in [
            "missing_rows",
            "unreadable_line",
            "legacy_coverage",
            "unrecorded",
        ] {
            let gap = project("following", None, reason).gap.unwrap();
            assert_eq!((gap.reason.as_str(), gap.missing_rows), (reason, None));
        }
    }

    #[test]
    fn legacy_health_numbers_without_presence_are_unknown() {
        let mut wire = serde_json::json!({
            "as_of_unix": 20, "source": "system", "installed": true,
            "warden": "unknown", "health": "readable", "health_written_unix": 19,
            "health_stale": false, "sensors": [{
                "id": "exec", "state": "bound", "last_ok_unix": null,
                "readings": 0, "errors": 0, "reason": null,
            }],
            "probes": {"connected": 0, "events": 0, "dropped": 0, "rejected": 0, "decode_errors": 0},
            "findings_state": "missing", "findings_complete": false, "findings": [],
        });
        let legacy =
            MobileDodSnapshot::from(serde_json::from_value::<dod::Snapshot>(wire.clone()).unwrap());
        assert_eq!(legacy.health_schema_version, None);
        assert_eq!(legacy.sensors[0].readings, None);
        assert_eq!(legacy.expected_sensors, None);
        assert_eq!(legacy.probes.unwrap().decode_errors, None);
        assert!(legacy.coverage.is_none());
        wire["sensors"][0]["readings_reported"] = true.into();
        wire["health_schema_version"] = 1.into();
        wire["probes"]["reported"] = serde_json::json!({
            "connected": false, "events": false, "dropped": false,
            "rejected": false, "decode_errors": true,
        });
        let current =
            MobileDodSnapshot::from(serde_json::from_value::<dod::Snapshot>(wire).unwrap());
        assert_eq!(current.health_schema_version, Some(1));
        assert_eq!(current.sensors[0].readings, Some(0));
        assert_eq!(current.sensors[0].errors, None);
        assert_eq!(current.probes.unwrap().decode_errors, Some(0));
    }

    fn request(
        query: MobileDodQuery,
        granted: &[&str],
    ) -> Result<dod::SnapshotRequest, harw_protocol::PortError> {
        snapshot_request(query, |feature: &str| {
            granted.iter().any(|name| *name == feature)
        })
    }

    fn history_query(before: Option<&str>) -> MobileDodQuery {
        MobileDodQuery {
            include_verdicts: false,
            feed: None,
            include_inbox: false,
            journal_after: None,
            question_after: None,
            verdict_before: None,
            history: Some(MobileDodHistoryRequest {
                before: before.map(|position| MobileDodHistoryCursor {
                    position: position.into(),
                }),
            }),
            include_assigned_details: true,
        }
    }

    #[test]
    fn an_old_server_receives_nothing_new() {
        let granted = [
            features::DOD_READ_V1,
            features::DOD_VERDICTS_V1,
            features::DOD_FEED_V1,
            features::DOD_INBOX_V1,
            features::DOD_INBOX_PAGES_V1,
        ];
        // A cursor that is never sent is not checked either.
        for before in [None, Some("e1.41"), Some("a b")] {
            let query = MobileDodQuery {
                include_verdicts: true,
                include_inbox: true,
                ..history_query(before)
            };
            assert_eq!(
                serde_json::to_value(request(query, &granted).unwrap()).unwrap(),
                serde_json::json!({"include_verdicts": true, "include_inbox": true})
            );
        }
    }

    /// The request is read strictly, so an unknown field costs the whole read.
    #[test]
    fn details_are_only_requested_with_the_inbox_and_every_grant() {
        let all = [
            features::DOD_READ_V1,
            features::DOD_INBOX_V1,
            features::DOD_ASSIGNED_V1,
            features::DOD_ASSIGNED_DETAIL_V1,
        ];
        let read = |granted: &[&str], include_inbox: bool, include_assigned_details: bool| {
            let query = MobileDodQuery {
                include_inbox,
                history: None,
                include_assigned_details,
                ..history_query(None)
            };
            let request = request(query, granted).unwrap();
            request.validate().unwrap();
            serde_json::to_value(request).unwrap()
        };
        let inbox = serde_json::json!({"include_inbox": true});
        assert_eq!(
            read(&all, true, true),
            serde_json::json!({"include_inbox": true, "include_assigned_details": true})
        );
        assert_eq!(read(&all, true, false), inbox);
        assert_eq!(read(&all, false, true), serde_json::json!({}));
        // A server which knows assignments but no details.
        assert_eq!(read(&all[..3], true, true), inbox);
        let without_assignments = [all[0], all[1], all[3]];
        assert_eq!(read(&without_assignments, true, true), inbox);
    }

    #[test]
    fn a_new_server_is_asked_for_origins_and_only_the_requested_page() {
        let granted = [features::DOD_READ_V1, features::DOD_HISTORY_V1];
        let plain = MobileDodQuery {
            history: None,
            ..history_query(None)
        };
        for (query, expected) in [
            (plain, serde_json::json!({"include_origin": true})),
            (
                history_query(None),
                serde_json::json!({"include_origin": true, "history": {}}),
            ),
            (
                history_query(Some("e1.41")),
                serde_json::json!({"include_origin": true, "history": {"before": "e1.41"}}),
            ),
        ] {
            let request = request(query, &granted).unwrap();
            request.validate().unwrap();
            assert_eq!(serde_json::to_value(request).unwrap(), expected);
        }
    }

    /// `Denied` would read as an unsupported server and retire the wake grant.
    #[test]
    fn a_malformed_history_cursor_is_refused_without_repeating_it() {
        let granted = [features::DOD_READ_V1, features::DOD_HISTORY_V1];
        for bad in ["", "a b"] {
            let error = request(history_query(Some(bad)), &granted).unwrap_err();
            assert!(matches!(error, harw_protocol::PortError::Protocol(_)));
            assert!(bad.is_empty() || !error.to_string().contains(bad));
        }
    }

    #[test]
    fn the_answer_check_asks_for_the_inbox_only() {
        assert_eq!(
            serde_json::to_value(answer_check()).unwrap(),
            serde_json::json!({"include_inbox": true})
        );
    }

    /// Every key the server knows keeps its wire name. A newer one arrives
    /// as unknown, or as other for a reason.
    #[test]
    fn origin_and_history_keys_match_the_wire_names() {
        let wire = |name: &str| serde_json::json!(name);
        for name in [
            "host",
            "sensor",
            "user",
            "process",
            "service",
            "container",
            "port",
            "protocol",
            "bind_address",
            "remote_address",
            "path",
            "unknown",
        ] {
            let kind = serde_json::from_value(wire(name)).unwrap();
            assert_eq!(origin_kind(kind), name);
        }
        for name in ["observed", "derived", "unknown"] {
            let certainty = serde_json::from_value(wire(name)).unwrap();
            assert_eq!(origin_certainty(certainty), name);
        }
        for name in [
            "no_permission",
            "process_ended",
            "not_reported",
            "several_sources",
            "withheld",
            "unverified_source",
            "other",
        ] {
            let reason = serde_json::from_value(wire(name)).unwrap();
            assert_eq!(origin_reason(reason), name);
        }
        for name in ["group", "repeated", "single", "unknown"] {
            let kind = serde_json::from_value(wire(name)).unwrap();
            assert_eq!(incident_kind(kind), name);
        }
        for name in [
            "notice",
            "dropped",
            "starved",
            "withdrawn",
            "answered",
            "failed",
            "verdict",
            "unknown",
        ] {
            let outcome = serde_json::from_value(wire(name)).unwrap();
            assert_eq!(incident_outcome(outcome), name);
        }
        let newer = || wire("moon_phase");
        assert_eq!(
            origin_kind(serde_json::from_value(newer()).unwrap()),
            "unknown"
        );
        assert_eq!(
            origin_certainty(serde_json::from_value(newer()).unwrap()),
            "unknown"
        );
        assert_eq!(
            origin_reason(serde_json::from_value(newer()).unwrap()),
            "other"
        );
        assert_eq!(
            incident_kind(serde_json::from_value(newer()).unwrap()),
            "unknown"
        );
        assert_eq!(
            incident_outcome(serde_json::from_value(newer()).unwrap()),
            "unknown"
        );
    }

    #[test]
    fn a_missing_origin_fact_keeps_its_reason_and_is_never_derived() {
        let instance = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
        let row = |id: &str| {
            serde_json::json!({
                "id": id, "rule": "listener-new", "severity": "high", "observed_unix": 12,
                "summary": "evidence", "instance": null, "sequence": null,
            })
        };
        let mut located = row("located");
        located["origin"] = serde_json::json!({"facts": [
            {"kind": "port", "value": "8080", "certainty": "observed"},
            {"kind": "process", "certainty": "unknown", "reason": "no_permission"},
            {"kind": "satellite", "value": "a", "certainty": "derived"},
        ]});
        // Left out for size: what the row already said about its source stays.
        let mut shortened = row("shortened");
        shortened["attribution"] = serde_json::json!({
            "uid": 0, "process": {"pid": 42, "comm": "curl"},
            "cgroup": {"kernel_id": 77, "target_digest": "ab".repeat(32)},
        });
        let mut replayed = row("replayed");
        replayed["instance"] = instance.into();
        replayed["sequence"] = 1.into();
        replayed["origin"] = serde_json::json!({
            "facts": [], "first_seen_unix": 12, "occurrences": 3,
        });
        let head = serde_json::json!({"instance": instance, "sequence": 1});
        let mut wire = serde_json::to_value(dod::Snapshot::no_assignments()).unwrap();
        wire["source"] = "system".into();
        wire["findings_state"] = "readable".into();
        wire["findings"] = serde_json::json!([located, shortened]);
        wire["feed_head"] = head.clone();
        wire["feed"] = serde_json::json!({
            "gap": false, "more": false, "next": head, "rows": [replayed],
        });
        let view = MobileDodSnapshot::from(serde_json::from_value::<dod::Snapshot>(wire).unwrap());

        let fact = |kind: &str, value: Option<&str>, certainty: &str, reason: Option<&str>| {
            MobileDodOriginFact {
                kind: kind.into(),
                value: value.map(Into::into),
                certainty: certainty.into(),
                reason: reason.map(Into::into),
            }
        };
        assert_eq!(
            view.findings[0].origin,
            Some(MobileDodOrigin {
                facts: vec![
                    fact("port", Some("8080"), "observed", None),
                    fact("process", None, "unknown", Some("no_permission")),
                    fact("unknown", Some("a"), "derived", None),
                ],
                first_seen_unix: None,
                occurrences: None,
            })
        );
        assert_eq!(view.findings[1].origin, None);
        let known = view.findings[1].attribution.as_ref().unwrap();
        assert_eq!((known.uid, known.pid), (Some(0), Some(42)));
        assert_eq!(
            view.feed.unwrap().rows[0].origin,
            Some(MobileDodOrigin {
                facts: Vec::new(),
                first_seen_unix: Some(12),
                occurrences: Some(3),
            })
        );
    }

    #[test]
    fn a_history_page_keeps_lost_details_and_an_empty_page_apart() {
        let view = |history: Option<serde_json::Value>| {
            let mut wire = serde_json::to_value(dod::Snapshot::no_assignments()).unwrap();
            if let Some(history) = history {
                wire["history"] = history;
            }
            let wire = serde_json::from_value::<dod::Snapshot>(wire).unwrap();
            MobileDodSnapshot::from(wire).history
        };
        assert_eq!(view(None), None);
        assert_eq!(
            view(Some(serde_json::json!({
                "rows": [], "total": 0, "unreadable_lines": 0, "complete": true,
            }))),
            Some(MobileDodHistoryPage {
                rows: Vec::new(),
                next_before: None,
                cursor_lost: false,
                total: 0,
                oldest_unix: None,
                unreadable_lines: 0,
                complete: true,
            })
        );

        let page = view(Some(serde_json::json!({
            "rows": [
                {"id": "b", "kind": "group", "incident_id": 4, "rule": "listener-new",
                 "severity": "high", "summary": "evidence", "first_unix": 20,
                 "last_unix": 30, "reports": 5, "findings": ["one", "two"],
                 "outcome": "dropped", "origin": {"facts": [], "occurrences": 5}},
                {"id": "a", "kind": "single", "first_unix": 10, "last_unix": 10,
                 "reports": 1, "findings": ["gone"]},
            ],
            "next_before": "e1.41", "cursor_lost": true, "total": 48,
            "unreadable_lines": 3, "complete": false,
        })))
        .unwrap();
        assert_eq!(
            page.rows,
            vec![
                MobileDodIncidentEntry {
                    id: "b".into(),
                    kind: "group".into(),
                    incident_id: Some(4),
                    rule: Some("listener-new".into()),
                    severity: Some("high".into()),
                    summary: Some("evidence".into()),
                    first_unix: 20,
                    last_unix: 30,
                    reports: 5,
                    findings: vec!["one".into(), "two".into()],
                    outcome: Some("dropped".into()),
                    origin: Some(MobileDodOrigin {
                        facts: Vec::new(),
                        first_seen_unix: None,
                        occurrences: Some(5),
                    }),
                },
                MobileDodIncidentEntry {
                    id: "a".into(),
                    kind: "single".into(),
                    incident_id: None,
                    rule: None,
                    severity: None,
                    summary: None,
                    first_unix: 10,
                    last_unix: 10,
                    reports: 1,
                    findings: vec!["gone".into()],
                    outcome: None,
                    origin: None,
                },
            ]
        );
        assert!(page.cursor_lost && !page.complete);
        assert_eq!((page.total, page.unreadable_lines), (48, 3));
        assert_eq!(page.oldest_unix, None);

        // The issued position goes back unchanged.
        let next = page.next_before.unwrap();
        assert_eq!(next.position, "e1.41");
        let older = request(
            history_query(Some(&next.position)),
            &[features::DOD_HISTORY_V1],
        )
        .unwrap();
        let before = older.history.unwrap().before.unwrap();
        assert_eq!(before.as_str(), next.position);
    }

    const SENTINEL: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";

    fn detail_wire(candidate: serde_json::Value, prior: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "incident": {"instance": SENTINEL, "sequence": 5},
            "observed_unix": 30,
            "candidate": candidate,
            "evidence": {"answers_withheld": false},
            "prior": prior,
        })
    }

    /// The wire drops an entry it cannot read, so the count is checked first.
    fn details(rows: Vec<serde_json::Value>) -> Vec<MobileDodAssignmentDetail> {
        let count = rows.len();
        let mut wire = serde_json::to_value(dod::Snapshot::no_assignments()).unwrap();
        wire["assigned_details"] = rows.into();
        let wire = serde_json::from_value::<dod::Snapshot>(wire).unwrap();
        let details = MobileDodSnapshot::from(wire)
            .assignment_details
            .unwrap_or_default();
        assert_eq!(details.len(), count);
        details
    }

    #[test]
    fn a_stored_recommendation_arrives_with_its_evidence_and_past_decisions() {
        let digest = harw_types::ContentDigest::of(b"observation");
        let mut wire = detail_wire(
            serde_json::json!({
                "state": "stored",
                "operation": {"kind": "enforcement_proposal", "action": "isolate_network"},
                "consequence": "blocks_network", "reversibility": "reversible",
                "approval": "signed_operator_action", "uncertainty": ["target_unknown"],
                "created_unix": 20, "deadline_unix": 40, "progress": "open", "stale": true,
            }),
            serde_json::json!({
                "state": "compared",
                "decisions": [{"answer": "treat_as_low", "decided_unix": 10, "pinned": true}],
                "omitted": 2, "preferences": ["evidence_first"],
            }),
        );
        wire["evidence"] = serde_json::json!({
            "supporting": [
                {"reference": {"source": "finding_record", "digest": digest,
                               "incomplete": false}, "stale": false},
                {"reference": {"source": "sensor_coverage", "digest": digest,
                               "observed_unix": 28, "incomplete": true}, "stale": false},
            ],
            "contradicting": [
                {"reference": {"source": "triage_verdict", "digest": digest,
                               "observed_unix": 0, "incomplete": false}, "stale": true},
            ],
            "answers_withheld": true,
        });
        wire["coverage"] = serde_json::json!(["source_gap"]);
        let evidence = |source, observed_unix, incomplete, stale| MobileDodEvidence {
            source,
            observed_unix,
            incomplete,
            stale,
        };
        assert_eq!(
            details(vec![wire]),
            vec![MobileDodAssignmentDetail {
                sentinel: SENTINEL.into(),
                sequence: 5,
                observed_unix: 30,
                candidate: MobileDodCandidateState::Stored {
                    candidate: MobileDodCandidate {
                        operation: MobileDodCandidateOperation::EnforcementProposal {
                            action: MobileDodDefenseAction::IsolateNetwork,
                        },
                        consequence: MobileDodConsequence::BlocksNetwork,
                        reversibility: MobileDodReversibility::Reversible,
                        approval: MobileDodRequiredApproval::SignedOperatorAction,
                        uncertainty: vec![MobileDodUncertainty::TargetUnknown],
                        created_unix: 20,
                        deadline_unix: 40,
                        progress: MobileDodCandidateProgress::Open,
                        stale: true,
                    },
                },
                supporting: vec![
                    evidence(MobileDodEvidenceSource::FindingRecord, None, false, false),
                    evidence(
                        MobileDodEvidenceSource::SensorCoverage,
                        Some(28),
                        true,
                        false,
                    ),
                ],
                contradicting: vec![evidence(
                    MobileDodEvidenceSource::TriageVerdict,
                    Some(0),
                    false,
                    true,
                )],
                answers_withheld: true,
                coverage: vec![MobileDodUncertainty::SourceGap],
                prior: MobileDodPrior::Compared {
                    decisions: vec![MobileDodPriorDecision {
                        answer: MobileDodAnswer::TreatAsLow,
                        decided_unix: 10,
                        pinned: true,
                    }],
                    omitted: 2,
                    preferences: vec![MobileDodPreference::EvidenceFirst],
                },
                containment: None,
                reviews: Vec::new(),
                work: None,
            }]
        );
    }

    #[test]
    fn missing_rights_unreadable_and_empty_context_stay_distinct() {
        let state = |name: &str| serde_json::json!({"state": name});
        let compared = MobileDodPrior::Compared {
            decisions: Vec::new(),
            omitted: 0,
            preferences: Vec::new(),
        };
        for (candidate, prior, expected) in [
            (
                "not_granted",
                "not_granted",
                (
                    MobileDodCandidateState::NotGranted,
                    MobileDodPrior::NotGranted,
                ),
            ),
            (
                "unreadable",
                "not_comparable",
                (
                    MobileDodCandidateState::Unreadable,
                    MobileDodPrior::NotComparable,
                ),
            ),
            (
                "none_stored",
                "compared",
                (MobileDodCandidateState::NoneStored, compared),
            ),
        ] {
            let detail = details(vec![detail_wire(state(candidate), state(prior))]).remove(0);
            assert_eq!((detail.candidate, detail.prior), expected);
        }
    }

    /// Both sides use the same names, so a swapped arm shows up here.
    #[test]
    fn every_detail_value_keeps_its_meaning() {
        use dod::containment_plan::{PlanStepState, ProtectedTarget, StepBlock, TargetClass};
        use dod::incident::{
            AssessmentLeaning, AssessmentQuestion, Consequence, DimensionState, EvidenceSource,
            HypothesisKind, RequiredApproval, Reversibility, ReviewOutcome, ReviewReading,
            Uncertainty,
        };
        use dod::{
            ApplicationEvent, AssignedCheckState, AssignedLinkKind, AssignedOperation,
            CandidateProgress, ReviewedPreference, TriageAnswer,
        };
        use harw_types::dod_audit::DefenseAction;

        fn same<W, M>(values: &[W])
        where
            W: Copy + std::fmt::Debug,
            M: From<W> + std::fmt::Debug,
        {
            for value in values {
                assert_eq!(format!("{:?}", M::from(*value)), format!("{value:?}"));
            }
        }
        same::<_, MobileDodCandidateProgress>(&[
            CandidateProgress::Open,
            CandidateProgress::Underway,
            CandidateProgress::Completed,
            CandidateProgress::Verified,
            CandidateProgress::Failed,
            CandidateProgress::Uncertain,
        ]);
        same::<_, MobileDodConsequence>(&[
            Consequence::NoTargetChange,
            Consequence::TriageRoutingOnly,
            Consequence::PausesProcesses,
            Consequence::ResumesProcesses,
            Consequence::BlocksNetwork,
            Consequence::RestoresNetwork,
            Consequence::EndsProcesses,
        ]);
        same::<_, MobileDodReversibility>(&[
            Reversibility::NotApplicable,
            Reversibility::Reversible,
            Reversibility::Irreversible,
        ]);
        same::<_, MobileDodRequiredApproval>(&[
            RequiredApproval::OwnerReview,
            RequiredApproval::OperatorAnswer,
            RequiredApproval::SignedOperatorAction,
        ]);
        same::<_, MobileDodUncertainty>(&[
            Uncertainty::SourceGap,
            Uncertainty::SensorUnbound,
            Uncertainty::CoverageIncomplete,
            Uncertainty::IndirectBasis,
            Uncertainty::TargetUnknown,
            Uncertainty::ReceiptUnresolved,
        ]);
        same::<_, MobileDodEvidenceSource>(&[
            EvidenceSource::FindingRecord,
            EvidenceSource::SensorCoverage,
            EvidenceSource::LiveContainment,
            EvidenceSource::DefenseReceipt,
            EvidenceSource::TriageVerdict,
            EvidenceSource::OperatorAnswer,
        ]);
        same::<_, MobileDodPreference>(&[
            ReviewedPreference::EvidenceFirst,
            ReviewedPreference::SummaryFirst,
            ReviewedPreference::ExplainImpact,
            ReviewedPreference::ExplainUncertainty,
        ]);
        same::<_, MobileDodAnswer>(&[
            TriageAnswer::AllowCurrent,
            TriageAnswer::TreatAsLow,
            TriageAnswer::TreatNormally,
        ]);
        let actions = [
            DefenseAction::Freeze,
            DefenseAction::Thaw,
            DefenseAction::IsolateNetwork,
            DefenseAction::LiftIsolation,
            DefenseAction::KillProcessTree,
        ];
        same::<_, MobileDodDefenseAction>(&actions);
        same::<_, MobileDodCandidateOperation>(&[
            AssignedOperation::VerifyEvidence,
            AssignedOperation::Classification,
            AssignedOperation::HumanQuestion,
        ]);
        for action in actions {
            same::<_, MobileDodCandidateOperation>(&[
                AssignedOperation::ReconcileReceipt { action },
                AssignedOperation::EnforcementProposal { action },
            ]);
        }
        same::<_, MobileDodTargetClass>(&[
            TargetClass::JobCgroup,
            TargetClass::ServiceGroup,
            TargetClass::SharedGroup,
            TargetClass::Unsupported,
        ]);
        same::<_, MobileDodProtectedTarget>(&[
            ProtectedTarget::DefenseService,
            ProtectedTarget::SystemService,
            ProtectedTarget::Init,
            ProtectedTarget::UserManager,
            ProtectedTarget::UserSession,
        ]);
        same::<_, MobileDodProtectionKind>(&PROTECTIONS);
        same::<_, MobileDodProtectionState>(&[
            DimensionState::Applied,
            DimensionState::NotApplied,
            DimensionState::Unknown,
        ]);
        same::<_, MobileDodPlanStepState>(&[
            PlanStepState::AwaitingApproval,
            PlanStepState::Applied,
            PlanStepState::Waiting,
            PlanStepState::Uncertain,
        ]);
        let blocks = [
            StepBlock::TargetUnknown,
            StepBlock::UnsupportedTarget,
            StepBlock::SharedTarget,
            StepBlock::ProtectedTarget,
            StepBlock::EvidenceIncomplete,
            StepBlock::ControlUnknown,
        ];
        same::<_, MobileDodStepBlock>(&blocks);
        for reason in blocks {
            same::<_, MobileDodPlanStepState>(&[PlanStepState::Blocked { reason }]);
        }
        same::<_, MobileDodReviewOutcome>(&[
            ReviewOutcome::Agrees,
            ReviewOutcome::Disagrees,
            ReviewOutcome::Unresolved,
            ReviewOutcome::NotCompared,
        ]);
        same::<_, MobileDodReviewReading>(&[
            ReviewReading::Harmful,
            ReviewReading::NotHarmful,
            ReviewReading::Unresolved,
        ]);
        same::<_, MobileDodLeaning>(&[
            AssessmentLeaning::LikelyHarmful,
            AssessmentLeaning::LikelyLegitimate,
            AssessmentLeaning::Inconclusive,
        ]);
        same::<_, MobileDodHypothesisKind>(&[
            HypothesisKind::HarmfulActivity,
            HypothesisKind::LegitimateActivity,
            HypothesisKind::IncompleteObservation,
        ]);
        same::<_, MobileDodAssessmentQuestion>(&[
            AssessmentQuestion::ActivityExpected,
            AssessmentQuestion::RecentChangeApproved,
            AssessmentQuestion::TargetOwnerKnown,
            AssessmentQuestion::SensorCoverageRestored,
            AssessmentQuestion::ReceiptReconciled,
            AssessmentQuestion::SimilarFindingsElsewhere,
        ]);
        same::<_, MobileDodLinkKind>(&[
            AssignedLinkKind::Session,
            AssignedLinkKind::Terminal,
            AssignedLinkKind::Work,
        ]);
        same::<_, MobileDodLinkEvent>(&[
            ApplicationEvent::DeviceAdmitted,
            ApplicationEvent::DeviceRefused,
            ApplicationEvent::DeviceRevoked,
            ApplicationEvent::DevicePolicyInvalidated,
            ApplicationEvent::TerminalOpened,
            ApplicationEvent::TerminalOpenReplayed,
            ApplicationEvent::TerminalAttached,
            ApplicationEvent::TerminalDetached,
            ApplicationEvent::TerminalCloseAccepted,
            ApplicationEvent::TerminalExited,
            ApplicationEvent::TerminalRevoked,
            ApplicationEvent::TerminalLost,
            ApplicationEvent::TerminalControlRefused,
            ApplicationEvent::TerminalChannelEnded,
            ApplicationEvent::CommandAdmitted,
            ApplicationEvent::CommandRefused,
            ApplicationEvent::CommandReceiptOnly,
            ApplicationEvent::CommandUnavailable,
            ApplicationEvent::ToolAdmitted,
            ApplicationEvent::ToolRefused,
            ApplicationEvent::ToolResultWithheld,
            ApplicationEvent::SandboxRefused,
        ]);
        same::<_, MobileDodCheckState>(&[
            AssignedCheckState::Running,
            AssignedCheckState::Complete,
            AssignedCheckState::Partial,
            AssignedCheckState::NotAllowed,
            AssignedCheckState::BudgetUsed,
            AssignedCheckState::PermissionBusy,
            AssignedCheckState::Withdrawn,
            AssignedCheckState::OutcomeUnknown,
        ]);
    }

    /// Every part with the same `state`, except where a part names it
    /// differently.
    fn work_wire(state: &str, links: &str, recovery: &str) -> serde_json::Value {
        serde_json::json!({
            "assessment": {"state": state}, "links": {"state": links},
            "checks": {"state": state}, "evidence": {"state": state},
            "analysis": {"state": state}, "recovery": {"state": recovery},
        })
    }

    fn worked(work: Option<serde_json::Value>) -> Option<MobileDodAssignedWork> {
        let mut wire = detail_wire(
            serde_json::json!({"state": "none_stored"}),
            serde_json::json!({"state": "not_granted"}),
        );
        if let Some(work) = work {
            wire["work"] = work;
        }
        let detail = details(vec![wire]).remove(0);
        let digest = harw_types::ContentDigest::of(b"observation").to_string();
        assert!(!format!("{detail:?}").contains(&digest));
        detail.work
    }

    #[test]
    fn stored_work_arrives_complete_and_without_a_digest() {
        let digest = harw_types::ContentDigest::of(b"observation");
        let work = worked(Some(serde_json::json!({
            "assessment": {
                "state": "stored",
                "result": {
                    "assessment": "likely_harmful",
                    "hypotheses": [{"kind": "harmful_activity",
                                    "supporting": ["finding_record"], "contradicting": []}],
                    "counterevidence": [], "uncertainty": ["source_gap"],
                    "next_questions": ["activity_expected"],
                },
                "model": "m", "created_unix": 20, "stale": true,
            },
            "links": {
                "state": "linked", "omitted": 3,
                "rows": [{"kind": "terminal", "reference": "0123456789ab",
                          "event": "terminal_detached", "observed_unix": 21,
                          "certain": false, "incomplete": true, "current": false}],
            },
            "checks": {
                "state": "stored", "omitted": 1,
                "rows": [{"state": "partial", "started_unix": 22, "recording_proposed": true}],
            },
            "evidence": {
                "state": "stored", "omitted": 2,
                "rows": [{"source": "preserved_snapshot", "digest": digest,
                          "observed_unix": 23, "incomplete": true}],
            },
            "analysis": {
                "state": "finished", "succeeded": false,
                "reference": {"source": "isolated_analysis", "digest": digest,
                              "incomplete": false},
            },
            "recovery": {"state": "planned", "revision": 2, "steps": 3, "done": 1, "blockers": 0},
        })));
        assert_eq!(
            work,
            Some(MobileDodAssignedWork {
                assessment: MobileDodAssessmentState::Stored {
                    assessment: MobileDodStoredAssessment {
                        leaning: MobileDodLeaning::LikelyHarmful,
                        hypotheses: vec![MobileDodHypothesis {
                            kind: MobileDodHypothesisKind::HarmfulActivity,
                            supporting: vec![MobileDodEvidenceSource::FindingRecord],
                            contradicting: Vec::new(),
                        }],
                        counterevidence: Vec::new(),
                        uncertainty: vec![MobileDodUncertainty::SourceGap],
                        questions: vec![MobileDodAssessmentQuestion::ActivityExpected],
                        model: "m".into(),
                        created_unix: 20,
                        stale: true,
                    },
                },
                links: MobileDodLinks::Linked {
                    rows: vec![MobileDodLink {
                        kind: MobileDodLinkKind::Terminal,
                        reference: "0123456789ab".into(),
                        event: MobileDodLinkEvent::TerminalDetached,
                        observed_unix: 21,
                        certain: false,
                        incomplete: true,
                        current: false,
                    }],
                    omitted: 3,
                },
                checks: MobileDodChecks::Stored {
                    rows: vec![MobileDodCheck {
                        state: MobileDodCheckState::Partial,
                        started_unix: 22,
                        observed_unix: None,
                        recording_proposed: true,
                    }],
                    omitted: 1,
                },
                evidence: MobileDodPreserved::Stored {
                    rows: vec![MobileDodWorkEvidence {
                        observed_unix: Some(23),
                        incomplete: true,
                    }],
                    omitted: 2,
                },
                analysis: MobileDodAnalysis::Finished {
                    succeeded: Some(false),
                    reference: Some(MobileDodWorkEvidence {
                        observed_unix: None,
                        incomplete: false,
                    }),
                },
                recovery: MobileDodRecovery::Planned {
                    plan: MobileDodRecoveryPlan {
                        revision: 2,
                        steps: 3,
                        done: 1,
                        blockers: 0,
                    },
                },
            })
        );
    }

    #[test]
    fn unknown_missing_unreadable_and_empty_work_stay_distinct() {
        assert_eq!(worked(None), None);
        for (state, links, recovery, expected) in [
            (
                "not_granted",
                "not_granted",
                "not_granted",
                MobileDodAssignedWork {
                    assessment: MobileDodAssessmentState::NotGranted,
                    links: MobileDodLinks::NotGranted,
                    checks: MobileDodChecks::NotGranted,
                    evidence: MobileDodPreserved::NotGranted,
                    analysis: MobileDodAnalysis::NotGranted,
                    recovery: MobileDodRecovery::NotGranted,
                },
            ),
            (
                "unreadable",
                "unreadable",
                "unreadable",
                MobileDodAssignedWork {
                    assessment: MobileDodAssessmentState::Unreadable,
                    links: MobileDodLinks::Unreadable,
                    checks: MobileDodChecks::Unreadable,
                    evidence: MobileDodPreserved::Unreadable,
                    analysis: MobileDodAnalysis::Unreadable,
                    recovery: MobileDodRecovery::Unreadable,
                },
            ),
            (
                "none_stored",
                "none_observed",
                "no_plan",
                MobileDodAssignedWork {
                    assessment: MobileDodAssessmentState::NoneStored,
                    links: MobileDodLinks::NoneObserved,
                    checks: MobileDodChecks::NoneStored,
                    evidence: MobileDodPreserved::NoneStored,
                    analysis: MobileDodAnalysis::NoneStored,
                    recovery: MobileDodRecovery::NoPlan,
                },
            ),
        ] {
            assert_eq!(
                worked(Some(work_wire(state, links, recovery))),
                Some(expected)
            );
        }
        // A result without its report is unknown and not a failure.
        let mut finished = work_wire("not_granted", "not_granted", "not_granted");
        finished["analysis"] = serde_json::json!({"state": "finished"});
        assert_eq!(
            worked(Some(finished)).map(|work| work.analysis),
            Some(MobileDodAnalysis::Finished {
                succeeded: None,
                reference: None,
            })
        );
    }

    #[test]
    fn a_plan_names_every_protection_and_a_review_leaves_out_its_texts() {
        let mut wire = detail_wire(
            serde_json::json!({"state": "none_stored"}),
            serde_json::json!({"state": "not_granted"}),
        );
        let old = details(vec![wire.clone()]).remove(0);
        assert_eq!((old.containment, old.reviews), (None, Vec::new()));

        wire["containment"] = serde_json::json!({
            "dimensions": [{
                "dimension": "network_egress", "state": "not_applied", "partial": true,
                "desired": true, "observed_unix": 28,
            }],
            "steps": [{
                "action": "freeze",
                "terms": {
                    "consequence": "pauses_processes", "reversibility": "reversible",
                    "approval": "signed_operator_action", "verification": ["kernel_frozen_state"],
                },
                "status": {"state": "blocked", "reason": "target_unknown"},
            }],
            "deadline_unix": 40,
        });
        wire["reviews"] = serde_json::json!([{
            "author": "second-01", "outcome": "disagrees", "reading": "not_harmful",
            "findings": ["free model text"], "omitted": 1, "conclusion_included": true,
            "stale": false, "created_unix": 29,
        }]);
        let detail = details(vec![wire]).remove(0);
        assert!(!format!("{detail:?}").contains("free model text"));
        let plan = detail.containment.unwrap();
        assert_eq!((plan.target_class, plan.tasks), (None, None));
        assert!(plan.protected_targets.is_empty());
        assert_eq!(plan.deadline_unix, 40);
        assert_eq!(
            plan.steps,
            vec![MobileDodPlanStep {
                action: MobileDodDefenseAction::Freeze,
                state: MobileDodPlanStepState::Blocked {
                    reason: MobileDodStepBlock::TargetUnknown,
                },
            }]
        );
        assert_eq!(plan.protections.len(), 10);
        let (unknown, known): (Vec<_>, Vec<_>) = plan
            .protections
            .into_iter()
            .partition(|row| row.state == MobileDodProtectionState::Unknown);
        assert_eq!(unknown.len(), 9);
        assert!(
            unknown
                .iter()
                .all(|row| !row.partial && row.observed_unix.is_none())
        );
        assert_eq!(
            known,
            vec![MobileDodProtection {
                kind: MobileDodProtectionKind::NetworkEgress,
                state: MobileDodProtectionState::NotApplied,
                partial: true,
                observed_unix: Some(28),
            }]
        );
        assert_eq!(
            detail.reviews,
            vec![MobileDodReview {
                author: "second-01".into(),
                outcome: MobileDodReviewOutcome::Disagrees,
                reading: MobileDodReviewReading::NotHarmful,
                conclusion_included: true,
                stale: false,
                created_unix: 29,
            }]
        );
    }

    #[test]
    fn offered_but_not_released_details_differ_from_an_older_server() {
        let plain = MobileDodSnapshot::from(dod::Snapshot::no_assignments());
        assert_eq!(plain.assignment_details, None);
        let known = details(vec![detail_wire(
            serde_json::json!({"state": "none_stored"}),
            serde_json::json!({"state": "not_granted"}),
        )]);
        let kept = |found: Option<&Vec<MobileDodAssignmentDetail>>, assigned: bool, requested| {
            let mut snapshot = plain.clone();
            snapshot.assignment_details = found.cloned();
            if !assigned {
                snapshot.assignments = None;
            }
            keep_details(&mut snapshot, requested);
            snapshot.assignment_details
        };
        assert_eq!(kept(None, true, true), Some(Vec::new()));
        assert_eq!(kept(Some(&known), true, true).as_ref(), Some(&known));
        assert_eq!(kept(Some(&known), true, false), None);
        assert_eq!(kept(Some(&known), false, true), None);
        assert_eq!(kept(None, true, false), None);
    }
}
