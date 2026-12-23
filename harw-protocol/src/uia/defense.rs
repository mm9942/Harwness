//! Owner-reviewed terms under which one named assistant accompanies security
//! findings. No finding content, evidence, host path, credential, actor,
//! owner or tenant can enter a request, and it always concerns the selected
//! instance. Work on one finding only names its position in the export. What
//! the owner decides about learning may carry a short wording of its own and
//! names an answer of the same person only by the id of its receipt.
//! Mandatory High and Critical alerts and the human tickets are independent of
//! every field here. Answering tickets, enforcement and signing stay human
//! actions that no duty can name.

use std::num::NonZeroU64;

use harw_types::ImpactSeverity;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceId, AssistantInstanceRef, DefinitionRef, UiaProtocolError,
    automation::zone,
    is_safe_display_name,
    notebook2::{distinct, fresh, token},
    safe_text,
};
use crate::{
    dod::{TriageAnswer, incident::Uncertainty},
    endpoint::EndpointKind,
};

/// Earlier limit of an assignment. It no longer limits anything and is removed
/// together with its export.
pub const ASSISTANT_DEFENSE_HOURS: i64 = 24;
pub const ASSISTANT_DEFENSE_ASSIGNMENTS: usize = 16;
pub const ASSISTANT_DEFENSE_SCOPE_ROWS: usize = 16;
const CHOICE_RULES: usize = 64;
const CHOICE_ROWS: usize = 32;
const CHOICE_PROCESSORS: usize = 8;
const DAY_SECS: u32 = 86_400;
const DAY_MINUTES: u16 = 24 * 60;
/// Sources of one permission for checks.
pub const ASSISTANT_DEFENSE_CHECK_SOURCES: usize = 4;
/// An own wording of a lesson, in bytes.
pub const ASSISTANT_DEFENSE_WORDING_BYTES: usize = 240;
const LEARNED_OBSERVATIONS: usize = 12;
const LEARNED_LESSONS: usize = 6;
const LESSON_SOURCES: usize = 6;
const LEARNED_DECISIONS: usize = 32;
const LEARNED_ANSWERS: usize = 16;
const LEARNED_SUGGESTIONS: usize = 8;

/// Finding rule, class or source name, as in the signed findings export.
fn rule(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn rules_valid(rows: &[String], max: usize) -> bool {
    rows.len() <= max && rows.iter().all(|row| rule(row)) && distinct(rows)
}

/// Separately granted assistance. Observation needs no duty.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseDuty {
    Orient,
    Recommend,
    Analyze,
    Recover,
    Learn,
    Notify,
    Correlate,
    Diagnose,
    ChatEvidence,
    Custody,
}

/// Actions that always need a human outside of this assignment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantHumanAction {
    AnswerTickets,
    Enforce,
    Sign,
}

impl AssistantHumanAction {
    pub const ALL: [Self; 3] = [Self::AnswerTickets, Self::Enforce, Self::Sign];
}

/// Classes and sources are names offered by the host. They have no meaning
/// beyond the findings the host already shows to this owner.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseScope {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
    /// An empty list does not narrow the sources of the rules and classes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
}

impl AssistantDefenseScope {
    /// Bounded, distinct names and at least one rule or class.
    #[must_use]
    pub fn valid(&self) -> bool {
        (!self.rules.is_empty() || !self.classes.is_empty())
            && [&self.rules, &self.classes, &self.sources]
                .into_iter()
                .all(|rows| rules_valid(rows, ASSISTANT_DEFENSE_SCOPE_ROWS))
    }
}

/// Local minutes after midnight. The window may span midnight.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantQuietHours {
    pub time_zone: String,
    pub from_minute: u16,
    pub until_minute: u16,
}

/// Only limits optional messages of the assistant, never a mandatory alert.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseContact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet: Option<AssistantQuietHours>,
    pub min_interval_secs: u32,
    pub severity_floor: ImpactSeverity,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefensePolicy {
    pub cadence_secs: u32,
    pub max_runs: u16,
    /// Zero permits no model call at all.
    pub max_tokens: u32,
    pub concurrency: u8,
    pub contact: AssistantDefenseContact,
    /// None keeps the retention of the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_secs: Option<u32>,
}

impl AssistantDefensePolicy {
    /// Every limit lies within the range the host accepts.
    #[must_use]
    pub fn valid(&self) -> bool {
        (60..=DAY_SECS).contains(&self.cadence_secs)
            && (1..=288).contains(&self.max_runs)
            && (1..=4).contains(&self.concurrency)
            && self.contact.min_interval_secs <= DAY_SECS
            && self.contact.quiet.as_ref().is_none_or(|quiet| {
                zone(&quiet.time_zone)
                    && quiet.from_minute < DAY_MINUTES
                    && quiet.until_minute < DAY_MINUTES
                    && quiet.from_minute != quiet.until_minute
            })
    }
}

/// An approved model route and the place where the redacted summary goes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseProcessor {
    pub route: String,
    pub model: String,
    pub destination: String,
    pub revision: NonZeroU64,
}

impl AssistantDefenseProcessor {
    /// Bounded texts that are safe to display. Approves no route.
    #[must_use]
    pub fn valid(&self) -> bool {
        [&self.route, &self.model, &self.destination]
            .into_iter()
            .all(|text| safe_text(text, 256))
    }
}

/// A processor is usable only with a token budget.
fn terms_valid(
    scope: &AssistantDefenseScope,
    policy: Option<&AssistantDefensePolicy>,
    processor: Option<&AssistantDefenseProcessor>,
) -> bool {
    scope.valid()
        && policy.is_none_or(AssistantDefensePolicy::valid)
        && processor.is_none_or(|processor| {
            processor.valid() && policy.is_some_and(|policy| policy.max_tokens > 0)
        })
}

/// Effective duties of an assignment. An empty list is pure observation.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseGrant {
    pub revision: NonZeroU64,
    pub duties: Vec<AssistantDefenseDuty>,
    /// `Timestamp::MAX` means until revoked.
    pub expires_at: Timestamp,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseAssignment {
    pub id: String,
    pub revision: NonZeroU64,
    pub scope: AssistantDefenseScope,
    /// None for an older assignment of a single rule without stored limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<AssistantDefensePolicy>,
    /// None is local handling without any model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processor: Option<AssistantDefenseProcessor>,
    /// `Timestamp::MAX` means until revoked.
    pub expires_at: Timestamp,
    /// None gives the assistant no right on these findings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<AssistantDefenseGrant>,
}

impl AssistantDefenseAssignment {
    fn valid(&self) -> bool {
        token(&self.id)
            && terms_valid(&self.scope, self.policy.as_ref(), self.processor.as_ref())
            && self
                .grant
                .as_ref()
                .is_none_or(|grant| distinct(&grant.duties) && grant.expires_at <= self.expires_at)
    }

    /// An ended grant is not effective and must not be shown as one.
    fn effective(&self, checked_at: Timestamp) -> bool {
        self.grant
            .as_ref()
            .is_none_or(|grant| grant.expires_at > checked_at)
    }
}

/// Values the owner may select. Offering one approves nothing.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseChoices {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// Empty if only local handling is available.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub processors: Vec<AssistantDefenseProcessor>,
}

impl AssistantDefenseChoices {
    fn valid(&self) -> bool {
        rules_valid(&self.rules, CHOICE_RULES)
            && rules_valid(&self.classes, CHOICE_ROWS)
            && rules_valid(&self.sources, CHOICE_ROWS)
            && self.processors.len() <= CHOICE_PROCESSORS
            && self.processors.iter().all(AssistantDefenseProcessor::valid)
            && distinct(&self.processors)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseView {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<AssistantDefenseAssignment>,
    pub choices: AssistantDefenseChoices,
    /// Always exactly [`AssistantHumanAction::ALL`], so that no client can
    /// present a shortened list.
    pub human_only: Vec<AssistantHumanAction>,
}

impl AssistantDefenseView {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.assignments.len() <= ASSISTANT_DEFENSE_ASSIGNMENTS
            && self.assignments.iter().enumerate().all(|(index, row)| {
                row.valid()
                    && row.effective(checked_at)
                    && !self.assignments[..index]
                        .iter()
                        .any(|other| other.id == row.id)
            })
            && self.choices.valid()
            && self.human_only == AssistantHumanAction::ALL
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantDefenseChange {
    /// Create or replace the terms. Earlier duties always end with it.
    Assign {
        /// None exactly for a new assignment with `expected` zero.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        expected: u64,
        scope: AssistantDefenseScope,
        policy: AssistantDefensePolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        processor: Option<AssistantDefenseProcessor>,
        /// Always stated. `Timestamp::MAX` means until revoked.
        expires_at: Timestamp,
    },
    /// Replaces all duties of the exact assignment revision.
    Grant {
        id: String,
        expected: u64,
        duties: Vec<AssistantDefenseDuty>,
        /// Always stated and never after the end of the assignment.
        /// `Timestamp::MAX` means until revoked.
        expires_at: Timestamp,
    },
    Revoke {
        id: String,
        expected: u64,
    },
    Unassign {
        id: String,
        expected: u64,
    },
}

impl AssistantDefenseChange {
    fn valid(&self) -> bool {
        let current = |expected: &u64| (1..u64::MAX).contains(expected);
        match self {
            Self::Assign {
                id,
                expected,
                scope,
                policy,
                processor,
                ..
            } => {
                id.is_none() == (*expected == 0)
                    && *expected != u64::MAX
                    && id.as_deref().is_none_or(token)
                    && terms_valid(scope, Some(policy), processor.as_ref())
            }
            Self::Grant {
                id,
                expected,
                duties,
                ..
            } => token(id) && current(expected) && distinct(duties),
            Self::Revoke { id, expected } | Self::Unassign { id, expected } => {
                token(id) && current(expected)
            }
        }
    }

    fn ends_at(&self) -> Option<Timestamp> {
        match self {
            Self::Assign { expires_at, .. } | Self::Grant { expires_at, .. } => Some(*expires_at),
            Self::Revoke { .. } | Self::Unassign { .. } => None,
        }
    }

    fn applied(&self, row: Option<&AssistantDefenseAssignment>) -> bool {
        match (self, row) {
            (
                Self::Assign {
                    id,
                    expected,
                    scope,
                    policy,
                    processor,
                    expires_at,
                },
                Some(row),
            ) => {
                id.as_ref().is_none_or(|id| *id == row.id)
                    && row.revision.get() > *expected
                    && row.scope == *scope
                    && row.policy.as_ref() == Some(policy)
                    && row.processor == *processor
                    && row.expires_at == *expires_at
                    && row.grant.is_none()
            }
            (
                Self::Grant {
                    id,
                    expected,
                    duties,
                    expires_at,
                },
                Some(row),
            ) => {
                row.id == *id
                    && row.revision.get() > *expected
                    && row.grant.as_ref().is_some_and(|grant| {
                        grant.expires_at == *expires_at
                            && grant.duties.len() == duties.len()
                            && duties.iter().all(|duty| grant.duties.contains(duty))
                    })
            }
            (Self::Revoke { id, expected }, Some(row)) => {
                row.id == *id && row.revision.get() > *expected && row.grant.is_none()
            }
            (Self::Unassign { .. }, None) => true,
            _ => false,
        }
    }
}

/// Lower case, as in the signed findings export.
fn uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            14 => byte == b'4',
            19 => matches!(byte, b'8' | b'9' | b'a' | b'b'),
            _ => byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'),
        })
}

/// What a snapshot may hold. Journals and files stay with the local command.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseEvidence {
    FindingRecord,
    DefenseAudit,
}

/// Work which the owner can also start with the local command. Each kind needs
/// its duty, and none of them changes a target.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantDefenseWorkKind {
    Assess {},
    Recommend {},
    Analyze {},
    Collect {
        evidence: AssistantDefenseEvidence,
    },
    /// By another assistant of the owner, without the first opinion.
    SecondReview {
        reviewer: AssistantInstanceId,
        max_tokens: u32,
        wall_secs: u32,
    },
}

/// One kind of work on exactly one finding of an assignment.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseWork {
    /// The assignment and its shown revision.
    pub id: String,
    pub expected: NonZeroU64,
    pub finding_id: String,
    pub sentinel: String,
    pub sequence: u64,
    pub record_digest: String,
    pub kind: AssistantDefenseWorkKind,
}

impl AssistantDefenseWork {
    /// Form and bounds only. It says nothing about a right.
    #[must_use]
    pub fn valid(&self) -> bool {
        let kind = match &self.kind {
            AssistantDefenseWorkKind::SecondReview {
                max_tokens,
                wall_secs,
                ..
            } => (2048..=100_000).contains(max_tokens) && (10..=3600).contains(wall_secs),
            AssistantDefenseWorkKind::Assess {}
            | AssistantDefenseWorkKind::Recommend {}
            | AssistantDefenseWorkKind::Analyze {}
            | AssistantDefenseWorkKind::Collect { .. } => true,
        };
        kind && token(&self.id)
            && self.expected != NonZeroU64::MAX
            && uuid(&self.finding_id)
            && uuid(&self.sentinel)
            && self.sequence > 0
            && token(&self.record_digest)
    }
}

/// How far requested work is. It never tells what came out of it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseWorkState {
    /// Waits for the limits of the assignment, at most for a short time.
    Queued,
    Running,
    /// Ended. The result is part of the finding.
    Done,
    /// It certainly did not begin.
    NotStarted,
    /// The assignment, its duty or the finding does not allow it any more.
    Refused,
    /// Begun without a known end. It is never repeated by itself.
    Unknown,
}

/// What checks may begin by themselves, inside one existing diagnostic
/// permission. It never creates or widens that permission.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseCheckLimits {
    /// Exact revision of the diagnostic permission.
    pub permission: NonZeroU64,
    /// Positions of its sources, starting with 1.
    pub sources: Vec<u8>,
    pub session: bool,
    pub status: bool,
    pub progress: bool,
    /// Single reads of one check.
    pub max_queries: u32,
    pub max_secs: u16,
    /// Checks within 24 hours.
    pub budget: u16,
    /// Every recording still needs its own unused approval.
    pub capture: bool,
    /// Leave a proposal when a check would go beyond this.
    pub escalate: bool,
}

fn position(value: u8) -> bool {
    (1..=ASSISTANT_DEFENSE_CHECK_SOURCES).contains(&usize::from(value))
}

impl AssistantDefenseCheckLimits {
    /// Form and bounds only. It says nothing about a permission.
    #[must_use]
    pub fn valid(&self) -> bool {
        (1..=ASSISTANT_DEFENSE_CHECK_SOURCES).contains(&self.sources.len())
            && self.sources.iter().all(|row| position(*row))
            && distinct(&self.sources)
            && (self.session || self.status || self.progress)
            && (1..=12).contains(&self.max_queries)
            && (20..=90).contains(&self.max_secs)
            && (1..=24).contains(&self.budget)
    }
}

/// What can be learned from the owner's own decisions and stored incidents.
/// Each field is off until the owner enables it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseField {
    DecisionPattern,
    WorkingStyle,
    ReviewFocus,
    Limitation,
    IncidentLesson,
    PolicyImprovement,
}

impl AssistantDefenseField {
    pub const ALL: [Self; 6] = [
        Self::DecisionPattern,
        Self::WorkingStyle,
        Self::ReviewFocus,
        Self::Limitation,
        Self::IncidentLesson,
        Self::PolicyImprovement,
    ];

    /// Whether this field holds lessons instead of observations.
    #[must_use]
    pub fn holds_lessons(self) -> bool {
        match self {
            Self::Limitation | Self::IncidentLesson | Self::PolicyImprovement => true,
            Self::DecisionPattern | Self::WorkingStyle | Self::ReviewFocus => false,
        }
    }

    #[must_use]
    pub fn accepts(self, value: AssistantDefenseFieldValue) -> bool {
        use AssistantDefenseFieldValue as V;
        matches!(
            (self, value),
            (Self::DecisionPattern, V::Observed | V::OneOff)
                | (Self::WorkingStyle, V::SummaryFirst | V::EvidenceFirst)
                | (Self::ReviewFocus, V::ExplainUncertainty | V::ExplainImpact)
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseFieldValue {
    Observed,
    /// The decision is no example for others.
    OneOff,
    SummaryFirst,
    EvidenceFirst,
    ExplainUncertainty,
    ExplainImpact,
}

/// How a stored decision may be shown again. It is never an answer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseDecisionUse {
    Normal,
    Pin,
    Ignore,
    Forget,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantDefenseControlKind {
    AllowChecks {
        limits: AssistantDefenseCheckLimits,
    },
    WithdrawChecks {},
    EnableField {
        field: AssistantDefenseField,
    },
    /// Also removes what the field holds.
    DisableField {
        field: AssistantDefenseField,
    },
    PinField {
        field: AssistantDefenseField,
    },
    UnpinField {
        field: AssistantDefenseField,
    },
    ClearField {
        field: AssistantDefenseField,
    },
    /// Sets or corrects one observation about an already stored decision.
    Observe {
        receipt: String,
        field: AssistantDefenseField,
        value: AssistantDefenseFieldValue,
        /// The shown observation of the same decision, if there is one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<String>,
    },
    AcceptLesson {
        incident: String,
        candidate: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wording: Option<String>,
    },
    DeclineLesson {
        incident: String,
        candidate: String,
    },
    /// None takes the own wording back.
    RewordLesson {
        lesson: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wording: Option<String>,
    },
    RemoveLesson {
        lesson: String,
    },
    UseDecision {
        receipt: String,
        usage: AssistantDefenseDecisionUse,
    },
    /// Stores one own answer as a decision to learn from. Answering a question
    /// never does this by itself.
    LearnAnswer {
        receipt: String,
    },
}

fn wording(value: Option<&str>) -> bool {
    value.is_none_or(|text| {
        (1..=ASSISTANT_DEFENSE_WORDING_BYTES).contains(&text.len())
            && text.trim() == text
            && !text.chars().any(char::is_control)
    })
}

impl AssistantDefenseControlKind {
    fn valid(&self) -> bool {
        match self {
            Self::AllowChecks { limits } => limits.valid(),
            Self::WithdrawChecks {}
            | Self::EnableField { .. }
            | Self::DisableField { .. }
            | Self::PinField { .. }
            | Self::UnpinField { .. }
            | Self::ClearField { .. } => true,
            Self::Observe {
                receipt,
                field,
                value,
                replaces,
            } => uuid(receipt) && field.accepts(*value) && replaces.as_deref().is_none_or(token),
            Self::AcceptLesson {
                incident,
                candidate,
                wording: text,
            } => token(incident) && token(candidate) && wording(text.as_deref()),
            Self::DeclineLesson {
                incident,
                candidate,
            } => token(incident) && token(candidate),
            Self::RewordLesson {
                lesson,
                wording: text,
            } => token(lesson) && wording(text.as_deref()),
            Self::RemoveLesson { lesson } => token(lesson),
            Self::UseDecision { receipt, .. } | Self::LearnAnswer { receipt } => uuid(receipt),
        }
    }

    /// Whether it only takes something back. This stays possible without a
    /// live right or a verified source of findings.
    #[must_use]
    pub fn shrinks(&self) -> bool {
        match self {
            Self::WithdrawChecks {}
            | Self::DisableField { .. }
            | Self::ClearField { .. }
            | Self::RemoveLesson { .. }
            | Self::UseDecision {
                usage: AssistantDefenseDecisionUse::Forget,
                ..
            } => true,
            Self::AllowChecks { .. }
            | Self::EnableField { .. }
            | Self::PinField { .. }
            | Self::UnpinField { .. }
            | Self::Observe { .. }
            | Self::AcceptLesson { .. }
            | Self::DeclineLesson { .. }
            | Self::RewordLesson { .. }
            | Self::UseDecision { .. }
            | Self::LearnAnswer { .. } => false,
        }
    }
}

/// One change of the checks or of what was learned, for exactly the shown
/// revision of the assignment.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseControl {
    pub id: String,
    pub expected: NonZeroU64,
    pub kind: AssistantDefenseControlKind,
}

impl AssistantDefenseControl {
    /// Form and bounds only. It says nothing about a right.
    #[must_use]
    pub fn valid(&self) -> bool {
        token(&self.id) && self.expected != NonZeroU64::MAX && self.kind.valid()
    }
}

/// Why something is not possible now. It names no host detail.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseMissing {
    /// The assignment has no stored limits.
    Limits,
    DiagnoseDuty,
    LearnDuty,
    /// There is no diagnostic permission. Only the server command gives one.
    DiagnosticPermission,
    /// The diagnostic permission has another revision now.
    PermissionChanged,
    PermissionEnded,
    SourceNotPermitted,
    ReadNotPermitted,
    CaptureNotPermitted,
    /// The chosen reads need more than the limit of one check.
    QueryLimit,
    /// The assignment belongs to another device of this owner.
    OtherDevice,
    FieldNotEnabled,
    FieldAlreadyEnabled,
    FieldPinned,
    FieldFull,
    /// Only the leading rule of an assignment can learn.
    LeadingRuleOnly,
    /// An assignment for single sensors gives no lessons.
    SingleSensors,
    /// This device has no right to answer questions.
    AnswerRight,
    /// The answer is not provably an own one about a current finding.
    AnswerUnknown,
    /// The protection data of the server cannot be verified now.
    ProtectionSource,
    StoreUnreadable,
    StoreFull,
    Unchanged,
}

const MISSING_REASONS: usize = 23;

fn reasons_valid(rows: &[AssistantDefenseMissing]) -> bool {
    rows.len() <= MISSING_REASONS && distinct(rows)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseChecksState {
    NotAllowed,
    Allowed,
    /// Given once, but a later change or its end took it away.
    Ended,
    Unknown,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseCurrentChecks {
    pub limits: AssistantDefenseCheckLimits,
    /// None lasts until it is withdrawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Timestamp>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseCheckSource {
    pub position: u8,
    pub kind: EndpointKind,
    /// None if the stored name cannot be shown safely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// The diagnostic permission from which the owner can choose.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefensePermittedChecks {
    pub revision: NonZeroU64,
    pub sources: Vec<AssistantDefenseCheckSource>,
    pub session: bool,
    pub status: bool,
    pub progress: bool,
    /// Whether an unused approval for one recording exists.
    pub capture: bool,
    /// None lasts until it is withdrawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Timestamp>,
}

impl AssistantDefensePermittedChecks {
    fn valid(&self) -> bool {
        let sources = &self.sources;
        (1..=ASSISTANT_DEFENSE_CHECK_SOURCES).contains(&sources.len())
            && sources.iter().enumerate().all(|(index, row)| {
                position(row.position)
                    && row.display_name.as_deref().is_none_or(is_safe_display_name)
                    && sources[..index]
                        .iter()
                        .all(|other| other.position != row.position)
            })
    }
}

/// A snapshot. Every check still asks for its permission before each read.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseChecks {
    pub state: AssistantDefenseChecksState,
    /// Exactly while the state is allowed or ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<AssistantDefenseCurrentChecks>,
    /// None if there is none or it is unknown. `missing` tells which.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permitted: Option<AssistantDefensePermittedChecks>,
    /// None is unknown, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_24h: Option<u32>,
    /// What stands against allowing checks now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<AssistantDefenseMissing>,
}

impl AssistantDefenseChecks {
    fn valid(&self) -> bool {
        use AssistantDefenseChecksState as S;
        let stored = matches!(self.state, S::Allowed | S::Ended);
        self.current.is_some() == stored
            && self.current.as_ref().is_none_or(|row| row.limits.valid())
            && self
                .permitted
                .as_ref()
                .is_none_or(AssistantDefensePermittedChecks::valid)
            && (self.state != S::Unknown || self.started_24h.is_none())
            && reasons_valid(&self.missing)
    }
}

/// The closed set of lessons. A client has its own text for each of them.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantDefenseLessonKind {
    KnownGap { gap: Uncertainty },
    FalseAlarm {},
    LateCoverage {},
    RecoveryHeld {},
    RecoveryReopened {},
    ReviewRule {},
    ImproveCoverage {},
    CheckRecovery {},
}

impl AssistantDefenseLessonKind {
    /// The only field that can hold it.
    #[must_use]
    pub fn field(self) -> AssistantDefenseField {
        match self {
            Self::KnownGap { .. } => AssistantDefenseField::Limitation,
            Self::FalseAlarm {}
            | Self::LateCoverage {}
            | Self::RecoveryHeld {}
            | Self::RecoveryReopened {} => AssistantDefenseField::IncidentLesson,
            Self::ReviewRule {} | Self::ImproveCoverage {} | Self::CheckRecovery {} => {
                AssistantDefenseField::PolicyImprovement
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseLessonOrigin {
    OperatorDecision,
    SensorCoverage,
    Proposal,
    DefenseReceipt,
    Assessment,
    SecondOpinion,
    RecoveryPlan,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseConfidence {
    ConflictingEvidence,
    SingleIncident,
    RepeatedObservation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseLessonSource {
    pub origin: AssistantDefenseLessonOrigin,
    /// None when the entry names no time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_unix: Option<i64>,
}

/// Where a lesson comes from. An own wording of the owner stays on the host.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseLesson {
    pub id: String,
    pub incident: String,
    pub lesson: AssistantDefenseLessonKind,
    pub sources: Vec<AssistantDefenseLessonSource>,
    pub conflicts: Vec<AssistantDefenseLessonSource>,
    /// More sources or conflicts exist than are listed.
    pub incomplete: bool,
    pub confidence: AssistantDefenseConfidence,
    pub own_text: bool,
}

impl AssistantDefenseLesson {
    fn valid(&self) -> bool {
        token(&self.id)
            && token(&self.incident)
            && (1..=LESSON_SOURCES).contains(&self.sources.len())
            && self.conflicts.len() <= LESSON_SOURCES
    }
}

fn lessons_valid<'l>(rows: impl Iterator<Item = &'l AssistantDefenseLesson> + Clone) -> bool {
    rows.clone()
        .enumerate()
        .all(|(index, row)| row.valid() && rows.clone().take(index).all(|other| other.id != row.id))
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseObservation {
    pub id: String,
    pub value: AssistantDefenseFieldValue,
    /// The own answer it belongs to.
    pub receipt: String,
    pub decided_unix: i64,
}

/// One enabled field. A field which is not listed is off.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseLearnedField {
    pub field: AssistantDefenseField,
    /// False after its end.
    pub active: bool,
    pub pinned: bool,
    /// None lasts until it is withdrawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Timestamp>,
    /// None while they cannot be shown, never an empty list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observations: Option<Vec<AssistantDefenseObservation>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lessons: Option<Vec<AssistantDefenseLesson>>,
}

impl AssistantDefenseLearnedField {
    fn valid(&self) -> bool {
        let lessons = self.field.holds_lessons();
        self.observations.as_ref().is_none_or(|rows| {
            rows.len() <= LEARNED_OBSERVATIONS
                && (rows.is_empty() || !lessons)
                && rows.iter().enumerate().all(|(index, row)| {
                    token(&row.id)
                        && uuid(&row.receipt)
                        && row.decided_unix > 0
                        && self.field.accepts(row.value)
                        && rows[..index]
                            .iter()
                            .all(|other| other.id != row.id && other.receipt != row.receipt)
                })
        }) && self.lessons.as_ref().is_none_or(|rows| {
            rows.len() <= LEARNED_LESSONS
                && rows.iter().all(|row| row.lesson.field() == self.field)
                && lessons_valid(rows.iter())
        })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseDecision {
    pub receipt: String,
    pub answer: TriageAnswer,
    pub decided_unix: i64,
    pub usage: AssistantDefenseDecisionUse,
    /// A note of the owner exists. Its text stays on the host.
    pub own_text: bool,
}

/// An own answer from which nothing was learned.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseAnswer {
    pub receipt: String,
    pub answer: TriageAnswer,
    pub decided_unix: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantDefenseSuggestionState {
    Open,
    /// It supports an accepted lesson with other sources.
    UpdatesAccepted,
    Declined,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseSuggestion {
    pub state: AssistantDefenseSuggestionState,
    pub lesson: AssistantDefenseLesson,
}

/// Everything learned under one assignment. Nothing here answers a question or
/// acts, and each list is None while it is unknown or not shown.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseLearning {
    pub fields: Vec<AssistantDefenseLearnedField>,
    /// Only decisions of the person behind this device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decisions: Option<Vec<AssistantDefenseDecision>>,
    /// Own recent answers without a stored decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<Vec<AssistantDefenseAnswer>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestions: Option<Vec<AssistantDefenseSuggestion>>,
    /// Suggestions which found no room.
    #[serde(default)]
    pub omitted: u32,
    /// Decisions are stored which are not proved to be own ones. They are not
    /// shown.
    pub others_hidden: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<AssistantDefenseMissing>,
}

impl AssistantDefenseLearning {
    fn valid(&self) -> bool {
        let fields = &self.fields;
        let decisions = self.decisions.as_deref().unwrap_or_default();
        let answers = self.answers.as_deref().unwrap_or_default();
        let suggestions = self.suggestions.as_deref().unwrap_or_default();
        fields.len() <= AssistantDefenseField::ALL.len()
            && fields.iter().enumerate().all(|(index, row)| {
                row.valid() && fields[..index].iter().all(|other| other.field != row.field)
            })
            && decisions.len() <= LEARNED_DECISIONS
            && decisions.iter().enumerate().all(|(index, row)| {
                uuid(&row.receipt)
                    && row.decided_unix > 0
                    && row.usage != AssistantDefenseDecisionUse::Forget
                    && decisions[..index]
                        .iter()
                        .all(|other| other.receipt != row.receipt)
            })
            && answers.len() <= LEARNED_ANSWERS
            && answers.iter().enumerate().all(|(index, row)| {
                uuid(&row.receipt)
                    && row.decided_unix > 0
                    && answers[..index]
                        .iter()
                        .all(|other| other.receipt != row.receipt)
                    && decisions.iter().all(|other| other.receipt != row.receipt)
            })
            && suggestions.len() <= LEARNED_SUGGESTIONS
            && suggestions.iter().all(|row| !row.lesson.own_text)
            && lessons_valid(suggestions.iter().map(|row| &row.lesson))
            && (self.suggestions.is_some() || self.omitted == 0)
            && reasons_valid(&self.missing)
    }
}

// Braces on variants without data make serde refuse unknown fields there
// too. A plain unit variant of a tagged enum silently ignores them.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantDefenseAction {
    Inspect {},
    Preview {
        change: AssistantDefenseChange,
    },
    /// Repeats the exact previewed change.
    Apply {
        change: AssistantDefenseChange,
        review: String,
        review_until: Timestamp,
    },
    /// Prepares work on one finding, or tells the state of the same open work.
    Ask {
        work: AssistantDefenseWork,
    },
    /// Repeats the exact prepared work. Sent again it only tells the state.
    Start {
        work: AssistantDefenseWork,
        review: String,
        review_until: Timestamp,
    },
    /// The checks which may begin by themselves, and what they could use.
    Checks {
        id: String,
        expected: NonZeroU64,
    },
    /// What was learned under one assignment.
    Learning {
        id: String,
        expected: NonZeroU64,
    },
    /// Shows what a control would change. It writes nothing.
    Propose {
        control: AssistantDefenseControl,
    },
    /// Repeats the exact proposed control.
    Settle {
        control: AssistantDefenseControl,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantDefenseAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(
            self,
            Self::Apply { .. } | Self::Start { .. } | Self::Settle { .. }
        )
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtained by an Inspect, then bound to every other action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantDefenseAction,
}

impl AssistantDefenseRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantDefenseAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let bound = self.sharing_revision.is_some();
        let valid = match &self.action {
            A::Inspect {} => true,
            A::Preview { change } => bound && change.valid(),
            A::Apply { change, review, .. } => bound && change.valid() && token(review),
            A::Ask { work } => bound && work.valid(),
            A::Start { work, review, .. } => bound && work.valid() && token(review),
            A::Checks { id, expected } | A::Learning { id, expected } => {
                bound && token(id) && *expected != NonZeroU64::MAX
            }
            A::Propose { control } => bound && control.valid(),
            A::Settle {
                control, review, ..
            } => bound && control.valid() && token(review),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantDefenseResult {
    View {
        view: Box<AssistantDefenseView>,
    },
    Review {
        review: String,
        review_until: Timestamp,
    },
    Applied {
        /// The stored assignment. None exactly after `Unassign`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assignment: Option<Box<AssistantDefenseAssignment>>,
        replay: bool,
    },
    /// Another assistant of this owner already covers part of the scope.
    Overlap {
        instance: AssistantInstanceId,
        display_name: String,
    },
    /// Only for requested work.
    Work {
        state: AssistantDefenseWorkState,
    },
    /// Only for `Checks`.
    Checks {
        checks: Box<AssistantDefenseChecks>,
    },
    /// Only for `Learning`.
    Learning {
        learning: Box<AssistantDefenseLearning>,
    },
    /// Only for `Propose`.
    Proposed {
        review: String,
        review_until: Timestamp,
        /// End of what it would allow. None has no end of its own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<Timestamp>,
        /// Something stored would be replaced.
        replaces: bool,
        /// Stored observations and lessons that would go away.
        removed: u16,
    },
    /// Only for `Settle`.
    Settled {
        replay: bool,
    },
    /// Only for `Propose` and `Settle`. Nothing was changed.
    Missing {
        reasons: Vec<AssistantDefenseMissing>,
    },
    Conflict {},
    Protected {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantDefenseReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    /// End of this reply, at most one review window after the check.
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantDefenseResult,
}

impl AssistantDefenseReply {
    pub fn validate_for(&self, request: &AssistantDefenseRequest) -> Result<(), UiaProtocolError> {
        use AssistantDefenseAction as A;
        use AssistantDefenseResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || !fresh(self.expires_at, self.checked_at)
            || (!matches!(request.action, A::Inspect {}) && !self.writable)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (A::Inspect {}, R::View { view }) => view.valid(self.checked_at),
            (
                A::Preview { change },
                R::Review {
                    review,
                    review_until,
                },
            ) => {
                token(review)
                    && fresh(*review_until, self.checked_at)
                    && *review_until <= self.expires_at
                    && change.ends_at().is_none_or(|end| end > self.checked_at)
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::Applied { assignment, replay },
            ) => {
                let row = assignment.as_deref();
                row.is_none_or(|row| row.valid() && (*replay || row.effective(self.checked_at)))
                    && change.applied(row)
                    && (*replay || fresh(*review_until, self.checked_at))
            }
            (
                A::Preview { change } | A::Apply { change, .. },
                R::Overlap {
                    instance,
                    display_name,
                },
            ) => {
                matches!(change, AssistantDefenseChange::Assign { .. })
                    && *instance != self.instance.key.instance_id
                    && is_safe_display_name(display_name)
            }
            (
                A::Ask { .. },
                R::Review {
                    review,
                    review_until,
                },
            ) => {
                token(review)
                    && fresh(*review_until, self.checked_at)
                    && *review_until <= self.expires_at
            }
            (A::Ask { .. } | A::Start { .. }, R::Work { .. }) => true,
            (A::Checks { .. }, R::Checks { checks }) => checks.valid(),
            (A::Learning { .. }, R::Learning { learning }) => learning.valid(),
            (
                A::Propose { .. },
                R::Proposed {
                    review,
                    review_until,
                    until,
                    ..
                },
            ) => {
                token(review)
                    && fresh(*review_until, self.checked_at)
                    && *review_until <= self.expires_at
                    && until.is_none_or(|end| end > self.checked_at)
            }
            (A::Settle { review_until, .. }, R::Settled { replay }) => {
                *replay || fresh(*review_until, self.checked_at)
            }
            (A::Propose { .. } | A::Settle { .. }, R::Missing { reasons }) => {
                !reasons.is_empty() && reasons_valid(reasons)
            }
            (
                A::Preview { .. }
                | A::Apply { .. }
                | A::Ask { .. }
                | A::Start { .. }
                | A::Checks { .. }
                | A::Learning { .. }
                | A::Propose { .. }
                | A::Settle { .. },
                R::Conflict {} | R::Protected {},
            ) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const DAY: i64 = 86_400;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn select(action: AssistantDefenseAction) -> TestResult<AssistantDefenseRequest> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "sharing_revision":7, "action":action
        }))?)
    }

    fn result(
        request: &AssistantDefenseRequest,
        result: AssistantDefenseResult,
    ) -> TestResult<AssistantDefenseReply> {
        Ok(AssistantDefenseReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: at(90)?,
            writable: true,
            result,
        })
    }

    fn scope() -> AssistantDefenseScope {
        AssistantDefenseScope {
            rules: vec!["ssh.bruteforce".into()],
            classes: vec!["network".into()],
            sources: vec![],
        }
    }

    fn policy() -> AssistantDefensePolicy {
        AssistantDefensePolicy {
            cadence_secs: 300,
            max_runs: 24,
            max_tokens: 0,
            concurrency: 1,
            contact: AssistantDefenseContact {
                quiet: Some(AssistantQuietHours {
                    time_zone: "Europe/Berlin".into(),
                    from_minute: 1320,
                    until_minute: 420,
                }),
                min_interval_secs: 3600,
                severity_floor: ImpactSeverity::Medium,
            },
            retain_secs: None,
        }
    }

    fn processor() -> AssistantDefenseProcessor {
        AssistantDefenseProcessor {
            route: "security".into(),
            model: "local model".into(),
            destination: "this host".into(),
            revision: NonZeroU64::MIN,
        }
    }

    fn assign(expires: i64) -> TestResult<AssistantDefenseChange> {
        Ok(AssistantDefenseChange::Assign {
            id: None,
            expected: 0,
            scope: scope(),
            policy: policy(),
            processor: None,
            expires_at: at(expires)?,
        })
    }

    fn assignment() -> TestResult<AssistantDefenseAssignment> {
        Ok(AssistantDefenseAssignment {
            id: "ef".repeat(32),
            revision: NonZeroU64::MIN,
            scope: scope(),
            policy: Some(policy()),
            processor: None,
            expires_at: at(DAY)?,
            grant: None,
        })
    }

    fn view(row: AssistantDefenseAssignment) -> AssistantDefenseView {
        AssistantDefenseView {
            assignments: vec![row],
            choices: AssistantDefenseChoices {
                rules: vec!["ssh.bruteforce".into()],
                classes: vec![],
                sources: vec![],
                processors: vec![processor()],
            },
            human_only: AssistantHumanAction::ALL.to_vec(),
        }
    }

    #[test]
    fn assignment_is_bound_to_scope_revisions_and_review() -> TestResult {
        let request = select(AssistantDefenseAction::Apply {
            change: assign(DAY)?,
            review: "cd".repeat(32),
            review_until: at(90)?,
        })?;
        let applied = |row, replay| AssistantDefenseResult::Applied {
            assignment: Some(Box::new(row)),
            replay,
        };
        let answer = result(&request, applied(assignment()?, false))?;
        answer.validate_for(&request)?;
        let copy: AssistantDefenseRequest =
            serde_json::from_str(&serde_json::to_string(&request)?)?;
        assert!(copy == request);
        let copy: AssistantDefenseReply = serde_json::from_str(&serde_json::to_string(&answer)?)?;
        assert!(copy == answer);

        for field in ["actor", "owner", "tenant", "path", "capability"] {
            for pointer in [
                "",
                "/action",
                "/action/change",
                "/action/change/scope",
                "/action/change/policy",
            ] {
                let mut injected = json!(request);
                injected.pointer_mut(pointer).ok_or("object")?[field] = json!("other");
                assert!(serde_json::from_value::<AssistantDefenseRequest>(injected).is_err());
            }
        }
        let injected = json!({"kind":"inspect","tenant":"other"});
        assert!(serde_json::from_value::<AssistantDefenseAction>(injected).is_err());

        let mut unbound = request.clone();
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        unbound.action = AssistantDefenseAction::Inspect {};
        unbound.validate()?;
        for field in ["config_revision", "grant_revision", "sharing_revision"] {
            let mut wrong = json!(answer);
            wrong[field] = json!(99);
            assert!(
                serde_json::from_value::<AssistantDefenseReply>(wrong)?
                    .validate_for(&request)
                    .is_err()
            );
        }
        let mut wrong = answer.clone();
        wrong.instance.key.scope.user_id = "other".into();
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.writable = false;
        assert!(wrong.validate_for(&request).is_err());
        for review in ["c".repeat(63), "CD".repeat(32)] {
            let bad = select(AssistantDefenseAction::Apply {
                change: assign(DAY)?,
                review,
                review_until: at(90)?,
            })?;
            assert!(bad.validate().is_err());
        }

        // New terms never carry a duty over.
        let mut granted = assignment()?;
        granted.grant = Some(AssistantDefenseGrant {
            revision: NonZeroU64::MIN,
            duties: vec![AssistantDefenseDuty::Notify],
            expires_at: at(DAY)?,
        });
        assert!(
            result(&request, applied(granted, false))?
                .validate_for(&request)
                .is_err()
        );
        let mut late = answer;
        late.checked_at = at(500)?;
        late.expires_at = at(590)?;
        assert!(late.validate_for(&request).is_err());
        late.result = applied(assignment()?, true);
        late.validate_for(&request)?;
        Ok(())
    }

    #[test]
    fn view_shows_only_effective_grants_and_every_human_action() -> TestResult {
        let request = select(AssistantDefenseAction::Inspect {})?;
        let accepted = |view| -> TestResult<bool> {
            Ok(result(
                &request,
                AssistantDefenseResult::View {
                    view: Box::new(view),
                },
            )?
            .validate_for(&request)
            .is_ok())
        };
        assert!(accepted(view(assignment()?))?);
        let mut shortened = view(assignment()?);
        shortened.human_only.pop();
        assert!(!accepted(shortened)?);

        let mut older = assignment()?;
        older.policy = None;
        assert!(accepted(view(older.clone()))?);
        older.processor = Some(processor());
        assert!(!accepted(view(older))?);

        let lasting = |end, grant_end| -> TestResult<AssistantDefenseView> {
            let mut row = assignment()?;
            row.expires_at = end;
            row.grant = Some(AssistantDefenseGrant {
                revision: NonZeroU64::MIN,
                duties: vec![AssistantDefenseDuty::Orient],
                expires_at: grant_end,
            });
            Ok(view(row))
        };
        assert!(accepted(lasting(at(DAY + 1)?, at(DAY + 1)?)?)?);
        assert!(accepted(lasting(Timestamp::MAX, Timestamp::MAX)?)?);
        assert!(accepted(lasting(Timestamp::MAX, at(DAY)?)?)?);
        assert!(!accepted(lasting(at(DAY)?, Timestamp::MAX)?)?);

        let grant = |duties, expires| -> TestResult<AssistantDefenseView> {
            let mut row = assignment()?;
            row.expires_at = at(600)?;
            row.grant = Some(AssistantDefenseGrant {
                revision: NonZeroU64::MIN,
                duties,
                expires_at: at(expires)?,
            });
            Ok(view(row))
        };
        assert!(accepted(grant(vec![], 600)?)?);
        assert!(accepted(grant(vec![AssistantDefenseDuty::Orient], 600)?)?);
        assert!(!accepted(grant(vec![AssistantDefenseDuty::Orient], 601)?)?);
        assert!(!accepted(grant(vec![AssistantDefenseDuty::Orient], 0)?)?);
        assert!(!accepted(grant(
            vec![AssistantDefenseDuty::Orient; 2],
            600
        )?)?);

        let mut twice = view(assignment()?);
        twice.assignments.push(assignment()?);
        assert!(!accepted(twice)?);
        Ok(())
    }

    #[test]
    fn reviews_bound_the_requested_time_and_name_an_overlap() -> TestResult {
        for (expires, seconds, accepted) in [
            (DAY, 90, true),
            (DAY + 1, 90, true),
            (0, 90, false),
            (DAY, 91, false),
        ] {
            let request = select(AssistantDefenseAction::Preview {
                change: assign(expires)?,
            })?;
            let review = AssistantDefenseResult::Review {
                review: "cd".repeat(32),
                review_until: at(seconds)?,
            };
            assert_eq!(
                result(&request, review)?.validate_for(&request).is_ok(),
                accepted
            );
        }

        let overlap = |instance: &str| -> TestResult<AssistantDefenseResult> {
            Ok(AssistantDefenseResult::Overlap {
                instance: AssistantInstanceId::parse(instance)?,
                display_name: "Second assistant".into(),
            })
        };
        let request = select(AssistantDefenseAction::Preview {
            change: assign(DAY)?,
        })?;
        result(&request, overlap("two")?)?.validate_for(&request)?;
        assert!(
            result(&request, overlap("one")?)?
                .validate_for(&request)
                .is_err()
        );
        let revoke = select(AssistantDefenseAction::Preview {
            change: AssistantDefenseChange::Revoke {
                id: "ef".repeat(32),
                expected: 1,
            },
        })?;
        assert!(
            result(&revoke, overlap("two")?)?
                .validate_for(&revoke)
                .is_err()
        );

        let unassign = select(AssistantDefenseAction::Apply {
            change: AssistantDefenseChange::Unassign {
                id: "ef".repeat(32),
                expected: 1,
            },
            review: "cd".repeat(32),
            review_until: at(90)?,
        })?;
        for (row, accepted) in [(None, true), (Some(Box::new(assignment()?)), false)] {
            let answer = result(
                &unassign,
                AssistantDefenseResult::Applied {
                    assignment: row,
                    replay: false,
                },
            )?;
            assert_eq!(answer.validate_for(&unassign).is_ok(), accepted);
        }
        Ok(())
    }

    #[test]
    fn a_right_until_revoked_is_stated_and_its_review_stays_short() -> TestResult {
        let mut change = assign(DAY)?;
        if let AssistantDefenseChange::Assign { expires_at, .. } = &mut change {
            *expires_at = Timestamp::MAX;
        }
        let preview = select(AssistantDefenseAction::Preview {
            change: change.clone(),
        })?;
        for (seconds, accepted) in [(90, true), (91, false)] {
            let review = AssistantDefenseResult::Review {
                review: "cd".repeat(32),
                review_until: at(seconds)?,
            };
            assert_eq!(
                result(&preview, review)?.validate_for(&preview).is_ok(),
                accepted
            );
        }

        let request = select(AssistantDefenseAction::Apply {
            change: change.clone(),
            review: "cd".repeat(32),
            review_until: at(90)?,
        })?;
        let applied = |end| -> TestResult<AssistantDefenseReply> {
            let mut row = assignment()?;
            row.expires_at = end;
            result(
                &request,
                AssistantDefenseResult::Applied {
                    assignment: Some(Box::new(row)),
                    replay: false,
                },
            )
        };
        let answer = applied(Timestamp::MAX)?;
        let sent: AssistantDefenseRequest =
            serde_json::from_str(&serde_json::to_string(&request)?)?;
        let received: AssistantDefenseReply =
            serde_json::from_str(&serde_json::to_string(&answer)?)?;
        assert!(sent == request && received == answer);
        received.validate_for(&sent)?;
        // Whole seconds of the reserved end are another end.
        let cut = at(Timestamp::MAX.as_second())?;
        assert!(applied(cut)?.validate_for(&request).is_err());

        // A missing end never becomes a permanent right.
        let mut missing = json!(change);
        missing
            .as_object_mut()
            .ok_or("object")?
            .remove("expires_at");
        assert!(serde_json::from_value::<AssistantDefenseChange>(missing).is_err());
        Ok(())
    }

    #[test]
    fn terms_are_bounded() -> TestResult {
        let accepted = |pointer: &str, value| -> TestResult<bool> {
            let mut change = json!(assign(DAY)?);
            *change.pointer_mut(pointer).ok_or("field")? = value;
            Ok(select(AssistantDefenseAction::Preview {
                change: serde_json::from_value(change)?,
            })?
            .validate()
            .is_ok())
        };
        let many = (0..17).map(|index| format!("r{index}")).collect::<Vec<_>>();
        assert!(accepted("/scope", json!({"classes":["network"]}))?);
        assert!(!accepted("/scope", json!({"sources":["journal"]}))?);
        assert!(!accepted("/scope/rules", json!(many))?);
        assert!(!accepted("/scope/rules", json!(["a", "a"]))?);
        assert!(!accepted("/scope/rules", json!(["a b"]))?);
        assert!(!accepted("/policy/cadence_secs", json!(59))?);
        assert!(!accepted("/policy/max_runs", json!(289))?);
        assert!(!accepted("/policy/concurrency", json!(5))?);
        assert!(!accepted(
            "/policy/contact/min_interval_secs",
            json!(86_401)
        )?);
        assert!(!accepted(
            "/policy/contact/quiet/until_minute",
            json!(1320)
        )?);
        assert!(!accepted("/expected", json!(1))?);

        // A model needs a token budget of its own.
        let mut change = assign(DAY)?;
        for (tokens, valid) in [(0, false), (1000, true)] {
            if let AssistantDefenseChange::Assign {
                policy,
                processor: chosen,
                ..
            } = &mut change
            {
                policy.max_tokens = tokens;
                *chosen = Some(processor());
            }
            let request = select(AssistantDefenseAction::Preview {
                change: change.clone(),
            })?;
            assert_eq!(request.validate().is_ok(), valid);
        }
        Ok(())
    }

    fn work(kind: AssistantDefenseWorkKind) -> AssistantDefenseWork {
        AssistantDefenseWork {
            id: "ab".repeat(32),
            expected: NonZeroU64::MIN,
            finding_id: "919e0f2a-e61c-4330-b937-2ff06d707dce".into(),
            sentinel: "0b4dac99-8300-42da-bb65-c44740a638d4".into(),
            sequence: 7,
            record_digest: "cd".repeat(32),
            kind,
        }
    }

    fn second(max_tokens: u32, wall_secs: u32) -> TestResult<AssistantDefenseWorkKind> {
        Ok(AssistantDefenseWorkKind::SecondReview {
            reviewer: AssistantInstanceId::parse("two")?,
            max_tokens,
            wall_secs,
        })
    }

    #[test]
    fn work_round_trips_and_names_no_unit_path_or_later_field() -> TestResult {
        let collect = AssistantDefenseWorkKind::Collect {
            evidence: AssistantDefenseEvidence::FindingRecord,
        };
        for kind in [
            AssistantDefenseWorkKind::Assess {},
            AssistantDefenseWorkKind::Recommend {},
            AssistantDefenseWorkKind::Analyze {},
            collect,
            second(2048, 10)?,
        ] {
            let request = select(AssistantDefenseAction::Start {
                work: work(kind),
                review: "ef".repeat(32),
                review_until: at(90)?,
            })?;
            request.validate()?;
            assert!(request.action.writes());
            let mut text = serde_json::to_value(&request)?;
            assert!(serde_json::from_value::<AssistantDefenseRequest>(text.clone())? == request);
            text["action"]["work"]["kind"]["unit"] = json!("ssh.service");
            assert!(serde_json::from_value::<AssistantDefenseRequest>(text).is_err());
        }
        let ask = AssistantDefenseAction::Ask {
            work: work(AssistantDefenseWorkKind::Assess {}),
        };
        assert!(!ask.writes());
        let mut unbound = select(ask)?;
        unbound.validate()?;
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        Ok(())
    }

    #[test]
    fn work_keeps_its_bounds_and_exact_coordinates() -> TestResult {
        for (max_tokens, wall_secs) in [(2047, 10), (100_001, 10), (2048, 9), (2048, 3601)] {
            assert!(!work(second(max_tokens, wall_secs)?).valid());
        }
        assert!(work(second(100_000, 3600)?).valid());
        let changes: [fn(&mut AssistantDefenseWork); 7] = [
            |row| row.id = "AB".repeat(32),
            |row| row.expected = NonZeroU64::MAX,
            |row| row.finding_id = row.finding_id.to_uppercase(),
            |row| row.sentinel.truncate(35),
            |row| row.sentinel = "0b4dac99-8300-12da-bb65-c44740a638d4".into(),
            |row| row.sequence = 0,
            |row| row.record_digest.clear(),
        ];
        for change in changes {
            let mut row = work(AssistantDefenseWorkKind::Assess {});
            assert!(row.valid());
            change(&mut row);
            assert!(!row.valid());
        }
        Ok(())
    }

    #[test]
    fn work_is_answered_only_with_a_review_or_its_state() -> TestResult {
        use AssistantDefenseResult as R;
        let assess = || work(AssistantDefenseWorkKind::Assess {});
        let ask = select(AssistantDefenseAction::Ask { work: assess() })?;
        let start = select(AssistantDefenseAction::Start {
            work: assess(),
            review: "ef".repeat(32),
            review_until: at(90)?,
        })?;
        let review = |second| -> TestResult<R> {
            Ok(R::Review {
                review: "ef".repeat(32),
                review_until: at(second)?,
            })
        };
        let state = |state| R::Work { state };
        result(&ask, review(90)?)?.validate_for(&ask)?;
        assert!(result(&ask, review(91)?)?.validate_for(&ask).is_err());
        assert!(result(&start, review(90)?)?.validate_for(&start).is_err());
        for request in [&ask, &start] {
            for answer in [
                state(AssistantDefenseWorkState::Queued),
                state(AssistantDefenseWorkState::Unknown),
                R::Conflict {},
                R::Protected {},
            ] {
                let mut reply = result(request, answer)?;
                reply.validate_for(request)?;
                reply.writable = false;
                assert!(reply.validate_for(request).is_err());
            }
            let applied = R::Applied {
                assignment: None,
                replay: true,
            };
            assert!(result(request, applied)?.validate_for(request).is_err());
        }
        let preview = select(AssistantDefenseAction::Preview {
            change: assign(80)?,
        })?;
        let queued = state(AssistantDefenseWorkState::Queued);
        assert!(result(&preview, queued)?.validate_for(&preview).is_err());
        Ok(())
    }

    const RECEIPT: &str = "919e0f2a-e61c-4330-b937-2ff06d707dce";

    fn hex(index: usize) -> String {
        format!("{index:064x}")
    }

    fn receipt(index: usize) -> String {
        format!("919e0f2a-e61c-4330-b937-{index:012x}")
    }

    fn limits() -> AssistantDefenseCheckLimits {
        AssistantDefenseCheckLimits {
            permission: NonZeroU64::MIN,
            sources: vec![2, 1],
            session: false,
            status: true,
            progress: false,
            max_queries: 4,
            max_secs: 60,
            budget: 3,
            capture: false,
            escalate: true,
        }
    }

    fn control(kind: AssistantDefenseControlKind) -> AssistantDefenseControl {
        AssistantDefenseControl {
            id: "ab".repeat(32),
            expected: NonZeroU64::MIN,
            kind,
        }
    }

    fn propose(kind: AssistantDefenseControlKind) -> AssistantDefenseAction {
        AssistantDefenseAction::Propose {
            control: control(kind),
        }
    }

    fn settle(kind: AssistantDefenseControlKind) -> TestResult<AssistantDefenseAction> {
        Ok(AssistantDefenseAction::Settle {
            control: control(kind),
            review: "ef".repeat(32),
            review_until: at(90)?,
        })
    }

    fn control_kinds() -> Vec<AssistantDefenseControlKind> {
        use AssistantDefenseControlKind as K;
        let field = AssistantDefenseField::WorkingStyle;
        vec![
            K::AllowChecks { limits: limits() },
            K::WithdrawChecks {},
            K::EnableField { field },
            K::DisableField { field },
            K::PinField { field },
            K::UnpinField { field },
            K::ClearField { field },
            K::Observe {
                receipt: RECEIPT.into(),
                field,
                value: AssistantDefenseFieldValue::SummaryFirst,
                replaces: Some("cd".repeat(32)),
            },
            K::AcceptLesson {
                incident: "cd".repeat(32),
                candidate: "ef".repeat(32),
                wording: Some("Own words".into()),
            },
            K::DeclineLesson {
                incident: "cd".repeat(32),
                candidate: "ef".repeat(32),
            },
            K::RewordLesson {
                lesson: "ef".repeat(32),
                wording: None,
            },
            K::RemoveLesson {
                lesson: "ef".repeat(32),
            },
            K::UseDecision {
                receipt: RECEIPT.into(),
                usage: AssistantDefenseDecisionUse::Forget,
            },
            K::LearnAnswer {
                receipt: RECEIPT.into(),
            },
        ]
    }

    fn checks() -> AssistantDefenseChecks {
        AssistantDefenseChecks {
            state: AssistantDefenseChecksState::Allowed,
            current: Some(AssistantDefenseCurrentChecks {
                limits: limits(),
                until: None,
            }),
            permitted: Some(AssistantDefensePermittedChecks {
                revision: NonZeroU64::MIN,
                sources: vec![AssistantDefenseCheckSource {
                    position: 1,
                    kind: EndpointKind::Server,
                    display_name: Some("Server".into()),
                }],
                session: false,
                status: true,
                progress: false,
                capture: false,
                until: None,
            }),
            started_24h: Some(0),
            missing: vec![],
        }
    }

    fn lesson(id: usize, kind: AssistantDefenseLessonKind) -> AssistantDefenseLesson {
        let source = AssistantDefenseLessonSource {
            origin: AssistantDefenseLessonOrigin::OperatorDecision,
            observed_unix: Some(i64::MAX),
        };
        AssistantDefenseLesson {
            id: hex(id),
            incident: "cd".repeat(32),
            lesson: kind,
            sources: vec![source; LESSON_SOURCES],
            conflicts: vec![source; LESSON_SOURCES],
            incomplete: true,
            confidence: AssistantDefenseConfidence::RepeatedObservation,
            own_text: false,
        }
    }

    /// As large as a valid reply can get.
    fn learning() -> AssistantDefenseLearning {
        use AssistantDefenseField as F;
        use AssistantDefenseLessonKind as K;
        let fields = F::ALL.map(|field| {
            let (value, kind) = match field {
                F::DecisionPattern => (Some(AssistantDefenseFieldValue::Observed), None),
                F::WorkingStyle => (Some(AssistantDefenseFieldValue::EvidenceFirst), None),
                F::ReviewFocus => (Some(AssistantDefenseFieldValue::ExplainUncertainty), None),
                F::Limitation => (
                    None,
                    Some(K::KnownGap {
                        gap: Uncertainty::CoverageIncomplete,
                    }),
                ),
                F::IncidentLesson => (None, Some(K::RecoveryReopened {})),
                F::PolicyImprovement => (None, Some(K::ImproveCoverage {})),
            };
            AssistantDefenseLearnedField {
                field,
                active: false,
                pinned: false,
                until: Some(Timestamp::MAX),
                observations: value.map(|value| {
                    (0..LEARNED_OBSERVATIONS)
                        .map(|index| AssistantDefenseObservation {
                            id: hex(index),
                            value,
                            receipt: receipt(index),
                            decided_unix: i64::MAX,
                        })
                        .collect()
                }),
                lessons: kind.map(|kind| (0..LEARNED_LESSONS).map(|id| lesson(id, kind)).collect()),
            }
        });
        AssistantDefenseLearning {
            fields: fields.to_vec(),
            decisions: Some(
                (0..LEARNED_DECISIONS)
                    .map(|index| AssistantDefenseDecision {
                        receipt: receipt(index),
                        answer: TriageAnswer::TreatNormally,
                        decided_unix: i64::MAX,
                        usage: AssistantDefenseDecisionUse::Normal,
                        own_text: false,
                    })
                    .collect(),
            ),
            answers: Some(
                (0..LEARNED_ANSWERS)
                    .map(|index| AssistantDefenseAnswer {
                        receipt: receipt(LEARNED_DECISIONS + index),
                        answer: TriageAnswer::TreatNormally,
                        decided_unix: i64::MAX,
                    })
                    .collect(),
            ),
            suggestions: Some(
                (0..LEARNED_SUGGESTIONS)
                    .map(|index| AssistantDefenseSuggestion {
                        state: AssistantDefenseSuggestionState::UpdatesAccepted,
                        lesson: lesson(index, K::RecoveryReopened {}),
                    })
                    .collect(),
            ),
            omitted: u32::MAX,
            others_hidden: false,
            missing: vec![
                AssistantDefenseMissing::ProtectionSource,
                AssistantDefenseMissing::AnswerRight,
                AssistantDefenseMissing::StoreUnreadable,
            ],
        }
    }

    #[test]
    fn every_control_round_trips_and_refuses_a_later_field() -> TestResult {
        for kind in control_kinds() {
            assert!(!propose(kind.clone()).writes());
            let request = select(settle(kind)?)?;
            request.validate()?;
            assert!(request.action.writes());
            let text = serde_json::to_value(&request)?;
            assert!(serde_json::from_value::<AssistantDefenseRequest>(text.clone())? == request);
            for pointer in ["", "/action", "/action/control", "/action/control/kind"] {
                let mut injected = text.clone();
                injected.pointer_mut(pointer).ok_or("object")?["tenant"] = json!("other");
                assert!(serde_json::from_value::<AssistantDefenseRequest>(injected).is_err());
            }
            let mut unbound = request;
            unbound.sharing_revision = None;
            assert!(unbound.validate().is_err());
        }
        for action in [
            AssistantDefenseAction::Checks {
                id: "ab".repeat(32),
                expected: NonZeroU64::MIN,
            },
            AssistantDefenseAction::Learning {
                id: "ab".repeat(32),
                expected: NonZeroU64::MIN,
            },
        ] {
            assert!(!action.writes());
            let mut request = select(action)?;
            request.validate()?;
            let mut injected = serde_json::to_value(&request)?;
            injected["action"]["owner"] = json!("other");
            assert!(serde_json::from_value::<AssistantDefenseRequest>(injected).is_err());
            request.sharing_revision = None;
            assert!(request.validate().is_err());
        }
        Ok(())
    }

    #[test]
    fn controls_keep_their_bounds() {
        use AssistantDefenseControlKind as K;
        let changes: [fn(&mut AssistantDefenseCheckLimits); 12] = [
            |row| row.sources.clear(),
            |row| row.sources = vec![1, 1],
            |row| row.sources = vec![0],
            |row| row.sources = vec![5],
            |row| row.status = false,
            |row| row.max_queries = 0,
            |row| row.max_queries = 13,
            |row| row.max_secs = 19,
            |row| row.max_secs = 91,
            |row| row.budget = 0,
            |row| row.budget = 25,
            |row| row.sources = vec![1, 2, 3, 4, 1],
        ];
        for change in changes {
            let mut limits = limits();
            assert!(limits.valid());
            change(&mut limits);
            assert!(!control(K::AllowChecks { limits }).valid());
        }
        for (field, value, accepted) in [
            (
                AssistantDefenseField::DecisionPattern,
                AssistantDefenseFieldValue::OneOff,
                true,
            ),
            (
                AssistantDefenseField::DecisionPattern,
                AssistantDefenseFieldValue::SummaryFirst,
                false,
            ),
            (
                AssistantDefenseField::IncidentLesson,
                AssistantDefenseFieldValue::Observed,
                false,
            ),
        ] {
            let kind = K::Observe {
                receipt: RECEIPT.into(),
                field,
                value,
                replaces: None,
            };
            assert_eq!(control(kind).valid(), accepted);
        }
        for (text, accepted) in [
            ("a".repeat(240), true),
            ("a".repeat(241), false),
            (String::new(), false),
            (" a".into(), false),
            ("a\nb".into(), false),
        ] {
            let kind = K::RewordLesson {
                lesson: "ef".repeat(32),
                wording: Some(text),
            };
            assert_eq!(control(kind).valid(), accepted);
        }
        let unnamed = K::LearnAnswer {
            receipt: "latest".into(),
        };
        assert!(!control(unnamed).valid());
        let mut last = control(K::WithdrawChecks {});
        assert!(last.valid());
        last.expected = NonZeroU64::MAX;
        assert!(!last.valid());
        let shrinking = control_kinds().iter().filter(|kind| kind.shrinks()).count();
        assert_eq!(shrinking, 5);
    }

    #[test]
    fn controls_are_answered_only_with_their_own_results() -> TestResult {
        use AssistantDefenseResult as R;
        let named = || ("ab".repeat(32), NonZeroU64::MIN);
        let (id, expected) = named();
        let checks_request = select(AssistantDefenseAction::Checks { id, expected })?;
        let (id, expected) = named();
        let learning_request = select(AssistantDefenseAction::Learning { id, expected })?;
        let withdraw = AssistantDefenseControlKind::WithdrawChecks {};
        let proposed_request = select(propose(withdraw.clone()))?;
        let settled_request = select(settle(withdraw)?)?;
        let proposed = |second| -> TestResult<R> {
            Ok(R::Proposed {
                review: "ef".repeat(32),
                review_until: at(second)?,
                until: Some(Timestamp::MAX),
                replaces: false,
                removed: 0,
            })
        };
        let own = [
            (
                &checks_request,
                R::Checks {
                    checks: Box::new(checks()),
                },
            ),
            (
                &learning_request,
                R::Learning {
                    learning: Box::new(learning()),
                },
            ),
            (&proposed_request, proposed(90)?),
            (&settled_request, R::Settled { replay: false }),
        ];
        let missing = || R::Missing {
            reasons: vec![AssistantDefenseMissing::PermissionEnded],
        };
        let older = [
            select(AssistantDefenseAction::Inspect {})?,
            select(AssistantDefenseAction::Preview {
                change: assign(DAY)?,
            })?,
            select(AssistantDefenseAction::Apply {
                change: assign(DAY)?,
                review: "ef".repeat(32),
                review_until: at(90)?,
            })?,
            select(AssistantDefenseAction::Ask {
                work: work(AssistantDefenseWorkKind::Assess {}),
            })?,
            select(AssistantDefenseAction::Start {
                work: work(AssistantDefenseWorkKind::Assess {}),
                review: "ef".repeat(32),
                review_until: at(90)?,
            })?,
        ];
        for (request, answer) in &own {
            let reply = result(request, answer.clone())?;
            reply.validate_for(request)?;
            let text = serde_json::to_value(&reply)?;
            assert!(serde_json::from_value::<AssistantDefenseReply>(text.clone())? == reply);
            let mut injected = text;
            injected["result"]["actor"] = json!("other");
            assert!(serde_json::from_value::<AssistantDefenseReply>(injected).is_err());
            let mut shown = reply;
            shown.writable = false;
            assert!(shown.validate_for(request).is_err());
            for (other, _) in own.iter().filter(|(other, _)| other != request) {
                assert!(result(other, answer.clone())?.validate_for(other).is_err());
            }
            for other in &older {
                assert!(result(other, answer.clone())?.validate_for(other).is_err());
                assert!(result(other, missing())?.validate_for(other).is_err());
            }
            for old in [
                R::View {
                    view: Box::new(view(assignment()?)),
                },
                R::Review {
                    review: "ef".repeat(32),
                    review_until: at(90)?,
                },
                R::Applied {
                    assignment: None,
                    replay: true,
                },
                R::Work {
                    state: AssistantDefenseWorkState::Done,
                },
            ] {
                assert!(result(request, old)?.validate_for(request).is_err());
            }
            result(request, R::Conflict {})?.validate_for(request)?;
            result(request, R::Protected {})?.validate_for(request)?;
        }
        for request in [&proposed_request, &settled_request] {
            result(request, missing())?.validate_for(request)?;
            for reasons in [vec![], vec![AssistantDefenseMissing::Unchanged; 2]] {
                let answer = result(request, R::Missing { reasons })?;
                assert!(answer.validate_for(request).is_err());
            }
        }
        for request in [&checks_request, &learning_request] {
            assert!(result(request, missing())?.validate_for(request).is_err());
        }
        assert!(
            result(&proposed_request, proposed(91)?)?
                .validate_for(&proposed_request)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn unknown_checks_name_no_number_and_no_limit() -> TestResult {
        assert!(checks().valid());
        let changes: [fn(&mut AssistantDefenseChecks); 5] = [
            |row| row.state = AssistantDefenseChecksState::NotAllowed,
            |row| row.current = None,
            |row| {
                row.state = AssistantDefenseChecksState::Unknown;
                row.current = None;
            },
            |row| {
                if let Some(permitted) = &mut row.permitted {
                    permitted.sources.clear();
                }
            },
            |row| {
                if let Some(permitted) = &mut row.permitted {
                    permitted.sources[0].display_name = Some("a\u{202e}b".into());
                }
            },
        ];
        for change in changes {
            let mut row = checks();
            change(&mut row);
            assert!(!row.valid());
        }
        let mut unknown = checks();
        unknown.state = AssistantDefenseChecksState::Unknown;
        unknown.current = None;
        unknown.started_24h = None;
        assert!(unknown.valid());
        for pointer in [
            "",
            "/current",
            "/current/limits",
            "/permitted",
            "/permitted/sources/0",
        ] {
            let mut injected = json!(checks());
            injected.pointer_mut(pointer).ok_or("object")?["address"] = json!("other");
            assert!(serde_json::from_value::<AssistantDefenseChecks>(injected).is_err());
        }
        Ok(())
    }

    #[test]
    fn the_largest_learning_reply_fits_and_carries_no_own_text() -> TestResult {
        assert!(learning().valid());
        let request = select(AssistantDefenseAction::Learning {
            id: "ab".repeat(32),
            expected: NonZeroU64::MIN,
        })?;
        let answer = result(
            &request,
            AssistantDefenseResult::Learning {
                learning: Box::new(learning()),
            },
        )?;
        answer.validate_for(&request)?;
        let bytes = serde_json::to_vec(&answer)?;
        assert!(bytes.len() < crate::channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - 4096);

        for (pointer, name) in [
            ("", "text"),
            ("/fields/0", "text"),
            ("/fields/0/observations/0", "context"),
            ("/fields/3/lessons/0", "wording"),
            ("/fields/3/lessons/0/lesson", "text"),
            ("/fields/4/lessons/0/lesson", "text"),
            ("/fields/3/lessons/0/sources/0", "digest"),
            ("/decisions/0", "rationale"),
            ("/answers/0", "ticket"),
            ("/suggestions/0", "text"),
        ] {
            let mut injected = json!(learning());
            injected.pointer_mut(pointer).ok_or("object")?[name] = json!("other");
            assert!(serde_json::from_value::<AssistantDefenseLearning>(injected).is_err());
        }
        Ok(())
    }

    #[test]
    fn learned_lists_are_bounded_and_belong_to_their_field() {
        let changes: [fn(&mut AssistantDefenseLearning); 9] = [
            |row| row.fields.push(row.fields[0].clone()),
            |row| row.fields[0].field = AssistantDefenseField::WorkingStyle,
            |row| row.fields[3].field = AssistantDefenseField::PolicyImprovement,
            |row| {
                if let Some(rows) = &mut row.decisions {
                    rows[0].usage = AssistantDefenseDecisionUse::Forget;
                }
            },
            |row| {
                if let Some(rows) = &mut row.decisions {
                    rows[0].receipt = receipt(1);
                }
            },
            |row| {
                if let Some(rows) = &mut row.answers {
                    rows[0].receipt = receipt(0);
                }
            },
            |row| {
                if let Some(rows) = &mut row.suggestions {
                    rows[0].lesson.own_text = true;
                }
            },
            |row| row.suggestions = None,
            |row| row.missing = vec![AssistantDefenseMissing::LearnDuty; 2],
        ];
        for change in changes {
            let mut row = learning();
            change(&mut row);
            assert!(!row.valid());
        }
        let mut hidden = learning();
        hidden.decisions = None;
        hidden.answers = None;
        hidden.others_hidden = true;
        assert!(hidden.valid());
    }
}
