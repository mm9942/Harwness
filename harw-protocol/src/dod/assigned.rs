//! Read-only guidance bound to an exact occurrence in one authenticated visit.
//! Every row is optional. None is a triage choice or a defense capability.

use super::{ExportSource, QuestionTicket, ReadState, Snapshot, digest_hex, label, uuid_v4};
use serde::{Deserialize, Serialize};

mod detail;
pub(super) use detail::readable;
pub use detail::{
    AssignedCandidate, AssignedCandidateState, AssignedEvidence, AssignedIncidentDetail,
    AssignedOperation, AssignedPrior, AssignedReference, CandidateProgress, MAX_DETAIL_EVIDENCE,
    MAX_PRIOR_DECISIONS, MAX_PRIOR_PREFERENCES, PriorDecision, ReviewedPreference,
};

pub const MAX_ASSIGNED_INCIDENTS: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentAdvice {
    MonitorOnly,
    ReviewCoverage,
    InspectControls,
    AwaitingOwner,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssignedIncident {
    pub finding_id: String,
    pub record_digest: String,
    pub rule: String,
    pub assistant_instance: String,
    pub assistant_name: String,
    /// Opaque commitment to the current source, tenant, installation and
    /// dispatcher epoch. It is not a locator or a cross-tenant join key.
    pub source: String,
    pub coordinator_epoch: u64,
    pub sentinel: String,
    pub sequence: u64,
    pub assignment_revision: u64,
    pub grant_revision: u64,
    pub expires_unix: i64,
    pub advice: AssignmentAdvice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<QuestionTicket>,
}

pub(super) fn valid(snapshot: &Snapshot) -> bool {
    valid_rows(snapshot, false) && detail::valid(snapshot)
}

pub(super) fn valid_rows(snapshot: &Snapshot, overview: bool) -> bool {
    if snapshot.assignments.is_empty() {
        return true;
    }
    let Some(inbox) = &snapshot.inbox else {
        return false;
    };
    if snapshot.assignments.len() > MAX_ASSIGNED_INCIDENTS
        || snapshot.source != ExportSource::System
        || !snapshot.installed
        || snapshot.health != ReadState::Readable
        || snapshot.health_stale != Some(false)
        || snapshot.health_schema_version != Some(1)
        || snapshot.findings_state != ReadState::Readable
        || !inbox.source_current
    {
        return false;
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut sources = std::collections::BTreeSet::new();
    let mut tickets = std::collections::BTreeSet::new();
    let time = snapshot.as_of_unix.max(inbox.as_of_unix);
    snapshot.assignments.iter().all(|row| {
        sources.insert((&row.source, row.coordinator_epoch));
        let current = time < row.expires_unix && time.abs_diff(row.expires_unix) <= 86_400;
        if !current
            || sources.len() != 1
            || !seen.insert((&row.sentinel, row.sequence))
            || !digest_hex(&row.source)
            || !digest_hex(&row.record_digest)
            || !uuid_v4(&row.finding_id)
            || !uuid_v4(&row.sentinel)
            || row.sequence == 0
            || row.assignment_revision == 0
            || row.grant_revision <= row.assignment_revision
            || row.coordinator_epoch == 0
            || row.rule.len() > 128
            || !row
                .rule
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':'))
            || !label(&row.rule)
            || !label(&row.assistant_name)
            || row.assistant_name.trim().is_empty()
            || crate::uia::AssistantInstanceId::parse(&row.assistant_instance).is_err()
        {
            return false;
        }
        let mut positions = snapshot.findings.iter().filter(|finding| {
            finding.instance.as_ref() == Some(&row.sentinel)
                && finding.sequence == Some(row.sequence)
        });
        let Some(finding) = positions.next() else {
            return false;
        };
        if positions.next().is_some()
            || finding.id != row.finding_id
            || finding.rule != row.rule
            || finding.record_digest.as_ref() != Some(&row.record_digest)
            || finding.observed_unix > snapshot.as_of_unix
            || !matches!(
                finding.severity.as_str(),
                "info" | "low" | "medium" | "high" | "critical"
            )
        {
            return false;
        }
        match (&row.ticket, row.advice) {
            (Some(ticket), AssignmentAdvice::AwaitingOwner) => {
                !inbox.question_gap
                    && !inbox.coverage_gap
                    && inbox.skipped_unattributed == 0
                    && tickets.insert(ticket.revision)
                    && ticket.owner_epoch == inbox.owner_epoch
                    && ticket.finding_id == row.finding_id
                    && ticket.record_digest == row.record_digest
                    && ticket.valid()
                    && inbox
                        .questions
                        .iter()
                        .filter(|q| {
                            q.ticket == *ticket
                                && q.expires_unix >= row.expires_unix
                                && q.severity == finding.severity
                                && finding
                                    .sensor
                                    .as_ref()
                                    .is_some_and(|sensor| sensor == &q.sensor)
                        })
                        .count()
                        == 1
            }
            (None, AssignmentAdvice::AwaitingOwner) => overview,
            (Some(_), _) => false,
            (None, _) => true,
        }
    })
}

impl super::SnapshotRequest {
    /// Request a source-qualified overview without reading the full feed.
    #[must_use]
    pub fn assigned() -> Self {
        Self {
            assignments_only: true,
            include_inbox: true,
            ..Self::default()
        }
    }

    /// The same read with a detail for each row. Only for a host which
    /// negotiated it, because an older one refuses the unknown field.
    #[must_use]
    pub fn assigned_details() -> Self {
        Self {
            include_assigned_details: true,
            ..Self::assigned()
        }
    }
}

impl Snapshot {
    /// Uniform response for an unavailable assignment. No source clock,
    /// health, owner epoch or activity is exposed.
    #[must_use]
    pub fn no_assignments() -> Self {
        // Whitelist the fields below explicitly. New fields require a review
        // before they can appear in the multi-source reader.
        Self {
            assignments: Vec::new(),
            assigned_details: Vec::new(),
            as_of_unix: 0,
            source: ExportSource::Unknown,
            installed: false,
            warden: super::WardenState::Unknown,
            health: ReadState::Unknown,
            health_schema_version: None,
            health_written_unix: None,
            health_stale: None,
            sensors: Vec::new(),
            expected_sensors: None,
            sensors_truncated: false,
            probes: None,
            coverage: None,
            findings_state: ReadState::Unknown,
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

    /// Build the unique response shape allowed on an assignment-only visit.
    ///
    /// # Errors
    /// Rejects inconsistent or unbound evidence.
    pub fn into_assignment_view(self) -> Result<Self, crate::PortError> {
        self.validate()?;
        let mut view = Self::no_assignments();
        if self.assignments.is_empty() {
            return Ok(view);
        }
        let inbox = self
            .inbox
            .ok_or_else(|| crate::PortError::Protocol("missing DoD inbox".into()))?;
        view.assignments = self.assignments;
        view.as_of_unix = self.as_of_unix;
        view.source = self.source;
        view.installed = self.installed;
        view.health = self.health;
        view.health_schema_version = self.health_schema_version;
        view.health_written_unix = self.health_written_unix;
        view.health_stale = self.health_stale;
        view.findings_state = self.findings_state;
        view.findings = self
            .findings
            .into_iter()
            .filter_map(|row| {
                let assignment = view.assignments.iter().find(|a| {
                    row.id == a.finding_id
                        && row.rule == a.rule
                        && row.sequence == Some(a.sequence)
                        && row.instance.as_ref() == Some(&a.sentinel)
                        && row.record_digest.as_ref() == Some(&a.record_digest)
                })?;
                Some(super::FindingRow {
                    id: row.id,
                    rule: row.rule,
                    severity: row.severity,
                    observed_unix: row.observed_unix,
                    summary: String::new(),
                    instance: row.instance,
                    sequence: row.sequence,
                    scope_obfuscated: true,
                    basis: None,
                    sensor: row.sensor.filter(|_| assignment.ticket.is_some()),
                    record_digest: row.record_digest,
                    containment: None,
                    attribution: None,
                    origin: None,
                })
            })
            .collect();
        let questions: Vec<_> = inbox
            .questions
            .into_iter()
            .filter(|q| {
                view.assignments
                    .iter()
                    .any(|a| a.ticket.as_ref() == Some(&q.ticket))
            })
            .map(|q| super::QuestionRow {
                ticket: q.ticket,
                severity: q.severity,
                sensor: q.sensor,
                uid: None,
                cgroup_kid: None,
                asked_unix: q.asked_unix,
                expires_unix: q.expires_unix,
            })
            .collect();
        view.inbox = Some(super::InboxPage {
            owner_epoch: inbox.owner_epoch,
            source_current: inbox.source_current,
            coverage_gap: inbox.coverage_gap,
            skipped_unattributed: 0,
            open_incidents: None,
            queued: 0,
            in_flight: 0,
            pending_total: questions.len() as u32,
            as_of_unix: inbox.as_of_unix,
            questions,
            recent_answers: Vec::new(),
            journal: None,
            question_next: None,
            question_gap: inbox.question_gap,
            receipt: None,
            answer_scope: None,
            terminal_committed: None,
            terminal: Vec::new(),
        });
        view.validate()?;
        Ok(view)
    }

    /// The same response together with the details of the kept rows.
    ///
    /// # Errors
    /// Rejects inconsistent or unbound evidence.
    pub fn into_assignment_detail_view(mut self) -> Result<Self, crate::PortError> {
        self.validate()?;
        let mut details = std::mem::take(&mut self.assigned_details);
        let mut view = self.into_assignment_view()?;
        details.retain(|detail| view.assignments.iter().any(|row| detail.describes(row)));
        view.assigned_details = details;
        view.validate()?;
        Ok(view)
    }
}
