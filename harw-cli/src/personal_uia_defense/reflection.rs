//! Rules over receipts that are already stored. There is no model, tool, clock
//! or file in here, and the same records always give the same candidates. A
//! candidate approves and changes nothing, it only waits for the owner.

use std::cmp::Reverse;

use harw_protocol::dod::{
    AnswerDisposition, TerminalDisposition, TriageAnswer,
    incident::{
        AssessmentLeaning, EvidenceSource, FindingOccurrence, IncidentReceipt, IncidentRecord,
        ReviewReading, SecurityActionCandidate, Uncertainty,
    },
};
use harw_types::{
    ContentDigest,
    dod_audit::{DefenseAction, DefenseAuditRow, DefenseOutcome},
};
use serde::{Deserialize, Serialize};

use super::{Result, assessment::Decision, digest, preferences};
use crate::cli::DodPreferenceField as Field;

/// For each list of one candidate.
pub(super) const MAX_SUPPORT: usize = 6;
const MIN_REPEATED: usize = 2;
const MIN_POLICY: usize = 3;
/// In bytes.
const MAX_NOTE: usize = 240;

const GAPS: [Uncertainty; 6] = [
    Uncertainty::SourceGap,
    Uncertainty::SensorUnbound,
    Uncertainty::CoverageIncomplete,
    Uncertainty::IndirectBasis,
    Uncertainty::TargetUnknown,
    Uncertainty::ReceiptUnresolved,
];

/// Whether an owner's own text can be stored.
pub(super) fn note(text: &str) -> bool {
    (1..=MAX_NOTE).contains(&text.len())
        && text.trim() == text
        && !text.chars().any(char::is_control)
}

/// The closed set of lessons. Its text is fixed and made only for display.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum LessonKind {
    KnownGap { gap: Uncertainty },
    FalseAlarm,
    LateCoverage,
    RecoveryHeld,
    RecoveryReopened,
    ReviewRule,
    ImproveCoverage,
    CheckRecovery,
}

impl LessonKind {
    pub(super) fn field(self) -> Field {
        match self {
            Self::KnownGap { .. } => Field::Limitation,
            Self::FalseAlarm | Self::LateCoverage | Self::RecoveryHeld | Self::RecoveryReopened => {
                Field::IncidentLesson
            }
            Self::ReviewRule | Self::ImproveCoverage | Self::CheckRecovery => {
                Field::PolicyImprovement
            }
        }
    }

    pub(super) fn text(self) -> &'static str {
        match self {
            Self::KnownGap { gap } => match gap {
                Uncertainty::SourceGap => {
                    "Bei dieser Regel fehlten wiederholt Meldungen der Quelle."
                }
                Uncertainty::SensorUnbound => {
                    "Bei dieser Regel war der Sensor wiederholt nicht aktiv gebunden."
                }
                Uncertainty::CoverageIncomplete => {
                    "Bei dieser Regel war die Sensorabdeckung wiederholt unvollständig."
                }
                Uncertainty::IndirectBasis => {
                    "Bei dieser Regel beruhten Befunde wiederholt nicht auf direkter Beobachtung."
                }
                Uncertainty::TargetUnknown => {
                    "Bei dieser Regel blieb das betroffene Ziel wiederholt unbekannt."
                }
                Uncertainty::ReceiptUnresolved => {
                    "Bei dieser Regel blieb der Ausgang einer Schutzmaßnahme wiederholt ungeklärt."
                }
            },
            Self::FalseAlarm => {
                "Im selben geprüften Kontext wurde wiederholt entwarnt. Das gilt nur für genau diesen Kontext und unterdrückt keine Warnung."
            }
            Self::LateCoverage => {
                "Die Sensorabdeckung war bei diesem Vorfall zuerst unvollständig und erst später vollständig."
            }
            Self::RecoveryHeld => {
                "Die geprüfte Wiederherstellung dieses Vorfalls hatte beim letzten Abgleich Bestand."
            }
            Self::RecoveryReopened => {
                "Nach der geprüften Wiederherstellung wurde dieser Vorfall erneut geöffnet."
            }
            Self::ReviewRule => {
                "Vorschlag: Diese Regel mit dem Operator überprüfen. Harw ändert keine Richtlinie."
            }
            Self::ImproveCoverage => {
                "Vorschlag: Die Sensorabdeckung für diese Regel verbessern. Harw ändert keine Richtlinie."
            }
            Self::CheckRecovery => {
                "Vorschlag: Die Schritte der Wiederherstellung überprüfen. Harw ändert keine Richtlinie."
            }
        }
    }

    /// What the lesson is about. A limitation and a proposal belong to the
    /// rule alone, so a rejected one does not return with the next incident.
    /// `context` is the decision context, used only by a false alarm.
    pub(super) fn subject(
        self,
        incident: ContentDigest,
        context: Option<ContentDigest>,
    ) -> Option<ContentDigest> {
        match self {
            Self::FalseAlarm => context,
            Self::LateCoverage | Self::RecoveryHeld | Self::RecoveryReopened => Some(incident),
            Self::KnownGap { .. }
            | Self::ReviewRule
            | Self::ImproveCoverage
            | Self::CheckRecovery => None,
        }
    }

    /// Names no fact, revision or time, so new facts keep the same id.
    pub(super) fn id(self, rule: &str, subject: Option<ContentDigest>) -> Result<ContentDigest> {
        digest(&("harw.dod.lesson.v1", rule, self, subject))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Origin {
    OperatorDecision,
    SensorCoverage,
    Proposal,
    DefenseReceipt,
    Assessment,
    SecondOpinion,
    RecoveryPlan,
}

/// A commitment to one stored entry, without its content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LessonSource {
    pub(super) origin: Origin,
    pub(super) digest: ContentDigest,
    /// None when the entry names no time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) observed_unix: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LearningCandidate {
    pub(super) id: ContentDigest,
    pub(super) kind: LessonKind,
    pub(super) incident: ContentDigest,
    pub(super) sources: Vec<LessonSource>,
    pub(super) conflicts: Vec<LessonSource>,
    /// More sources or conflicts exist than are listed.
    pub(super) incomplete: bool,
}

impl LearningCandidate {
    /// The same entries, also when one of them was observed again later.
    pub(super) fn same_basis(&self, other: &Self) -> bool {
        let equal = |left: &[LessonSource], right: &[LessonSource]| {
            left.len() == right.len()
                && left.iter().all(|row| {
                    right
                        .iter()
                        .any(|held| held.origin == row.origin && held.digest == row.digest)
                })
        };
        equal(&self.sources, &other.sources)
            && equal(&self.conflicts, &other.conflicts)
            && self.incomplete == other.incomplete
    }

    pub(super) fn confidence(&self) -> &'static str {
        match self.support() {
            Support::Conflicting => "conflicting_evidence",
            Support::SingleIncident => "single_incident",
            Support::Repeated => "repeated_observation",
        }
    }

    pub(super) fn support(&self) -> Support {
        if !self.conflicts.is_empty() {
            return Support::Conflicting;
        }
        match self.kind {
            LessonKind::LateCoverage
            | LessonKind::RecoveryHeld
            | LessonKind::RecoveryReopened
            | LessonKind::CheckRecovery => Support::SingleIncident,
            LessonKind::KnownGap { .. }
            | LessonKind::FalseAlarm
            | LessonKind::ReviewRule
            | LessonKind::ImproveCoverage => Support::Repeated,
        }
    }
}

/// How far the listed entries carry a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Support {
    Conflicting,
    SingleIncident,
    Repeated,
}

/// A plan which was verified once.
#[derive(Clone, Copy)]
pub(super) struct Recovery {
    pub(super) reopened: bool,
    pub(super) plan: ContentDigest,
    pub(super) verified_unix: Option<i64>,
}

pub(super) struct Material<'a> {
    pub(super) record: &'a IncidentRecord,
    pub(super) rule: &'a str,
    /// Only usable decisions of one person.
    pub(super) decisions: &'a [&'a Decision],
    /// None while there is no verified plan or it is unknown.
    pub(super) recovery: Option<Recovery>,
}

/// The occurrence of `record` which this decision answered.
pub(super) fn answered<'r>(
    record: &'r IncidentRecord,
    decision: &Decision,
) -> Option<&'r FindingOccurrence> {
    let digest = decision.receipt.request.ticket.record_digest.parse().ok()?;
    record.occurrence(&decision.position, digest)
}

fn executed(outcome: DefenseOutcome) -> bool {
    match outcome {
        DefenseOutcome::RecordedExecution
        | DefenseOutcome::ObservedFrozen
        | DefenseOutcome::ObservedThawed
        | DefenseOutcome::ObservedIsolated
        | DefenseOutcome::ObservedIsolationLifted
        | DefenseOutcome::ObservedProcessesGone => true,
        DefenseOutcome::Denied
        | DefenseOutcome::RecordedFailure
        | DefenseOutcome::NoEffect
        | DefenseOutcome::Unresolved
        | DefenseOutcome::RetiredUnresolved => false,
    }
}

fn protective(action: DefenseAction) -> bool {
    match action {
        DefenseAction::Freeze | DefenseAction::IsolateNetwork | DefenseAction::KillProcessTree => {
            true
        }
        DefenseAction::Thaw | DefenseAction::LiftIsolation => false,
    }
}

/// Distinct entries in a fixed order, only the newest ones, and whether some
/// were left out. An unknown time counts as the oldest.
fn bounded(mut rows: Vec<LessonSource>) -> (Vec<LessonSource>, bool) {
    rows.sort_by_key(|row| (row.observed_unix, row.digest));
    let mut kept: Vec<LessonSource> = Vec::new();
    for row in rows.into_iter().rev() {
        if !kept.iter().any(|held| held.digest == row.digest) {
            kept.push(row);
        }
    }
    let cut = kept.len() > MAX_SUPPORT;
    kept.truncate(MAX_SUPPORT);
    kept.reverse();
    (kept, cut)
}

impl Material<'_> {
    fn covers(&self, digest: ContentDigest) -> bool {
        self.record
            .occurrences
            .iter()
            .any(|row| row.rule == self.rule && row.record_digest == digest)
    }

    fn candidate(
        &self,
        kind: LessonKind,
        context: Option<ContentDigest>,
        sources: Vec<LessonSource>,
        conflicts: Vec<LessonSource>,
    ) -> Result<LearningCandidate> {
        let (sources, fewer) = bounded(sources);
        let (conflicts, cut) = bounded(conflicts);
        Ok(LearningCandidate {
            id: kind.id(self.rule, kind.subject(self.record.id, context))?,
            kind,
            incident: self.record.id,
            sources,
            conflicts,
            incomplete: fewer || cut,
        })
    }

    /// Receipts of defense actions on findings of this rule.
    fn defenses(
        &self,
        wanted: impl Fn(&IncidentReceipt, &DefenseAuditRow) -> bool,
    ) -> Result<Vec<LessonSource>> {
        self.record
            .receipts
            .iter()
            .filter_map(|receipt| match receipt {
                IncidentReceipt::Defense { row, .. }
                    if self.covers(row.record_digest) && wanted(receipt, row) =>
                {
                    Some((receipt, row.issued_unix))
                }
                _ => None,
            })
            .map(|(receipt, issued_unix)| {
                Ok(LessonSource {
                    origin: Origin::DefenseReceipt,
                    digest: digest(receipt)?,
                    observed_unix: Some(issued_unix),
                })
            })
            .collect()
    }

    fn known_gaps(&self) -> Result<Vec<LearningCandidate>> {
        let proposals: Vec<_> = self
            .record
            .candidates
            .iter()
            .map(|entry| &entry.candidate)
            .filter(|row| {
                self.record
                    .occurrence(&row.position, row.record_digest)
                    .is_some_and(|occurrence| occurrence.rule == self.rule)
            })
            .collect();
        let mut list = Vec::new();
        for gap in GAPS {
            let (with, without): (Vec<_>, Vec<_>) = proposals
                .iter()
                .copied()
                .partition(|row| row.uncertainty.contains(&gap));
            let Some(newest) = with.iter().map(|row| row.created_unix).max() else {
                continue;
            };
            if with.len() < MIN_REPEATED {
                continue;
            }
            let source = |row: &SecurityActionCandidate| LessonSource {
                origin: Origin::Proposal,
                digest: row.id,
                observed_unix: Some(row.created_unix),
            };
            list.push(
                self.candidate(
                    LessonKind::KnownGap { gap },
                    None,
                    with.into_iter().map(source).collect(),
                    without
                        .into_iter()
                        .filter(|row| row.created_unix > newest)
                        .map(source)
                        .collect(),
                )?,
            );
        }
        Ok(list)
    }

    /// Everything in this incident which speaks against a false alarm. The
    /// opinion of a model or a second assistant counts only here.
    fn alarming(&self) -> Result<Vec<LessonSource>> {
        let mut list = self.defenses(|_, row| protective(row.action) && executed(row.outcome))?;
        list.extend(
            self.record
                .assessments
                .iter()
                .filter(|row| row.result.assessment == AssessmentLeaning::LikelyHarmful)
                .map(|row| LessonSource {
                    origin: Origin::Assessment,
                    digest: row.output_digest,
                    observed_unix: Some(row.created_unix),
                }),
        );
        list.extend(
            self.record
                .reviews
                .iter()
                .filter(|row| row.reading == ReviewReading::Harmful)
                .map(|row| LessonSource {
                    origin: Origin::SecondOpinion,
                    digest: row.contribution,
                    observed_unix: Some(row.created_unix),
                }),
        );
        Ok(list)
    }

    /// The lesson and the number of findings behind it, per decision context.
    fn false_alarms(&self) -> Result<Vec<(LearningCandidate, usize)>> {
        let mut contexts: Vec<ContentDigest> = self
            .decisions
            .iter()
            .filter(|row| {
                answered(self.record, row).is_some_and(|occurrence| occurrence.rule == self.rule)
            })
            .map(|row| row.context)
            .collect();
        contexts.sort_unstable();
        contexts.dedup();
        let alarming = self.alarming()?;
        let mut list = Vec::new();
        for context in contexts {
            let mut calm: Vec<(&str, LessonSource)> = Vec::new();
            let mut conflicts = alarming.clone();
            let mut same: Vec<&Decision> = self
                .decisions
                .iter()
                .copied()
                .filter(|row| row.context == context)
                .collect();
            // The newest decision stands for its finding.
            same.sort_by_key(|row| {
                let receipt = &row.receipt;
                Reverse((receipt.accepted_unix, receipt.request.request_id.clone()))
            });
            for row in same {
                let source = LessonSource {
                    origin: Origin::OperatorDecision,
                    digest: preferences::source(row)?,
                    observed_unix: Some(row.receipt.accepted_unix),
                };
                let request = &row.receipt.request;
                let finding = request.ticket.finding_id.as_str();
                match request.answer {
                    TriageAnswer::TreatNormally => conflicts.push(source),
                    TriageAnswer::AllowCurrent | TriageAnswer::TreatAsLow => {
                        if !calm.iter().any(|(held, _)| *held == finding) {
                            calm.push((finding, source));
                        }
                    }
                }
            }
            if calm.len() < MIN_REPEATED {
                continue;
            }
            let findings = calm.len();
            let sources = calm.into_iter().map(|(_, source)| source).collect();
            let kind = LessonKind::FalseAlarm;
            list.push((
                self.candidate(kind, Some(context), sources, conflicts)?,
                findings,
            ));
        }
        Ok(list)
    }

    fn late_coverage(&self) -> Result<Option<LearningCandidate>> {
        // An unknown time orders nothing.
        let timed = |incomplete: bool| {
            self.record.evidence.iter().filter_map(move |row| {
                (row.source == EvidenceSource::SensorCoverage && row.incomplete == incomplete)
                    .then_some(row)
                    .and_then(|row| Some((row.observed_unix?, row.digest)))
            })
        };
        let Some(complete) = timed(false).max() else {
            return Ok(None);
        };
        let Some(before) = timed(true).filter(|row| row.0 < complete.0).max() else {
            return Ok(None);
        };
        let sources = [before, complete]
            .into_iter()
            .map(|(observed_unix, digest)| LessonSource {
                origin: Origin::SensorCoverage,
                digest,
                observed_unix: Some(observed_unix),
            })
            .collect();
        self.candidate(LessonKind::LateCoverage, None, sources, Vec::new())
            .map(Some)
    }

    fn recovery(&self) -> Result<Option<LearningCandidate>> {
        let Some(recovery) = self.recovery else {
            return Ok(None);
        };
        let (kind, conflicts) = if recovery.reopened {
            (LessonKind::RecoveryReopened, Vec::new())
        } else {
            (
                LessonKind::RecoveryHeld,
                self.defenses(|receipt, _| receipt.unresolved())?,
            )
        };
        let source = LessonSource {
            origin: Origin::RecoveryPlan,
            digest: recovery.plan,
            observed_unix: recovery.verified_unix,
        };
        self.candidate(kind, None, vec![source], conflicts)
            .map(Some)
    }

    /// The proposal which follows from another lesson, with the same basis.
    fn derived(&self, kind: LessonKind, from: &LearningCandidate) -> Result<LearningCandidate> {
        Ok(LearningCandidate {
            id: kind.id(self.rule, kind.subject(self.record.id, None))?,
            kind,
            ..from.clone()
        })
    }
}

/// Every lesson that the stored entries of one incident support, with distinct
/// ids and in a fixed order.
pub(super) fn reflect(material: &Material<'_>) -> Result<Vec<LearningCandidate>> {
    let gaps = material.known_gaps()?;
    let alarms = material.false_alarms()?;
    let recovery = material.recovery()?;
    let mut proposals = Vec::new();
    if let Some((alarm, _)) = alarms
        .iter()
        .find(|(alarm, findings)| *findings >= MIN_POLICY && alarm.conflicts.is_empty())
    {
        proposals.push(material.derived(LessonKind::ReviewRule, alarm)?);
    }
    if let Some(gap) = gaps.iter().find(|row| {
        matches!(
            row.kind,
            LessonKind::KnownGap {
                gap: Uncertainty::SourceGap
                    | Uncertainty::SensorUnbound
                    | Uncertainty::CoverageIncomplete
            }
        )
    }) {
        proposals.push(material.derived(LessonKind::ImproveCoverage, gap)?);
    }
    if let Some(reopened) = recovery
        .as_ref()
        .filter(|row| row.kind == LessonKind::RecoveryReopened)
    {
        proposals.push(material.derived(LessonKind::CheckRecovery, reopened)?);
    }
    let mut list = gaps;
    list.extend(alarms.into_iter().map(|(alarm, _)| alarm));
    list.extend(material.late_coverage()?);
    list.extend(recovery);
    list.extend(proposals);
    Ok(list)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum OutcomeKind {
    /// Executed, and an independent readback confirms it.
    DefenseConfirmed,
    /// Executed according to its receipt only.
    DefenseReported,
    DefenseFailed,
    DefenseUncertain,
    TriageConcluded,
    TriageFailed,
}

/// What the receipts of the incident show after a decision. It judges neither
/// the decision nor the finding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DecisionOutcome {
    pub(super) kind: OutcomeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) action: Option<DefenseAction>,
    pub(super) incident: ContentDigest,
    pub(super) receipt: ContentDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) at_unix: Option<i64>,
}

impl DecisionOutcome {
    /// Only a defense receipt names an action and a time.
    pub(super) fn valid(&self) -> bool {
        match self.kind {
            OutcomeKind::DefenseConfirmed
            | OutcomeKind::DefenseReported
            | OutcomeKind::DefenseFailed
            | OutcomeKind::DefenseUncertain => {
                self.action.is_some() && self.at_unix.is_some_and(|at| at > 0)
            }
            OutcomeKind::TriageConcluded | OutcomeKind::TriageFailed => {
                self.action.is_none() && self.at_unix.is_none()
            }
        }
    }
}

/// The outcome of one decision as far as the incident proves it. None is
/// unknown, never a success.
pub(super) fn outcome(
    record: &IncidentRecord,
    decision: &Decision,
) -> Result<Option<DecisionOutcome>> {
    let Some(occurrence) = answered(record, decision) else {
        return Ok(None);
    };
    let since = decision.receipt.accepted_unix;
    let defense = record
        .receipts
        .iter()
        .filter_map(|receipt| match receipt {
            IncidentReceipt::Defense { row, readback }
                if row.record_digest == occurrence.record_digest && row.issued_unix >= since =>
            {
                Some((receipt, row, readback.is_some()))
            }
            _ => None,
        })
        .max_by_key(|(_, row, _)| row.issued_unix);
    if let Some((receipt, row, confirmed)) = defense {
        let kind = match row.outcome {
            DefenseOutcome::Unresolved | DefenseOutcome::RetiredUnresolved => {
                OutcomeKind::DefenseUncertain
            }
            outcome if !executed(outcome) => OutcomeKind::DefenseFailed,
            _ if confirmed => OutcomeKind::DefenseConfirmed,
            _ => OutcomeKind::DefenseReported,
        };
        return Ok(Some(DecisionOutcome {
            kind,
            action: Some(row.action),
            incident: record.id,
            receipt: digest(receipt)?,
            at_unix: Some(row.issued_unix),
        }));
    }
    if decision.receipt.disposition != AnswerDisposition::TriageQueued {
        return Ok(None);
    }
    let end = record.receipts.iter().find_map(|receipt| match receipt {
        IncidentReceipt::Terminal {
            position,
            record_digest,
            disposition,
            ..
        } if occurrence.is(position, *record_digest) => Some((receipt, disposition)),
        _ => None,
    });
    let Some((receipt, disposition)) = end else {
        return Ok(None);
    };
    let kind = match disposition {
        TerminalDisposition::Verdict { .. }
        | TerminalDisposition::Grouped {
            reference: Some(_), ..
        } => OutcomeKind::TriageConcluded,
        TerminalDisposition::Failed
        | TerminalDisposition::Dropped
        | TerminalDisposition::Withdrawn
        | TerminalDisposition::Grouped {
            reference: None, ..
        } => OutcomeKind::TriageFailed,
        TerminalDisposition::Notice => return Ok(None),
    };
    Ok(Some(DecisionOutcome {
        kind,
        action: None,
        incident: record.id,
        receipt: digest(receipt)?,
        at_unix: None,
    }))
}

#[cfg(test)]
pub(super) mod tests {
    use harw_protocol::dod::{
        AnswerReceipt, AnswerRequest, FeedCursor, QuestionTicket,
        incident::{
            CandidateDraft, CandidateEntry, CandidateOperation, DiagnosticCheck, EvidenceRef,
        },
    };
    use serde_json::{Value, json};

    use super::super::containment;
    use super::*;
    use crate::cli::DodDecisionUse;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// The dispatcher of the assignment fixtures.
    const DISPATCHER: &str = "00000000-0000-4000-8000-000000000003";
    const ALLOW: TriageAnswer = TriageAnswer::AllowCurrent;
    const LOW: TriageAnswer = TriageAnswer::TreatAsLow;
    const NORMAL: TriageAnswer = TriageAnswer::TreatNormally;

    /// Index 7 answers the finding of [`record`], every other one an older
    /// finding in the same context.
    pub(in crate::personal_uia_defense) fn decision(index: u8, answer: TriageAnswer) -> Decision {
        let own = index == 7;
        let digest = if own {
            ContentDigest::of(b"record")
        } else {
            ContentDigest::of(&[index])
        };
        Decision {
            context: ContentDigest::of(b"context"),
            position: FeedCursor {
                instance: "0b4dac99-8300-42da-bb65-c44740a638d4".into(),
                sequence: index.into(),
            },
            receipt: AnswerReceipt {
                request: AnswerRequest {
                    request_id: format!("01234567-89ab-4cde-afe1-{index:012}"),
                    ticket: QuestionTicket {
                        owner_epoch: DISPATCHER.into(),
                        finding_id: format!("01234567-89ab-4cde-aed1-{index:012}"),
                        record_digest: digest.to_string(),
                        revision: 1,
                    },
                    answer,
                },
                accepted_unix: 60 + i64::from(index),
                disposition: if answer == NORMAL {
                    AnswerDisposition::TriageQueued
                } else {
                    AnswerDisposition::SkippedCurrentTriage
                },
            },
            expires_unix: 1_000,
            usage: DodDecisionUse::Normal,
            actor: Some(ContentDigest::of(b"operator")),
            rationale: None,
            outcome: None,
        }
    }

    /// One incident of the rule `exec` with these proposals of its finding.
    pub(in crate::personal_uia_defense) fn record(
        proposals: &[(i64, &[Uncertainty])],
    ) -> TestResult<IncidentRecord> {
        let mut record = containment::tests::record()?;
        let occurrence = record.occurrences.first().cloned().ok_or("occurrence")?;
        for (created_unix, uncertainty) in proposals {
            let draft = CandidateDraft {
                assistant: "assistant-a".into(),
                record_digest: occurrence.record_digest,
                position: occurrence.position.clone(),
                operation: CandidateOperation::Diagnostic {
                    check: DiagnosticCheck::VerifyEvidence,
                },
                evidence: Vec::new(),
                counterevidence: Vec::new(),
                uncertainty: uncertainty.to_vec(),
                created_unix: *created_unix,
                deadline_unix: created_unix + 10,
            };
            let candidate = SecurityActionCandidate::propose(&record, draft).ok_or("candidate")?;
            record.candidates.push(CandidateEntry {
                candidate,
                appended_revision: 1,
                handed_over_unix: None,
            });
        }
        Ok(record)
    }

    fn lessons(
        record: &IncidentRecord,
        rule: &str,
        decisions: &[Decision],
    ) -> TestResult<Vec<LearningCandidate>> {
        let decisions: Vec<_> = decisions.iter().collect();
        Ok(reflect(&Material {
            record,
            rule,
            decisions: &decisions,
            recovery: None,
        })?)
    }

    fn find(list: &[LearningCandidate], kind: LessonKind) -> Option<&LearningCandidate> {
        list.iter().find(|row| row.kind == kind)
    }

    fn defense(issued_unix: i64, action: &str, outcome: &str, readback: bool) -> Value {
        let mut receipt = json!({"kind":"defense", "row":{
            "record_digest":ContentDigest::of(b"record"), "issued_unix":issued_unix,
            "action":action, "outcome":outcome,
        }});
        if readback {
            receipt["readback"] = json!({
                "target":ContentDigest::of(b"target"), "observed_unix":issued_unix + 1,
            });
        }
        receipt
    }

    #[test]
    fn a_repeated_gap_is_one_stable_limitation() -> TestResult {
        let gap = Uncertainty::SensorUnbound;
        let kind = LessonKind::KnownGap { gap };
        let single = record(&[(60, &[gap])])?;
        assert!(lessons(&single, "exec", &[])?.is_empty());

        let mut twice = record(&[(60, &[gap]), (70, &[gap]), (65, &[])])?;
        let first = lessons(&twice, "exec", &[])?;
        assert_eq!(first, lessons(&twice, "exec", &[])?);
        let limit = find(&first, kind).ok_or("limitation")?;
        assert_eq!(limit.sources.len(), 2);
        assert!(limit.conflicts.is_empty() && !limit.incomplete);
        assert_eq!(limit.confidence(), "repeated_observation");
        let improve = find(&first, LessonKind::ImproveCoverage).ok_or("proposal")?;
        assert!(improve.same_basis(limit) && improve.id != limit.id);
        // Another rule has no finding in this incident.
        assert!(lessons(&twice, "egress-flow", &[])?.is_empty());

        // The next incident brings the same limitation, not a second one.
        twice.id = ContentDigest::of(b"another incident");
        let next = lessons(&twice, "exec", &[])?;
        assert_eq!(find(&next, kind).ok_or("next")?.id, limit.id);

        // A newer proposal without the gap speaks against it.
        let closed = record(&[(60, &[gap]), (70, &[gap]), (80, &[])])?;
        let closed = lessons(&closed, "exec", &[])?;
        let limit = find(&closed, kind).ok_or("closed")?;
        assert_eq!(limit.conflicts.len(), 1);
        assert_eq!(limit.confidence(), "conflicting_evidence");
        Ok(())
    }

    #[test]
    fn a_long_history_keeps_its_newest_sources() -> TestResult {
        let gap = Uncertainty::SourceGap;
        let gaps: &[Uncertainty] = &[gap];
        let rows: Vec<_> = (0..8).map(|index| (60 + index, gaps)).collect();
        let list = lessons(&record(&rows)?, "exec", &[])?;
        let limit = find(&list, LessonKind::KnownGap { gap }).ok_or("limitation")?;
        assert!(limit.incomplete);
        let times: Vec<_> = limit.sources.iter().map(|row| row.observed_unix).collect();
        assert_eq!(times, (62..68).map(Some).collect::<Vec<_>>());
        Ok(())
    }

    #[test]
    fn a_false_alarm_needs_two_findings_in_the_same_context() -> TestResult {
        let record = record(&[])?;
        let alarm = |decisions: &[Decision]| -> TestResult<Option<LearningCandidate>> {
            let list = lessons(&record, "exec", decisions)?;
            Ok(find(&list, LessonKind::FalseAlarm).cloned())
        };
        assert!(alarm(&[decision(7, ALLOW)])?.is_none());
        let found = alarm(&[decision(7, ALLOW), decision(2, LOW)])?.ok_or("alarm")?;
        assert_eq!(found.sources.len(), 2);
        assert_eq!(found.confidence(), "repeated_observation");

        let mut same = decision(2, ALLOW);
        same.receipt.request.ticket.finding_id =
            decision(7, ALLOW).receipt.request.ticket.finding_id;
        assert!(alarm(&[decision(7, ALLOW), same])?.is_none());
        let mut elsewhere = decision(2, ALLOW);
        elsewhere.context = ContentDigest::of(b"another context");
        assert!(alarm(&[decision(7, ALLOW), elsewhere])?.is_none());
        // No decision answers a finding of this incident.
        assert!(alarm(&[decision(1, ALLOW), decision(2, ALLOW)])?.is_none());
        let both = [decision(7, ALLOW), decision(2, ALLOW)];
        assert!(lessons(&record, "egress-flow", &both)?.is_empty());
        Ok(())
    }

    #[test]
    fn opposing_entries_only_conflict_and_stop_the_proposal() -> TestResult {
        let calm = [decision(7, ALLOW), decision(1, LOW), decision(2, ALLOW)];
        let quiet = record(&[])?;
        let list = lessons(&quiet, "exec", &calm)?;
        assert!(find(&list, LessonKind::ReviewRule).is_some());

        let conflict =
            |record: &IncidentRecord, decisions: &[Decision], origin: Origin| -> TestResult {
                let list = lessons(record, "exec", decisions)?;
                let alarm = find(&list, LessonKind::FalseAlarm).ok_or("alarm")?;
                assert_eq!(alarm.conflicts.len(), 1, "{origin:?}");
                assert_eq!(alarm.conflicts[0].origin, origin);
                assert!(
                    alarm
                        .sources
                        .iter()
                        .all(|row| row.origin == Origin::OperatorDecision)
                );
                assert_eq!(alarm.sources.len(), 3);
                assert!(find(&list, LessonKind::ReviewRule).is_none());
                Ok(())
            };
        let mut mixed = calm.to_vec();
        mixed.push(decision(3, NORMAL));
        conflict(&quiet, &mixed, Origin::OperatorDecision)?;

        let mut frozen = quiet.clone();
        for receipt in [
            defense(80, "freeze", "recorded_execution", false),
            // Neither a refused nor a lifting action speaks for harm.
            defense(81, "kill_process_tree", "denied", false),
            defense(82, "thaw", "observed_thawed", false),
        ] {
            frozen.receipts.push(serde_json::from_value(receipt)?);
        }
        conflict(&frozen, &calm, Origin::DefenseReceipt)?;

        let key = |name: &str| ContentDigest::of(name.as_bytes());
        let mut assessed = quiet.clone();
        assessed.assessments.push(serde_json::from_value(json!({
            "assistant":"assistant-a", "position":assessed.occurrences[0].position,
            "record_digest":key("record"), "bound":assessed.facts,
            "processor":{"route":"r", "model":"m", "destination":"d", "revision":1},
            "input_digest":key("input"), "output_digest":key("output"),
            "usage":{"reserved_tokens":10},
            "result":{
                "assessment":"likely_harmful",
                "hypotheses":[{"kind":"harmful_activity", "supporting":[], "contradicting":[]}],
                "counterevidence":[], "uncertainty":[], "next_questions":[],
            },
            "created_unix":90,
        }))?);
        conflict(&assessed, &calm, Origin::Assessment)?;

        let mut reviewed = quiet.clone();
        reviewed.reviews.push(serde_json::from_value(json!({
            "author":"assistant-b", "revision":1, "bound":reviewed.facts,
            "fields":["findings"], "evidence_digest":key("evidence"),
            "contribution":key("work"), "reading":"harmful", "outcome":"unresolved",
            "findings":["free text of a reviewer"], "created_unix":90,
        }))?);
        conflict(&reviewed, &calm, Origin::SecondOpinion)?;
        let shown = serde_json::to_string(&lessons(&reviewed, "exec", &calm)?)?;
        assert!(!shown.contains("free text"));
        Ok(())
    }

    #[test]
    fn coverage_and_recovery_speak_only_for_their_incident() -> TestResult {
        let mut record = record(&[])?;
        let coverage = |name: &str, observed_unix, incomplete| EvidenceRef {
            source: EvidenceSource::SensorCoverage,
            digest: ContentDigest::of(name.as_bytes()),
            observed_unix,
            incomplete,
        };
        for (complete, found) in [(Some(70), true), (Some(50), false), (None, false)] {
            record.evidence = vec![
                coverage("open", Some(60), true),
                coverage("whole", complete, false),
            ];
            let list = lessons(&record, "exec", &[])?;
            assert_eq!(find(&list, LessonKind::LateCoverage).is_some(), found);
        }
        record.evidence.clear();
        let unclear = defense(80, "freeze", "unresolved", false);
        record.receipts.push(serde_json::from_value(unclear)?);
        let with = |reopened: bool| {
            reflect(&Material {
                record: &record,
                rule: "exec",
                decisions: &[],
                recovery: Some(Recovery {
                    reopened,
                    plan: ContentDigest::of(b"plan"),
                    verified_unix: Some(90),
                }),
            })
        };
        let held = with(false)?;
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].kind, LessonKind::RecoveryHeld);
        assert_eq!(held[0].confidence(), "conflicting_evidence");
        let again = with(true)?;
        assert_eq!(again.len(), 2);
        assert_eq!(again[0].kind, LessonKind::RecoveryReopened);
        assert_eq!(again[1].kind, LessonKind::CheckRecovery);
        assert_eq!(again[1].confidence(), "single_incident");
        Ok(())
    }

    #[test]
    fn an_outcome_comes_only_from_later_receipts_of_the_same_finding() -> TestResult {
        use OutcomeKind::{
            DefenseConfirmed, DefenseFailed, DefenseReported, DefenseUncertain, TriageConcluded,
            TriageFailed,
        };
        let base = record(&[])?;
        // Accepted at 67.
        let answered = decision(7, NORMAL);
        let read = |receipts: Vec<Value>, decision: &Decision| -> TestResult<_> {
            let mut record = base.clone();
            for receipt in receipts {
                record.receipts.push(serde_json::from_value(receipt)?);
            }
            let found = outcome(&record, decision)?;
            assert!(found.as_ref().is_none_or(DecisionOutcome::valid));
            Ok(found.map(|found| found.kind))
        };
        assert_eq!(read(Vec::new(), &answered)?, None);
        for (at, state, readback, expected) in [
            (70, "recorded_execution", true, Some(DefenseConfirmed)),
            (70, "recorded_execution", false, Some(DefenseReported)),
            (70, "observed_frozen", false, Some(DefenseReported)),
            (70, "recorded_failure", false, Some(DefenseFailed)),
            (70, "denied", false, Some(DefenseFailed)),
            (70, "no_effect", false, Some(DefenseFailed)),
            (70, "unresolved", false, Some(DefenseUncertain)),
            (66, "recorded_execution", true, None),
        ] {
            let receipt = defense(at, "freeze", state, readback);
            assert_eq!(read(vec![receipt], &answered)?, expected, "{at} {state}");
        }
        let newest = vec![
            defense(80, "thaw", "unresolved", false),
            defense(70, "freeze", "recorded_execution", true),
        ];
        assert_eq!(read(newest, &answered)?, Some(DefenseUncertain));

        let end = |disposition: Value| {
            json!({
                "kind":"terminal", "position":answered.position, "finding_id":"finding",
                "record_digest":ContentDigest::of(b"record"), "disposition":disposition,
            })
        };
        let verdict = json!({"state":"verdict", "reference":{
            "sequence":1, "verdict_digest":"ab".repeat(32),
        }});
        assert_eq!(
            read(vec![end(verdict.clone())], &answered)?,
            Some(TriageConcluded)
        );
        for (state, expected) in [
            ("failed", Some(TriageFailed)),
            ("dropped", Some(TriageFailed)),
            ("withdrawn", Some(TriageFailed)),
            ("notice", None),
        ] {
            let receipt = end(json!({"state":state}));
            assert_eq!(read(vec![receipt], &answered)?, expected, "{state}");
        }
        // This answer queued no triage, and the other one is no part of it.
        let skipped = decision(7, ALLOW);
        assert_eq!(read(vec![end(verdict.clone())], &skipped)?, None);
        assert_eq!(read(vec![end(verdict)], &decision(2, NORMAL))?, None);
        Ok(())
    }

    #[test]
    fn a_note_is_short_and_plain() {
        for good in ["Geplantes Update.", &"a".repeat(MAX_NOTE)] {
            assert!(note(good), "{good}");
        }
        for bad in ["", " ", " a", "a ", "a\nb", &"a".repeat(MAX_NOTE + 1)] {
            assert!(!note(bad), "{bad:?}");
        }
        // Counted in bytes.
        assert!(!note(&"ä".repeat(MAX_NOTE / 2 + 1)));
    }

    #[test]
    fn a_proposal_names_its_limits() {
        for kind in [
            LessonKind::ReviewRule,
            LessonKind::ImproveCoverage,
            LessonKind::CheckRecovery,
        ] {
            assert_eq!(kind.field(), Field::PolicyImprovement);
            assert!(kind.text().starts_with("Vorschlag:"));
            assert!(kind.text().contains("ändert keine Richtlinie"));
        }
        assert!(
            LessonKind::FalseAlarm
                .text()
                .contains("unterdrückt keine Warnung")
        );
    }
}
