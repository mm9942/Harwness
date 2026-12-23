//! Only typed, bounded observations cross the assistant boundary. Untrusted
//! summaries, process arguments, sensor errors and verdict rationales do not.

use harw_ops::dod_assignment::DodIncidentObservation;
use harw_protocol::dod::{
    AnswerReceipt, DefenseAuditState, FeedCursor, FindingBasis, LiveContainment,
    MAX_CONTAINMENT_AGE_SECS, QuestionTicket, SensorRow, SensorState, Snapshot,
    TerminalDisposition, TriageAnswer,
    containment_plan::ContainmentPlan,
    incident::{
        CandidateDraft, CandidateOperation, DiagnosticCheck, EvidenceRef, EvidenceSource,
        FindingOccurrence, HypothesisKind, IncidentHypothesis, IncidentRecord,
        MAX_CANDIDATE_EVIDENCE, SecurityActionCandidate, Uncertainty, containment_state,
    },
};
use harw_runtime::dod_watch::{
    IncidentError, IncidentFacts, IncidentOwner, OwnedIncident, append_candidate, hand_over,
    read_incident, read_incidents, record_containment, record_incident,
};
use harw_session_host::HostError;
use harw_types::{
    ContentDigest, ImpactSeverity,
    dod_audit::{DefenseAction, DefenseAuditRow, DefenseOutcome, MAX_TIMED_HOLD_AGE_SECS},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cli::DodDecisionUse;

use super::{
    Action, Frame, Result, commit, containment, delegation, denied, digest, processor, recovery,
    reflection, show_end,
    state::{Assignment, Locked, MAX_DECISIONS, State, now},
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
    /// The owner's own note. It is shown locally and never leaves this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rationale: Option<String>,
    /// Read from verified receipts of the incident. None is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) outcome: Option<reflection::DecisionOutcome>,
}

impl Decision {
    pub fn valid(&self, a: &Assignment) -> bool {
        self.receipt.validate().is_ok()
            && self.usage != DodDecisionUse::Forget
            && self.position.valid()
            && self.receipt.request.ticket.owner_epoch == a.source.dispatcher
            && self.receipt.accepted_unix < self.expires_unix
            && self.rationale.as_deref().is_none_or(reflection::note)
            && self
                .outcome
                .as_ref()
                .is_none_or(reflection::DecisionOutcome::valid)
            && a.grant
                .as_ref()
                .is_some_and(|g| g.learn && g.expires_unix == self.expires_unix)
    }

    /// For display only. The stored form keeps the exact end.
    pub fn view(&self) -> Value {
        let mut view = json!(self);
        view["outcome"] = json!(self.outcome);
        show_end(&mut view, "expires_unix", self.expires_unix);
        view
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

/// How long a stored proposal can wait for the owner, within the grant.
const PROPOSAL_SECS: i64 = 900;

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
    /// For the local view and the plan only. It is part of no digest and
    /// reaches no processor.
    #[serde(skip)]
    pub(super) containment: Option<containment::Reading>,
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

/// Whether every configured sensor reports. Hardware which this machine does
/// not have is no gap. A missing row or any other state is one.
fn inventory_complete(expected: Option<&[String]>, sensors: &[SensorRow]) -> bool {
    expected.is_some_and(|names| {
        names.len() == sensors.len()
            && names.iter().all(|name| {
                sensors.iter().any(|sensor| {
                    sensor.id == *name
                        && (matches!(sensor.state, SensorState::Bound | SensorState::NotPresent)
                            || (sensor.state == SensorState::Unknown
                                && sensor.detail.as_ref().and_then(|detail| detail.configured)
                                    == Some(false)))
                })
            })
    })
}

/// Whether the page cannot prove that every configured sensor reports.
pub(super) fn sensors_incomplete(snapshot: &Snapshot) -> bool {
    !inventory_complete(snapshot.expected_sensors.as_deref(), &snapshot.sensors)
        || snapshot.sensors_truncated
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
                || sensors_incomplete(snapshot)
                || audit.is_none_or(|history| history.truncated),
            terminal,
            ticket,
            containment: None,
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

    /// The typed form of a proposal. Anything unknown asks for evidence, never
    /// for a defense action, and nothing here ends or releases a process. Only
    /// the containment plan decides whether a measure is `offered`.
    fn operation(&self, proposal: Proposal, offered: Option<DefenseAction>) -> CandidateOperation {
        let verify = CandidateOperation::Diagnostic {
            check: DiagnosticCheck::VerifyEvidence,
        };
        match proposal {
            Proposal::ReconcileOriginalReceipt => {
                self.receipt
                    .map_or(verify, |row| CandidateOperation::Diagnostic {
                        check: DiagnosticCheck::ReconcileReceipt {
                            action: row.action,
                            issued_unix: row.issued_unix,
                        },
                    })
            }
            Proposal::VerifyEvidence => verify,
            Proposal::ReviewOriginalQuestion => {
                self.ticket
                    .clone()
                    .map_or(verify, |ticket| CandidateOperation::HumanQuestion {
                        ticket,
                    })
            }
            Proposal::ReviewProtectionWithOperator => offered
                .filter(|_| self.target.is_some())
                .map_or(verify, |action| CandidateOperation::EnforcementProposal {
                    action,
                }),
            Proposal::CompareWithApprovedBaseline => CandidateOperation::Classification,
        }
    }

    pub(super) fn uncertainty(&self) -> Vec<Uncertainty> {
        [
            (self.gap, Uncertainty::SourceGap),
            (!self.sensor_bound, Uncertainty::SensorUnbound),
            (self.coverage_incomplete, Uncertainty::CoverageIncomplete),
            (
                self.basis != Some(FindingBasis::Observed),
                Uncertainty::IndirectBasis,
            ),
            (self.target.is_none(), Uncertainty::TargetUnknown),
            (self.unresolved(), Uncertainty::ReceiptUnresolved),
        ]
        .into_iter()
        .filter_map(|(present, reason)| present.then_some(reason))
        .collect()
    }

    fn coverage(&self, as_of: i64) -> Result<EvidenceRef> {
        Ok(EvidenceRef {
            source: EvidenceSource::SensorCoverage,
            digest: digest(&(
                "harw.dod.sensor-coverage.v1",
                self.sensor_bound,
                self.gap,
                self.coverage_incomplete,
                self.basis,
            ))?,
            observed_unix: Some(as_of),
            incomplete: self.gap
                || !self.sensor_bound
                || self.coverage_incomplete
                || self.basis != Some(FindingBasis::Observed),
        })
    }

    pub(super) fn supporting(&self, as_of: i64) -> Result<Vec<EvidenceRef>> {
        let whole = |source, digest, observed_unix| EvidenceRef {
            source,
            digest,
            observed_unix,
            incomplete: false,
        };
        let mut list = vec![
            whole(
                EvidenceSource::FindingRecord,
                self.record,
                Some(self.observed_unix),
            ),
            self.coverage(as_of)?,
        ];
        if let Some(live) = &self.live {
            list.push(whole(
                EvidenceSource::LiveContainment,
                containment_state(live),
                Some(live.observed_unix),
            ));
        }
        if let Some(row) = &self.receipt {
            list.push(whole(
                EvidenceSource::DefenseReceipt,
                digest(row)?,
                Some(row.issued_unix),
            ));
        }
        if let Some(
            TerminalDisposition::Verdict { reference }
            | TerminalDisposition::Grouped {
                reference: Some(reference),
                ..
            },
        ) = &self.terminal
        {
            let verdict: ContentDigest = reference
                .verdict_digest
                .parse()
                .map_err(|_| denied("Der Triage-Verweis ist ungültig."))?;
            list.push(whole(EvidenceSource::TriageVerdict, verdict, None));
        }
        Ok(list)
    }

    /// Answers of an operator who did not treat this exact finding as harmful.
    pub(super) fn contradicting(&self, frame: &Frame) -> Result<Vec<EvidenceRef>> {
        let inbox = frame.inbox()?;
        let record = self.record.to_string();
        let mut list: Vec<EvidenceRef> = Vec::new();
        for receipt in inbox.receipt.iter().chain(&inbox.recent_answers) {
            let request = &receipt.request;
            if request.ticket.finding_id != self.finding
                || request.ticket.record_digest != record
                || !matches!(
                    request.answer,
                    TriageAnswer::AllowCurrent | TriageAnswer::TreatAsLow
                )
            {
                continue;
            }
            let item = EvidenceRef {
                source: EvidenceSource::OperatorAnswer,
                digest: digest(receipt)?,
                observed_unix: Some(receipt.accepted_unix),
                incomplete: false,
            };
            if !list.iter().any(|held| held.same(&item)) {
                list.push(item);
            }
        }
        Ok(list)
    }

    /// Always unconfirmed. A harmless cause stays possible without an answer.
    fn hypotheses(
        &self,
        coverage: &EvidenceRef,
        contradicting: &[EvidenceRef],
    ) -> Vec<IncidentHypothesis> {
        let answers: Vec<_> = contradicting.iter().map(|item| item.digest).collect();
        let mut list = vec![
            IncidentHypothesis {
                kind: HypothesisKind::HarmfulActivity,
                supporting: vec![self.record],
                contradicting: answers.clone(),
            },
            IncidentHypothesis {
                kind: HypothesisKind::LegitimateActivity,
                supporting: answers,
                contradicting: Vec::new(),
            },
        ];
        if coverage.incomplete || self.live.is_none() {
            list.push(IncidentHypothesis {
                kind: HypothesisKind::IncompleteObservation,
                supporting: vec![coverage.digest],
                contradicting: Vec::new(),
            });
        }
        list
    }
}

pub(super) fn incident_error(error: IncidentError) -> HostError {
    match error {
        IncidentError::Busy => HostError::Busy("Vorfallprotokoll ist belegt.".into()),
        IncidentError::Conflict | IncidentError::Stale => HostError::Revoked,
        IncidentError::Full => {
            denied("Vorfallprotokoll voll. Offene Vorgänge vor weiterer Aufnahme prüfen.")
        }
        IncidentError::Storage | IncidentError::Refused => {
            HostError::Storage("Ungültiges oder nicht sicher lesbares Vorfallprotokoll.".into())
        }
        IncidentError::Uncertain => HostError::Storage(
            "Speicherstatus des Vorfallprotokolls unklar. Vor weiterer Aktion den Status prüfen."
                .into(),
        ),
    }
}

/// The store belongs to the owner, not to one assistant, so its records
/// outlive a change of assistant.
pub(super) fn incident_owner(locked: &Locked<'_>) -> Result<IncidentOwner> {
    let assistant = &locked.principal.assistant;
    IncidentOwner::open(
        locked.remote,
        digest(&("harw.dod.incident-owner.v1", &assistant.key.scope))?,
        assistant.coordinator.node.clone(),
    )
    .map_err(incident_error)
}

/// Adds the verified evidence to its incident. The host calls this for every
/// view of a finding, independent of what the assistant proposes.
fn observe_incident<'a>(
    owner: &'a IncidentOwner,
    locked: &Locked<'_>,
    frame: &Frame,
    evidence: &Evidence,
    at: i64,
) -> Result<OwnedIncident<'a>> {
    let occurrence = FindingOccurrence {
        finding_id: evidence.finding.clone(),
        position: evidence.position.clone(),
        record_digest: evidence.record,
        // The rule of this finding, not the leading one of the assignment.
        rule: locked.rule.clone(),
        severity: evidence.severity,
        basis: evidence.basis,
        observed_unix: evidence.observed_unix,
        boot: None,
        target: evidence.target,
        process: evidence.process,
    };
    let mut facts = IncidentFacts::read(
        &frame.source,
        &frame.snapshot,
        occurrence,
        evidence.live.clone(),
        at,
    )
    .map_err(incident_error)?;
    let as_of = frame.snapshot.as_of_unix;
    facts.evidence = evidence.supporting(as_of)?;
    // An unreadable evidence store never holds back a verified finding.
    for row in super::custody::references(locked, evidence).unwrap_or_default() {
        facts.evidence.push(EvidenceRef {
            source: if row.analysis {
                EvidenceSource::IsolatedAnalysis
            } else {
                EvidenceSource::PreservedSnapshot
            },
            digest: row.digest,
            observed_unix: Some(row.observed_unix),
            incomplete: row.incomplete,
        });
    }
    facts.counterevidence = evidence.contradicting(frame)?;
    facts.hypotheses = evidence.hypotheses(&evidence.coverage(as_of)?, &facts.counterevidence);
    record_incident(owner, facts).map_err(incident_error)
}

/// Every stored record of this owner. Reads only.
pub(super) fn recorded(locked: &Locked<'_>) -> Result<Vec<IncidentRecord>> {
    read_incidents(&incident_owner(locked)?).map_err(incident_error)
}

/// Enters verified evidence for an optional message, before anything is sent.
pub(super) fn entered(
    locked: &Locked<'_>,
    frame: &Frame,
    evidence: &Evidence,
) -> Result<IncidentRecord> {
    let owner = incident_owner(locked)?;
    let incident = observe_incident(&owner, locked, frame, evidence, now())?;
    Ok(incident.record().clone())
}

/// The stored record with exactly this ID. Reads only.
pub(super) fn named(locked: &Locked<'_>, id: &str) -> Result<IncidentRecord> {
    let bad = || denied("Vorfall benötigt seine exakte ID.");
    let digest: ContentDigest = id.parse().map_err(|_| bad())?;
    if digest.to_string() != id {
        return Err(bad());
    }
    let owner = incident_owner(locked)?;
    let incident = read_incident(&owner, digest)
        .map_err(incident_error)?
        .ok_or(HostError::NotFound)?;
    Ok(incident.record().clone())
}

/// One stored record with its derived phases and its plan. Reads only.
pub(super) fn show_incident(locked: &Locked<'_>, id: &str) -> Result<Value> {
    let record = named(locked, id)?;
    let mut view = json!({
        "state":"recorded", "incident":record.view(now()),
        "recovery":recovery::view(locked, Some(&record)),
        "containment_plan":record.containment_plan.as_ref()
            .map(|plan| containment::view(plan, record.facts, now())),
        "defense_authority":false,
    });
    delegation::attach(&mut view, locked, Some(&record));
    Ok(view)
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
            // The plan replaces this with the measure it offers.
            Self::ReviewProtectionWithOperator => containment::review(None),
            Self::CompareWithApprovedBaseline => (
                "Abweichung mit dem genehmigten Sollzustand vergleichen.",
                "Versions- und Konfigurationsnachweise unabhängig bestätigen.",
            ),
        }
    }
}

/// The next state with one more own decision. The caller has checked the duty
/// to learn and stores nothing without a confirmation of exactly this state.
pub(super) fn learned(
    locked: &Locked<'_>,
    frame: &Frame,
    evidence: &Evidence,
    receipt_id: &str,
) -> Result<(State, Decision)> {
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
        rationale: None,
        outcome: None,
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
    Ok((next, decision))
}

fn remember(
    locked: &Locked<'_>,
    frame: &Frame,
    evidence: &Evidence,
    receipt_id: &str,
    review: &crate::cli::DodReview,
) -> Result<Value> {
    let (next, decision) = learned(locked, frame, evidence, receipt_id)?;
    commit(
        locked,
        next,
        "learn_receipt",
        review,
        json!({
            "observation":decision.view(), "scope":"one_off_triage_decision",
            "automatic_answer":false, "general_memory":false,
        }),
    )
}

/// `outcome` is the finished assessment of an `orient`. No lock was held for it
/// and nothing here calls a model.
pub(super) fn present(
    locked: &Locked<'_>,
    action: &Action,
    frame: &Frame,
    evidence: &Evidence,
    outcome: Option<&processor::Outcome>,
) -> Result<Value> {
    let a = locked.current.current(&locked.principal)?;
    let grant = a.authorize(&locked.principal, action, now())?;
    if let Action::Learn {
        receipt, review, ..
    } = action
    {
        return remember(locked, frame, evidence, receipt, review);
    }
    let reading = evidence
        .containment
        .as_ref()
        .filter(|reading| reading.current(now()));
    let mut result = json!({
        "state":"observed", "source":a.source, "assistant":a.principal.assistant,
        "assignment_revision":a.revision, "grant_revision":grant.revision,
        "rule":a.principal.rule, "as_of_unix":frame.snapshot.as_of_unix,
        "occurrence":evidence.position, "finding_id":evidence.finding,
        "record_digest":evidence.record, "observed_unix":evidence.observed_unix,
        "severity":evidence.severity, "basis":evidence.basis,
        "source_gap":evidence.gap, "sensor_bound":evidence.sensor_bound,
        "target_digest":evidence.target, "process_digest":evidence.process, "live":evidence.live,
        "unknown_controls":containment::unknown_controls(reading),
        "controls":containment::shown(reading),
        "defense_authority":false,
    });
    // The record is additional. Only a stored recommendation depends on it.
    let owner = incident_owner(locked).ok();
    let mut observed = owner
        .as_ref()
        .ok_or_else(|| incident_error(IncidentError::Storage))
        .and_then(|owner| observe_incident(owner, locked, frame, evidence, now()));
    if matches!(action, Action::Observe(_)) {
        if let Ok(incident) = &observed {
            super::preferences::suggest(&mut result, locked, a, incident.record());
        }
        let record = observed.as_ref().ok().map(OwnedIncident::record);
        delegation::attach(&mut result, locked, record);
        result["incident"] = observed.map_or_else(
            |_| json!({"state":"unknown"}),
            |incident| {
                let record = incident.record();
                json!({"id":record.id, "revision":record.revision})
            },
        );
        // The exact values for the owner. Only `orient` sends them.
        if let Some(chosen) = a.processor() {
            result["processing"] = processor::preview(chosen, &locked.rule, frame, evidence);
        }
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
        let own = observed.as_ref().ok().map(|incident| incident.record().id);
        super::preferences::advice(&mut result, locked, action, frame, evidence, own)?;
        let mut incident = observed?;
        frame.revalidate(&a.source)?;
        a.authorize(&locked.principal, action, now())?;
        let created_unix = now();
        let deadline_unix = grant
            .expires_unix
            .min(created_unix.saturating_add(PROPOSAL_SECS));
        let plan = containment::plan(
            reading.filter(|reading| reading.current(created_unix)),
            evidence,
            incident.record(),
            created_unix,
            deadline_unix,
        );
        if proposal == Proposal::ReviewProtectionWithOperator {
            let (effect, verification) = containment::review(plan.as_ref());
            result["proposal"]["proposed_effect"] = json!(effect);
            result["proposal"]["verification"] = json!(verification);
        }
        let offered = plan.as_ref().and_then(ContainmentPlan::offered);
        let mut supporting = evidence.supporting(frame.snapshot.as_of_unix)?;
        supporting.truncate(MAX_CANDIDATE_EVIDENCE);
        let mut contradicting = evidence.contradicting(frame)?;
        contradicting.truncate(MAX_CANDIDATE_EVIDENCE);
        let draft = CandidateDraft {
            assistant: a.principal.assistant.key.instance_id.as_str().to_owned(),
            record_digest: evidence.record,
            position: evidence.position.clone(),
            operation: evidence.operation(proposal, offered),
            evidence: supporting,
            counterevidence: contradicting,
            uncertainty: evidence.uncertainty(),
            created_unix,
            deadline_unix,
        };
        let candidate =
            SecurityActionCandidate::propose(incident.record(), draft).ok_or(HostError::Revoked)?;
        let revision = incident.record().revision;
        let id = append_candidate(&mut incident, revision, candidate).map_err(incident_error)?;
        let revision = incident.record().revision;
        let candidate = hand_over(&mut incident, revision, id, now()).map_err(incident_error)?;
        result["proposal"]["candidate"] = json!(candidate);
        // The proposal is stored already, so a failure here is only shown.
        let revision = incident.record().revision;
        result["containment_plan"] = plan.map_or(Value::Null, |plan| {
            let (plan, stored) = record_containment(&mut incident, revision, plan.clone())
                .map_or((plan, false), |kept| (kept, true));
            let mut view = containment::view(&plan, incident.record().facts, now());
            view["stored"] = json!(stored);
            view
        });
        super::preferences::suggest(&mut result, locked, a, incident.record());
        delegation::attach(&mut result, locked, Some(incident.record()));
        result["incident"] = json!(incident.record().view(now()));
        return Ok(result);
    }
    // Stored first, so that the record shown below contains the entry.
    if let Some(outcome) = outcome.filter(|_| matches!(action, Action::Orient(_))) {
        let assistant = a.principal.assistant.key.instance_id.as_str();
        result["processing"] =
            processor::settle(outcome, assistant, evidence, observed.as_mut().ok());
    }
    if matches!(action, Action::Recover(_)) {
        let record = observed.as_ref().ok().map(OwnedIncident::record);
        result["recovery"] = recovery::view(locked, record);
        result["recovery"]["reconcile_original_receipt"] =
            json!(evidence.unresolved() || !evidence.receipt_fresh);
    }
    if let Ok(incident) = &observed {
        super::preferences::suggest(&mut result, locked, a, incident.record());
    }
    let record = observed.as_ref().ok().map(OwnedIncident::record);
    delegation::attach(&mut result, locked, record);
    result["incident"] = observed.map_or_else(
        |_| json!({"state":"unknown"}),
        |incident| json!(incident.record().view(now())),
    );
    Ok(result)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::personal_uia_defense) fn evidence() -> Evidence {
        let target = ContentDigest::of(b"target");
        Evidence {
            position: FeedCursor {
                instance: "0b4dac99-8300-42da-bb65-c44740a638d4".into(),
                sequence: 7,
            },
            finding: "919e0f2a-e61c-4330-b937-2ff06d707dce".into(),
            record: ContentDigest::of(b"record"),
            observed_unix: 50,
            severity: ImpactSeverity::High,
            basis: Some(FindingBasis::Observed),
            target: Some(target),
            process: None,
            sensor_bound: true,
            gap: false,
            live: Some(LiveContainment {
                target_digest: target.to_string(),
                observed_unix: 60,
                freeze_requested: None,
                kernel_frozen: None,
                warden_marker_present: None,
                warden_hold_checked_unix: None,
                warden_thaw_at_unix: None,
                network_observed_unix: None,
                network_generation: None,
                network_ingress: None,
                network_egress: None,
            }),
            receipt: None,
            receipt_fresh: false,
            coverage_incomplete: false,
            terminal: None,
            ticket: None,
            containment: None,
        }
    }

    #[test]
    fn a_defense_proposal_needs_a_known_open_control()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use harw_protocol::dod::{
            containment_plan::TargetClass, incident::ContainmentDimension as Dimension,
        };

        use super::super::containment::tests::{reading, record};

        let record = record()?;
        let offered = |evidence: &Evidence| {
            let reading = evidence.containment.as_ref();
            containment::plan(reading, evidence, &record, 100, 200)
                .as_ref()
                .and_then(ContainmentPlan::offered)
        };
        let verify = CandidateOperation::Diagnostic {
            check: DiagnosticCheck::VerifyEvidence,
        };
        let enforce = |action| CandidateOperation::EnforcementProposal { action };
        let (frozen, running) = (Some(true), Some(false));
        for (kernel, ingress, egress, expected) in [
            (running, None, None, enforce(DefenseAction::Freeze)),
            (
                running,
                Some(true),
                Some(true),
                enforce(DefenseAction::Freeze),
            ),
            (
                frozen,
                Some(false),
                Some(true),
                enforce(DefenseAction::IsolateNetwork),
            ),
            (
                frozen,
                None,
                Some(false),
                enforce(DefenseAction::IsolateNetwork),
            ),
            (frozen, Some(true), Some(true), verify.clone()),
            (frozen, None, None, verify.clone()),
            (None, Some(false), Some(false), verify.clone()),
        ] {
            let mut evidence = evidence();
            if let Some(live) = &mut evidence.live {
                live.kernel_frozen = kernel;
                live.network_ingress = ingress;
                live.network_egress = egress;
            }
            let known = [
                (Dimension::KernelFrozen, kernel),
                (Dimension::NetworkIngress, ingress),
                (Dimension::NetworkEgress, egress),
            ];
            let proposal = evidence.proposal();
            assert!(proposal == Proposal::ReviewProtectionWithOperator);
            for (class, expected) in [
                (TargetClass::JobCgroup, &expected),
                (TargetClass::SharedGroup, &verify),
                (TargetClass::Unsupported, &verify),
            ] {
                evidence.containment = Some(reading(class, &known));
                assert_eq!(
                    evidence.operation(proposal, offered(&evidence)),
                    *expected,
                    "{class:?}"
                );
            }
        }
        let mut lost = evidence();
        let review = Proposal::ReviewProtectionWithOperator;
        assert_eq!(lost.operation(review, offered(&lost)), verify);
        lost.target = None;
        assert_eq!(lost.operation(review, Some(DefenseAction::Freeze)), verify);
        Ok(())
    }

    #[test]
    fn a_reading_of_the_target_changes_no_digest() -> Result<()> {
        use harw_protocol::dod::containment_plan::TargetClass;

        let mut evidence = evidence();
        let before = (digest(&evidence)?, evidence.context()?);
        evidence.containment = Some(super::super::containment::tests::reading(
            TargetClass::JobCgroup,
            &[],
        ));
        assert_eq!((digest(&evidence)?, evidence.context()?), before);
        Ok(())
    }

    #[test]
    fn an_unclear_receipt_is_reconciled_under_its_original_time() {
        let mut evidence = evidence();
        assert!(evidence.uncertainty().is_empty());
        evidence.receipt = Some(DefenseAuditRow {
            record_digest: evidence.record,
            issued_unix: 55,
            action: DefenseAction::Freeze,
            outcome: DefenseOutcome::Unresolved,
        });
        assert_eq!(
            evidence.operation(evidence.proposal(), None),
            CandidateOperation::Diagnostic {
                check: DiagnosticCheck::ReconcileReceipt {
                    action: DefenseAction::Freeze,
                    issued_unix: 55,
                },
            }
        );
        assert_eq!(evidence.uncertainty(), [Uncertainty::ReceiptUnresolved]);
    }

    #[test]
    fn missing_hardware_is_no_gap_but_every_other_state_is() {
        let row = |id: &str, state| SensorRow {
            id: id.into(),
            state,
            last_ok_unix: None,
            readings: 0,
            errors: 0,
            readings_reported: false,
            errors_reported: false,
            reason: None,
            detail: None,
        };
        let expected = vec!["exec".to_owned(), "thermal-0".to_owned()];
        for (state, complete) in [
            (SensorState::Bound, true),
            (SensorState::NotPresent, true),
            (SensorState::Retrying, false),
            (SensorState::Degraded, false),
            (SensorState::Unknown, false),
        ] {
            let sensors = [row("exec", SensorState::Bound), row("thermal-0", state)];
            assert_eq!(
                inventory_complete(Some(&expected), &sensors),
                complete,
                "{state:?}"
            );
            assert!(!inventory_complete(None, &sensors));
        }
        let mut sensors = vec![row("exec", SensorState::Bound)];
        assert!(!inventory_complete(Some(&expected), &sensors));
        sensors.push(row("gpu-0", SensorState::NotPresent));
        assert!(!inventory_complete(Some(&expected), &sensors));
    }

    #[test]
    fn every_gap_is_named() {
        let mut evidence = evidence();
        evidence.gap = true;
        evidence.sensor_bound = false;
        evidence.coverage_incomplete = true;
        evidence.basis = None;
        evidence.target = None;
        assert_eq!(
            evidence.uncertainty(),
            [
                Uncertainty::SourceGap,
                Uncertainty::SensorUnbound,
                Uncertainty::CoverageIncomplete,
                Uncertainty::IndirectBasis,
                Uncertainty::TargetUnknown,
            ]
        );
        assert!(evidence.proposal() == Proposal::VerifyEvidence);
    }
}
