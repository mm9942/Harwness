use std::time::Instant;

use harw_protocol::dod as wire;
pub use harw_protocol::dod::DefenseAuditState as DodDefenseAuditState;
pub use harw_protocol::dod::LiveContainment;
pub use harw_protocol::dod::SeverityCounts as DodSeverityCounts;
pub use harw_protocol::dod::{AssignedIncident, AssignedIncidentDetail, AssignmentAdvice};
use harw_types::dod_audit::DefenseAudit;
use serde_json::{Value, json};

use super::{DodError, DodSourceIdentity};

mod observations;

/// One triage-routing answer to an existing loopback question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DodChoice {
    /// Allow this occurrence by skipping its current triage.
    AllowCurrent,
    /// Treat as low in the current dispatcher and skip triage.
    TreatAsLow,
    /// Route this occurrence through normal triage.
    TreatNormally,
}

impl DodChoice {
    pub(super) fn to_wire(self) -> wire::TriageAnswer {
        match self {
            Self::AllowCurrent => wire::TriageAnswer::AllowCurrent,
            Self::TreatAsLow => wire::TriageAnswer::TreatAsLow,
            Self::TreatNormally => wire::TriageAnswer::TreatNormally,
        }
    }

    fn from_wire(choice: wire::TriageAnswer) -> Self {
        match choice {
            wire::TriageAnswer::AllowCurrent => Self::AllowCurrent,
            wire::TriageAnswer::TreatAsLow => Self::TreatAsLow,
            wire::TriageAnswer::TreatNormally => Self::TreatNormally,
        }
    }
}

/// A bounded finding from the currently authenticated DoD projection.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DodFinding {
    /// Finding ID assigned by the source.
    pub id: String,
    /// Source rule.
    pub rule: String,
    /// Original observed severity.
    pub severity: String,
    /// Observation time in seconds since Unix epoch.
    pub observed_unix: i64,
    /// Inert detail text.
    pub summary: String,
    /// Observation basis, if present in the verified producer record.
    pub basis: Option<String>,
    /// Source sensor, if recorded.
    pub sensor: Option<String>,
    /// Verified original record digest, when available.
    pub record_digest: Option<String>,
    /// Whether origin scope is obfuscated by the producer.
    pub scope_obfuscated: bool,
    /// Independent execution and native rule observations at the given times.
    pub containment: Option<LiveContainment>,
    /// Server-checked attribution at the observation. Absent when the host
    /// did not check it. An empty field inside is an explicit unknown.
    pub attribution: Option<wire::FindingAttribution>,
}

/// A producer-reported sensor health row.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DodSensor {
    /// Sensor identifier.
    pub id: String,
    /// Reported health state.
    pub state: String,
    /// Last successful sample time, if reported.
    pub last_ok_unix: Option<i64>,
    /// Readings counter, if supplied.
    pub readings: Option<u64>,
    /// Errors counter, if supplied.
    pub errors: Option<u64>,
    /// Producer-provided degradation detail.
    pub reason: Option<String>,
    /// What the producer knows about the sensor. Absent when the producer or
    /// host does not report it. An absent field inside is unknown.
    pub detail: Option<wire::SensorDetail>,
}

/// Producer-reported collection coverage.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DodCoverage {
    /// Filesystem coverage.
    pub filesystem: String,
    /// Advisory database coverage.
    pub advisory_db: String,
    /// Docker cgroup coverage.
    pub docker_cgroupfs: String,
    /// IPC listener coverage.
    pub ipc_listener: String,
    /// Sentinel Landlock state.
    pub landlock: String,
    /// Requested Landlock ABI if reported.
    pub landlock_requested_abi: Option<u32>,
    /// Effective Landlock ABI if reported.
    pub landlock_effective_abi: Option<u32>,
}

/// Bounded IPC probe counters with producer presence preserved.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DodProbeCounters {
    /// Connected probes, if reported.
    pub connected: Option<u64>,
    /// Received probe events, if reported.
    pub events: Option<u64>,
    /// Probe-side drops, if reported.
    pub dropped: Option<u64>,
    /// Rejected events, if reported.
    pub rejected: Option<u64>,
    /// Decode errors, if reported.
    pub decode_errors: Option<u64>,
}

/// Model advisory annotation projected independently of human triage receipts.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DodVerdict {
    /// The exact finding the advisory describes.
    pub finding_id: String,
    /// The original verified record digest.
    pub record_digest: String,
    /// Model classification.
    pub classification: String,
    /// Model-reported severity.
    pub severity: String,
    /// Inert model rationale.
    pub rationale: String,
    /// Model name when disclosed.
    pub model: Option<String>,
}

/// A read-only view over at most eight independently admitted Owner visits.
/// No source is dialed implicitly. Missing or expired assignments have no
/// representation, including in the rule counts.
pub struct DodAssignmentOverview<'a> {
    visits: Vec<&'a DodSnapshot>,
}

impl<'a> DodAssignmentOverview<'a> {
    /// Combine snapshots selected by the human operator. No endpoint,
    /// challenge, permission or cursor is shared between these visits.
    ///
    /// # Errors
    /// Returns an error on duplicate or excessive sources. Multi-host
    /// correlation requires assignment-only summaries from the same
    /// currently authenticated issuer via [`super::DodOverviewSource`].
    pub fn from_sources(
        visits: impl IntoIterator<Item = &'a DodSnapshot>,
    ) -> Result<Self, DodError> {
        let mut selected = Vec::new();
        let mut checked: Vec<&DodSnapshot> = Vec::new();
        let mut sources = std::collections::BTreeSet::new();
        for (index, snapshot) in visits.into_iter().enumerate() {
            if index >= 8 {
                return Err(DodError::Invalid);
            }
            if snapshot
                .inbox
                .as_ref()
                .is_some_and(|page| page.questions.iter().any(|q| q.recipient.is_some()))
                || snapshot
                    .overview
                    .as_ref()
                    .is_some_and(|proof| !proof.live(snapshot))
                || checked.iter().any(|prior| {
                    !prior
                        .overview
                        .as_ref()
                        .zip(snapshot.overview.as_ref())
                        .is_some_and(|(a, b)| a.distinct_sibling(b))
                })
            {
                return Err(DodError::Denied);
            }
            checked.push(snapshot);
            if let Some(first) = snapshot.current_assignments().next() {
                if !sources.insert(&first.source) {
                    return Err(DodError::Invalid);
                }
                selected.push(snapshot);
            }
        }
        Ok(Self { visits: selected })
    }

    /// Preserve source-qualified occurrence IDs and the exact original
    /// question. A matching rule alone never combines two tickets.
    pub fn incidents(
        &self,
    ) -> impl Iterator<Item = (&'a AssignedIncident, Option<&'a DodQuestion>)> + '_ {
        self.visits.iter().copied().flat_map(|visit| {
            visit
                .current_assignments()
                .map(move |incident| (incident, visit.assigned_question(incident)))
        })
    }

    /// Number of currently authorized sources reporting this same rule.
    /// This is a correlation hint and makes no attribution.
    #[must_use]
    pub fn sources_for_rule(&self, rule: &str) -> usize {
        self.visits
            .iter()
            .filter(|visit| visit.current_assignments().any(|row| row.rule == rule))
            .count()
    }
}

/// A bounded DoD read on the authenticated source.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DodSnapshot {
    /// Advisory-only, authenticated incident assignments as of this bounded read.
    /// Use `current_assignments()` for presentation.
    pub assignments: Vec<AssignedIncident>,
    /// Whether this exact Owner connection negotiated the optional projection.
    pub assignments_supported: bool,
    /// Context beside the assignments, at most one entry for each. Use
    /// `assignment_detail()` for presentation.
    pub assignment_details: Vec<AssignedIncidentDetail>,
    /// Whether this read asked for that context. Without it a missing entry
    /// says nothing about the incident.
    pub assignment_details_supported: bool,
    pub(super) overview: Option<super::overview::Evidence>,
    pub(super) assignment_start: Instant,
    pub(super) retirement: harw_session_remote::ConnectCancellation,
    /// Exact authenticated source and client visit of this read.
    pub source: DodSourceIdentity,
    /// Host projection time in seconds since Unix epoch.
    pub as_of_unix: i64,
    /// Whether the source is the verified system export.
    pub verified_source: bool,
    /// Whether the producer is installed.
    pub installed: bool,
    /// Host-reported Warden socket activation at capture. This does not
    /// establish that a policy, action or kernel effect was verified.
    pub warden_activation: String,
    /// Health export read state.
    pub health: String,
    /// Exact Sentinel producer schema, when reported by the host.
    pub health_schema_version: Option<u32>,
    /// Producer report age classification, if known.
    pub health_stale: Option<bool>,
    /// Last health publication time, if reported.
    pub health_written_unix: Option<i64>,
    /// Independently reported producer capabilities.
    pub coverage: Option<DodCoverage>,
    /// Bounded sensor observations.
    pub sensors: Vec<DodSensor>,
    /// Configured Sentinel row identifiers on current, complete, verified
    /// health exports. Presence alone never proves sensor health.
    pub expected_sensors: Option<Vec<String>>,
    /// Whether more sensor rows were omitted.
    pub sensors_truncated: bool,
    /// IPC probe counters when the producer included a probe summary.
    pub probes: Option<DodProbeCounters>,
    /// Findings read state.
    pub findings_state: String,
    /// Whether this findings view covers the complete export.
    pub findings_complete: bool,
    /// Exact count on full, verified export coverage, independent of page size.
    pub findings_retained_total: Option<u64>,
    /// Severity counts for the full verified export, when reported by the host.
    pub findings_retained_severity: Option<DodSeverityCounts>,
    /// Availability and recency of the independently verified Escalator journal.
    pub defense_audit_state: DodDefenseAuditState,
    /// Bounded historical outcomes when the journal could be read.
    pub defense_audit: Option<DefenseAudit>,
    /// Whether an empty findings export was verified by descriptor.
    pub verified_empty: bool,
    /// Current dispatcher owner status when supplied.
    pub owner_status: Option<String>,
    /// Recent findings.
    pub findings: Vec<DodFinding>,
    /// Recent advisory verdicts, when negotiated.
    pub verdicts: Vec<DodVerdict>,
    /// Advisory export status when the capability supplied a page.
    pub verdict_state: Option<String>,
    /// Bounded inbox page, when admitted.
    pub inbox: Option<DodInbox>,
}

impl DodSnapshot {
    /// Outer monotonic deadline for this read, including a uniform empty
    /// assignment result. For individual incidents use current_assignments()
    /// because sensor evidence and grants can expire earlier.
    #[must_use]
    pub fn assignment_observation_deadline(&self) -> Option<Instant> {
        let until = self.assignment_start.checked_add(super::MAX_VIEW_AGE)?;
        (self.assignments_supported
            && !self.visit_retired()
            && Instant::now() < until
            && self.overview.as_ref().is_none_or(|proof| proof.live(self)))
        .then_some(until)
    }

    /// Suppress retired visits, stale observations and expired grants even
    /// after a client wall-clock rollback. Includes the RPC in the age bound.
    pub fn current_assignments(&self) -> impl Iterator<Item = &AssignedIncident> {
        self.assignments.iter().filter(|row| {
            let age = self.assignment_start.elapsed();
            self.assignment_observation_deadline().is_some()
                && self.current_health_stale() == Some(false)
                && row.expires_unix > self.as_of_unix
                && age.as_secs() < row.expires_unix.abs_diff(self.as_of_unix)
        })
    }

    /// Resolve only the unchanged occurrence on this page and visit.
    /// The caller still needs the separate human answer permission.
    #[must_use]
    pub fn assigned_question(&self, row: &AssignedIncident) -> Option<&DodQuestion> {
        let ticket = row.ticket.as_ref()?;
        if !self.current_assignments().any(|current| current == row) {
            return None;
        }
        let inbox = self
            .inbox
            .as_ref()
            .filter(|page| page.current && !page.coverage_gap)?;
        inbox.questions.iter().find(|question| {
            question.visit == self.source
                && question.row.ticket == *ticket
                && question.row.expires_unix >= row.expires_unix
        })
    }

    /// The context of one current assignment on this page and visit. None also
    /// when the host confirmed none, which is never a finding of its own.
    #[must_use]
    pub fn assignment_detail(&self, row: &AssignedIncident) -> Option<&AssignedIncidentDetail> {
        if !self.assignment_details_supported
            || !self.current_assignments().any(|current| current == row)
        {
            return None;
        }
        self.assignment_details
            .iter()
            .find(|detail| detail.describes(row))
    }

    pub(super) fn from_wire(
        view: wire::Snapshot,
        visit: &DodSourceIdentity,
        after: Option<wire::DodQuestionCursor>,
        caller: Option<&str>,
        paged: bool,
    ) -> Self {
        let verified_source = view.source == wire::ExportSource::System;
        let defense_audit_state = view.defense_audit_state(super::MAX_VIEW_AGE);
        let started = Instant::now();
        let retirement = harw_session_remote::ConnectCancellation::new();
        let inbox = view.inbox.map(|inbox| {
            let current = inbox.source_current && !inbox.question_gap;
            let recipient = caller
                .filter(|_| {
                    verified_source
                        && view.installed
                        && view.health == wire::ReadState::Readable
                        && view.health_stale == Some(false)
                        && current
                })
                .and_then(|caller| {
                    if paged {
                        inbox.answer_scope
                    } else {
                        inbox.answer_scope.is_none().then(|| caller.to_owned())
                    }
                });
            DodInbox {
                current,
                as_of_unix: inbox.as_of_unix,
                coverage_gap: inbox.coverage_gap,
                pending_total: inbox.pending_total,
                open_incidents: inbox.open_incidents,
                answered: inbox
                    .recent_answers
                    .into_iter()
                    .map(|receipt| DodReceipt::from_wire(receipt, visit))
                    .collect(),
                next: inbox.question_next.map(|cursor| DodPageCursor {
                    visit: visit.clone(),
                    cursor,
                }),
                questions: inbox
                    .questions
                    .into_iter()
                    .map(|row| DodQuestion {
                        visit: visit.clone(),
                        received: started,
                        lifetime: super::question_lifetime(
                            view.as_of_unix,
                            inbox.as_of_unix,
                            view.health_written_unix,
                            row.expires_unix,
                        ),
                        retirement: retirement.clone(),
                        recipient: recipient
                            .clone()
                            .filter(|_| row.expires_unix > inbox.as_of_unix.max(view.as_of_unix)),
                        after: after.clone(),
                        row,
                    })
                    .collect(),
            }
        });
        Self {
            assignments: view.assignments,
            assignments_supported: false,
            assignment_details: view.assigned_details,
            assignment_details_supported: false,
            overview: None,
            assignment_start: started,
            retirement,
            source: visit.clone(),
            as_of_unix: view.as_of_unix,
            verified_source,
            installed: view.installed,
            warden_activation: status(view.warden),
            health: status(view.health),
            health_stale: view.health_stale,
            health_written_unix: view.health_written_unix,
            health_schema_version: view.health_schema_version,
            coverage: view.coverage.map(|coverage| DodCoverage {
                filesystem: status(coverage.filesystem),
                advisory_db: status(coverage.advisory_db),
                docker_cgroupfs: status(coverage.docker_cgroupfs),
                ipc_listener: status(coverage.ipc_listener),
                landlock: status(coverage.landlock),
                landlock_requested_abi: coverage.landlock_requested_abi,
                landlock_effective_abi: coverage.landlock_effective_abi,
            }),
            sensors: view
                .sensors
                .into_iter()
                .map(|row| DodSensor {
                    id: row.id,
                    state: sensor_state(row.state),
                    last_ok_unix: row.last_ok_unix,
                    readings: row.readings_reported.then_some(row.readings),
                    errors: row.errors_reported.then_some(row.errors),
                    reason: row.reason,
                    detail: row.detail,
                })
                .collect(),
            sensors_truncated: view.sensors_truncated,
            expected_sensors: view.expected_sensors,
            probes: view.probes.map(|row| DodProbeCounters {
                connected: row
                    .reported
                    .filter(|present| present.connected)
                    .map(|_| row.connected),
                events: row
                    .reported
                    .filter(|present| present.events)
                    .map(|_| row.events),
                dropped: row
                    .reported
                    .filter(|present| present.dropped)
                    .map(|_| row.dropped),
                rejected: row
                    .reported
                    .filter(|present| present.rejected)
                    .map(|_| row.rejected),
                decode_errors: row
                    .reported
                    .filter(|present| present.decode_errors)
                    .map(|_| row.decode_errors),
            }),
            findings_state: status(view.findings_state),
            findings_complete: view.findings_complete,
            findings_retained_total: view.findings_retained_total,
            findings_retained_severity: view.findings_retained_severity,
            defense_audit_state,
            defense_audit: view.defense_audit,
            verified_empty: view.verified_empty,
            owner_status: view.owner_status,
            findings: view
                .findings
                .into_iter()
                .map(|row| DodFinding {
                    id: row.id,
                    rule: row.rule,
                    severity: row.severity,
                    observed_unix: row.observed_unix,
                    summary: row.summary,
                    basis: row.basis.map(status),
                    sensor: row.sensor,
                    record_digest: row.record_digest,
                    scope_obfuscated: row.scope_obfuscated,
                    containment: row.containment,
                    attribution: row.attribution,
                })
                .collect(),
            verdict_state: view.verdicts.as_ref().map(|page| status(page.state)),
            verdicts: view
                .verdicts
                .into_iter()
                .flat_map(|page| page.rows)
                .map(|row| DodVerdict {
                    finding_id: row.finding_id,
                    record_digest: row.record_digest,
                    classification: row.classification,
                    severity: row.severity,
                    rationale: row.rationale,
                    model: row.model,
                })
                .collect(),
            inbox,
        }
    }
}

fn status(value: impl std::fmt::Debug) -> String {
    format!("{value:?}").to_ascii_lowercase()
}

/// Like [`status`], but with the stable wire label for a two-word state.
fn sensor_state(value: wire::SensorState) -> String {
    match value {
        wire::SensorState::NotPresent => "not_present".to_owned(),
        other => status(other),
    }
}

/// Opaque cursor bound to this authenticated DoD visit.
#[derive(Clone, Debug)]
pub struct DodPageCursor {
    pub(super) visit: DodSourceIdentity,
    pub(super) cursor: wire::DodQuestionCursor,
}

/// Page of exact triage questions and this scope's recent answer receipts.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DodInbox {
    pub(super) as_of_unix: i64,
    /// Whether this is a current question page.
    pub current: bool,
    /// Whether the durable history reports a coverage gap.
    pub coverage_gap: bool,
    /// Total pending questions reported by this inbox.
    pub pending_total: u32,
    /// Distinct open triage groups reported by the current dispatcher owner.
    pub open_incidents: Option<u32>,
    /// Exact occurrence references from this view.
    pub questions: Vec<DodQuestion>,
    /// Recent human routing receipts.
    pub answered: Vec<DodReceipt>,
    /// Cursor for the next inbox page.
    pub next: Option<DodPageCursor>,
}

/// Exact question occurrence qualified by its authenticated view.
#[derive(Clone, Debug)]
pub struct DodQuestion {
    pub(super) visit: DodSourceIdentity,
    pub(super) received: Instant,
    pub(super) lifetime: std::time::Duration,
    pub(super) retirement: harw_session_remote::ConnectCancellation,
    pub(super) recipient: Option<String>,
    pub(super) after: Option<wire::DodQuestionCursor>,
    pub(super) row: wire::QuestionRow,
}

impl DodQuestion {
    /// Original finding identifier.
    #[must_use]
    pub fn finding_id(&self) -> &str {
        &self.row.ticket.finding_id
    }
    /// Exact observed record digest.
    #[must_use]
    pub fn record_digest(&self) -> &str {
        &self.row.ticket.record_digest
    }
    /// Dispatcher epoch for this occurrence.
    #[must_use]
    pub fn owner_epoch(&self) -> &str {
        &self.row.ticket.owner_epoch
    }
    /// Revision of the exact occurrence.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.row.ticket.revision
    }
    /// Source-reported original severity.
    #[must_use]
    pub fn severity(&self) -> &str {
        &self.row.severity
    }
    /// Source sensor.
    #[must_use]
    pub fn sensor(&self) -> &str {
        &self.row.sensor
    }
    /// Time the question was issued.
    #[must_use]
    pub fn asked_unix(&self) -> i64 {
        self.row.asked_unix
    }
    /// Time the occurrence expires on the worker.
    #[must_use]
    pub fn expires_unix(&self) -> i64 {
        self.row.expires_unix
    }
    /// Whether the observed page included answer authority.
    #[must_use]
    pub fn answer_available(&self) -> bool {
        self.recipient.is_some()
            && self.received.elapsed() < self.lifetime
            && !self.retirement.is_cancelled()
    }
}

/// A one-attempt answer qualified by the current view and exact occurrence.
pub struct DodAnswerIntent {
    pub(super) visit: DodSourceIdentity,
    pub(super) received: Instant,
    pub(super) lifetime: std::time::Duration,
    pub(super) page: Option<wire::DodQuestionCursor>,
    pub(super) recovery: DodRecovery,
}

impl DodAnswerIntent {
    /// Stable read-only metadata for the exact prepared answer.
    #[must_use]
    pub fn recovery(&self) -> &DodRecovery {
        &self.recovery
    }
}

/// Metadata for lookup of one answer. A restored record cannot become an intent.
#[derive(Clone, Debug)]
pub struct DodRecovery {
    pub(super) node: String,
    pub(super) pin: String,
    pub(super) route: String,
    pub(super) recipient: String,
    pub(super) caller: Option<String>,
    pub(super) request: wire::AnswerRequest,
}

impl DodRecovery {
    /// Exact request ID generated before any answer effect.
    #[must_use]
    pub fn request_id(&self) -> &str {
        &self.request.request_id
    }
    /// Original finding this answer addresses.
    #[must_use]
    pub fn finding_id(&self) -> &str {
        &self.request.ticket.finding_id
    }
    /// Exact record digest for the displayed finding.
    #[must_use]
    pub fn record_digest(&self) -> &str {
        &self.request.ticket.record_digest
    }
    /// Exact question occurrence revision.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.request.ticket.revision
    }
    /// Recorded decision before dispatch.
    #[must_use]
    pub fn choice(&self) -> DodChoice {
        DodChoice::from_wire(self.request.answer)
    }
    /// The authenticated server-issued recipient scope disclosed with the inbox.
    #[must_use]
    pub fn recipient(&self) -> &str {
        &self.recipient
    }

    /// Whether both saved records address the same occurrence and recipient
    /// on the same pinned source, independent of their proposed choices.
    #[must_use]
    pub fn same_question(&self, other: &Self) -> bool {
        self.node == other.node
            && self.pin == other.pin
            && self.route == other.route
            && self.recipient == other.recipient
            && self.request.ticket == other.request.ticket
    }

    /// Safe metadata for a private local journal, without signing credentials.
    #[must_use]
    pub fn metadata(&self) -> Value {
        if let Some(caller) = &self.caller {
            return json!({
                "version": 2, "node": self.node, "pin": self.pin, "route": self.route,
                "recipient": self.recipient, "caller": caller, "request": self.request,
            });
        }
        json!({
            "version": 1, "node": self.node, "pin": self.pin, "route": self.route,
            "recipient": self.recipient, "request": self.request,
        })
    }

    /// Restore metadata for lookup; this cannot create an answer capability.
    ///
    /// # Errors
    /// Malformed or unsupported metadata is rejected.
    pub fn from_metadata(value: Value) -> Result<Self, DodError> {
        let map = value.as_object().ok_or(DodError::Invalid)?;
        let string = |field| {
            map.get(field)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or(DodError::Invalid)
        };
        let caller = match (map.get("version").and_then(Value::as_u64), map.len()) {
            (Some(1), 6) => None,
            (Some(2), 7) => {
                let caller = string("caller")?;
                caller
                    .parse::<harw_types::ContentDigest>()
                    .map_err(|_| DodError::Invalid)?;
                Some(caller)
            }
            _ => return Err(DodError::Invalid),
        };
        let node = string("node")?;
        let pin = string("pin")?;
        let route = string("route")?;
        let recipient = string("recipient")?;
        let request: wire::AnswerRequest =
            serde_json::from_value(map.get("request").cloned().ok_or(DodError::Invalid)?)
                .map_err(|_| DodError::Invalid)?;
        request.validate().map_err(|_| DodError::Invalid)?;
        if harw_types::NodeId::try_from_str(&node).is_err()
            || pin.parse::<harw_types::ContentDigest>().is_err()
            || route.parse::<harw_types::ContentDigest>().is_err()
            || recipient.len() != 64
            || !recipient
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(DodError::Invalid);
        }
        Ok(Self {
            node,
            pin,
            route,
            recipient,
            caller,
            request,
        })
    }
}

/// What the dispatcher durably recorded for a human routing decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DodDisposition {
    /// The current triage was skipped.
    SkippedCurrentTriage,
    /// Normal triage was queued.
    TriageQueued,
    /// Normal triage could not be queued.
    TriageNotQueued,
}

/// A typed receipt for triage routing.
#[derive(Clone, Debug)]
pub struct DodReceipt(wire::AnswerReceipt, DodSourceIdentity);

impl DodReceipt {
    pub(super) fn from_wire(receipt: wire::AnswerReceipt, source: &DodSourceIdentity) -> Self {
        Self(receipt, source.clone())
    }
    /// Exact authenticated source and client visit of this receipt.
    #[must_use]
    pub fn source(&self) -> &DodSourceIdentity {
        &self.1
    }
    /// Original client request ID.
    #[must_use]
    pub fn request_id(&self) -> &str {
        &self.0.request.request_id
    }
    /// Original finding ID.
    #[must_use]
    pub fn finding_id(&self) -> &str {
        &self.0.request.ticket.finding_id
    }
    /// Exact finding record digest.
    #[must_use]
    pub fn record_digest(&self) -> &str {
        &self.0.request.ticket.record_digest
    }
    /// Dispatcher occurrence revision.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.0.request.ticket.revision
    }
    /// Human answer recorded by the worker.
    #[must_use]
    pub fn choice(&self) -> DodChoice {
        DodChoice::from_wire(self.0.request.answer)
    }
    /// Acceptance time reported by the worker.
    #[must_use]
    pub fn accepted_unix(&self) -> i64 {
        self.0.accepted_unix
    }
    /// Durable routing disposition.
    #[must_use]
    pub fn disposition(&self) -> DodDisposition {
        match self.0.disposition {
            wire::AnswerDisposition::SkippedCurrentTriage => DodDisposition::SkippedCurrentTriage,
            wire::AnswerDisposition::TriageQueued => DodDisposition::TriageQueued,
            wire::AnswerDisposition::TriageNotQueued => DodDisposition::TriageNotQueued,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{sensor_state, wire};

    #[test]
    fn sensor_states_keep_their_wire_labels() {
        for (state, label) in [
            (wire::SensorState::Bound, "bound"),
            (wire::SensorState::Retrying, "retrying"),
            (wire::SensorState::Degraded, "degraded"),
            (wire::SensorState::NotPresent, "not_present"),
            (wire::SensorState::Unknown, "unknown"),
        ] {
            assert_eq!(sensor_state(state), label);
        }
    }
}
