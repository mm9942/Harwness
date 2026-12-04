//! Mobile DoD projection and separately granted exact operator answers.
//! No generic command, local fallback, or privileged execution path.
use harw_protocol::{PortError, dod, session_wire::features};
use crate::{MobileCore, MobileError};

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodSensor {
    pub id: String,
    pub state: String,
    pub last_ok_unix: Option<i64>,
    pub readings: u64,
    pub errors: u64,
    pub reason: Option<String>,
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
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodProbeCounters {
    pub connected: u64,
    pub events: u64,
    pub dropped: u64,
    pub rejected: u64,
    pub decode_errors: u64,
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
pub enum MobileDodAnswer { AllowCurrent, TreatAsLow, TreatNormally }

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDodDisposition { SkippedCurrentTriage, TriageQueued, TriageNotQueued }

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
            retained_total: v.retained_total, head_sequence: v.head_sequence,
            next_sequence: v.next_sequence, gap: v.gap, more: v.more,
            rows: v.rows.into_iter().map(|row| MobileDodDispatchEvent {
                sequence: row.sequence, at_unix: row.at_unix,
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
                }.into(),
                finding_id: row.finding_id, job_id: row.job_id,
                related_job_id: row.related_job_id, incident_id: row.incident_id,
                detail: row.detail, severity: row.severity,
            }).collect(),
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
}

impl From<dod::QuestionTicket> for MobileDodTicket {
    fn from(v: dod::QuestionTicket) -> Self {
        Self { owner_epoch: v.owner_epoch, finding_id: v.finding_id,
            record_digest: v.record_digest, revision: v.revision }
    }
}

impl From<MobileDodAnswerRequest> for dod::AnswerRequest {
    fn from(v: MobileDodAnswerRequest) -> Self {
        Self { request_id: v.request_id,
            ticket: dod::QuestionTicket { owner_epoch: v.ticket.owner_epoch,
                finding_id: v.ticket.finding_id, record_digest: v.ticket.record_digest,
                revision: v.ticket.revision },
            answer: match v.answer {
                MobileDodAnswer::AllowCurrent => dod::TriageAnswer::AllowCurrent,
                MobileDodAnswer::TreatAsLow => dod::TriageAnswer::TreatAsLow,
                MobileDodAnswer::TreatNormally => dod::TriageAnswer::TreatNormally,
            } }
    }
}

impl From<dod::AnswerReceipt> for MobileDodAnswerReceipt {
    fn from(v: dod::AnswerReceipt) -> Self {
        Self {
            request: MobileDodAnswerRequest {
                request_id: v.request.request_id,
                ticket: v.request.ticket.into(),
                answer: match v.request.answer {
                    dod::TriageAnswer::AllowCurrent => MobileDodAnswer::AllowCurrent,
                    dod::TriageAnswer::TreatAsLow => MobileDodAnswer::TreatAsLow,
                    dod::TriageAnswer::TreatNormally => MobileDodAnswer::TreatNormally,
                },
            },
            accepted_unix: v.accepted_unix,
            disposition: match v.disposition {
                dod::AnswerDisposition::SkippedCurrentTriage => MobileDodDisposition::SkippedCurrentTriage,
                dod::AnswerDisposition::TriageQueued => MobileDodDisposition::TriageQueued,
                dod::AnswerDisposition::TriageNotQueued => MobileDodDisposition::TriageNotQueued,
            },
        }
    }
}

impl From<dod::InboxPage> for MobileDodInbox {
    fn from(v: dod::InboxPage) -> Self {
        Self { owner_epoch: v.owner_epoch, source_current: v.source_current,
            coverage_gap: v.coverage_gap, skipped_unattributed: v.skipped_unattributed,
            queued: v.queued, in_flight: v.in_flight, pending_total: v.pending_total,
            as_of_unix: v.as_of_unix,
            questions: v.questions.into_iter().map(|q| MobileDodQuestion {
                ticket: q.ticket.into(), severity: q.severity, sensor: q.sensor,
                uid: q.uid, cgroup_kid: q.cgroup_kid, asked_unix: q.asked_unix,
                expires_unix: q.expires_unix,
            }).collect(),
            recent_answers: v.recent_answers.into_iter().map(Into::into).collect(),
            journal: v.journal.map(Into::into) }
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
    pub health_stale: Option<bool>,
    pub sensors: Vec<MobileDodSensor>,
    pub probes: Option<MobileDodProbeCounters>,
    pub findings_state: String,
    pub findings_complete: bool,
    pub findings: Vec<MobileDodFinding>,
    pub verdicts: Option<MobileDodVerdictPage>,
    pub defense_audit_state: MobileDodDefenseAuditState,
    pub defense_audit: Option<MobileDodDefenseAudit>,
    pub feed_head: Option<MobileDodCursor>,
    pub feed: Option<MobileDodFeedPage>,
    pub inbox: Option<MobileDodInbox>,
}

fn read_state(state: dod::ReadState) -> String {
    match state {
        dod::ReadState::Readable => "readable",
        dod::ReadState::Missing => "missing",
        dod::ReadState::Unreadable => "unreadable",
        dod::ReadState::Unknown => "unknown",
    }.into()
}

impl From<dod::Snapshot> for MobileDodSnapshot {
    fn from(value: dod::Snapshot) -> Self {
        use dod::DefenseAuditState;
        use harw_types::dod_audit::DefenseAction;

        // Use the same observation window as the authenticated DoD SDK view.
        let defense_audit_state = match value.defense_audit_state(std::time::Duration::from_secs(30)) {
            DefenseAuditState::Missing => MobileDodDefenseAuditState::Missing,
            DefenseAuditState::Invalid => MobileDodDefenseAuditState::Invalid,
            DefenseAuditState::Stale => MobileDodDefenseAuditState::Stale,
            DefenseAuditState::Verified => MobileDodDefenseAuditState::Verified,
        };
        let defense_audit = value.defense_audit.filter(|_| {
            matches!(
                defense_audit_state,
                MobileDodDefenseAuditState::Stale | MobileDodDefenseAuditState::Verified
            )
        }).map(|audit| MobileDodDefenseAudit {
            written_unix: audit.written_unix,
            truncated: audit.truncated,
            rows: audit.rows.into_iter().map(|row| MobileDodDefenseAuditRow {
                record_digest: row.record_digest.to_string(),
                issued_unix: row.issued_unix,
                action: match row.action {
                    DefenseAction::Freeze => MobileDodDefenseAction::Freeze,
                    DefenseAction::Thaw => MobileDodDefenseAction::Thaw,
                },
                outcome: row.outcome.into(),
            }).collect(),
        });
        Self {
            defense_audit_state,
            defense_audit,
            as_of_unix: value.as_of_unix,
            source: match value.source {
                dod::ExportSource::System => "system",
                dod::ExportSource::Unverified => "unverified",
                dod::ExportSource::Unknown => "unknown",
            }.into(),
            installed: value.installed,
            warden: match value.warden {
                dod::WardenState::Enabled => "enabled",
                dod::WardenState::Disabled => "disabled",
                dod::WardenState::Unknown => "unknown",
            }.into(),
            health: read_state(value.health),
            health_written_unix: value.health_written_unix,
            health_stale: value.health_stale,
            sensors: value.sensors.into_iter().map(|row| MobileDodSensor {
                id: row.id,
                state: match row.state {
                    dod::SensorState::Bound => "bound",
                    dod::SensorState::Retrying => "retrying",
                    dod::SensorState::Degraded => "degraded",
                    dod::SensorState::Unknown => "unknown",
                }.into(),
                last_ok_unix: row.last_ok_unix,
                readings: row.readings,
                errors: row.errors,
                reason: row.reason,
            }).collect(),
            probes: value.probes.map(|row| MobileDodProbeCounters {
                connected: row.connected, events: row.events, dropped: row.dropped,
                rejected: row.rejected, decode_errors: row.decode_errors,
            }),
            findings_state: read_state(value.findings_state),
            findings_complete: value.findings_complete,
            findings: value.findings.into_iter().map(finding).collect(),
            inbox: value.inbox.map(Into::into),
            feed_head: value.feed_head.map(cursor),
            feed: value.feed.map(|page| MobileDodFeedPage {
                gap: page.gap, more: page.more, next: page.next.map(cursor),
                rows: page.rows.into_iter().map(finding).collect(),
            }),
            verdicts: value.verdicts.map(|page| MobileDodVerdictPage {
                state: read_state(page.state), retained_total: page.retained_total,
                rows: page.rows.into_iter().map(|row| MobileDodVerdict {
                    sequence: row.sequence, finding_id: row.finding_id,
                    classification: row.classification, severity: row.severity,
                    suggested_response: row.suggested_response, rationale: row.rationale,
                    model: row.model, created_unix: row.created_unix,
                    record_digest: row.record_digest, verdict_digest: row.verdict_digest,
                }).collect(),
            }),
        }
    }
}

fn cursor(row: dod::FeedCursor) -> MobileDodCursor {
    MobileDodCursor { instance: row.instance, sequence: row.sequence }
}

fn finding(row: dod::FindingRow) -> MobileDodFinding {
    MobileDodFinding { id: row.id, rule: row.rule, severity: row.severity,
        observed_unix: row.observed_unix, summary: row.summary,
        instance: row.instance, sequence: row.sequence, scope_obfuscated: row.scope_obfuscated }
}

#[uniffi::export]
impl MobileCore {
    /// Negotiated only for the current authenticated connection.
    pub fn dod_read_supported(&self) -> bool {
        self.dod_has_feature(features::DOD_READ_V1).unwrap_or(false)
    }

    /// Whether bounded Sentinel cursor replay is negotiated on this link.
    pub fn dod_feed_supported(&self) -> bool {
        self.dod_has_feature(features::DOD_FEED_V1).unwrap_or(false)
    }

    /// Fixed read request, no client-provided path, identity or command.
    pub fn dod_snapshot(&self, include_verdicts: bool, feed: Option<MobileDodFeedRequest>, include_inbox: bool, journal_after: Option<MobileDodJournalCursor>) -> Result<MobileDodSnapshot, MobileError> {
        self.with_dod_port(move |port, features| {
            let granted = move |name: &str| features.iter().any(|feature| feature == name);
            let include_inbox = include_inbox && granted(features::DOD_INBOX_V1);
            let request = dod::SnapshotRequest {
                include_verdicts: include_verdicts && granted(features::DOD_VERDICTS_V1),
                include_inbox,
                journal_after: if include_inbox {
                    journal_after.map(|cursor| dod::DispatchJournalCursor {
                        owner_epoch: cursor.owner_epoch,
                        sequence: cursor.sequence,
                    })
                } else {
                    None
                },
                feed: if granted(features::DOD_FEED_V1) {
                    feed.map(|request| dod::FeedRequest {
                        after: request.after.map(|cursor| dod::FeedCursor {
                            instance: cursor.instance,
                            sequence: cursor.sequence,
                        }),
                    })
                } else {
                    None
                },
            };
            Box::pin(async move {
                if !granted(features::DOD_READ_V1) {
                    return Err(PortError::Denied("DoD read was not granted".into()));
                }
                port.dod_snapshot(request).await
            })
        })
        .map(Into::into)
    }

    pub fn dod_answer_supported(&self) -> bool {
        self.dod_has_feature(features::DOD_ANSWER_V1).unwrap_or(false)
    }

    /// One exact answer; no automatic resend or generic command route.
    pub fn dod_answer(&self, request: MobileDodAnswerRequest) -> Result<MobileDodAnswerReceipt, MobileError> {
        let request: dod::AnswerRequest = request.into();
        self.with_dod_port(move |port, negotiated| Box::pin(async move {
            if !negotiated.iter().any(|feature| feature == features::DOD_ANSWER_V1) {
                return Err(PortError::Denied("DoD answer was not granted".into()));
            }
            port.dod_answer(request).await
        }))
        .map(Into::into)
    }

    /// Read the receipt under the current exact DoD authority. This never answers a question.
    pub fn dod_answer_receipt(
        &self,
        request: MobileDodAnswerRequest,
    ) -> Result<Option<MobileDodAnswerReceipt>, MobileError> {
        self.with_dod_port(move |port, negotiated| Box::pin(async move {
            if !negotiated.iter().any(|feature| feature == features::DOD_ANSWER_RECEIPT_V1) {
                return Err(PortError::Denied("DoD receipt lookup was not granted".into()));
            }
            port.dod_answer_receipt(request.into()).await
        }))
        .map(|receipt| receipt.map(Into::into))
    }
}

impl MobileCore {
    fn dod_has_feature(&self, name: &'static str) -> Result<bool, MobileError> {
        self.with_dod_port(move |_, negotiated| {
            Box::pin(async move { Ok(negotiated.iter().any(|feature| feature == name)) })
        })
    }
}
