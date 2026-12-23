//! Context beside one assigned incident: the stored recommendation, its
//! evidence, past decisions and what the assistant has done so far. It is
//! read-only and never an answer, an approval or a preselection. No ticket,
//! id, target, boot or service epoch crosses, and no path, unit or job. Later
//! optional fields stay readable for an older reader.

use harw_types::dod_audit::DefenseAction;
use serde::{Deserialize, Deserializer, Serialize};

use super::super::containment_plan::AssignedContainment;
use super::super::{
    ApplicationEvent, FeedCursor, Snapshot, TriageAnswer,
    incident::{
        CandidateOperation, Consequence, DiagnosticCheck, EvidenceRef, EvidenceSource,
        IncidentPhase, MAX_CANDIDATE_EVIDENCE, MAX_CANDIDATE_SECS, RequiredApproval, Reversibility,
        SecurityAssessment, Uncertainty,
    },
};
use super::{AssignedIncident, AssignedReview, MAX_ASSIGNED_INCIDENTS, MAX_ASSIGNED_REVIEWS};

/// For the supporting and the contradicting list separately. One half is for
/// the current read, the other for what only the recommendation relied on.
pub const MAX_DETAIL_EVIDENCE: usize = 2 * MAX_CANDIDATE_EVIDENCE;
pub const MAX_PRIOR_DECISIONS: usize = 8;
pub const MAX_PRIOR_PREFERENCES: usize = 4;
pub const MAX_WORK_LINKS: usize = 4;
pub const MAX_WORK_CHECKS: usize = 4;
pub const MAX_WORK_EVIDENCE: usize = 8;
/// Leading digits of an alias, as in the list of activities.
pub const WORK_REFERENCE_CHARS: usize = 12;
/// As much as the name of a chosen processor can take.
const MAX_MODEL_BYTES: usize = 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AssignedIncidentDetail {
    /// Position of exactly one assignment in the same reply.
    pub incident: FeedCursor,
    /// When the host checked this, equal to the time of the snapshot.
    pub observed_unix: i64,
    pub candidate: AssignedCandidateState,
    pub evidence: AssignedEvidence,
    pub prior: AssignedPrior,
    /// Current gaps. Empty means that no gap is known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coverage: Vec<Uncertainty>,
    /// The current containment plan without its target. Absent when none is
    /// stored, current or granted, and on older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub containment: Option<AssignedContainment>,
    /// Second opinions on the stored recommendation. They change nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviews: Vec<AssignedReview>,
    /// What this assistant has stored about the incident. Absent on older
    /// hosts, which is unknown and not nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<Box<AssignedWork>>,
}

/// An unreadable record is not an empty one.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum AssignedCandidateState {
    NotGranted,
    Unreadable,
    NoneStored,
    Stored(Box<AssignedCandidate>),
}

/// The stored recommendation without its ticket, id or target.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AssignedCandidate {
    pub operation: AssignedOperation,
    pub consequence: Consequence,
    pub reversibility: Reversibility,
    pub approval: RequiredApproval,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncertainty: Vec<Uncertainty>,
    pub created_unix: i64,
    pub deadline_unix: i64,
    pub progress: CandidateProgress,
    /// Its facts or its deadline have moved on.
    pub stale: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum AssignedOperation {
    VerifyEvidence,
    ReconcileReceipt { action: DefenseAction },
    Classification,
    HumanQuestion,
    EnforcementProposal { action: DefenseAction },
}

impl From<&CandidateOperation> for AssignedOperation {
    /// Leaves out the ticket and the time of an original receipt.
    fn from(operation: &CandidateOperation) -> Self {
        match operation {
            CandidateOperation::Diagnostic {
                check: DiagnosticCheck::VerifyEvidence,
            } => Self::VerifyEvidence,
            CandidateOperation::Diagnostic {
                check: DiagnosticCheck::ReconcileReceipt { action, .. },
            } => Self::ReconcileReceipt { action: *action },
            CandidateOperation::Classification => Self::Classification,
            CandidateOperation::HumanQuestion { .. } => Self::HumanQuestion,
            CandidateOperation::EnforcementProposal { action } => {
                Self::EnforcementProposal { action: *action }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateProgress {
    Open,
    Underway,
    Completed,
    Verified,
    Failed,
    Uncertain,
}

impl From<IncidentPhase> for CandidateProgress {
    fn from(phase: IncidentPhase) -> Self {
        match phase {
            IncidentPhase::Proposed | IncidentPhase::AwaitingHuman => Self::Open,
            IncidentPhase::Admitted | IncidentPhase::Running => Self::Underway,
            IncidentPhase::Completed => Self::Completed,
            IncidentPhase::Verified => Self::Verified,
            IncidentPhase::Failed => Self::Failed,
            IncidentPhase::Uncertain => Self::Uncertain,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AssignedEvidence {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supporting: Vec<AssignedReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contradicting: Vec<AssignedReference>,
    /// This reader may not see operator answers. An empty contradicting list
    /// is then unknown, not zero.
    pub answers_withheld: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AssignedReference {
    pub reference: EvidenceRef,
    /// Only the stored recommendation relied on it. The current read does not
    /// confirm it.
    pub stale: bool,
}

/// Past decisions of the owner in comparable cases. Context only.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum AssignedPrior {
    NotGranted,
    NotComparable,
    Compared {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        decisions: Vec<PriorDecision>,
        /// Comparable decisions beyond the limit.
        #[serde(default)]
        omitted: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        preferences: Vec<ReviewedPreference>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PriorDecision {
    pub answer: TriageAnswer,
    pub decided_unix: i64,
    pub pinned: bool,
}

/// How the owner wants a case explained. None of these names an answer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewedPreference {
    EvidenceFirst,
    SummaryFirst,
    ExplainImpact,
    ExplainUncertainty,
}

/// Each part follows its own duty. None of them is a verdict or starts
/// anything.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AssignedWork {
    pub assessment: AssignedAssessmentState,
    pub links: AssignedLinks,
    pub checks: AssignedChecks,
    pub evidence: AssignedPreserved,
    pub analysis: AssignedAnalysis,
    pub recovery: AssignedRecovery,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum AssignedAssessmentState {
    NotGranted,
    Unreadable,
    NoneStored,
    Stored(Box<AssignedAssessment>),
}

/// The latest answer of the chosen model. It stays unconfirmed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AssignedAssessment {
    pub result: SecurityAssessment,
    pub model: String,
    pub created_unix: i64,
    /// The facts of the incident have moved on.
    pub stale: bool,
}

/// What the reader's own device did on this gateway around the finding.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum AssignedLinks {
    NotGranted,
    Unreadable,
    /// No entry. Whether there was anything to observe is unknown.
    NoneObserved,
    Linked {
        /// Newest first.
        rows: Vec<AssignedLink>,
        #[serde(default)]
        omitted: u32,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AssignedLink {
    pub kind: AssignedLinkKind,
    /// Short alias of the chat, terminal or work. It is not a locator.
    pub reference: String,
    pub event: ApplicationEvent,
    pub observed_unix: i64,
    /// False for the same chat or terminal as a certain one. The cause stays
    /// open.
    pub certain: bool,
    /// Earlier observations were lost.
    pub incomplete: bool,
    /// Whether the alias stems from the running gateway. An earlier one names
    /// nothing any more.
    pub current: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignedLinkKind {
    Session,
    Terminal,
    Work,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum AssignedChecks {
    NotGranted,
    Unreadable,
    NoneStored,
    Stored {
        /// Newest first.
        rows: Vec<AssignedCheck>,
        #[serde(default)]
        omitted: u32,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AssignedCheck {
    pub state: AssignedCheckState,
    pub started_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_unix: Option<i64>,
    /// The assistant proposes one recording. It needs its own approval.
    pub recording_proposed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignedCheckState {
    Running,
    Complete,
    Partial,
    NotAllowed,
    BudgetUsed,
    PermissionBusy,
    Withdrawn,
    OutcomeUnknown,
}

/// Snapshots in the sealed evidence store, without their content.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum AssignedPreserved {
    NotGranted,
    Unreadable,
    NoneStored,
    Stored {
        /// Newest first.
        rows: Vec<EvidenceRef>,
        #[serde(default)]
        omitted: u32,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum AssignedAnalysis {
    NotGranted,
    Unreadable,
    NoneStored,
    Reserved,
    Submitted,
    Finished {
        /// Whether a checked report exists. Absent when only its reference is
        /// left.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        succeeded: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reference: Option<EvidenceRef>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum AssignedRecovery {
    NotGranted,
    Unreadable,
    NoPlan,
    Planned(AssignedPlan),
    Recovered(AssignedPlan),
    /// Something changed after the last verification.
    Reopened(AssignedPlan),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AssignedPlan {
    pub revision: u64,
    pub steps: u32,
    pub done: u32,
    pub blockers: u32,
}

/// An unknown later value costs only its own detail, never the alert.
pub(in crate::dod) fn readable<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<AssignedIncidentDetail>, D::Error> {
    Ok(Vec::<serde_json::Value>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect())
}

fn distinct<T: PartialEq>(rows: &[T]) -> bool {
    rows.iter()
        .enumerate()
        .all(|(index, row)| !rows[..index].contains(row))
}

impl AssignedLink {
    fn valid(&self) -> bool {
        self.observed_unix > 0
            && self.reference.len() == WORK_REFERENCE_CHARS
            && self
                .reference
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    }
}

impl AssignedWork {
    /// Bounds and form only. A host leaves out work that is not valid, because
    /// it would otherwise cost every detail of the reply.
    #[must_use]
    pub fn valid(&self) -> bool {
        let assessment = match &self.assessment {
            AssignedAssessmentState::Stored(stored) => {
                stored.created_unix > 0
                    && !stored.model.is_empty()
                    && stored.model.len() <= MAX_MODEL_BYTES
                    && !stored.model.chars().any(char::is_control)
                    && stored.result.valid()
            }
            _ => true,
        };
        let links = match &self.links {
            AssignedLinks::Linked { rows, .. } => {
                (1..=MAX_WORK_LINKS).contains(&rows.len()) && rows.iter().all(AssignedLink::valid)
            }
            _ => true,
        };
        let checks = match &self.checks {
            AssignedChecks::Stored { rows, .. } => {
                (1..=MAX_WORK_CHECKS).contains(&rows.len())
                    && rows.iter().all(|row| {
                        row.started_unix > 0 && row.observed_unix.is_none_or(|at| at > 0)
                    })
            }
            _ => true,
        };
        let named = |row: &EvidenceRef, source: EvidenceSource| {
            row.source == source && row.observed_unix.is_none_or(|at| at > 0)
        };
        let evidence = match &self.evidence {
            AssignedPreserved::Stored { rows, .. } => {
                (1..=MAX_WORK_EVIDENCE).contains(&rows.len())
                    && rows
                        .iter()
                        .all(|row| named(row, EvidenceSource::PreservedSnapshot))
            }
            _ => true,
        };
        let analysis = match &self.analysis {
            AssignedAnalysis::Finished { reference, .. } => reference
                .as_ref()
                .is_none_or(|row| named(row, EvidenceSource::IsolatedAnalysis)),
            _ => true,
        };
        let recovery = match &self.recovery {
            AssignedRecovery::Planned(plan)
            | AssignedRecovery::Recovered(plan)
            | AssignedRecovery::Reopened(plan) => plan.revision > 0 && plan.done <= plan.steps,
            _ => true,
        };
        assessment && links && checks && evidence && analysis && recovery
    }
}

impl AssignedIncidentDetail {
    /// Whether this detail belongs to `row` of the same reply.
    #[must_use]
    pub fn describes(&self, row: &AssignedIncident) -> bool {
        self.incident.sequence == row.sequence && self.incident.instance == row.sentinel
    }

    fn bounded(&self) -> bool {
        let candidate = match &self.candidate {
            AssignedCandidateState::NotGranted
            | AssignedCandidateState::Unreadable
            | AssignedCandidateState::NoneStored => true,
            AssignedCandidateState::Stored(candidate) => {
                candidate.created_unix > 0
                    && candidate
                        .deadline_unix
                        .checked_sub(candidate.created_unix)
                        .is_some_and(|secs| (1..=MAX_CANDIDATE_SECS).contains(&secs))
                    && distinct(&candidate.uncertainty)
            }
        };
        let prior = match &self.prior {
            AssignedPrior::NotGranted | AssignedPrior::NotComparable => true,
            AssignedPrior::Compared {
                decisions,
                preferences,
                ..
            } => {
                decisions.len() <= MAX_PRIOR_DECISIONS
                    && preferences.len() <= MAX_PRIOR_PREFERENCES
                    && distinct(preferences)
            }
        };
        candidate
            && prior
            && self.evidence.supporting.len() <= MAX_DETAIL_EVIDENCE
            && self.evidence.contradicting.len() <= MAX_DETAIL_EVIDENCE
            && distinct(&self.coverage)
            && self
                .containment
                .as_ref()
                .is_none_or(AssignedContainment::valid)
            && self.reviews.len() <= MAX_ASSIGNED_REVIEWS
            && self.reviews.iter().all(AssignedReview::valid)
            && self.work.as_ref().is_none_or(|work| work.valid())
    }
}

/// Structure only. The terms are not compared with the operation, because a
/// newer host would otherwise hide its alerts from an older reader.
pub(super) fn valid(snapshot: &Snapshot) -> bool {
    let details = &snapshot.assigned_details;
    details.len() <= MAX_ASSIGNED_INCIDENTS
        && details.iter().enumerate().all(|(index, detail)| {
            detail.observed_unix == snapshot.as_of_unix
                && !details[..index]
                    .iter()
                    .any(|other| other.incident == detail.incident)
                && snapshot
                    .assignments
                    .iter()
                    .filter(|row| detail.describes(row))
                    .count()
                    == 1
                && detail.bounded()
        })
}

#[cfg(test)]
mod tests;
