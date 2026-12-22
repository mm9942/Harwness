//! Only typed, bounded observations cross the assistant boundary. Untrusted
//! summaries, process arguments, sensor errors and verdict rationales do not.

use harw_ops::dod_assignment::DodIncidentObservation;
use harw_protocol::dod::{
    AnswerReceipt, DefenseAuditState, FeedCursor, FindingBasis, LiveContainment,
    MAX_CONTAINMENT_AGE_SECS, QuestionTicket, SensorState, TerminalDisposition,
};
use harw_session_host::HostError;
use harw_types::{
    ContentDigest, ImpactSeverity,
    dod_audit::{DefenseAuditRow, DefenseOutcome, MAX_TIMED_HOLD_AGE_SECS},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cli::DodDecisionUse;

use super::{
    Action, Frame, Result, commit, denied, digest,
    state::{Assignment, Locked, MAX_DECISIONS, now},
};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Decision {
    pub(super) context: ContentDigest,
    pub(super) position: FeedCursor,
    pub(super) receipt: AnswerReceipt,
    pub(super) expires_unix: i64,
    pub(super) usage: DodDecisionUse,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) actor: Option<ContentDigest>,
}

impl Decision {
    pub fn valid(&self, a: &Assignment) -> bool {
        self.receipt.validate().is_ok()
            && self.usage != DodDecisionUse::Forget
            && self.position.valid()
            && self.receipt.request.ticket.owner_epoch == a.source.dispatcher
            && self.receipt.accepted_unix < self.expires_unix
            && a.grant
                .as_ref()
                .is_some_and(|g| g.learn && g.expires_unix == self.expires_unix)
    }
}

pub(super) fn adjust(
    assignment: &mut Assignment,
    principal: &super::state::Principal,
    receipt: &str,
    usage: DodDecisionUse,
    at: i64,
) -> Result<()> {
    if usage != DodDecisionUse::Forget
        && (assignment.principal != *principal
            || !assignment
                .grant
                .as_ref()
                .is_some_and(|grant| grant.learn && at < grant.expires_unix))
    {
        return Err(HostError::Revoked);
    }
    let index = assignment
        .decisions
        .iter()
        .position(|decision| decision.receipt.request.request_id == receipt)
        .ok_or(HostError::NotFound)?;
    if usage == DodDecisionUse::Forget {
        assignment.decisions.remove(index);
    } else {
        assignment
            .decisions
            .get_mut(index)
            .ok_or(HostError::NotFound)?
            .usage = usage;
    }
    Ok(())
}

/// A projection of one authenticated occurrence. Control-plane timestamps
/// stay separate from the source event and from historical audit timestamps.
#[derive(Serialize)]
pub(super) struct Evidence {
    pub position: FeedCursor,
    pub finding: String,
    pub record: ContentDigest,
    pub observed_unix: i64,
    pub severity: ImpactSeverity,
    pub basis: Option<FindingBasis>,
    pub target: Option<ContentDigest>,
    pub process: Option<ContentDigest>,
    pub sensor_bound: bool,
    pub gap: bool,
    pub live: Option<LiveContainment>,
    pub receipt: Option<DefenseAuditRow>,
    pub receipt_fresh: bool,
    pub coverage_incomplete: bool,
    pub(super) terminal: Option<TerminalDisposition>,
    pub(super) ticket: Option<QuestionTicket>,
}

/// Sampling a fresh finding does not renew the independent network readback
/// or timer. Losing any dimension is never evidence of a release.
pub(super) fn current_sample(sample: &LiveContainment, at: i64) -> Option<LiveContainment> {
    let current = |stamp: i64, age: u64| stamp > 0 && stamp <= at && stamp.abs_diff(at) <= age;
    if !current(sample.observed_unix, MAX_CONTAINMENT_AGE_SECS) {
        return None;
    }
    let mut live = sample.clone();
    if !live
        .network_observed_unix
        .is_some_and(|stamp| current(stamp, MAX_CONTAINMENT_AGE_SECS))
    {
        live.network_ingress = None;
        live.network_egress = None;
        live.network_generation = None;
        live.network_observed_unix = None;
    }
    if !live
        .warden_hold_checked_unix
        .zip(live.warden_thaw_at_unix)
        .is_some_and(|(stamp, deadline)| deadline > at && current(stamp, MAX_TIMED_HOLD_AGE_SECS))
    {
        live.warden_hold_checked_unix = None;
        live.warden_thaw_at_unix = None;
    }
    Some(live)
}

impl Evidence {
    pub fn project(frame: &Frame, observed: DodIncidentObservation) -> Result<Self> {
        let snapshot = &frame.snapshot;
        let inbox = frame.inbox()?;
        let at = now();
        let cursor = observed.incident.cursor;
        let position = FeedCursor {
            instance: cursor.instance,
            sequence: cursor.seq,
        };
        let candidate = |row: &&harw_protocol::dod::FindingRow| {
            row.instance.as_deref() == Some(&position.instance)
                && row.sequence == Some(position.sequence)
        };
        let mut rows = snapshot.findings.iter().filter(candidate);
        let row = rows
            .next()
            .ok_or_else(|| denied("Befund fehlt auf der aktuellen DoD-Seite."))?;
        let record = observed.incident.record_digest;
        let record_hex = record.to_string();
        let observed_unix = observed.observed_at.unix_timestamp();
        if rows.next().is_some()
            || row.id != observed.incident.finding.as_str()
            || row.observed_unix != observed_unix
            || observed_unix > snapshot.as_of_unix
            || row.rule != observed.rule
            || row.severity != observed.severity.to_string()
            || row.record_digest.as_deref() != Some(&record_hex)
            || row.basis != observed.basis
            || row.sensor != observed.sensor
            || row.containment.as_ref().is_some_and(|sample| {
                observed
                    .target_digest
                    .map(|target| target.to_string())
                    .as_ref()
                    != Some(&sample.target_digest)
            })
        {
            return Err(denied(
                "Lokaler Export und Gateway bestätigen nicht denselben Befund.",
            ));
        }
        let terminal = inbox
            .terminal
            .iter()
            .find(|end| {
                end.finding_id == row.id
                    && end.position == position
                    && end.record_digest.as_deref() == Some(&record_hex)
            })
            .map(|end| end.disposition.clone());
        let ticket = inbox
            .questions
            .iter()
            .find(|q| {
                q.ticket.finding_id == row.id
                    && q.ticket.record_digest == record_hex
                    && q.expires_unix > at
                    && q.severity == row.severity
                    && row.sensor.as_ref() == Some(&q.sensor)
            })
            .map(|q| q.ticket.clone());
        let sensor_bound = row.sensor.as_ref().is_some_and(|id| {
            snapshot
                .sensors
                .iter()
                .any(|sensor| sensor.id == *id && sensor.state == SensorState::Bound)
        });
        let audit = snapshot.defense_audit.as_ref();
        let receipt = audit
            .and_then(|history| {
                history
                    .rows
                    .iter()
                    .find(|item| item.record_digest == record && item.issued_unix >= observed_unix)
            })
            .copied();
        let receipt_fresh = receipt.is_some()
            && audit.is_some_and(|report| {
                report.written_unix > 0
                    && report.written_unix <= at
                    && report.written_unix.abs_diff(at) <= MAX_CONTAINMENT_AGE_SECS
            })
            && snapshot
                .defense_audit_state(std::time::Duration::from_secs(MAX_CONTAINMENT_AGE_SECS))
                == DefenseAuditState::Verified;
        let inventory_incomplete = snapshot.expected_sensors.as_ref().is_none_or(|names| {
            names.len() != snapshot.sensors.len()
                || names.iter().any(|name| {
                    !snapshot
                        .sensors
                        .iter()
                        .any(|sensor| sensor.id == *name && sensor.state == SensorState::Bound)
                })
        });
        let counters_uncertain = snapshot.probes.as_ref().is_none_or(|probes| {
            probes
                .reported
                .is_none_or(|present| !present.dropped || !present.decode_errors)
                || probes.dropped > 0
                || probes.decode_errors > 0
        });
        Ok(Self {
            position,
            finding: row.id.clone(),
            record,
            observed_unix,
            severity: observed.severity,
            basis: observed.basis,
            target: observed.target_digest,
            process: observed.process_digest,
            sensor_bound,
            gap: inbox.coverage_gap || inbox.question_gap || inbox.skipped_unattributed != 0,
            live: row
                .containment
                .as_ref()
                .and_then(|sample| current_sample(sample, at)),
            receipt,
            receipt_fresh,
            coverage_incomplete: counters_uncertain
                || inventory_incomplete
                || snapshot.sensors_truncated
                || audit.is_none_or(|history| history.truncated),
            terminal,
            ticket,
        })
    }

    pub(super) fn context(&self) -> Result<ContentDigest> {
        let target = self.target.ok_or(HostError::Revoked)?;
        let live = self.live.as_ref().ok_or(HostError::Revoked)?;
        digest(&(
            "harw.dod.context.v1",
            target,
            self.process,
            self.severity,
            self.basis,
            self.sensor_bound,
            self.gap,
            self.coverage_incomplete,
            live.freeze_requested,
            live.kernel_frozen,
            live.warden_marker_present,
            live.network_ingress,
            live.network_egress,
        ))
    }

    pub fn unresolved(&self) -> bool {
        self.receipt.is_some_and(|entry| {
            matches!(
                entry.outcome,
                DefenseOutcome::Unresolved | DefenseOutcome::RetiredUnresolved
            )
        })
    }

    fn proposal(&self) -> Proposal {
        if self.unresolved() {
            Proposal::ReconcileOriginalReceipt
        } else if self.gap
            || !self.sensor_bound
            || self.coverage_incomplete
            || self.live.is_none()
            || self.basis != Some(FindingBasis::Observed)
        {
            Proposal::VerifyEvidence
        } else if self.ticket.is_some() {
            Proposal::ReviewOriginalQuestion
        } else if self.severity >= ImpactSeverity::High {
            Proposal::ReviewProtectionWithOperator
        } else {
            Proposal::CompareWithApprovedBaseline
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Proposal {
    ReconcileOriginalReceipt,
    VerifyEvidence,
    ReviewOriginalQuestion,
    ReviewProtectionWithOperator,
    CompareWithApprovedBaseline,
}

impl Proposal {
    fn review(self) -> (&'static str, &'static str) {
        match self {
            Self::ReconcileOriginalReceipt => (
                "Unklaren Ausgang unter der ursprünglichen ID nachlesen. Nicht erneut absenden.",
                "Originalbeleg und aktuelle Zielbeobachtung unabhängig abgleichen.",
            ),
            Self::VerifyEvidence => (
                "Unvollständige oder indirekte Beobachtung mit dem Operator prüfen.",
                "Boot, Zielidentität, Sensorzustand und Zeitfenster erneut bestätigen.",
            ),
            Self::ReviewOriginalQuestion => (
                "Der Operator kann die Originalfrage zur Triage prüfen. Das ändert keine Schutzmaßnahme.",
                "Nur ein passender gespeicherter Beleg bestätigt die Routing-Antwort.",
            ),
            Self::ReviewProtectionWithOperator => (
                "Der Operator prüft Auswirkungen auf weitere Prozesse und geschützte Dienste vor jeder Maßnahme.",
                "Kernelzustand und beide Netzwerkrichtungen am unveränderten Ziel getrennt prüfen.",
            ),
            Self::CompareWithApprovedBaseline => (
                "Abweichung mit dem genehmigten Sollzustand vergleichen.",
                "Versions- und Konfigurationsnachweise unabhängig bestätigen.",
            ),
        }
    }
}

fn remember(
    locked: &Locked<'_>,
    frame: &Frame,
    evidence: &Evidence,
    receipt_id: &str,
    review: &crate::cli::DodReview,
) -> Result<Value> {
    let inbox = frame.inbox()?;
    let receipt = inbox
        .receipt
        .as_ref()
        .ok_or_else(|| denied("Der exakte Operatorbeleg fehlt."))?;
    let request = &receipt.request;
    if request.request_id != receipt_id
        || inbox.answer_scope.is_none()
        || request.ticket.finding_id != evidence.finding
        || request.ticket.record_digest != evidence.record.to_string()
        || request.ticket.owner_epoch != inbox.owner_epoch
        || !(evidence.observed_unix..=inbox.as_of_unix).contains(&receipt.accepted_unix)
        || evidence.gap
        || !evidence.sensor_bound
        || evidence.unresolved()
    {
        return Err(denied(
            "Antwortbeleg und aktueller Vorfall sind nicht eindeutig zuordenbar.",
        ));
    }
    locked.current.preferences.permits(receipt, None)?;
    let mut next = locked.current.clone();
    next.revision = next.next_revision()?.get();
    let assignment = next.edit(&locked.principal)?;
    let grant = assignment
        .grant
        .as_ref()
        .filter(|g| g.learn)
        .ok_or(HostError::Revoked)?;
    let decision = Decision {
        context: evidence.context()?,
        position: evidence.position.clone(),
        receipt: receipt.clone(),
        expires_unix: grant.expires_unix,
        usage: DodDecisionUse::Normal,
        actor: Some(super::preferences::actor(frame, receipt)?),
    };
    if assignment.decisions.iter().any(|d| {
        d.receipt.request.request_id == receipt_id || d.receipt.request.ticket == request.ticket
    }) {
        return Err(denied("Dieser Operatorentscheid ist bereits erfasst."));
    }
    if assignment.decisions.len() >= MAX_DECISIONS {
        return Err(denied(
            "Entscheidungsspeicher voll. Hinweise vor weiterer Aufnahme prüfen.",
        ));
    }
    assignment.decisions.push(decision.clone());
    commit(
        locked,
        next,
        "learn_receipt",
        review,
        json!({
            "observation":decision, "scope":"one_off_triage_decision",
            "automatic_answer":false, "general_memory":false,
        }),
    )
}

pub(super) fn present(
    locked: &Locked<'_>,
    action: &Action,
    frame: &Frame,
    evidence: &Evidence,
) -> Result<Value> {
    let a = locked.current.current(&locked.principal)?;
    let grant = a.authorize(&locked.principal, action, now())?;
    if let Action::Learn {
        receipt, review, ..
    } = action
    {
        return remember(locked, frame, evidence, receipt, review);
    }
    let mut result = json!({
        "state":"observed", "source":a.source, "assistant":a.principal.assistant,
        "assignment_revision":a.revision, "grant_revision":grant.revision,
        "rule":a.principal.rule, "as_of_unix":frame.snapshot.as_of_unix,
        "occurrence":evidence.position, "finding_id":evidence.finding,
        "record_digest":evidence.record, "observed_unix":evidence.observed_unix,
        "severity":evidence.severity, "basis":evidence.basis,
        "source_gap":evidence.gap, "sensor_bound":evidence.sensor_bound,
        "target_digest":evidence.target, "process_digest":evidence.process, "live":evidence.live,
        "unknown_controls":["filesystem","ipc","devices","inherited_handles","prior_side_effects"],
        "defense_authority":false,
    });
    if matches!(action, Action::Observe(_)) {
        return Ok(result);
    }
    result["orientation"] = json!({
        "terminal":evidence.terminal, "historical_defense_receipt":evidence.receipt,
        "receipt_export_recent":evidence.receipt_fresh, "coverage_incomplete":evidence.coverage_incomplete,
        "assessment":"Verdacht. Ein legitimer Vorgang kann dieselbe Beobachtung auslösen.",
        "confidence":"unconfirmed", "original_question":evidence.ticket,
        "operator_handoff":"harw dod inbox",
    });
    if matches!(action, Action::Recommend(_)) {
        let proposal = evidence.proposal();
        let (effect, verification) = proposal.review();
        let valid_until = grant
            .expires_unix
            .min(frame.snapshot.as_of_unix.saturating_add(30));
        if valid_until <= now() {
            return Err(HostError::Revoked);
        }
        result["proposal"] = json!({
            "kind":proposal, "proposed_effect":effect, "verification":verification,
            "state":"awaiting_independent_human_review", "changes_target":false,
            "valid_until_unix":valid_until, "evidence_digest":digest(evidence)?,
            "requires_current_operator_authority":true,
        });
        super::preferences::advice(&mut result, locked, action, frame, evidence)?;
    } else if matches!(action, Action::Recover(_)) {
        result["recovery"] = json!({
            "state":"independent_verification_required", "recovered":false,
            "preserve_holds":true, "automatic_resume":false, "automatic_retry":false,
            "reconcile_original_receipt":evidence.unresolved() || !evidence.receipt_fresh,
            "steps":[
                "Originalbelege, Boot und Ziel erneut prüfen. Timer und Marker beim Warden klären.",
                "Bei unklarer Hostintegrität einen unabhängigen Wiederherstellungszugang verwenden.",
                "Vertrauenswürdige Pakete und Konfiguration prüfen. Nur freigegebene Daten wiederherstellen.",
                "Möglicherweise betroffene Zugänge über den zuständigen Betreiber erneuern.",
                "Neustart in einer neuen, verifizierten Umgebung separat genehmigen lassen.",
                "Gesundheitszustand, Sensorabdeckung und Schutzmaßnahmen unabhängig am neuen Ziel prüfen."
            ],
        });
    }
    Ok(result)
}
