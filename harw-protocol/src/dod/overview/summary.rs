//! Closed projection. There are deliberately no fields for a decision ticket,
//! receipt, raw finding, model verdict, command, credential or execution state.

use super::{Deserialize, PortError, Serialize, invalid};
use crate::dod::{
    self, AssignedIncident, AssignmentAdvice, ExportSource, ReadState, SensorState, Snapshot,
};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sensor {
    id: String,
    state: SensorState,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inbox {
    owner_epoch: String,
    source_current: bool,
    coverage_gap: bool,
    pending_total: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queued: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    in_flight: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_incidents: Option<u32>,
    question_gap: bool,
    as_of_unix: i64,
}

impl Inbox {
    fn valid_counts(&self, assignments_only: bool) -> bool {
        // Older summaries have none of these counters. An incident count
        // requires both source counts for the shared InboxPage bounds check.
        match (self.queued, self.in_flight) {
            (None, None) => self.open_incidents.is_none(),
            (Some(_), Some(_)) => !assignments_only,
            _ => false,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Incident {
    finding_id: String,
    record_digest: String,
    rule: String,
    assistant_instance: String,
    assistant_name: String,
    source: String,
    coordinator_epoch: u64,
    sentinel: String,
    sequence: u64,
    assignment_revision: u64,
    grant_revision: u64,
    expires_unix: i64,
    advice: AssignmentAdvice,
    severity: String,
    observed_unix: i64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverviewSummary {
    as_of_unix: i64,
    source: ExportSource,
    installed: bool,
    health: ReadState,
    health_schema_version: Option<u32>,
    health_written_unix: Option<i64>,
    health_stale: Option<bool>,
    sensors: Vec<Sensor>,
    expected_sensors: Option<Vec<String>>,
    sensors_truncated: bool,
    findings_state: ReadState,
    findings_complete: bool,
    verified_empty: bool,
    findings_retained_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    findings_retained_severity: Option<dod::SeverityCounts>,
    inbox: Option<Inbox>,
    assignments: Vec<Incident>,
}

impl OverviewSummary {
    /// Optional inbox and assignment details need their own negotiated rights.
    #[must_use]
    pub fn negotiated(&self, inbox: bool, assignments: bool) -> bool {
        (self.inbox.is_none() || inbox) && (self.assignments.is_empty() || assignments)
    }

    /// Project only independently granted coordinates, with no decision
    /// selectors or navigable handles. An empty assignment read is uniform.
    pub fn from_snapshot(source: Snapshot, assignments_only: bool) -> Result<Self, PortError> {
        source.validate()?;
        let source = if assignments_only {
            source.into_assignment_view()?
        } else {
            source
        };
        let mut assignments = Vec::with_capacity(source.assignments.len());
        for row in source.assignments {
            let finding = source
                .findings
                .iter()
                .find(|f| {
                    f.id == row.finding_id
                        && f.instance.as_ref() == Some(&row.sentinel)
                        && f.sequence == Some(row.sequence)
                        && f.rule == row.rule
                        && f.record_digest.as_ref() == Some(&row.record_digest)
                })
                .ok_or_else(invalid)?;
            assignments.push(Incident {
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
                advice: row.advice,
                severity: finding.severity.clone(),
                observed_unix: finding.observed_unix,
            });
        }
        let view = Self {
            as_of_unix: source.as_of_unix,
            source: source.source,
            installed: source.installed,
            health: source.health,
            health_schema_version: source.health_schema_version,
            health_written_unix: source.health_written_unix,
            health_stale: source.health_stale,
            sensors: source
                .sensors
                .into_iter()
                .map(|s| Sensor {
                    id: s.id,
                    state: s.state,
                })
                .collect(),
            expected_sensors: source.expected_sensors,
            sensors_truncated: source.sensors_truncated,
            findings_state: source.findings_state,
            findings_complete: source.findings_complete,
            verified_empty: source.verified_empty,
            findings_retained_total: source.findings_retained_total,
            findings_retained_severity: if assignments_only {
                None
            } else {
                source.findings_retained_severity
            },
            inbox: source.inbox.map(|i| Inbox {
                owner_epoch: i.owner_epoch,
                source_current: i.source_current,
                coverage_gap: i.coverage_gap || i.skipped_unattributed != 0,
                pending_total: i.pending_total,
                queued: (!assignments_only).then_some(i.queued),
                in_flight: (!assignments_only).then_some(i.in_flight),
                open_incidents: if assignments_only {
                    None
                } else {
                    i.open_incidents
                },
                question_gap: i.question_gap,
                as_of_unix: i.as_of_unix,
            }),
            assignments,
        };
        view.validate(assignments_only)?;
        Ok(view)
    }

    pub(super) fn validate(&self, assignments_only: bool) -> Result<(), PortError> {
        if self.assignments.len() > dod::MAX_ASSIGNED_INCIDENTS
            || self.sensors.len() > dod::MAX_SENSORS
            || self
                .expected_sensors
                .as_ref()
                .is_some_and(|v| v.len() > dod::MAX_SENSORS)
        {
            return Err(invalid());
        }
        let mut display = self.clone().display();
        if assignments_only && self.assignments.is_empty() {
            return if display == Snapshot::no_assignments() {
                Ok(())
            } else {
                Err(invalid())
            };
        }
        let awaiting = self
            .assignments
            .iter()
            .filter(|a| a.advice == AssignmentAdvice::AwaitingOwner)
            .count();
        if self.as_of_unix <= 0
            || self.inbox.as_ref().is_some_and(|i| {
                !i.valid_counts(assignments_only)
                    || i.as_of_unix <= 0
                    || (i.pending_total as usize) < awaiting
                    || (awaiting != 0 && (i.coverage_gap || i.question_gap))
            })
            || self.health_stale == Some(false)
                && self.health_written_unix.is_none_or(|at| {
                    at <= 0
                        || at > self.as_of_unix
                        || self.as_of_unix.abs_diff(at)
                            > harw_types::dod_health::MAX_HEALTH_AGE_SECS
                })
            || !dod::assigned::valid_rows(&display, true)
            || self.findings_retained_total.is_some_and(|count| {
                self.source != ExportSource::System
                    || self.findings_state != ReadState::Readable
                    || count < self.assignments.len() as u64
                    || self.verified_empty && count != 0
                    || self.findings_complete != (count <= dod::MAX_FINDINGS as u64)
            })
            || self.findings_retained_severity.is_some_and(|counts| {
                assignments_only
                    || self
                        .findings_retained_total
                        .is_none_or(|total| counts.total() != Some(total))
                    || !counts.covers(&display.findings)
            })
            || assignments_only
                && (!self.sensors.is_empty()
                    || self.sensors_truncated
                    || self.expected_sensors.is_some()
                    || self.verified_empty
                    || self.findings_complete
                    || self.findings_retained_total.is_some()
                    || self
                        .inbox
                        .as_ref()
                        .is_none_or(|i| i.pending_total as usize != awaiting))
        {
            return Err(invalid());
        }
        // Health, inventory, occurrence and inbox invariants are shared. The
        // reported total counts the underlying rows, not just assignments.
        display.assignments.clear();
        display.findings_retained_total = None;
        display.findings_retained_severity = None;
        display.validate()
    }

    /// Convert to a display model. This subset has no answer selectors,
    /// even when the owner is waiting for a decision in another view.
    pub fn into_display(self, assignments_only: bool) -> Result<Snapshot, PortError> {
        self.validate(assignments_only)?;
        Ok(self.display())
    }

    fn display(self) -> Snapshot {
        let mut view = Snapshot::no_assignments();
        view.as_of_unix = self.as_of_unix;
        view.source = self.source;
        view.installed = self.installed;
        view.health = self.health;
        view.health_schema_version = self.health_schema_version;
        view.health_written_unix = self.health_written_unix;
        view.health_stale = self.health_stale;
        view.sensors = self
            .sensors
            .into_iter()
            .map(|s| dod::SensorRow {
                id: s.id,
                state: s.state,
                last_ok_unix: None,
                readings: 0,
                errors: 0,
                readings_reported: false,
                errors_reported: false,
                reason: None,
                detail: None,
            })
            .collect();
        view.expected_sensors = self.expected_sensors;
        view.sensors_truncated = self.sensors_truncated;
        view.findings_state = self.findings_state;
        view.findings_complete = self.findings_complete;
        view.verified_empty = self.verified_empty;
        view.findings_retained_total = self.findings_retained_total;
        view.findings_retained_severity = self.findings_retained_severity;
        view.inbox = self.inbox.map(|i| dod::InboxPage {
            owner_epoch: i.owner_epoch,
            source_current: i.source_current,
            coverage_gap: i.coverage_gap,
            skipped_unattributed: 0,
            queued: i.queued.unwrap_or_default(),
            in_flight: i.in_flight.unwrap_or_default(),
            open_incidents: i.open_incidents,
            pending_total: i.pending_total,
            as_of_unix: i.as_of_unix,
            questions: Vec::new(),
            recent_answers: Vec::new(),
            journal: None,
            question_next: None,
            question_gap: i.question_gap,
            receipt: None,
            answer_scope: None,
            terminal_committed: None,
            terminal: Vec::new(),
        });
        for row in self.assignments {
            view.findings.push(dod::FindingRow {
                id: row.finding_id.clone(),
                rule: row.rule.clone(),
                severity: row.severity,
                observed_unix: row.observed_unix,
                summary: String::new(),
                instance: Some(row.sentinel.clone()),
                sequence: Some(row.sequence),
                scope_obfuscated: true,
                basis: None,
                sensor: None,
                record_digest: Some(row.record_digest.clone()),
                containment: None,
                attribution: None,
                origin: None,
            });
            view.assignments.push(AssignedIncident {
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
                advice: row.advice,
                ticket: None,
            });
        }
        view
    }
}
