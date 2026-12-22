//! One lasting record per security incident of one owner. It stays in the
//! owner's private store and is never a wire answer, an approval or a defense
//! capability. A phase is derived from receipts on every read, never stored.

use harw_types::{
    ContentDigest, ImpactSeverity, NodeId,
    dod_audit::{DefenseAction, DefenseAuditRow, DefenseOutcome},
};
use serde::{Deserialize, Serialize};

use super::{
    AnswerDisposition, AnswerReceipt, AssignedOperation, FeedCursor, FindingBasis, LiveContainment,
    QuestionTicket, TerminalDisposition, digest_hex, label, uuid_v4,
};
use crate::uia::AssistantDefenseProcessor;

pub const MAX_INCIDENT_OCCURRENCES: usize = 32;
/// For the evidence and the counterevidence list separately.
pub const MAX_INCIDENT_EVIDENCE: usize = 64;
pub const MAX_INCIDENT_RECEIPTS: usize = 48;
pub const MAX_INCIDENT_CANDIDATES: usize = 16;
pub const MAX_INCIDENT_HYPOTHESES: usize = 8;
pub const MAX_INCIDENT_ASSESSMENTS: usize = 8;
pub const MAX_INCIDENT_REVIEWS: usize = 4;
/// For all texts of one stored review together.
pub const MAX_REVIEW_TEXT_BYTES: usize = 8 * 1024;
/// For each evidence list of one candidate.
pub const MAX_CANDIDATE_EVIDENCE: usize = 8;
pub const MAX_ABSORBED: usize = 16;
pub const MAX_CANDIDATE_SECS: i64 = 86_400;
/// Two attempts of the dispatcher fit well into this time.
pub const TRIAGE_UNCERTAIN_SECS: i64 = 600;

/// Changes of facts only. A proposal never moves one of these counters,
/// otherwise it would make itself stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactRevisions {
    pub finding: u64,
    pub record: u64,
    pub target: u64,
}

impl FactRevisions {
    pub const FIRST: Self = Self {
        finding: 1,
        record: 1,
        target: 1,
    };
}

/// The dispatcher number is a local sequence inside one owner epoch. An
/// unknown grouping is not an ungrouped finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state", deny_unknown_fields)]
pub enum IncidentGrouping {
    Unknown,
    Ungrouped,
    Group { epoch: String, number: u64 },
}

/// One exact exported occurrence. Absent fields are unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingOccurrence {
    pub finding_id: String,
    pub position: FeedCursor,
    pub record_digest: ContentDigest,
    pub rule: String,
    pub severity: ImpactSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<FindingBasis>,
    pub observed_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<ContentDigest>,
}

impl FindingOccurrence {
    #[must_use]
    pub fn is(&self, position: &FeedCursor, record: ContentDigest) -> bool {
        self.position == *position && self.record_digest == record
    }

    fn valid(&self) -> bool {
        uuid_v4(&self.finding_id)
            && self.position.valid()
            && label(&self.rule)
            && self.observed_unix > 0
            && self.boot.as_deref().is_none_or(uuid_v4)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceSource {
    FindingRecord,
    SensorCoverage,
    LiveContainment,
    DefenseReceipt,
    TriageVerdict,
    OperatorAnswer,
    /// A sealed snapshot in the owner's evidence store.
    PreservedSnapshot,
    /// The checked result of one isolated analysis of a snapshot.
    IsolatedAnalysis,
}

/// A commitment to one observation, without its content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceRef {
    pub source: EvidenceSource,
    pub digest: ContentDigest,
    /// None when the source names no time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_unix: Option<i64>,
    pub incomplete: bool,
}

impl EvidenceRef {
    /// The same content, also when it was observed again later.
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        self.source == other.source && self.digest == other.digest
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HypothesisKind {
    HarmfulActivity,
    LegitimateActivity,
    IncompleteObservation,
}

/// Always unconfirmed. The digests name evidence which the record holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncidentHypothesis {
    pub kind: HypothesisKind,
    pub supporting: Vec<ContentDigest>,
    pub contradicting: Vec<ContentDigest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncidentImpact {
    pub severity: ImpactSeverity,
    pub targets: Vec<ContentDigest>,
    /// Some occurrence names no target or is no longer retained.
    pub unknown_targets: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainmentDimension {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DimensionState {
    Applied,
    NotApplied,
    Unknown,
}

impl From<Option<bool>> for DimensionState {
    fn from(observed: Option<bool>) -> Self {
        match observed {
            Some(true) => Self::Applied,
            Some(false) => Self::NotApplied,
            None => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryPlanRef {
    pub revision: u64,
    pub digest: ContentDigest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "check", deny_unknown_fields)]
pub enum DiagnosticCheck {
    VerifyEvidence,
    ReconcileReceipt {
        action: DefenseAction,
        issued_unix: i64,
    },
}

/// The closed set of things a candidate can ask for. None of them runs here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", deny_unknown_fields)]
pub enum CandidateOperation {
    Diagnostic { check: DiagnosticCheck },
    Classification,
    HumanQuestion { ticket: QuestionTicket },
    EnforcementProposal { action: DefenseAction },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Uncertainty {
    SourceGap,
    SensorUnbound,
    CoverageIncomplete,
    IndirectBasis,
    TargetUnknown,
    ReceiptUnresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Consequence {
    NoTargetChange,
    TriageRoutingOnly,
    PausesProcesses,
    ResumesProcesses,
    BlocksNetwork,
    RestoresNetwork,
    EndsProcesses,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reversibility {
    NotApplicable,
    Reversible,
    Irreversible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequiredApproval {
    OwnerReview,
    OperatorAnswer,
    SignedOperatorAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationCriterion {
    OriginalReceipt,
    SavedAnswerReceipt,
    KernelFrozenState,
    BothNetworkDirections,
    ProcessesGone,
    SensorAndBootBinding,
    ApprovedBaseline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateTerms {
    pub consequence: Consequence,
    pub reversibility: Reversibility,
    pub approval: RequiredApproval,
    pub verification: Vec<VerificationCriterion>,
}

impl CandidateOperation {
    /// What this operation means for the owner. A candidate cannot claim less.
    #[must_use]
    pub fn terms(&self) -> CandidateTerms {
        use VerificationCriterion as Check;
        let (consequence, reversibility, approval, verification) = match self {
            Self::Diagnostic { check } => (
                Consequence::NoTargetChange,
                Reversibility::NotApplicable,
                RequiredApproval::OwnerReview,
                match check {
                    DiagnosticCheck::VerifyEvidence => vec![Check::SensorAndBootBinding],
                    DiagnosticCheck::ReconcileReceipt { .. } => vec![Check::OriginalReceipt],
                },
            ),
            Self::Classification => (
                Consequence::NoTargetChange,
                Reversibility::NotApplicable,
                RequiredApproval::OwnerReview,
                vec![Check::ApprovedBaseline],
            ),
            Self::HumanQuestion { .. } => (
                Consequence::TriageRoutingOnly,
                Reversibility::NotApplicable,
                RequiredApproval::OperatorAnswer,
                vec![Check::SavedAnswerReceipt],
            ),
            Self::EnforcementProposal { action } => {
                let (consequence, reversibility, check) = match action {
                    DefenseAction::Freeze => (
                        Consequence::PausesProcesses,
                        Reversibility::Reversible,
                        Check::KernelFrozenState,
                    ),
                    DefenseAction::Thaw => (
                        Consequence::ResumesProcesses,
                        Reversibility::Reversible,
                        Check::KernelFrozenState,
                    ),
                    DefenseAction::IsolateNetwork => (
                        Consequence::BlocksNetwork,
                        Reversibility::Reversible,
                        Check::BothNetworkDirections,
                    ),
                    DefenseAction::LiftIsolation => (
                        Consequence::RestoresNetwork,
                        Reversibility::Reversible,
                        Check::BothNetworkDirections,
                    ),
                    DefenseAction::KillProcessTree => (
                        Consequence::EndsProcesses,
                        Reversibility::Irreversible,
                        Check::ProcessesGone,
                    ),
                };
                (
                    consequence,
                    reversibility,
                    RequiredApproval::SignedOperatorAction,
                    vec![Check::OriginalReceipt, check],
                )
            }
        };
        CandidateTerms {
            consequence,
            reversibility,
            approval,
            verification,
        }
    }
}

/// The part of a candidate which its author chooses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateDraft {
    pub assistant: String,
    pub record_digest: ContentDigest,
    pub position: FeedCursor,
    pub operation: CandidateOperation,
    pub evidence: Vec<EvidenceRef>,
    pub counterevidence: Vec<EvidenceRef>,
    pub uncertainty: Vec<Uncertainty>,
    pub created_unix: i64,
    pub deadline_unix: i64,
}

/// A typed proposal. It carries no approval, admission or result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityActionCandidate {
    /// Commits to every other field.
    pub id: ContentDigest,
    pub incident: ContentDigest,
    pub assistant: String,
    pub finding_id: String,
    pub position: FeedCursor,
    pub record_digest: ContentDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<String>,
    pub service_epoch: String,
    pub bound: FactRevisions,
    pub operation: CandidateOperation,
    pub terms: CandidateTerms,
    pub evidence: Vec<EvidenceRef>,
    pub counterevidence: Vec<EvidenceRef>,
    pub uncertainty: Vec<Uncertainty>,
    pub created_unix: i64,
    pub deadline_unix: i64,
}

impl SecurityActionCandidate {
    /// Binds a draft to the current facts of `record`. None when the record
    /// does not hold the occurrence or the result would be invalid.
    #[must_use]
    pub fn propose(record: &IncidentRecord, draft: CandidateDraft) -> Option<Self> {
        let occurrence = record.occurrence(&draft.position, draft.record_digest)?;
        let mut candidate = Self {
            id: record.id,
            incident: record.id,
            assistant: draft.assistant,
            finding_id: occurrence.finding_id.clone(),
            position: draft.position,
            record_digest: draft.record_digest,
            target: occurrence.target,
            boot: occurrence.boot.clone(),
            service_epoch: record.epoch.clone(),
            bound: record.facts,
            terms: draft.operation.terms(),
            operation: draft.operation,
            evidence: draft.evidence,
            counterevidence: draft.counterevidence,
            uncertainty: draft.uncertainty,
            created_unix: draft.created_unix,
            deadline_unix: draft.deadline_unix,
        };
        candidate.id = candidate.computed_id()?;
        candidate.valid().then_some(candidate)
    }

    fn computed_id(&self) -> Option<ContentDigest> {
        serde_json::to_vec(&(
            "harw.dod.candidate.v1",
            (
                self.incident,
                &self.assistant,
                &self.finding_id,
                &self.position,
                self.record_digest,
                self.target,
                &self.boot,
                &self.service_epoch,
            ),
            (
                self.bound,
                &self.operation,
                &self.terms,
                &self.evidence,
                &self.counterevidence,
                &self.uncertainty,
                self.created_unix,
                self.deadline_unix,
            ),
        ))
        .ok()
        .map(|bytes| ContentDigest::of(&bytes))
    }

    #[must_use]
    pub fn valid(&self) -> bool {
        let operation_valid = match &self.operation {
            CandidateOperation::Diagnostic { .. } | CandidateOperation::Classification => true,
            CandidateOperation::HumanQuestion { ticket } => {
                ticket.valid()
                    && ticket.finding_id == self.finding_id
                    && ticket.record_digest == self.record_digest.to_string()
                    && ticket.owner_epoch == self.service_epoch
            }
            CandidateOperation::EnforcementProposal { .. } => self.target.is_some(),
        };
        operation_valid
            && self.terms == self.operation.terms()
            && self.created_unix > 0
            && self
                .deadline_unix
                .checked_sub(self.created_unix)
                .is_some_and(|secs| (1..=MAX_CANDIDATE_SECS).contains(&secs))
            && self.evidence.len() <= MAX_CANDIDATE_EVIDENCE
            && self.counterevidence.len() <= MAX_CANDIDATE_EVIDENCE
            && self
                .uncertainty
                .iter()
                .enumerate()
                .all(|(index, reason)| !self.uncertainty[..index].contains(reason))
            && label(&self.assistant)
            && uuid_v4(&self.finding_id)
            && self.position.valid()
            && self.boot.as_deref().is_none_or(uuid_v4)
            && uuid_v4(&self.service_epoch)
            && self.computed_id() == Some(self.id)
    }

    /// The same proposal on the same facts, regardless of its times.
    #[must_use]
    pub fn equivalent(&self, other: &Self) -> bool {
        self.incident == other.incident
            && self.assistant == other.assistant
            && self.finding_id == other.finding_id
            && self.position == other.position
            && self.record_digest == other.record_digest
            && self.target == other.target
            && self.service_epoch == other.service_epoch
            && self.bound == other.bound
            && self.operation == other.operation
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateEntry {
    pub candidate: SecurityActionCandidate,
    /// The record revision which added this entry.
    pub appended_revision: u64,
    /// When the proposal reached the owner. This is not an approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_over_unix: Option<i64>,
}

fn distinct<T: PartialEq>(rows: &[T]) -> bool {
    rows.iter()
        .enumerate()
        .all(|(index, row)| !rows[..index].contains(row))
}

/// What the chosen model considers likely. It is never a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssessmentLeaning {
    LikelyHarmful,
    LikelyLegitimate,
    Inconclusive,
}

/// A fixed question for the owner. A model cannot bring its own text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssessmentQuestion {
    ActivityExpected,
    RecentChangeApproved,
    TargetOwnerKnown,
    SensorCoverageRestored,
    ReceiptReconciled,
    SimilarFindingsElsewhere,
}

/// Names only kinds of evidence, because the model never sees a digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssessedHypothesis {
    pub kind: HypothesisKind,
    pub supporting: Vec<EvidenceSource>,
    pub contradicting: Vec<EvidenceSource>,
}

/// The complete answer of the chosen model. Every field is required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityAssessment {
    pub assessment: AssessmentLeaning,
    pub hypotheses: Vec<AssessedHypothesis>,
    pub counterevidence: Vec<EvidenceSource>,
    pub uncertainty: Vec<Uncertainty>,
    pub next_questions: Vec<AssessmentQuestion>,
}

impl SecurityAssessment {
    /// Bounded lists without a repeated value. One source may both support
    /// and contradict a hypothesis.
    #[must_use]
    pub fn valid(&self) -> bool {
        (1..=3).contains(&self.hypotheses.len())
            && self.hypotheses.iter().enumerate().all(|(index, row)| {
                distinct(&row.supporting)
                    && distinct(&row.contradicting)
                    && !self.hypotheses[..index]
                        .iter()
                        .any(|other| other.kind == row.kind)
            })
            && distinct(&self.counterevidence)
            && distinct(&self.uncertainty)
            && self.next_questions.len() <= 4
            && distinct(&self.next_questions)
    }

    /// Whether every named source is one of `sources`.
    #[must_use]
    pub fn cites(&self, sources: &[EvidenceSource]) -> bool {
        self.hypotheses
            .iter()
            .flat_map(|row| row.supporting.iter().chain(&row.contradicting))
            .chain(&self.counterevidence)
            .all(|source| sources.contains(source))
    }
}

/// None is an unknown count, not zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssessmentUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    pub reserved_tokens: u32,
}

/// One unconfirmed opinion on exact facts, with the place its input went to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncidentAssessment {
    pub assistant: String,
    pub position: FeedCursor,
    pub record_digest: ContentDigest,
    /// The facts of the record when the answer was stored.
    pub bound: FactRevisions,
    pub processor: AssistantDefenseProcessor,
    pub input_digest: ContentDigest,
    pub output_digest: ContentDigest,
    pub usage: AssessmentUsage,
    pub result: SecurityAssessment,
    pub created_unix: i64,
}

impl IncidentAssessment {
    #[must_use]
    pub fn valid(&self) -> bool {
        label(&self.assistant)
            && self.position.valid()
            && self.processor.valid()
            && self.result.valid()
            && self.created_unix > 0
            && self.usage.reserved_tokens > 0
    }
}

/// A part of an incident which the owner can approve for a second opinion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewField {
    Findings,
    Impact,
    Containment,
    Evidence,
    Receipts,
    /// The first opinion: verdict, answers, hypotheses, assessments and
    /// proposals.
    Conclusion,
}

impl ReviewField {
    pub const ALL: [Self; 6] = [
        Self::Findings,
        Self::Impact,
        Self::Containment,
        Self::Evidence,
        Self::Receipts,
        Self::Conclusion,
    ];
}

/// How the reviewer reads the approved evidence. It is never a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewReading {
    Harmful,
    NotHarmful,
    Unresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewOutcome {
    Agrees,
    Disagrees,
    Unresolved,
    /// There was no first conclusion on the same facts.
    NotCompared,
}

/// One attributed second opinion on exactly the approved evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncidentReview {
    pub author: String,
    /// The record revision which the evidence was taken from.
    pub revision: u64,
    pub bound: FactRevisions,
    pub fields: Vec<ReviewField>,
    pub evidence_digest: ContentDigest,
    /// The work which returned it. The same work is stored once.
    pub contribution: ContentDigest,
    pub reading: ReviewReading,
    pub outcome: ReviewOutcome,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_evidence: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limitations: Vec<String>,
    /// Texts which did not fit.
    #[serde(default)]
    pub omitted: u32,
    /// None is an unknown count, not zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    pub created_unix: i64,
}

impl IncidentReview {
    #[must_use]
    pub fn valid(&self) -> bool {
        let texts = [&self.findings, &self.missing_evidence, &self.limitations];
        label(&self.author)
            && self.revision > 0
            && self.bound.finding > 0
            && self.bound.record > 0
            && self.bound.target > 0
            && !self.fields.is_empty()
            && distinct(&self.fields)
            && self.created_unix > 0
            && self.findings.len() <= 16
            && self.missing_evidence.len() <= 8
            && self.limitations.len() <= 8
            && texts
                .iter()
                .all(|list| list.iter().all(|text| review_text(text)))
            && texts
                .iter()
                .flat_map(|list| list.iter())
                .map(String::len)
                .sum::<usize>()
                <= MAX_REVIEW_TEXT_BYTES
    }

    /// Whether the reviewer saw the first opinion.
    #[must_use]
    pub fn conclusion_included(&self) -> bool {
        self.fields.contains(&ReviewField::Conclusion)
    }
}

/// Whether a review can hold this text.
#[must_use]
pub fn review_text(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(|c| c.is_control() && c != '\n')
}

/// An observation of the unchanged target after a receipt, independent of the
/// enforcement journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainmentReadback {
    pub target: ContentDigest,
    pub observed_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", deny_unknown_fields)]
pub enum IncidentReceipt {
    Defense {
        row: DefenseAuditRow,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        readback: Option<ContainmentReadback>,
    },
    Answer {
        receipt: AnswerReceipt,
    },
    Running {
        epoch: String,
        finding_id: String,
        sequence: u64,
        at_unix: i64,
    },
    Terminal {
        position: FeedCursor,
        finding_id: String,
        record_digest: ContentDigest,
        disposition: TerminalDisposition,
    },
}

const fn unresolved(outcome: DefenseOutcome) -> bool {
    matches!(
        outcome,
        DefenseOutcome::Unresolved | DefenseOutcome::RetiredUnresolved
    )
}

impl IncidentReceipt {
    /// A defense action whose outcome is not settled yet.
    #[must_use]
    pub fn unresolved(&self) -> bool {
        matches!(self, Self::Defense { row, .. } if unresolved(row.outcome))
    }

    fn valid(&self) -> bool {
        match self {
            Self::Defense { row, readback } => {
                row.outcome.fits(row.action)
                    && readback.is_none_or(|seen| {
                        row.action != DefenseAction::KillProcessTree
                            && seen.observed_unix > row.issued_unix
                    })
            }
            Self::Answer { receipt } => receipt.validate().is_ok(),
            Self::Running {
                epoch,
                finding_id,
                sequence,
                ..
            } => uuid_v4(epoch) && uuid_v4(finding_id) && *sequence > 0,
            Self::Terminal {
                position,
                finding_id,
                ..
            } => position.valid() && label(finding_id),
        }
    }
}

/// Derived from receipts and independent readback on every read. No stored
/// type has a field for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentPhase {
    Proposed,
    AwaitingHuman,
    Admitted,
    Running,
    Completed,
    Failed,
    Uncertain,
    Verified,
}

impl IncidentPhase {
    /// No receipt shows that anything happened yet.
    #[must_use]
    pub const fn open(self) -> bool {
        matches!(self, Self::Proposed | Self::AwaitingHuman)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncidentRecord {
    pub version: u8,
    pub id: ContentDigest,
    pub owner: ContentDigest,
    pub node: NodeId,
    /// The dispatcher epoch of the latest observation.
    pub epoch: String,
    pub grouping: IncidentGrouping,
    /// Compare-and-swap counter of every write.
    pub revision: u64,
    pub facts: FactRevisions,
    pub opened_unix: i64,
    pub updated_unix: i64,
    pub occurrences: Vec<FindingOccurrence>,
    #[serde(default)]
    pub omitted_occurrences: u32,
    /// None is a lost sample. It never means that a hold was released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub containment: Option<LiveContainment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<EvidenceRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub counterevidence: Vec<EvidenceRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hypotheses: Vec<IncidentHypothesis>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<CandidateEntry>,
    /// Unconfirmed opinions of the chosen model, oldest first. An older
    /// version cannot read a record which has one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assessments: Vec<IncidentAssessment>,
    /// Attributed second opinions, oldest first. They change no fact, phase or
    /// proposal. An older version cannot read a record which has one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<IncidentReview>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipts: Vec<IncidentReceipt>,
    /// At least this many are missing. Zero means none.
    #[serde(default)]
    pub omitted_receipts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryPlanRef>,
    /// The latest containment plan for review. It approves nothing. An older
    /// version cannot read a record that has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub containment_plan: Option<super::containment_plan::ContainmentPlan>,
    /// Records which a later group joined into this one. Their ids stay valid.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absorbed: Vec<ContentDigest>,
}

impl IncidentRecord {
    #[must_use]
    pub fn occurrence(
        &self,
        position: &FeedCursor,
        record: ContentDigest,
    ) -> Option<&FindingOccurrence> {
        self.occurrences
            .iter()
            .find(|occurrence| occurrence.is(position, record))
    }

    /// The target of the newest occurrence, None while it is unknown.
    #[must_use]
    pub fn target(&self) -> Option<ContentDigest> {
        self.occurrences
            .iter()
            .max_by_key(|occurrence| (occurrence.observed_unix, occurrence.position.sequence))
            .and_then(|occurrence| occurrence.target)
    }

    #[must_use]
    pub fn impact(&self) -> IncidentImpact {
        let mut targets = Vec::new();
        for target in self.occurrences.iter().filter_map(|row| row.target) {
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        IncidentImpact {
            // A valid record has an occurrence. Without one the impact is open.
            severity: self
                .occurrences
                .iter()
                .map(|row| row.severity)
                .max()
                .unwrap_or(ImpactSeverity::Critical),
            targets,
            unknown_targets: self.omitted_occurrences > 0
                || self.occurrences.iter().any(|row| row.target.is_none()),
        }
    }

    #[must_use]
    pub fn dimensions(&self) -> Vec<(ContainmentDimension, DimensionState)> {
        use ContainmentDimension as Dimension;
        let sample = self.containment.as_ref();
        let observed = |field: fn(&LiveContainment) -> Option<bool>| -> DimensionState {
            sample.and_then(field).into()
        };
        vec![
            (
                Dimension::FreezeRequested,
                observed(|live| live.freeze_requested),
            ),
            (Dimension::KernelFrozen, observed(|live| live.kernel_frozen)),
            (
                Dimension::WardenMarker,
                observed(|live| live.warden_marker_present),
            ),
            (
                Dimension::NetworkIngress,
                observed(|live| live.network_ingress),
            ),
            (
                Dimension::NetworkEgress,
                observed(|live| live.network_egress),
            ),
            // No sensor reports these. They stay open even under a full hold.
            (Dimension::Filesystem, DimensionState::Unknown),
            (Dimension::Ipc, DimensionState::Unknown),
            (Dimension::Devices, DimensionState::Unknown),
            (Dimension::InheritedHandles, DimensionState::Unknown),
            (Dimension::PriorSideEffects, DimensionState::Unknown),
        ]
    }

    fn defenses(&self) -> impl Iterator<Item = (&DefenseAuditRow, bool)> {
        self.receipts.iter().filter_map(|receipt| match receipt {
            IncidentReceipt::Defense { row, readback } => Some((row, readback.is_some())),
            _ => None,
        })
    }

    /// The receipt which settles a defense candidate, and whether an
    /// independent readback confirms it.
    fn defense_for(&self, candidate: &SecurityActionCandidate) -> Option<(&DefenseAuditRow, bool)> {
        let own = |row: &DefenseAuditRow, action: DefenseAction| {
            row.record_digest == candidate.record_digest && row.action == action
        };
        match &candidate.operation {
            CandidateOperation::EnforcementProposal { action } => self
                .defenses()
                .filter(|(row, _)| {
                    own(row, *action)
                        && (candidate.created_unix..=candidate.deadline_unix)
                            .contains(&row.issued_unix)
                })
                .max_by_key(|(row, _)| row.issued_unix),
            CandidateOperation::Diagnostic {
                check:
                    DiagnosticCheck::ReconcileReceipt {
                        action,
                        issued_unix,
                    },
            } => self
                .defenses()
                .find(|(row, _)| own(row, *action) && row.issued_unix == *issued_unix),
            CandidateOperation::Diagnostic {
                check: DiagnosticCheck::VerifyEvidence,
            }
            | CandidateOperation::Classification
            | CandidateOperation::HumanQuestion { .. } => None,
        }
    }

    /// The latest start of a triage of `finding` in `epoch`.
    fn started(&self, epoch: &str, finding: &str) -> Option<(u64, i64)> {
        self.receipts
            .iter()
            .filter_map(|receipt| match receipt {
                IncidentReceipt::Running {
                    epoch: owner,
                    finding_id,
                    sequence,
                    at_unix,
                } if owner == epoch && finding_id == finding => Some((*sequence, *at_unix)),
                _ => None,
            })
            .max()
    }

    #[must_use]
    pub fn phase(&self, entry: &CandidateEntry, at: i64) -> IncidentPhase {
        use IncidentPhase as Phase;
        let candidate = &entry.candidate;
        let open = if entry.handed_over_unix.is_some() {
            Phase::AwaitingHuman
        } else {
            Phase::Proposed
        };
        let done = |confirmed: bool| {
            if confirmed {
                Phase::Verified
            } else {
                Phase::Completed
            }
        };
        match &candidate.operation {
            CandidateOperation::EnforcementProposal { .. } => {
                let Some((row, confirmed)) = self.defense_for(candidate) else {
                    return open;
                };
                match row.outcome {
                    DefenseOutcome::Denied
                    | DefenseOutcome::RecordedFailure
                    | DefenseOutcome::NoEffect => Phase::Failed,
                    DefenseOutcome::Unresolved | DefenseOutcome::RetiredUnresolved => {
                        Phase::Uncertain
                    }
                    DefenseOutcome::RecordedExecution
                    | DefenseOutcome::ObservedFrozen
                    | DefenseOutcome::ObservedThawed
                    | DefenseOutcome::ObservedIsolated
                    | DefenseOutcome::ObservedIsolationLifted
                    | DefenseOutcome::ObservedProcessesGone => done(confirmed),
                }
            }
            CandidateOperation::Diagnostic {
                check: DiagnosticCheck::ReconcileReceipt { .. },
            } => match self.defense_for(candidate) {
                Some((row, confirmed)) if !unresolved(row.outcome) => done(confirmed),
                _ => open,
            },
            CandidateOperation::HumanQuestion { ticket } => {
                self.question_phase(candidate, ticket, open, at)
            }
            // No receipt exists for these two today, so they stay open until
            // their deadline.
            CandidateOperation::Diagnostic {
                check: DiagnosticCheck::VerifyEvidence,
            }
            | CandidateOperation::Classification => open,
        }
    }

    /// An answer only routes the triage, so it never verifies anything.
    fn question_phase(
        &self,
        candidate: &SecurityActionCandidate,
        ticket: &QuestionTicket,
        open: IncidentPhase,
        at: i64,
    ) -> IncidentPhase {
        use IncidentPhase as Phase;
        let answer = self.receipts.iter().find_map(|receipt| match receipt {
            IncidentReceipt::Answer { receipt } if receipt.request.ticket == *ticket => {
                Some(receipt)
            }
            _ => None,
        });
        let Some(answer) = answer else {
            return open;
        };
        match answer.disposition {
            AnswerDisposition::SkippedCurrentTriage => return Phase::Completed,
            AnswerDisposition::TriageNotQueued => return Phase::Failed,
            AnswerDisposition::TriageQueued => {}
        }
        let end = self.receipts.iter().find_map(|receipt| match receipt {
            IncidentReceipt::Terminal {
                position,
                record_digest,
                disposition,
                ..
            } if *position == candidate.position && *record_digest == candidate.record_digest => {
                Some(disposition)
            }
            _ => None,
        });
        match end {
            Some(
                TerminalDisposition::Verdict { .. }
                | TerminalDisposition::Grouped {
                    reference: Some(_), ..
                },
            ) => return Phase::Completed,
            Some(
                TerminalDisposition::Failed
                | TerminalDisposition::Dropped
                | TerminalDisposition::Withdrawn
                | TerminalDisposition::Grouped {
                    reference: None, ..
                },
            ) => return Phase::Failed,
            Some(TerminalDisposition::Notice) => return Phase::Uncertain,
            None => {}
        }
        // Another owner epoch cannot tell what became of the queued work.
        if self.epoch != ticket.owner_epoch {
            return Phase::Uncertain;
        }
        match self.started(&ticket.owner_epoch, &ticket.finding_id) {
            Some((_, since)) if since >= answer.accepted_unix => {
                if (0..=TRIAGE_UNCERTAIN_SECS).contains(&at.saturating_sub(since)) {
                    Phase::Running
                } else {
                    Phase::Uncertain
                }
            }
            _ => Phase::Admitted,
        }
    }

    /// An open proposal whose facts or time have moved on. A proposal with a
    /// receipt is history and keeps its phase instead.
    #[must_use]
    pub fn stale(&self, entry: &CandidateEntry, at: i64) -> bool {
        let candidate = &entry.candidate;
        self.phase(entry, at).open()
            && (candidate.incident != self.id
                || candidate.service_epoch != self.epoch
                || candidate.bound != self.facts
                || self
                    .occurrence(&candidate.position, candidate.record_digest)
                    .is_none()
                || at >= candidate.deadline_unix
                || at < candidate.created_unix)
    }

    /// Whether the phase of `candidate` depends on `receipt`.
    #[must_use]
    pub fn uses(&self, candidate: &SecurityActionCandidate, receipt: &IncidentReceipt) -> bool {
        let question = match &candidate.operation {
            CandidateOperation::HumanQuestion { ticket } => Some(ticket),
            _ => None,
        };
        match receipt {
            IncidentReceipt::Defense { row, .. } => self
                .defense_for(candidate)
                .is_some_and(|(used, _)| used == row),
            IncidentReceipt::Answer { receipt } => question == Some(&receipt.request.ticket),
            IncidentReceipt::Running {
                epoch,
                finding_id,
                sequence,
                at_unix,
            } => question.is_some_and(|ticket| {
                ticket.owner_epoch == *epoch
                    && ticket.finding_id == *finding_id
                    && self.started(epoch, finding_id) == Some((*sequence, *at_unix))
            }),
            IncidentReceipt::Terminal {
                position,
                record_digest,
                ..
            } => {
                question.is_some()
                    && candidate.position == *position
                    && candidate.record_digest == *record_digest
            }
        }
    }

    /// Whether this receipt must be kept. An unresolved defense action always
    /// must, with or without a candidate.
    #[must_use]
    pub fn referenced(&self, receipt: &IncidentReceipt) -> bool {
        receipt.unresolved()
            || self
                .candidates
                .iter()
                .any(|entry| self.uses(&entry.candidate, receipt))
    }

    #[must_use]
    pub fn valid(&self) -> bool {
        let grouping_valid = match &self.grouping {
            IncidentGrouping::Unknown | IncidentGrouping::Ungrouped => true,
            IncidentGrouping::Group { epoch, number } => uuid_v4(epoch) && *number > 0,
        };
        let facts = self.facts;
        let known = |digest: &ContentDigest| {
            self.evidence
                .iter()
                .chain(&self.counterevidence)
                .any(|item| item.digest == *digest)
        };
        self.version == 1
            && self.revision > 0
            && facts.finding > 0
            && facts.record > 0
            && facts.target > 0
            && uuid_v4(&self.epoch)
            && grouping_valid
            && self.opened_unix > 0
            && self.opened_unix <= self.updated_unix
            && (1..=MAX_INCIDENT_OCCURRENCES).contains(&self.occurrences.len())
            && self.evidence.len() <= MAX_INCIDENT_EVIDENCE
            && self.counterevidence.len() <= MAX_INCIDENT_EVIDENCE
            && self.hypotheses.len() <= MAX_INCIDENT_HYPOTHESES
            && self.candidates.len() <= MAX_INCIDENT_CANDIDATES
            && self.assessments.len() <= MAX_INCIDENT_ASSESSMENTS
            && self.receipts.len() <= MAX_INCIDENT_RECEIPTS
            && self.absorbed.len() <= MAX_ABSORBED
            && !self.absorbed.contains(&self.id)
            && self.recovery.is_none_or(|plan| plan.revision > 0)
            && self
                .containment_plan
                .as_ref()
                .is_none_or(super::containment_plan::ContainmentPlan::valid)
            && self
                .containment
                .as_ref()
                .is_none_or(|sample| digest_hex(&sample.target_digest))
            && self.occurrences.iter().enumerate().all(|(index, row)| {
                row.valid()
                    && !self.occurrences[..index]
                        .iter()
                        .any(|other| other.is(&row.position, row.record_digest))
            })
            && self.hypotheses.iter().all(|hypothesis| {
                [&hypothesis.supporting, &hypothesis.contradicting]
                    .iter()
                    .all(|list| list.len() <= MAX_INCIDENT_EVIDENCE && list.iter().all(known))
            })
            && self.candidates.iter().enumerate().all(|(index, entry)| {
                let candidate = &entry.candidate;
                (1..=self.revision).contains(&entry.appended_revision)
                    && entry
                        .handed_over_unix
                        .is_none_or(|time| time >= candidate.created_unix)
                    && (candidate.incident == self.id
                        || self.absorbed.contains(&candidate.incident))
                    && candidate.valid()
                    && !self.candidates[..index]
                        .iter()
                        .any(|other| other.candidate.id == candidate.id)
            })
            && self.receipts.iter().all(IncidentReceipt::valid)
            // The named occurrence may have been dropped since then.
            && self.assessments.iter().all(IncidentAssessment::valid)
            && self.reviews.len() <= MAX_INCIDENT_REVIEWS
            && self.reviews.iter().enumerate().all(|(index, review)| {
                review.valid()
                    && !self.reviews[..index]
                        .iter()
                        .any(|other| other.contribution == review.contribution)
            })
    }

    /// Whether the facts have moved on since the review. A write which changes
    /// no fact does not count.
    #[must_use]
    pub fn review_stale(&self, review: &IncidentReview) -> bool {
        review.bound != self.facts
    }

    /// Exactly the approved parts for a second opinion, as kinds and states.
    /// It names no id, digest, host, process, target or path, and no part of
    /// the first opinion unless [`ReviewField::Conclusion`] is approved.
    #[must_use]
    pub fn review_evidence(&self, fields: &[ReviewField]) -> ReviewEvidence {
        let approved = |field: ReviewField| fields.contains(&field);
        let concluded = approved(ReviewField::Conclusion);
        let references = |list: &[EvidenceRef]| {
            list.iter()
                .filter(|item| {
                    concluded
                        || !matches!(
                            item.source,
                            EvidenceSource::TriageVerdict | EvidenceSource::OperatorAnswer
                        )
                })
                .map(|item| ReviewReference {
                    source: item.source,
                    incomplete: item.incomplete,
                })
                .collect::<Vec<_>>()
        };
        ReviewEvidence {
            contract: REVIEW_CONTRACT,
            withheld: ReviewField::ALL
                .into_iter()
                .filter(|field| !approved(*field))
                .collect(),
            findings: approved(ReviewField::Findings).then(|| ReviewFindings {
                rows: self
                    .occurrences
                    .iter()
                    .map(|row| ReviewFinding {
                        rule: row.rule.clone(),
                        severity: row.severity,
                        basis: row.basis,
                        observed_unix: row.observed_unix,
                    })
                    .collect(),
                omitted: self.omitted_occurrences,
            }),
            impact: approved(ReviewField::Impact).then(|| {
                let impact = self.impact();
                ReviewImpact {
                    severity: impact.severity,
                    known_targets: impact.targets.len(),
                    unknown_targets: impact.unknown_targets,
                }
            }),
            containment: approved(ReviewField::Containment).then(|| self.dimension_rows()),
            evidence: approved(ReviewField::Evidence).then(|| ReviewReferences {
                supporting: references(&self.evidence),
                contradicting: references(&self.counterevidence),
            }),
            receipts: approved(ReviewField::Receipts).then(|| ReviewReceipts {
                rows: self
                    .receipts
                    .iter()
                    .filter_map(|receipt| match receipt {
                        IncidentReceipt::Defense { row, readback } => Some(ReviewReceipt {
                            action: row.action,
                            outcome: row.outcome,
                            issued_unix: row.issued_unix,
                            confirmed_by_sample: readback.is_some(),
                        }),
                        IncidentReceipt::Answer { .. }
                        | IncidentReceipt::Running { .. }
                        | IncidentReceipt::Terminal { .. } => None,
                    })
                    .collect(),
                omitted_at_least: self.omitted_receipts,
            }),
            conclusion: concluded.then(|| ReviewConclusion {
                hypotheses: self.hypotheses.iter().map(|row| row.kind).collect(),
                assessments: self
                    .assessments
                    .iter()
                    .map(|row| row.result.clone())
                    .collect(),
                proposals: self
                    .candidates
                    .iter()
                    .map(|entry| AssignedOperation::from(&entry.candidate.operation))
                    .collect(),
            }),
        }
    }

    fn dimension_rows(&self) -> Vec<DimensionRow> {
        self.dimensions()
            .into_iter()
            .map(|(dimension, state)| DimensionRow { dimension, state })
            .collect()
    }

    /// The record with everything that is only derived from it.
    #[must_use]
    pub fn view(&self, at: i64) -> IncidentView<'_> {
        IncidentView {
            record: self,
            impact: self.impact(),
            dimensions: self.dimension_rows(),
            actions: self
                .candidates
                .iter()
                .map(|entry| ActionStatus {
                    candidate: entry.candidate.id,
                    phase: self.phase(entry, at),
                    stale: self.stale(entry, at),
                })
                .collect(),
            reviews: self
                .reviews
                .iter()
                .map(|review| ReviewStatus {
                    contribution: review.contribution,
                    stale: self.review_stale(review),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DimensionRow {
    pub dimension: ContainmentDimension,
    pub state: DimensionState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ActionStatus {
    pub candidate: ContentDigest,
    pub phase: IncidentPhase,
    pub stale: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ReviewStatus {
    pub contribution: ContentDigest,
    pub stale: bool,
}

const REVIEW_CONTRACT: &str = "harwness.dod-incident-review/v1";

/// Everything a reviewer gets to see. An absent part is unknown to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewEvidence {
    pub contract: &'static str,
    /// Parts which the owner did not approve.
    pub withheld: Vec<ReviewField>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub findings: Option<ReviewFindings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impact: Option<ReviewImpact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub containment: Option<Vec<DimensionRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<ReviewReferences>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipts: Option<ReviewReceipts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<ReviewConclusion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewFindings {
    pub rows: Vec<ReviewFinding>,
    pub omitted: u32,
}

/// An absent basis is unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewFinding {
    pub rule: String,
    pub severity: ImpactSeverity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub basis: Option<FindingBasis>,
    pub observed_unix: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ReviewImpact {
    pub severity: ImpactSeverity,
    pub known_targets: usize,
    pub unknown_targets: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewReferences {
    pub supporting: Vec<ReviewReference>,
    pub contradicting: Vec<ReviewReference>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ReviewReference {
    pub source: EvidenceSource,
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewReceipts {
    pub rows: Vec<ReviewReceipt>,
    /// Receipts of every kind count here. Zero means none.
    pub omitted_at_least: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ReviewReceipt {
    pub action: DefenseAction,
    pub outcome: DefenseOutcome,
    pub issued_unix: i64,
    pub confirmed_by_sample: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewConclusion {
    pub hypotheses: Vec<HypothesisKind>,
    pub assessments: Vec<SecurityAssessment>,
    pub proposals: Vec<AssignedOperation>,
}

/// For local display only. It cannot be read back into a record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IncidentView<'a> {
    pub record: &'a IncidentRecord,
    pub impact: IncidentImpact,
    pub dimensions: Vec<DimensionRow>,
    pub actions: Vec<ActionStatus>,
    pub reviews: Vec<ReviewStatus>,
}

/// Whether a live sample of the same target shows the state `action` aims at,
/// observed after the action was issued.
#[must_use]
pub fn confirms(action: DefenseAction, issued_unix: i64, sample: &LiveContainment) -> bool {
    let observed = sample.observed_unix > issued_unix;
    let network = |blocked: bool| {
        sample
            .network_observed_unix
            .is_some_and(|time| time > issued_unix)
            && sample.network_ingress == Some(blocked)
            && sample.network_egress == Some(blocked)
    };
    match action {
        DefenseAction::Freeze => observed && sample.kernel_frozen == Some(true),
        DefenseAction::Thaw => {
            observed
                && sample.freeze_requested == Some(false)
                && sample.kernel_frozen == Some(false)
                && sample.warden_marker_present == Some(false)
        }
        DefenseAction::IsolateNetwork => network(true),
        DefenseAction::LiftIsolation => network(false),
        // Nothing independent of the journal observes that processes are gone.
        DefenseAction::KillProcessTree => false,
    }
}

/// The observed state without its times. Timer fields expire within seconds
/// and would make every candidate stale.
#[must_use]
pub fn containment_state(sample: &LiveContainment) -> ContentDigest {
    let flag = |value: Option<bool>| match value {
        Some(true) => "1",
        Some(false) => "0",
        None => "-",
    };
    let generation = sample
        .network_generation
        .map_or_else(|| "-".to_owned(), |value| value.to_string());
    ContentDigest::of(
        [
            "harw.dod.containment-state.v1",
            &sample.target_digest,
            flag(sample.freeze_requested),
            flag(sample.kernel_frozen),
            flag(sample.warden_marker_present),
            &generation,
            flag(sample.network_ingress),
            flag(sample.network_egress),
        ]
        .join("\0")
        .as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::super::{AnswerRequest, TerminalVerdictRef, TriageAnswer};
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const EPOCH: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
    const OTHER_EPOCH: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6c";
    const FINDING: &str = "919e0f2a-e61c-4330-b937-2ff06d707dce";
    const SENTINEL: &str = "0b4dac99-8300-42da-bb65-c44740a638d4";
    const CREATED: i64 = 1_000;
    const DEADLINE: i64 = 1_900;

    fn position() -> FeedCursor {
        FeedCursor {
            instance: SENTINEL.into(),
            sequence: 7,
        }
    }

    fn row_digest() -> ContentDigest {
        ContentDigest::of(b"record")
    }

    fn target() -> ContentDigest {
        ContentDigest::of(b"target")
    }

    fn sample() -> LiveContainment {
        LiveContainment {
            target_digest: target().to_string(),
            observed_unix: 1_200,
            freeze_requested: Some(true),
            kernel_frozen: Some(true),
            warden_marker_present: None,
            warden_hold_checked_unix: None,
            warden_thaw_at_unix: None,
            network_observed_unix: Some(1_200),
            network_generation: Some(3),
            network_ingress: Some(true),
            network_egress: Some(false),
        }
    }

    fn record() -> TestResult<IncidentRecord> {
        Ok(IncidentRecord {
            version: 1,
            id: ContentDigest::of(b"incident"),
            owner: ContentDigest::of(b"owner"),
            node: NodeId::try_from_str("node")?,
            epoch: EPOCH.into(),
            grouping: IncidentGrouping::Unknown,
            revision: 1,
            facts: FactRevisions::FIRST,
            opened_unix: 900,
            updated_unix: 900,
            occurrences: vec![FindingOccurrence {
                finding_id: FINDING.into(),
                position: position(),
                record_digest: row_digest(),
                rule: "exec".into(),
                severity: ImpactSeverity::High,
                basis: Some(FindingBasis::Observed),
                observed_unix: 900,
                boot: None,
                target: Some(target()),
                process: None,
            }],
            omitted_occurrences: 0,
            containment: None,
            evidence: Vec::new(),
            counterevidence: Vec::new(),
            hypotheses: Vec::new(),
            candidates: Vec::new(),
            assessments: Vec::new(),
            reviews: Vec::new(),
            receipts: Vec::new(),
            omitted_receipts: 0,
            recovery: None,
            containment_plan: None,
            absorbed: Vec::new(),
        })
    }

    fn entry(record: &IncidentRecord, operation: CandidateOperation) -> TestResult<CandidateEntry> {
        let candidate = SecurityActionCandidate::propose(
            record,
            CandidateDraft {
                assistant: "assistant-a".into(),
                record_digest: row_digest(),
                position: position(),
                operation,
                evidence: Vec::new(),
                counterevidence: Vec::new(),
                uncertainty: Vec::new(),
                created_unix: CREATED,
                deadline_unix: DEADLINE,
            },
        )
        .ok_or("refused candidate")?;
        Ok(CandidateEntry {
            candidate,
            appended_revision: 1,
            handed_over_unix: None,
        })
    }

    fn assessment() -> IncidentAssessment {
        IncidentAssessment {
            assistant: "assistant-a".into(),
            position: position(),
            record_digest: row_digest(),
            bound: FactRevisions::FIRST,
            processor: AssistantDefenseProcessor {
                route: "near".into(),
                model: "small".into(),
                destination: "http://127.0.0.1:39101".into(),
                revision: std::num::NonZeroU64::MIN,
            },
            input_digest: ContentDigest::of(b"input"),
            output_digest: ContentDigest::of(b"output"),
            usage: AssessmentUsage {
                input_tokens: None,
                output_tokens: None,
                reserved_tokens: 4096,
            },
            result: SecurityAssessment {
                assessment: AssessmentLeaning::Inconclusive,
                hypotheses: vec![AssessedHypothesis {
                    kind: HypothesisKind::HarmfulActivity,
                    supporting: vec![EvidenceSource::FindingRecord],
                    contradicting: vec![EvidenceSource::FindingRecord],
                }],
                counterevidence: vec![EvidenceSource::OperatorAnswer],
                uncertainty: vec![Uncertainty::SourceGap],
                next_questions: vec![AssessmentQuestion::ActivityExpected],
            },
            created_unix: CREATED,
        }
    }

    fn freeze() -> CandidateOperation {
        CandidateOperation::EnforcementProposal {
            action: DefenseAction::Freeze,
        }
    }

    fn defense(
        action: DefenseAction,
        issued_unix: i64,
        outcome: DefenseOutcome,
        observed: Option<i64>,
    ) -> IncidentReceipt {
        IncidentReceipt::Defense {
            row: DefenseAuditRow {
                record_digest: row_digest(),
                issued_unix,
                action,
                outcome,
            },
            readback: observed.map(|observed_unix| ContainmentReadback {
                target: target(),
                observed_unix,
            }),
        }
    }

    fn ticket() -> QuestionTicket {
        QuestionTicket {
            owner_epoch: EPOCH.into(),
            finding_id: FINDING.into(),
            record_digest: row_digest().to_string(),
            revision: 4,
        }
    }

    fn answer(answer: TriageAnswer, disposition: AnswerDisposition) -> IncidentReceipt {
        IncidentReceipt::Answer {
            receipt: AnswerReceipt {
                request: AnswerRequest {
                    request_id: OTHER_EPOCH.into(),
                    ticket: ticket(),
                    answer,
                },
                accepted_unix: 1_100,
                disposition,
            },
        }
    }

    #[test]
    fn every_defense_outcome_has_its_own_phase() -> TestResult {
        use DefenseOutcome as Outcome;
        let cases = [
            (Outcome::Denied, IncidentPhase::Failed),
            (Outcome::RecordedFailure, IncidentPhase::Failed),
            (Outcome::NoEffect, IncidentPhase::Failed),
            (Outcome::Unresolved, IncidentPhase::Uncertain),
            (Outcome::RetiredUnresolved, IncidentPhase::Uncertain),
            (Outcome::RecordedExecution, IncidentPhase::Completed),
            (Outcome::ObservedFrozen, IncidentPhase::Completed),
            (Outcome::ObservedThawed, IncidentPhase::Completed),
            (Outcome::ObservedIsolated, IncidentPhase::Completed),
            (Outcome::ObservedIsolationLifted, IncidentPhase::Completed),
            (Outcome::ObservedProcessesGone, IncidentPhase::Completed),
        ];
        let actions = [
            DefenseAction::Freeze,
            DefenseAction::Thaw,
            DefenseAction::IsolateNetwork,
            DefenseAction::LiftIsolation,
            DefenseAction::KillProcessTree,
        ];
        for (outcome, expected) in cases {
            for action in actions.into_iter().filter(|action| outcome.fits(*action)) {
                let mut record = record()?;
                let entry = entry(&record, CandidateOperation::EnforcementProposal { action })?;
                assert_eq!(record.phase(&entry, 1_300), IncidentPhase::Proposed);
                record.receipts = vec![defense(action, 1_100, outcome, None)];
                assert_eq!(record.phase(&entry, 1_300), expected);
                // Only the separate readback turns completed into verified.
                record.receipts = vec![defense(action, 1_100, outcome, Some(1_200))];
                if action == DefenseAction::KillProcessTree {
                    assert!(!record.valid());
                    continue;
                }
                let confirmed = if expected == IncidentPhase::Completed {
                    IncidentPhase::Verified
                } else {
                    expected
                };
                assert_eq!(record.phase(&entry, 1_300), confirmed);
            }
        }
        Ok(())
    }

    #[test]
    fn a_receipt_outside_the_candidate_window_does_not_count() -> TestResult {
        let mut record = record()?;
        let mut entry = entry(&record, freeze())?;
        entry.handed_over_unix = Some(1_050);
        for issued in [CREATED - 1, DEADLINE + 1] {
            record.receipts = vec![defense(
                DefenseAction::Freeze,
                issued,
                DefenseOutcome::ObservedFrozen,
                Some(issued + 1),
            )];
            assert_eq!(record.phase(&entry, 1_300), IncidentPhase::AwaitingHuman);
        }
        record.receipts = vec![defense(
            DefenseAction::Thaw,
            1_100,
            DefenseOutcome::ObservedThawed,
            None,
        )];
        assert_eq!(record.phase(&entry, 1_300), IncidentPhase::AwaitingHuman);
        Ok(())
    }

    #[test]
    fn a_reconciled_receipt_leaves_the_open_state_only_when_settled() -> TestResult {
        let mut record = record()?;
        let entry = entry(
            &record,
            CandidateOperation::Diagnostic {
                check: DiagnosticCheck::ReconcileReceipt {
                    action: DefenseAction::Freeze,
                    issued_unix: 950,
                },
            },
        )?;
        let receipt = |outcome, seen| defense(DefenseAction::Freeze, 950, outcome, seen);
        record.receipts = vec![receipt(DefenseOutcome::Unresolved, None)];
        assert_eq!(record.phase(&entry, 1_300), IncidentPhase::Proposed);
        record.receipts = vec![receipt(DefenseOutcome::RecordedExecution, None)];
        assert_eq!(record.phase(&entry, 1_300), IncidentPhase::Completed);
        record.receipts = vec![receipt(DefenseOutcome::RecordedExecution, Some(1_200))];
        assert_eq!(record.phase(&entry, 1_300), IncidentPhase::Verified);
        Ok(())
    }

    #[test]
    fn a_question_follows_its_answer_and_triage() -> TestResult {
        let mut record = record()?;
        let mut entry = entry(
            &record,
            CandidateOperation::HumanQuestion { ticket: ticket() },
        )?;
        assert_eq!(record.phase(&entry, 1_050), IncidentPhase::Proposed);
        entry.handed_over_unix = Some(1_050);
        assert_eq!(record.phase(&entry, 1_050), IncidentPhase::AwaitingHuman);

        for (given, disposition, phase) in [
            (
                TriageAnswer::AllowCurrent,
                AnswerDisposition::SkippedCurrentTriage,
                IncidentPhase::Completed,
            ),
            (
                TriageAnswer::TreatNormally,
                AnswerDisposition::TriageNotQueued,
                IncidentPhase::Failed,
            ),
            (
                TriageAnswer::TreatNormally,
                AnswerDisposition::TriageQueued,
                IncidentPhase::Admitted,
            ),
        ] {
            record.receipts = vec![answer(given, disposition)];
            assert_eq!(record.phase(&entry, 1_150), phase);
        }

        let running = |at_unix| IncidentReceipt::Running {
            epoch: EPOCH.into(),
            finding_id: FINDING.into(),
            sequence: 9,
            at_unix,
        };
        record.receipts.push(running(1_099));
        assert_eq!(record.phase(&entry, 1_150), IncidentPhase::Admitted);
        record.receipts.pop();
        record.receipts.push(running(1_120));
        assert_eq!(record.phase(&entry, 1_150), IncidentPhase::Running);
        assert_eq!(record.phase(&entry, 1_119), IncidentPhase::Uncertain);
        assert_eq!(
            record.phase(&entry, 1_121 + TRIAGE_UNCERTAIN_SECS),
            IncidentPhase::Uncertain
        );
        record.epoch = OTHER_EPOCH.into();
        assert_eq!(record.phase(&entry, 1_150), IncidentPhase::Uncertain);

        let reference = TerminalVerdictRef {
            sequence: 1,
            verdict_digest: "ab".repeat(32),
        };
        let grouped = |reference| TerminalDisposition::Grouped {
            representative: SENTINEL.into(),
            reference,
        };
        for (disposition, phase) in [
            (
                TerminalDisposition::Verdict {
                    reference: reference.clone(),
                },
                IncidentPhase::Completed,
            ),
            (grouped(Some(reference)), IncidentPhase::Completed),
            (grouped(None), IncidentPhase::Failed),
            (TerminalDisposition::Failed, IncidentPhase::Failed),
            (TerminalDisposition::Dropped, IncidentPhase::Failed),
            (TerminalDisposition::Withdrawn, IncidentPhase::Failed),
            (TerminalDisposition::Notice, IncidentPhase::Uncertain),
        ] {
            record.receipts.push(IncidentReceipt::Terminal {
                position: position(),
                finding_id: FINDING.into(),
                record_digest: row_digest(),
                disposition,
            });
            assert_eq!(record.phase(&entry, 1_150), phase);
            record.receipts.pop();
        }
        Ok(())
    }

    #[test]
    fn a_candidate_cannot_understate_its_terms_or_change_a_field() -> TestResult {
        let record = record()?;
        let kill = CandidateOperation::EnforcementProposal {
            action: DefenseAction::KillProcessTree,
        };
        assert_eq!(kill.terms().reversibility, Reversibility::Irreversible);
        assert_eq!(
            kill.terms().approval,
            RequiredApproval::SignedOperatorAction
        );
        let candidate = entry(&record, kill)?.candidate;
        assert!(candidate.valid());

        let mut milder = candidate.clone();
        milder.terms.reversibility = Reversibility::Reversible;
        milder.id = milder.computed_id().ok_or("id")?;
        assert!(!milder.valid());
        let mut longer = candidate.clone();
        longer.deadline_unix += 1;
        assert!(!longer.valid());
        let mut untargeted = candidate;
        untargeted.target = None;
        untargeted.id = untargeted.computed_id().ok_or("id")?;
        assert!(!untargeted.valid());

        let mut foreign = ticket();
        foreign.owner_epoch = OTHER_EPOCH.into();
        assert!(
            entry(
                &record,
                CandidateOperation::HumanQuestion { ticket: foreign }
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn each_moved_fact_and_the_deadline_make_an_open_candidate_stale() -> TestResult {
        let record = record()?;
        let entry = entry(&record, freeze())?;
        assert!(!record.stale(&entry, 1_300));
        assert!(record.stale(&entry, DEADLINE));
        assert!(record.stale(&entry, CREATED - 1));
        let changes: [fn(&mut IncidentRecord); 6] = [
            |record| record.facts.finding += 1,
            |record| record.facts.record += 1,
            |record| record.facts.target += 1,
            |record| record.epoch = OTHER_EPOCH.into(),
            |record| record.id = ContentDigest::of(b"survivor"),
            |record| record.occurrences.clear(),
        ];
        for change in changes {
            let mut moved = record.clone();
            change(&mut moved);
            assert!(moved.stale(&entry, 1_300));
            // With a receipt the candidate is history, not an open proposal.
            moved.receipts = vec![defense(
                DefenseAction::Freeze,
                1_100,
                DefenseOutcome::Unresolved,
                None,
            )];
            assert!(!moved.stale(&entry, 1_300));
        }
        let mut written = record;
        written.revision += 1;
        assert!(!written.stale(&entry, 1_300));
        Ok(())
    }

    #[test]
    fn a_stored_phase_is_refused_and_a_record_round_trips() -> TestResult {
        let mut record = record()?;
        record.candidates = vec![
            entry(&record, freeze())?,
            entry(
                &record,
                CandidateOperation::HumanQuestion { ticket: ticket() },
            )?,
            entry(
                &record,
                CandidateOperation::Diagnostic {
                    check: DiagnosticCheck::VerifyEvidence,
                },
            )?,
        ];
        record.receipts = vec![
            defense(
                DefenseAction::Freeze,
                1_100,
                DefenseOutcome::ObservedFrozen,
                Some(1_200),
            ),
            answer(TriageAnswer::TreatNormally, AnswerDisposition::TriageQueued),
        ];
        assert!(record.valid());
        let stored = serde_json::to_value(&record)?;
        assert_eq!(
            serde_json::from_value::<IncidentRecord>(stored.clone())?,
            record
        );
        let phase = serde_json::json!("verified");
        let mut whole = stored.clone();
        whole["phase"] = phase.clone();
        assert!(serde_json::from_value::<IncidentRecord>(whole).is_err());
        let mut nested = stored.clone();
        nested["candidates"][0]["phase"] = phase.clone();
        assert!(serde_json::from_value::<IncidentRecord>(nested).is_err());
        let mut receipt = stored;
        receipt["receipts"][0]["phase"] = phase;
        assert!(serde_json::from_value::<IncidentRecord>(receipt).is_err());
        Ok(())
    }

    #[test]
    fn a_record_without_an_assessment_keeps_its_form() -> TestResult {
        let mut record = record()?;
        let plain = serde_json::to_value(&record)?;
        assert!(plain.get("assessments").is_none());
        assert_eq!(serde_json::from_value::<IncidentRecord>(plain)?, record);

        record.assessments = vec![assessment(); MAX_INCIDENT_ASSESSMENTS];
        assert!(record.valid());
        let stored = serde_json::to_value(&record)?;
        // An unknown count is absent, zero is a count.
        assert_eq!(
            stored["assessments"][0]["usage"],
            serde_json::json!({"reserved_tokens": 4096})
        );
        assert_eq!(serde_json::from_value::<IncidentRecord>(stored)?, record);
        record.assessments[0].usage.input_tokens = Some(0);
        let stored = serde_json::to_value(&record)?;
        assert_eq!(stored["assessments"][0]["usage"]["input_tokens"], 0);

        // A dropped occurrence must not make the whole store unreadable.
        record.assessments[0].record_digest = ContentDigest::of(b"dropped");
        assert!(record.valid());
        record.assessments.push(assessment());
        assert!(!record.valid());
        Ok(())
    }

    fn review(work: &[u8]) -> IncidentReview {
        IncidentReview {
            author: "assistant-b".into(),
            revision: 1,
            bound: FactRevisions::FIRST,
            fields: vec![ReviewField::Findings, ReviewField::Impact],
            evidence_digest: ContentDigest::of(b"evidence"),
            contribution: ContentDigest::of(work),
            reading: ReviewReading::Harmful,
            outcome: ReviewOutcome::Disagrees,
            findings: vec!["Two lines\nof text".into()],
            missing_evidence: Vec::new(),
            limitations: Vec::new(),
            omitted: 0,
            tokens: None,
            created_unix: CREATED,
        }
    }

    /// A record which holds the first opinion in every place.
    fn concluded() -> TestResult<IncidentRecord> {
        let mut record = record()?;
        let reference = |source, text: &[u8]| EvidenceRef {
            source,
            digest: ContentDigest::of(text),
            observed_unix: Some(987),
            incomplete: false,
        };
        record.evidence = vec![
            reference(EvidenceSource::FindingRecord, b"finding"),
            reference(EvidenceSource::TriageVerdict, b"verdict"),
        ];
        record.counterevidence = vec![reference(EvidenceSource::OperatorAnswer, b"answer")];
        record.hypotheses = vec![IncidentHypothesis {
            kind: HypothesisKind::HarmfulActivity,
            supporting: vec![ContentDigest::of(b"verdict")],
            contradicting: Vec::new(),
        }];
        record.candidates = vec![entry(&record, freeze())?];
        record.assessments = vec![assessment()];
        record.receipts = vec![
            defense(
                DefenseAction::IsolateNetwork,
                1_100,
                DefenseOutcome::ObservedIsolated,
                Some(1_200),
            ),
            answer(TriageAnswer::AllowCurrent, AnswerDisposition::TriageQueued),
            IncidentReceipt::Terminal {
                position: position(),
                finding_id: FINDING.into(),
                record_digest: row_digest(),
                disposition: TerminalDisposition::Failed,
            },
        ];
        Ok(record)
    }

    #[test]
    fn a_record_without_a_review_keeps_its_form() -> TestResult {
        let mut record = record()?;
        let plain = serde_json::to_value(&record)?;
        assert!(plain.get("reviews").is_none());
        assert_eq!(serde_json::from_value::<IncidentRecord>(plain)?, record);

        record.reviews = (0..MAX_INCIDENT_REVIEWS as u8)
            .map(|work| review(&[work]))
            .collect();
        assert!(record.valid());
        let stored = serde_json::to_value(&record)?;
        // An unknown count is absent, zero is a count.
        assert!(stored["reviews"][0].get("tokens").is_none());
        assert_eq!(serde_json::from_value::<IncidentRecord>(stored)?, record);
        record.reviews[1].contribution = record.reviews[0].contribution;
        assert!(!record.valid());
        record.reviews[1] = review(b"other");
        assert!(record.valid());
        record.reviews.push(review(b"one more"));
        assert!(!record.valid());
        Ok(())
    }

    #[test]
    fn a_review_is_attributed_and_bounded() {
        assert!(review(b"work").valid());
        let changes: [fn(&mut IncidentReview); 10] = [
            |row| row.author.clear(),
            |row| row.revision = 0,
            |row| row.bound.target = 0,
            |row| row.fields.clear(),
            |row| row.fields = vec![ReviewField::Impact; 2],
            |row| row.created_unix = 0,
            |row| row.findings = vec!["text".into(); 17],
            |row| row.missing_evidence = vec!["text".into(); 9],
            |row| row.limitations = vec![" ".into()],
            |row| row.limitations = vec!["x".repeat(MAX_REVIEW_TEXT_BYTES)],
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut row = review(b"work");
            change(&mut row);
            assert!(!row.valid(), "{index}");
        }
        assert!(!review_text("a\u{1b}[2J"));
    }

    #[test]
    fn a_reviewer_sees_exactly_the_approved_parts() -> TestResult {
        let record = concluded()?;
        for field in ReviewField::ALL {
            let evidence = serde_json::to_value(record.review_evidence(&[field]))?;
            let parts = evidence.as_object().ok_or("object")?;
            let name = serde_json::to_value(field)?;
            let name = name.as_str().ok_or("name")?;
            let mut keys: Vec<_> = parts.keys().map(String::as_str).collect();
            keys.sort_unstable();
            let mut expected = vec!["contract", "withheld", name];
            expected.sort_unstable();
            assert_eq!(keys, expected);
            let withheld = evidence["withheld"].as_array().ok_or("list")?;
            assert_eq!(withheld.len(), ReviewField::ALL.len() - 1);
            assert!(!withheld.contains(&serde_json::json!(name)));
        }

        let whole = serde_json::to_string(&record.review_evidence(&ReviewField::ALL))?;
        for hidden in [
            FINDING,
            EPOCH,
            SENTINEL,
            "assistant-a",
            "\"node\"",
            "987",
            &record.id.to_string(),
            &row_digest().to_string(),
            &target().to_string(),
            &ContentDigest::of(b"finding").to_string(),
        ] {
            assert!(!whole.contains(hidden), "{hidden}");
        }
        let impact = serde_json::to_string(&record.review_evidence(&[ReviewField::Impact]))?;
        assert!(!impact.contains("exec"));
        Ok(())
    }

    #[test]
    fn the_first_opinion_needs_its_own_approval() -> TestResult {
        let record = concluded()?;
        let parts = &ReviewField::ALL[..5];
        let evidence = record.review_evidence(parts);
        assert_eq!(evidence.withheld, [ReviewField::Conclusion]);
        assert!(evidence.conclusion.is_none());
        let text = serde_json::to_string(&evidence)?;
        for hidden in [
            "triage_verdict",
            "operator_answer",
            "harmful_activity",
            "inconclusive",
            "allow_current",
            "freeze\"",
            "failed",
        ] {
            assert!(!text.contains(hidden), "{hidden}");
        }
        let receipts = evidence.receipts.ok_or("receipts")?;
        assert_eq!(receipts.rows.len(), 1);
        assert!(receipts.rows[0].confirmed_by_sample);

        let evidence = record.review_evidence(&ReviewField::ALL);
        assert!(evidence.withheld.is_empty());
        let conclusion = evidence.conclusion.ok_or("conclusion")?;
        assert_eq!(conclusion.hypotheses, [HypothesisKind::HarmfulActivity]);
        assert_eq!(conclusion.assessments, [assessment().result]);
        assert_eq!(
            conclusion.proposals,
            [AssignedOperation::EnforcementProposal {
                action: DefenseAction::Freeze
            }]
        );
        Ok(())
    }

    #[test]
    fn an_unobserved_control_reaches_the_reviewer_as_unknown() -> TestResult {
        let evidence = record()?.review_evidence(&[ReviewField::Containment]);
        let rows = evidence.containment.ok_or("containment")?;
        assert_eq!(rows.len(), 10);
        assert!(rows.iter().all(|row| row.state == DimensionState::Unknown));
        Ok(())
    }

    #[test]
    fn a_review_gets_stale_with_the_facts_only() -> TestResult {
        let mut record = record()?;
        record.reviews = vec![review(b"work")];
        record.revision += 1;
        assert!(!record.view(1_300).reviews[0].stale);
        record.facts.record += 1;
        assert!(record.view(1_300).reviews[0].stale);
        assert!(record.valid());
        Ok(())
    }

    #[test]
    fn an_assessment_is_complete_bounded_and_without_repetition() -> TestResult {
        assert!(assessment().valid());
        let changes: [fn(&mut IncidentAssessment); 11] = [
            |row| row.assistant.clear(),
            |row| row.processor.route.clear(),
            |row| row.usage.reserved_tokens = 0,
            |row| row.created_unix = 0,
            |row| row.result.hypotheses.clear(),
            |row| {
                let mut again = row.result.hypotheses[0].clone();
                again.supporting.clear();
                row.result.hypotheses.push(again);
            },
            |row| row.result.hypotheses[0].supporting = vec![EvidenceSource::FindingRecord; 2],
            |row| row.result.hypotheses[0].contradicting = vec![EvidenceSource::FindingRecord; 2],
            |row| row.result.counterevidence = vec![EvidenceSource::OperatorAnswer; 2],
            |row| row.result.uncertainty = vec![Uncertainty::SourceGap; 2],
            |row| {
                row.result.next_questions = vec![
                    AssessmentQuestion::ActivityExpected,
                    AssessmentQuestion::RecentChangeApproved,
                    AssessmentQuestion::TargetOwnerKnown,
                    AssessmentQuestion::SensorCoverageRestored,
                    AssessmentQuestion::ReceiptReconciled,
                ];
            },
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut row = assessment();
            change(&mut row);
            assert!(!row.valid(), "{index}");
        }

        let result = assessment().result;
        let (finding, answer) = (
            EvidenceSource::FindingRecord,
            EvidenceSource::OperatorAnswer,
        );
        assert!(result.cites(&[finding, answer]));
        assert!(!result.cites(&[finding]) && !result.cites(&[answer]));

        let whole = serde_json::to_value(&result)?;
        for field in [
            "assessment",
            "hypotheses",
            "counterevidence",
            "uncertainty",
            "next_questions",
        ] {
            let mut part = whole.clone();
            part.as_object_mut().ok_or("object")?.remove(field);
            assert!(serde_json::from_value::<SecurityAssessment>(part).is_err());
        }
        let mut more = whole;
        more["command"] = serde_json::json!("none");
        assert!(serde_json::from_value::<SecurityAssessment>(more).is_err());
        Ok(())
    }

    #[test]
    fn an_absent_observation_stays_unknown() -> TestResult {
        let mut record = record()?;
        assert!(
            record
                .dimensions()
                .iter()
                .all(|(_, state)| *state == DimensionState::Unknown)
        );
        record.containment = Some(sample());
        let states: Vec<_> = record
            .dimensions()
            .into_iter()
            .map(|(_, state)| state)
            .collect();
        assert_eq!(
            states[..5],
            [
                DimensionState::Applied,
                DimensionState::Applied,
                DimensionState::Unknown,
                DimensionState::Applied,
                DimensionState::NotApplied,
            ]
        );
        assert!(
            states[5..]
                .iter()
                .all(|state| *state == DimensionState::Unknown)
        );
        assert!(!record.impact().unknown_targets);
        record.occurrences[0].target = None;
        assert!(record.impact().unknown_targets);
        Ok(())
    }

    #[test]
    fn a_readback_needs_a_later_sample_of_every_aimed_state() {
        let mut live = sample();
        assert!(confirms(DefenseAction::Freeze, 1_199, &live));
        assert!(!confirms(DefenseAction::Freeze, 1_200, &live));
        assert!(!confirms(DefenseAction::IsolateNetwork, 1_199, &live));
        live.network_egress = Some(true);
        assert!(confirms(DefenseAction::IsolateNetwork, 1_199, &live));
        assert!(!confirms(DefenseAction::LiftIsolation, 1_199, &live));
        assert!(!confirms(DefenseAction::KillProcessTree, 1, &live));
        live.freeze_requested = Some(false);
        live.kernel_frozen = Some(false);
        // An unknown marker does not show a release.
        assert!(!confirms(DefenseAction::Thaw, 1_199, &live));
        live.warden_marker_present = Some(false);
        assert!(confirms(DefenseAction::Thaw, 1_199, &live));
    }

    #[test]
    fn the_containment_state_ignores_times_but_not_controls() {
        let first = sample();
        let mut later = first.clone();
        later.observed_unix += 5;
        later.network_observed_unix = Some(1_205);
        later.warden_hold_checked_unix = Some(1_205);
        assert_eq!(containment_state(&first), containment_state(&later));
        later.kernel_frozen = None;
        assert_ne!(containment_state(&first), containment_state(&later));
    }
}
