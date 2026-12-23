//! Protection state of the server: which security findings the selected
//! assistant accompanies and with which duties. New terms and new duties are
//! two separate changes, each with its own host preview and confirmation. The
//! app names rows by position on one page. It never supplies a stored id, a
//! revision or a review token.
//!
//! The owner can also ask for work on one finding of an assignment. That has
//! its own preview and confirmation. After a lost answer only the owner asks
//! again, with exactly the confirmed values, which never begins the work twice.
//!
//! One assignment has two more pages: the checks that may begin by themselves
//! and what was learned. A page allows several previews one after the other,
//! because a preview writes nothing. Every change is proposed first and then
//! settled with exactly the same values, and it follows the same rule after a
//! lost answer. Nothing here isolates, freezes, answers or signs.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use crate::{MobileDodAnswer, MobileDodUncertainty};
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::{
        endpoint::EndpointKind,
        uia::{
            AssistantDefenseAction, AssistantDefenseAnswer, AssistantDefenseAssignment,
            AssistantDefenseChange, AssistantDefenseCheckLimits, AssistantDefenseCheckSource,
            AssistantDefenseChecks, AssistantDefenseChecksState, AssistantDefenseChoices,
            AssistantDefenseConfidence, AssistantDefenseContact, AssistantDefenseControl,
            AssistantDefenseControlKind, AssistantDefenseDecision, AssistantDefenseDecisionUse,
            AssistantDefenseDuty, AssistantDefenseEvidence, AssistantDefenseField,
            AssistantDefenseFieldValue, AssistantDefenseLearning, AssistantDefenseLesson,
            AssistantDefenseLessonKind, AssistantDefenseLessonOrigin, AssistantDefenseLessonSource,
            AssistantDefenseMissing, AssistantDefensePolicy, AssistantDefenseProcessor,
            AssistantDefenseReply, AssistantDefenseRequest, AssistantDefenseResult,
            AssistantDefenseScope, AssistantDefenseSuggestionState, AssistantDefenseView,
            AssistantDefenseWork, AssistantDefenseWorkKind, AssistantDefenseWorkState,
            AssistantHumanAction, AssistantInstanceId, AssistantPermissionsRequest,
            AssistantQuietHours,
        },
    },
    harw_types::ImpactSeverity,
    jiff::Timestamp,
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;
/// How long the state of confirmed work can be asked for, like the host's wait
/// for the limits of the assignment. A confirmed control uses the same time.
#[cfg(feature = "onion")]
const WORK_CHECK_MILLIS: u64 = 15 * 60 * 1_000;
/// How long changes can be prepared from one page about checks or learning. The
/// host compares every one of them with its current state again.
#[cfg(feature = "onion")]
const DETAIL_MILLIS: u64 = 15 * 60 * 1_000;

/// Always false. This page lives under Settings and DoD, opens its own visit
/// and has to explain a missing function. The visit holds no local proof that
/// the host offers it, so the conversation never lists it.
pub(super) fn available(_: &MobilePersonalUiaVisit) -> bool {
    false
}

/// Separately granted assistance. Observation needs no duty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseDuty {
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

/// Actions that always stay with a human. Display only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseHumanAction {
    AnswerTickets,
    Enforce,
    Sign,
}

/// Lowest severity of an optional message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseSeverity {
    Info,
    Low,
    Medium,
    High,
    Critical,
}

/// What a preserved snapshot may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseEvidence {
    FindingRecord,
    DefenseAudit,
}

/// How far requested work is. It never tells what came out of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseWorkState {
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

/// Work that the owner can ask for. None of it changes a target.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseWorkKind {
    Assess,
    Recommend,
    Analyze,
    Collect {
        evidence: MobileDefenseEvidence,
    },
    /// By another assistant of the owner, without the first opinion.
    SecondReview {
        /// Instance of the other assistant.
        reviewer: String,
        max_tokens: u32,
        wall_secs: u32,
    },
}

/// One finding exactly as the security page shows it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseFinding {
    pub finding_id: String,
    pub sentinel: String,
    pub sequence: u64,
    pub record_digest: String,
    pub rule: String,
    /// Grant under which the page showed it as assigned.
    pub grant_revision: u64,
}

/// Requested work for display.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseWork {
    /// Start of the id of the assignment.
    pub reference: String,
    pub finding: MobileDefenseFinding,
    pub kind: MobileDefenseWorkKind,
}

/// Local minutes after midnight. The window may span midnight.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseQuiet {
    pub time_zone: String,
    pub from_minute: u16,
    pub until_minute: u16,
}

/// Limits of an assignment. Mandatory alerts do not depend on them.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseLimits {
    pub cadence_secs: u32,
    pub max_runs: u16,
    /// Zero permits no model call at all.
    pub max_tokens: u32,
    pub concurrency: u8,
    pub quiet: Option<MobileDefenseQuiet>,
    pub min_interval_secs: u32,
    pub severity_floor: MobileDefenseSeverity,
    /// None keeps the retention of the host.
    pub retain_secs: Option<u32>,
}

/// Names offered by the host. An empty source list means every source.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseScope {
    pub rules: Vec<String>,
    pub classes: Vec<String>,
    pub sources: Vec<String>,
}

/// An approved model route and the place where the redacted summary goes.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseProcessor {
    pub route: String,
    pub model: String,
    pub destination: String,
}

/// Requested terms of a new or replaced assignment.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseTerms {
    pub scope: MobileDefenseScope,
    pub limits: MobileDefenseLimits,
    /// Position in the shown processors. None is local handling without any
    /// model.
    pub processor: Option<u32>,
    /// None is until revoked.
    pub lifetime_secs: Option<u32>,
}

/// The duties that are effective on the host.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseGrant {
    /// An empty list is pure observation.
    pub duties: Vec<MobileDefenseDuty>,
    /// None is until revoked.
    pub expires_at: Option<String>,
    /// For matching a finding only.
    #[uniffi(default = None)]
    pub revision: Option<u64>,
}

/// One current assignment of the selected assistant.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseAssignment {
    /// Start of the id, for comparison and display only.
    pub reference: String,
    pub revision: u64,
    pub scope: MobileDefenseScope,
    /// None for an older assignment without stored limits.
    pub limits: Option<MobileDefenseLimits>,
    /// None is local handling without any model.
    pub processor: Option<MobileDefenseProcessor>,
    /// None is until revoked.
    pub expires_at: Option<String>,
    /// None gives the assistant no right on these findings.
    pub grant: Option<MobileDefenseGrant>,
}

/// What the owner can let the assistant learn. Each field is off at first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseField {
    DecisionPattern,
    WorkingStyle,
    ReviewFocus,
    Limitation,
    IncidentLesson,
    PolicyImprovement,
}

/// An observation about one own decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseFieldValue {
    Observed,
    /// The decision is no example for others.
    OneOff,
    SummaryFirst,
    EvidenceFirst,
    ExplainUncertainty,
    ExplainImpact,
}

/// How a stored decision may be shown again. It is never an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseDecisionUse {
    Normal,
    Pin,
    Ignore,
    Forget,
}

/// Why something is not possible now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseMissing {
    Limits,
    DiagnoseDuty,
    LearnDuty,
    /// Only the server command gives this permission.
    DiagnosticPermission,
    PermissionChanged,
    PermissionEnded,
    SourceNotPermitted,
    ReadNotPermitted,
    CaptureNotPermitted,
    QueryLimit,
    OtherDevice,
    FieldNotEnabled,
    FieldAlreadyEnabled,
    FieldPinned,
    FieldFull,
    LeadingRuleOnly,
    SingleSensors,
    AnswerRight,
    /// It cannot be verified as an own answer.
    AnswerUnknown,
    /// The protection data cannot be verified now.
    ProtectionSource,
    /// Unknown, not empty.
    StoreUnreadable,
    StoreFull,
    Unchanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseChecksState {
    NotAllowed,
    Allowed,
    /// Given once, but a later change or its end took it away.
    Ended,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseLessonOrigin {
    OperatorDecision,
    SensorCoverage,
    Proposal,
    DefenseReceipt,
    Assessment,
    SecondOpinion,
    RecoveryPlan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseConfidence {
    ConflictingEvidence,
    SingleIncident,
    RepeatedObservation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseSuggestionState {
    Open,
    /// It supports an accepted lesson with other sources.
    UpdatesAccepted,
    Declined,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseFieldAction {
    Enable,
    /// Also removes what the field holds.
    Disable,
    Pin,
    Unpin,
    Clear,
}

/// What checks may begin by themselves.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseCheckLimits {
    /// Positions as the host names them, starting with 1.
    pub sources: Vec<u32>,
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

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseCheckSource {
    pub position: u32,
    /// Otherwise a server.
    pub phone: bool,
    /// None if the stored name cannot be shown safely.
    pub display_name: Option<String>,
}

/// The diagnostic permission from which the owner can choose.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefensePermittedChecks {
    pub sources: Vec<MobileDefenseCheckSource>,
    pub session: bool,
    pub status: bool,
    pub progress: bool,
    /// Whether an unused approval for one recording exists.
    pub capture: bool,
    /// None is until revoked.
    pub until: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseCurrentChecks {
    pub limits: MobileDefenseCheckLimits,
    /// None is until revoked.
    pub until: Option<String>,
    /// Whether the positions name the sources of the shown permission. They
    /// belong to an earlier one otherwise, where they name others.
    pub names_shown_sources: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseChecks {
    pub state: MobileDefenseChecksState,
    pub current: Option<MobileDefenseCurrentChecks>,
    /// None if there is none or it is unknown. `missing` tells which.
    pub permitted: Option<MobileDefensePermittedChecks>,
    /// None is unknown, never zero.
    pub started_24h: Option<u32>,
    pub missing: Vec<MobileDefenseMissing>,
}

/// The reason behind a lesson, from a closed set.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseLessonKind {
    KnownGap { gap: MobileDodUncertainty },
    FalseAlarm,
    LateCoverage,
    RecoveryHeld,
    RecoveryReopened,
    ReviewRule,
    ImproveCoverage,
    CheckRecovery,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseLessonSource {
    pub origin: MobileDefenseLessonOrigin,
    /// None when the entry names no time.
    pub observed_unix: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseLesson {
    /// Start of the id of its incident, for display only.
    pub incident: String,
    pub kind: MobileDefenseLessonKind,
    pub sources: Vec<MobileDefenseLessonSource>,
    pub conflicts: Vec<MobileDefenseLessonSource>,
    /// More sources or conflicts exist than are listed.
    pub incomplete: bool,
    pub confidence: MobileDefenseConfidence,
    /// An own wording exists. Its text stays on the host.
    pub own_text: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseObservation {
    pub value: MobileDefenseFieldValue,
    pub decided_unix: i64,
    /// Position in the shown decisions, if its decision is among them.
    pub decision: Option<u32>,
}

/// One enabled field. A field which is not listed is off.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseLearnedField {
    pub field: MobileDefenseField,
    /// False after its end.
    pub active: bool,
    pub pinned: bool,
    /// None is until revoked.
    pub until: Option<String>,
    /// None while they cannot be shown, never an empty list.
    pub observations: Option<Vec<MobileDefenseObservation>>,
    /// None while they cannot be shown, never an empty list.
    pub lessons: Option<Vec<MobileDefenseLesson>>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseDecision {
    pub answer: MobileDodAnswer,
    pub decided_unix: i64,
    pub usage: MobileDefenseDecisionUse,
    /// An own note exists. Its text stays on the host.
    pub own_text: bool,
}

/// An own answer from which nothing was learned.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseAnswer {
    pub answer: MobileDodAnswer,
    pub decided_unix: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseSuggestion {
    pub state: MobileDefenseSuggestionState,
    pub lesson: MobileDefenseLesson,
}

/// Everything learned under one assignment. Each list is None while it is
/// unknown or not shown, never empty instead.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDefenseLearning {
    pub fields: Vec<MobileDefenseLearnedField>,
    pub decisions: Option<Vec<MobileDefenseDecision>>,
    pub answers: Option<Vec<MobileDefenseAnswer>>,
    pub suggestions: Option<Vec<MobileDefenseSuggestion>>,
    /// Suggestions which found no room.
    pub omitted: u32,
    /// Decisions exist which are not proved to be own ones.
    pub others_hidden: bool,
    pub missing: Vec<MobileDefenseMissing>,
}

/// A wanted change of the checks or of what was learned. Every position refers
/// to the page of the passed review.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseControl {
    AllowChecks {
        limits: MobileDefenseCheckLimits,
    },
    WithdrawChecks,
    Field {
        field: MobileDefenseField,
        action: MobileDefenseFieldAction,
    },
    /// Sets or corrects one observation about a stored decision.
    Observe {
        decision: u32,
        field: MobileDefenseField,
        value: MobileDefenseFieldValue,
    },
    AcceptLesson {
        suggestion: u32,
        /// None keeps an own wording that already exists.
        wording: Option<String>,
    },
    DeclineLesson {
        suggestion: u32,
    },
    RewordLesson {
        field: MobileDefenseField,
        lesson: u32,
        /// None takes the own wording back.
        wording: Option<String>,
    },
    RemoveLesson {
        field: MobileDefenseField,
        lesson: u32,
    },
    UseDecision {
        decision: u32,
        usage: MobileDefenseDecisionUse,
    },
    /// Learns from one own answer. Answering never does this by itself.
    LearnAnswer {
        answer: u32,
    },
}

/// Exactly what was proposed, with everything that a position named.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseControlChange {
    AllowChecks {
        limits: MobileDefenseCheckLimits,
        /// The chosen ones only.
        sources: Vec<MobileDefenseCheckSource>,
    },
    WithdrawChecks,
    Field {
        field: MobileDefenseField,
        action: MobileDefenseFieldAction,
    },
    Observe {
        decision: MobileDefenseDecision,
        field: MobileDefenseField,
        value: MobileDefenseFieldValue,
        /// The shown observation that this one replaces.
        earlier: Option<MobileDefenseFieldValue>,
    },
    AcceptLesson {
        lesson: MobileDefenseLesson,
        wording: Option<String>,
    },
    DeclineLesson {
        lesson: MobileDefenseLesson,
    },
    RewordLesson {
        field: MobileDefenseField,
        lesson: MobileDefenseLesson,
        wording: Option<String>,
    },
    RemoveLesson {
        field: MobileDefenseField,
        lesson: MobileDefenseLesson,
    },
    UseDecision {
        decision: MobileDefenseDecision,
        usage: MobileDefenseDecisionUse,
    },
    LearnAnswer {
        answer: MobileDefenseAnswer,
    },
}

/// Every position refers to the page of the passed review.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseCommand {
    Inspect,
    /// New terms, which grant nothing and end all earlier duties.
    PreviewAssign {
        replace: Option<u32>,
        terms: MobileDefenseTerms,
    },
    /// Replaces all duties of one assignment.
    PreviewGrant {
        index: u32,
        duties: Vec<MobileDefenseDuty>,
        /// None is as long as the assignment.
        lifetime_secs: Option<u32>,
    },
    PreviewRevoke {
        index: u32,
    },
    PreviewUnassign {
        index: u32,
    },
    /// Prepares one kind of work on one finding of an assignment.
    PreviewWork {
        index: u32,
        finding: MobileDefenseFinding,
        kind: MobileDefenseWorkKind,
    },
    /// The checks of one assignment that may begin by themselves.
    OpenChecks {
        index: u32,
    },
    /// What was learned under one assignment.
    OpenLearning {
        index: u32,
    },
    /// Prepares one change from an opened page. It writes nothing.
    PreviewControl {
        control: MobileDefenseControl,
    },
    /// Sends exactly the previewed change, work or control once.
    Confirm,
    /// Asks for the state of work that was already confirmed. It repeats the
    /// exact confirmation, which can never begin the work a second time.
    CheckWork,
    /// Only after a lost answer and only for a tap of the owner. It repeats
    /// exactly the confirmed control, which is never applied a second time.
    RepeatControl,
}

/// Exactly what the host has reviewed.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseChange {
    Assign {
        replaces: Option<String>,
        scope: MobileDefenseScope,
        limits: MobileDefenseLimits,
        processor: Option<MobileDefenseProcessor>,
        /// None is until revoked.
        expires_at: Option<String>,
    },
    Grant {
        reference: String,
        duties: Vec<MobileDefenseDuty>,
        /// None is until revoked.
        expires_at: Option<String>,
    },
    Revoke {
        reference: String,
    },
    Unassign {
        reference: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDefenseResult {
    View {
        assignments: Vec<MobileDefenseAssignment>,
        rules: Vec<String>,
        classes: Vec<String>,
        sources: Vec<String>,
        /// Empty if only local handling is available.
        processors: Vec<MobileDefenseProcessor>,
        human_only: Vec<MobileDefenseHumanAction>,
        /// False if this device may only view the assignments.
        writable: bool,
    },
    Review {
        change: MobileDefenseChange,
    },
    Applied {
        /// None after the end of an assignment.
        assignment: Option<MobileDefenseAssignment>,
        /// The same confirmation had already been stored.
        replay: bool,
    },
    /// Another assistant of this owner already covers part of the findings.
    Overlap {
        display_name: String,
    },
    /// The work exactly as it would be confirmed.
    WorkReview {
        work: MobileDefenseWork,
    },
    /// Confirmed work, or the same work that was already open.
    Work {
        work: MobileDefenseWork,
        state: MobileDefenseWorkState,
    },
    Checks {
        checks: MobileDefenseChecks,
    },
    Learning {
        learning: MobileDefenseLearning,
    },
    /// The control exactly as it would be confirmed.
    ControlReview {
        change: MobileDefenseControlChange,
        /// End of what it would allow. None has no end of its own.
        until: Option<String>,
        /// Something stored would be replaced.
        replaces: bool,
        /// Stored observations and lessons that would go away.
        removed: u32,
    },
    Settled {
        change: MobileDefenseControlChange,
        /// The same confirmation had already been stored.
        replay: bool,
    },
    /// What stands against the control. This answer changed nothing.
    Missing {
        reasons: Vec<MobileDefenseMissing>,
    },
    Conflict,
    Protected,
}

/// Single-use permission for the next step on one page. Only a page about
/// checks or learning allows several previews, because these write nothing.
#[derive(uniffi::Object)]
pub struct MobileDefenseReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobileDefensePage {
    pub status: Status,
    pub valid_for_millis: u64,
    pub result: Option<MobileDefenseResult>,
    /// Absent if nothing can follow, for example on a read-only page. Without a
    /// result the answer to a confirmation was lost. Only `CheckWork` can follow
    /// for work and only `RepeatControl` for a control.
    pub review: Option<Arc<MobileDefenseReview>>,
    /// Device grant behind this answer. For comparison only, never for display.
    #[uniffi(default = None)]
    pub grant_revision: Option<u64>,
    /// Sharing behind this answer. A draft ends if either revision changed.
    #[uniffi(default = None)]
    pub sharing_revision: Option<u64>,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Only `Inspect` starts without a review. Any other command, `CheckWork`
    /// and `RepeatControl` included, consumes the review of the page before,
    /// even if it fails. Only `PreviewControl` leaves the review of its page
    /// usable for the next preview.
    pub async fn defense_assignment(
        &self,
        command: MobileDefenseCommand,
        reviewed: Option<Arc<MobileDefenseReview>>,
    ) -> MobileDefensePage {
        #[cfg(feature = "onion")]
        let status = match self.review_defense(command, reviewed).await {
            Ok(page) => return page,
            Err(status) => status,
        };
        #[cfg(not(feature = "onion"))]
        let status = {
            let _ = (command, reviewed);
            Status::Unsupported
        };
        MobileDefensePage {
            status,
            valid_for_millis: 0,
            result: None,
            review: None,
            grant_revision: None,
            sharing_revision: None,
        }
    }
}

#[cfg(feature = "onion")]
struct Authority {
    grant: NonZeroU64,
    sharing: NonZeroU64,
    until: Instant,
    state: Bound,
}

#[cfg(feature = "onion")]
enum Bound {
    View(Box<Shown>),
    Reviewed(Box<Reviewed>),
    Work(Box<Order>),
    /// The only state that stays after a preview.
    Detail(Arc<Detail>),
    Control(Box<ControlOrder>),
}

#[cfg(feature = "onion")]
struct Shown {
    checked: Timestamp,
    assignments: Vec<AssistantDefenseAssignment>,
    choices: AssistantDefenseChoices,
}

#[cfg(feature = "onion")]
struct Reviewed {
    change: AssistantDefenseChange,
    review: String,
    review_until: Timestamp,
}

/// Reviewed work. Everything sent for it repeats these exact values.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Order {
    work: AssistantDefenseWork,
    shown: MobileDefenseWork,
    review: String,
    review_until: Timestamp,
    /// Confirmed at least once, whatever became of the answer.
    sent: bool,
}

/// The checks or the learning of one assignment at one revision.
#[cfg(feature = "onion")]
struct Detail {
    id: String,
    expected: NonZeroU64,
    rows: Rows,
}

#[cfg(feature = "onion")]
enum Rows {
    Checks(Box<AssistantDefenseChecks>),
    Learning(Box<AssistantDefenseLearning>),
}

/// A proposed control. Everything sent for it repeats these exact values.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct ControlOrder {
    control: AssistantDefenseControl,
    shown: MobileDefenseControlChange,
    review: String,
    review_until: Timestamp,
    /// Confirmed at least once, whatever became of the answer.
    sent: bool,
}

#[cfg(feature = "onion")]
type Preview = (AssistantDefenseChange, MobileDefenseChange);

/// What an answer belongs to.
#[cfg(feature = "onion")]
enum Prepared {
    Change(Box<Preview>),
    Work(Box<(AssistantDefenseWork, MobileDefenseWork)>),
    Order {
        order: Box<Order>,
        /// It was already sent before.
        again: bool,
    },
    /// The id and revision of the assignment whose page was asked for.
    Open(Box<(String, NonZeroU64)>),
    Control(Box<(AssistantDefenseControl, MobileDefenseControlChange)>),
    Settle {
        order: Box<ControlOrder>,
        /// It was already sent before.
        again: bool,
    },
}

#[cfg(feature = "onion")]
impl MobileDefenseReview {
    /// Single use, except that a page about checks or learning stays for its
    /// next preview. The guard ends here, before any suspension.
    fn take(&self, now: Instant, command: &MobileDefenseCommand) -> Result<Authority, Status> {
        let mut page = self.page.lock().map_err(|_| Status::RefreshRequired)?;
        let saved = page
            .take()
            .filter(|saved| now < saved.until)
            .ok_or(Status::RefreshRequired)?;
        if let Bound::Detail(detail) = &saved.state
            && matches!(command, MobileDefenseCommand::PreviewControl { .. })
        {
            *page = Some(Authority {
                grant: saved.grant,
                sharing: saved.sharing,
                until: saved.until,
                state: Bound::Detail(Arc::clone(detail)),
            });
        }
        Ok(saved)
    }
}

#[cfg(feature = "onion")]
impl Bound {
    /// The next host action, with what its answer belongs to.
    fn action(
        self,
        command: MobileDefenseCommand,
    ) -> Result<(AssistantDefenseAction, Option<Prepared>), Status> {
        match self {
            Self::View(shown) => match command {
                MobileDefenseCommand::PreviewWork {
                    index,
                    finding,
                    kind,
                } => {
                    let prepared = shown.work(index, finding, kind)?;
                    let work = prepared.0.clone();
                    Ok((
                        AssistantDefenseAction::Ask { work },
                        Some(Prepared::Work(Box::new(prepared))),
                    ))
                }
                MobileDefenseCommand::OpenChecks { index } => {
                    let row = shown.row(index)?;
                    let (id, expected) = (row.id.clone(), row.revision);
                    Ok((
                        AssistantDefenseAction::Checks {
                            id: id.clone(),
                            expected,
                        },
                        Some(Prepared::Open(Box::new((id, expected)))),
                    ))
                }
                MobileDefenseCommand::OpenLearning { index } => {
                    let row = shown.row(index)?;
                    let (id, expected) = (row.id.clone(), row.revision);
                    Ok((
                        AssistantDefenseAction::Learning {
                            id: id.clone(),
                            expected,
                        },
                        Some(Prepared::Open(Box::new((id, expected)))),
                    ))
                }
                command => {
                    let preview = shown.change(command)?;
                    let change = preview.0.clone();
                    Ok((
                        AssistantDefenseAction::Preview { change },
                        Some(Prepared::Change(Box::new(preview))),
                    ))
                }
            },
            Self::Reviewed(reviewed) if command == MobileDefenseCommand::Confirm => {
                let Reviewed {
                    change,
                    review,
                    review_until,
                } = *reviewed;
                let action = AssistantDefenseAction::Apply {
                    change,
                    review,
                    review_until,
                };
                Ok((action, None))
            }
            Self::Reviewed(_) => Err(Status::RefreshRequired),
            Self::Work(mut order) => {
                let again = order.sent;
                let expected = if again {
                    MobileDefenseCommand::CheckWork
                } else {
                    MobileDefenseCommand::Confirm
                };
                if command != expected {
                    return Err(Status::RefreshRequired);
                }
                order.sent = true;
                let action = AssistantDefenseAction::Start {
                    work: order.work.clone(),
                    review: order.review.clone(),
                    review_until: order.review_until,
                };
                Ok((action, Some(Prepared::Order { order, again })))
            }
            Self::Detail(detail) => {
                let MobileDefenseCommand::PreviewControl { control } = command else {
                    return Err(Status::RefreshRequired);
                };
                let prepared = detail.control(control)?;
                let control = prepared.0.clone();
                Ok((
                    AssistantDefenseAction::Propose { control },
                    Some(Prepared::Control(Box::new(prepared))),
                ))
            }
            Self::Control(mut order) => {
                let again = order.sent;
                let expected = if again {
                    MobileDefenseCommand::RepeatControl
                } else {
                    MobileDefenseCommand::Confirm
                };
                if command != expected {
                    return Err(Status::RefreshRequired);
                }
                order.sent = true;
                let action = AssistantDefenseAction::Settle {
                    control: order.control.clone(),
                    review: order.review.clone(),
                    review_until: order.review_until,
                };
                Ok((action, Some(Prepared::Settle { order, again })))
            }
        }
    }
}

/// Whole seconds after the host's own check. The host refuses any other end.
#[cfg(feature = "onion")]
fn end(checked: Timestamp, lifetime_secs: u32) -> Result<Timestamp, Status> {
    if lifetime_secs == 0 {
        return Err(Status::Denied);
    }
    checked
        .as_second()
        .checked_add(i64::from(lifetime_secs))
        .and_then(|second| Timestamp::from_second(second).ok())
        .ok_or(Status::Denied)
}

/// `Timestamp::MAX` is reserved for an end by revocation only.
#[cfg(feature = "onion")]
fn shown_end(end: Timestamp) -> Option<String> {
    (end != Timestamp::MAX).then(|| end.to_string())
}

#[cfg(feature = "onion")]
fn reference(id: &str) -> String {
    id.chars().take(12).collect()
}

/// These duties need stored limits, which an older assignment lacks.
#[cfg(feature = "onion")]
fn needs_limits(duty: MobileDefenseDuty) -> bool {
    match duty {
        MobileDefenseDuty::Notify
        | MobileDefenseDuty::Correlate
        | MobileDefenseDuty::Diagnose
        | MobileDefenseDuty::ChatEvidence
        | MobileDefenseDuty::Custody => true,
        MobileDefenseDuty::Orient
        | MobileDefenseDuty::Recommend
        | MobileDefenseDuty::Analyze
        | MobileDefenseDuty::Recover
        | MobileDefenseDuty::Learn => false,
    }
}

#[cfg(feature = "onion")]
impl Shown {
    fn row(&self, index: u32) -> Result<&AssistantDefenseAssignment, Status> {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.assignments.get(index))
            .ok_or(Status::RefreshRequired)
    }

    /// A name counts if the host offers it now or the replaced row has it.
    fn offers(&self, scope: &AssistantDefenseScope, old: Option<&AssistantDefenseScope>) -> bool {
        let known = |rows: &[String], offered: &[String], kept: Option<&Vec<String>>| {
            rows.iter()
                .all(|row| offered.contains(row) || kept.is_some_and(|kept| kept.contains(row)))
        };
        scope.valid()
            && known(&scope.rules, &self.choices.rules, old.map(|old| &old.rules))
            && known(
                &scope.classes,
                &self.choices.classes,
                old.map(|old| &old.classes),
            )
            && known(
                &scope.sources,
                &self.choices.sources,
                old.map(|old| &old.sources),
            )
    }

    fn change(&self, command: MobileDefenseCommand) -> Result<Preview, Status> {
        match command {
            MobileDefenseCommand::PreviewAssign { replace, terms } => {
                let row = replace.map(|index| self.row(index)).transpose()?;
                self.assign(row, terms)
            }
            MobileDefenseCommand::PreviewGrant {
                index,
                duties,
                lifetime_secs,
            } => self.grant(self.row(index)?, duties, lifetime_secs),
            MobileDefenseCommand::PreviewRevoke { index } => {
                let row = self.row(index)?;
                if row.grant.is_none() {
                    return Err(Status::Denied);
                }
                Ok((
                    AssistantDefenseChange::Revoke {
                        id: row.id.clone(),
                        expected: row.revision.get(),
                    },
                    MobileDefenseChange::Revoke {
                        reference: reference(&row.id),
                    },
                ))
            }
            MobileDefenseCommand::PreviewUnassign { index } => {
                let row = self.row(index)?;
                Ok((
                    AssistantDefenseChange::Unassign {
                        id: row.id.clone(),
                        expected: row.revision.get(),
                    },
                    MobileDefenseChange::Unassign {
                        reference: reference(&row.id),
                    },
                ))
            }
            MobileDefenseCommand::Inspect
            | MobileDefenseCommand::PreviewWork { .. }
            | MobileDefenseCommand::OpenChecks { .. }
            | MobileDefenseCommand::OpenLearning { .. }
            | MobileDefenseCommand::PreviewControl { .. }
            | MobileDefenseCommand::Confirm
            | MobileDefenseCommand::CheckWork
            | MobileDefenseCommand::RepeatControl => Err(Status::RefreshRequired),
        }
    }

    /// One kind of work under the grant that the finding was shown with. The
    /// host checks all of this again and decides.
    fn work(
        &self,
        index: u32,
        finding: MobileDefenseFinding,
        kind: MobileDefenseWorkKind,
    ) -> Result<(AssistantDefenseWork, MobileDefenseWork), Status> {
        let row = self.row(index)?;
        let grant = row
            .grant
            .as_ref()
            .filter(|grant| grant.revision.get() == finding.grant_revision)
            .ok_or(Status::RefreshRequired)?;
        let duty = |duty| grant.duties.contains(&duty);
        let (allowed, wanted) = match &kind {
            // Without a processor there is nobody to assess it.
            MobileDefenseWorkKind::Assess => (
                duty(AssistantDefenseDuty::Orient) && row.processor.is_some(),
                AssistantDefenseWorkKind::Assess {},
            ),
            MobileDefenseWorkKind::Recommend => (
                duty(AssistantDefenseDuty::Recommend),
                AssistantDefenseWorkKind::Recommend {},
            ),
            MobileDefenseWorkKind::Analyze => (
                duty(AssistantDefenseDuty::Analyze),
                AssistantDefenseWorkKind::Analyze {},
            ),
            MobileDefenseWorkKind::Collect { evidence } => (
                duty(AssistantDefenseDuty::Custody),
                AssistantDefenseWorkKind::Collect {
                    evidence: (*evidence).into(),
                },
            ),
            MobileDefenseWorkKind::SecondReview {
                reviewer,
                max_tokens,
                wall_secs,
            } => (
                duty(AssistantDefenseDuty::Orient) || duty(AssistantDefenseDuty::Recommend),
                AssistantDefenseWorkKind::SecondReview {
                    reviewer: AssistantInstanceId::parse(reviewer).map_err(|_| Status::Denied)?,
                    max_tokens: *max_tokens,
                    wall_secs: *wall_secs,
                },
            ),
        };
        // Only the host knows which rules a class covers.
        let covered = row.scope.rules.contains(&finding.rule) || !row.scope.classes.is_empty();
        let work = AssistantDefenseWork {
            id: row.id.clone(),
            expected: row.revision,
            finding_id: finding.finding_id.clone(),
            sentinel: finding.sentinel.clone(),
            sequence: finding.sequence,
            record_digest: finding.record_digest.clone(),
            kind: wanted,
        };
        if !allowed || !covered || !work.valid() {
            return Err(Status::Denied);
        }
        let shown = MobileDefenseWork {
            reference: reference(&row.id),
            finding,
            kind,
        };
        Ok((work, shown))
    }

    fn assign(
        &self,
        row: Option<&AssistantDefenseAssignment>,
        terms: MobileDefenseTerms,
    ) -> Result<Preview, Status> {
        let scope = AssistantDefenseScope::from(terms.scope);
        let policy = AssistantDefensePolicy::from(terms.limits);
        if !self.offers(&scope, row.map(|row| &row.scope))
            || !policy.valid()
            || policy.retain_secs == Some(0)
        {
            return Err(Status::Denied);
        }
        let processor = terms
            .processor
            .map(|index| {
                usize::try_from(index)
                    .ok()
                    .filter(|_| policy.max_tokens > 0)
                    .and_then(|index| self.choices.processors.get(index))
                    .cloned()
                    .ok_or(Status::Denied)
            })
            .transpose()?;
        let expires_at = terms
            .lifetime_secs
            .map_or(Ok(Timestamp::MAX), |secs| end(self.checked, secs))?;
        let shown = MobileDefenseChange::Assign {
            replaces: row.map(|row| reference(&row.id)),
            scope: (&scope).into(),
            limits: (&policy).into(),
            processor: processor.as_ref().map(Into::into),
            expires_at: shown_end(expires_at),
        };
        let change = AssistantDefenseChange::Assign {
            id: row.map(|row| row.id.clone()),
            expected: row.map_or(0, |row| row.revision.get()),
            scope,
            policy,
            processor,
            expires_at,
        };
        Ok((change, shown))
    }

    fn grant(
        &self,
        row: &AssistantDefenseAssignment,
        duties: Vec<MobileDefenseDuty>,
        lifetime_secs: Option<u32>,
    ) -> Result<Preview, Status> {
        if row.policy.is_none() && duties.iter().any(|duty| needs_limits(*duty)) {
            return Err(Status::Denied);
        }
        // A right never outlives its assignment.
        let expires_at = match lifetime_secs {
            Some(secs) => end(self.checked, secs)?.min(row.expires_at),
            None => row.expires_at,
        };
        let retained = row
            .policy
            .as_ref()
            .filter(|_| duties.contains(&MobileDefenseDuty::Learn))
            .and_then(|policy| policy.retain_secs);
        if let Some(keep) = retained
            && expires_at > end(self.checked, keep)?
        {
            return Err(Status::Denied);
        }
        let change = AssistantDefenseChange::Grant {
            id: row.id.clone(),
            expected: row.revision.get(),
            duties: duties.iter().copied().map(Into::into).collect(),
            expires_at,
        };
        let shown = MobileDefenseChange::Grant {
            reference: reference(&row.id),
            duties,
            expires_at: shown_end(expires_at),
        };
        Ok((change, shown))
    }
}

/// One row of a shown list. A list that is not shown offers nothing.
#[cfg(feature = "onion")]
fn listed<T>(rows: Option<&Vec<T>>, position: u32) -> Result<&T, Status> {
    let rows = rows.ok_or(Status::Denied)?;
    usize::try_from(position)
        .ok()
        .and_then(|index| rows.get(index))
        .ok_or(Status::RefreshRequired)
}

#[cfg(feature = "onion")]
impl Detail {
    /// The exact control behind the shown positions. The host checks all of
    /// this again and decides.
    fn control(
        &self,
        wanted: MobileDefenseControl,
    ) -> Result<(AssistantDefenseControl, MobileDefenseControlChange), Status> {
        let (kind, shown) = match &self.rows {
            Rows::Checks(checks) => checks_control(checks, wanted)?,
            Rows::Learning(learning) => learning_control(learning, wanted)?,
        };
        let control = AssistantDefenseControl {
            id: self.id.clone(),
            expected: self.expected,
            kind,
        };
        if !control.valid() {
            return Err(Status::Denied);
        }
        Ok((control, shown))
    }
}

/// Only sources and reads of the shown permission, at exactly its revision.
#[cfg(feature = "onion")]
fn checks_control(
    page: &AssistantDefenseChecks,
    wanted: MobileDefenseControl,
) -> Result<(AssistantDefenseControlKind, MobileDefenseControlChange), Status> {
    match wanted {
        MobileDefenseControl::AllowChecks { limits } => {
            let permitted = page.permitted.as_ref().ok_or(Status::Denied)?;
            if (limits.session && !permitted.session)
                || (limits.status && !permitted.status)
                || (limits.progress && !permitted.progress)
                || (limits.capture && !permitted.capture)
            {
                return Err(Status::Denied);
            }
            let chosen = limits
                .sources
                .iter()
                .map(|position| {
                    let position = u8::try_from(*position).ok()?;
                    permitted
                        .sources
                        .iter()
                        .find(|row| row.position == position)
                })
                .collect::<Option<Vec<_>>>()
                .ok_or(Status::Denied)?;
            let kind = AssistantDefenseControlKind::AllowChecks {
                limits: AssistantDefenseCheckLimits {
                    permission: permitted.revision,
                    sources: chosen.iter().map(|row| row.position).collect(),
                    session: limits.session,
                    status: limits.status,
                    progress: limits.progress,
                    max_queries: limits.max_queries,
                    max_secs: limits.max_secs,
                    budget: limits.budget,
                    capture: limits.capture,
                    escalate: limits.escalate,
                },
            };
            let sources = chosen.into_iter().map(Into::into).collect();
            let shown = MobileDefenseControlChange::AllowChecks { limits, sources };
            Ok((kind, shown))
        }
        MobileDefenseControl::WithdrawChecks if page.current.is_some() => Ok((
            AssistantDefenseControlKind::WithdrawChecks {},
            MobileDefenseControlChange::WithdrawChecks,
        )),
        MobileDefenseControl::WithdrawChecks
        | MobileDefenseControl::Field { .. }
        | MobileDefenseControl::Observe { .. }
        | MobileDefenseControl::AcceptLesson { .. }
        | MobileDefenseControl::DeclineLesson { .. }
        | MobileDefenseControl::RewordLesson { .. }
        | MobileDefenseControl::RemoveLesson { .. }
        | MobileDefenseControl::UseDecision { .. }
        | MobileDefenseControl::LearnAnswer { .. } => Err(Status::Denied),
    }
}

/// Only what the page lists. Every stored id comes from the page itself.
#[cfg(feature = "onion")]
fn learning_control(
    page: &AssistantDefenseLearning,
    wanted: MobileDefenseControl,
) -> Result<(AssistantDefenseControlKind, MobileDefenseControlChange), Status> {
    use AssistantDefenseControlKind as Kind;
    use MobileDefenseControl as Wanted;
    use MobileDefenseControlChange as Change;
    let enabled = |field: MobileDefenseField| {
        let field = AssistantDefenseField::from(field);
        page.fields.iter().find(|row| row.field == field)
    };
    Ok(match wanted {
        Wanted::Field { field, action } => {
            use MobileDefenseFieldAction as Action;
            let row = enabled(field);
            let offered = match action {
                Action::Enable => row.is_none(),
                Action::Disable | Action::Clear => row.is_some(),
                Action::Pin | Action::Unpin => row.is_some_and(|row| row.active),
            };
            if !offered {
                return Err(Status::Denied);
            }
            let shown = Change::Field { field, action };
            let field = field.into();
            let kind = match action {
                Action::Enable => Kind::EnableField { field },
                Action::Disable => Kind::DisableField { field },
                Action::Pin => Kind::PinField { field },
                Action::Unpin => Kind::UnpinField { field },
                Action::Clear => Kind::ClearField { field },
            };
            (kind, shown)
        }
        Wanted::Observe {
            decision,
            field,
            value,
        } => {
            let decision = listed(page.decisions.as_ref(), decision)?;
            let row = enabled(field)
                .filter(|row| row.active && !row.pinned)
                .filter(|row| row.field.accepts(value.into()))
                .ok_or(Status::Denied)?;
            if decision.usage == AssistantDefenseDecisionUse::Ignore {
                return Err(Status::Denied);
            }
            let earlier = row
                .observations
                .as_ref()
                .ok_or(Status::Denied)?
                .iter()
                .find(|row| row.receipt == decision.receipt);
            let kind = Kind::Observe {
                receipt: decision.receipt.clone(),
                field: field.into(),
                value: value.into(),
                replaces: earlier.map(|row| row.id.clone()),
            };
            let shown = Change::Observe {
                decision: decision.into(),
                field,
                value,
                earlier: earlier.map(|row| row.value.into()),
            };
            (kind, shown)
        }
        Wanted::AcceptLesson {
            suggestion,
            wording,
        } => {
            let row = listed(page.suggestions.as_ref(), suggestion)?;
            let kind = Kind::AcceptLesson {
                incident: row.lesson.incident.clone(),
                candidate: row.lesson.id.clone(),
                wording: wording.clone(),
            };
            let lesson = (&row.lesson).into();
            (kind, Change::AcceptLesson { lesson, wording })
        }
        Wanted::DeclineLesson { suggestion } => {
            let row = listed(page.suggestions.as_ref(), suggestion)?;
            if row.state != AssistantDefenseSuggestionState::Open {
                return Err(Status::Denied);
            }
            let kind = Kind::DeclineLesson {
                incident: row.lesson.incident.clone(),
                candidate: row.lesson.id.clone(),
            };
            let lesson = (&row.lesson).into();
            (kind, Change::DeclineLesson { lesson })
        }
        Wanted::RewordLesson {
            field,
            lesson,
            wording,
        } => {
            let row = enabled(field).ok_or(Status::Denied)?;
            let row = listed(row.lessons.as_ref(), lesson)?;
            if wording.is_none() && !row.own_text {
                return Err(Status::Denied);
            }
            let kind = Kind::RewordLesson {
                lesson: row.id.clone(),
                wording: wording.clone(),
            };
            let shown = Change::RewordLesson {
                field,
                lesson: row.into(),
                wording,
            };
            (kind, shown)
        }
        Wanted::RemoveLesson { field, lesson } => {
            let row = enabled(field).ok_or(Status::Denied)?;
            let row = listed(row.lessons.as_ref(), lesson)?;
            let kind = Kind::RemoveLesson {
                lesson: row.id.clone(),
            };
            let lesson = row.into();
            (kind, Change::RemoveLesson { field, lesson })
        }
        Wanted::UseDecision { decision, usage } => {
            let row = listed(page.decisions.as_ref(), decision)?;
            if row.usage == AssistantDefenseDecisionUse::from(usage) {
                return Err(Status::Denied);
            }
            let kind = Kind::UseDecision {
                receipt: row.receipt.clone(),
                usage: usage.into(),
            };
            let decision = row.into();
            (kind, Change::UseDecision { decision, usage })
        }
        Wanted::LearnAnswer { answer } => {
            let row = listed(page.answers.as_ref(), answer)?;
            let kind = Kind::LearnAnswer {
                receipt: row.receipt.clone(),
            };
            let answer = row.into();
            (kind, Change::LearnAnswer { answer })
        }
        Wanted::AllowChecks { .. } | Wanted::WithdrawChecks => return Err(Status::Denied),
    })
}

/// The page of one assignment that can be changed from here.
#[cfg(feature = "onion")]
fn opened((id, expected): (String, NonZeroU64), rows: Rows) -> Bound {
    Bound::Detail(Arc::new(Detail { id, expected, rows }))
}

/// What the page shows, what may follow it and the earliest end of both.
#[cfg(feature = "onion")]
fn project(
    result: AssistantDefenseResult,
    checked: Timestamp,
    expires: Timestamp,
    writable: bool,
    preview: Option<Prepared>,
) -> Result<(MobileDefenseResult, Option<Bound>, Timestamp), Status> {
    Ok(match result {
        AssistantDefenseResult::View { view } => {
            let AssistantDefenseView {
                assignments,
                choices,
                human_only,
            } = *view;
            let shown = MobileDefenseResult::View {
                assignments: assignments.iter().map(Into::into).collect(),
                rules: choices.rules.clone(),
                classes: choices.classes.clone(),
                sources: choices.sources.clone(),
                processors: choices.processors.iter().map(Into::into).collect(),
                human_only: human_only.into_iter().map(Into::into).collect(),
                writable,
            };
            let next = writable.then(|| {
                Bound::View(Box::new(Shown {
                    checked,
                    assignments,
                    choices,
                }))
            });
            (shown, next, expires)
        }
        AssistantDefenseResult::Review {
            review,
            review_until,
        } => {
            let (shown, next) = match preview {
                Some(Prepared::Change(preview)) => {
                    let (change, shown) = *preview;
                    let next = Bound::Reviewed(Box::new(Reviewed {
                        change,
                        review,
                        review_until,
                    }));
                    (MobileDefenseResult::Review { change: shown }, next)
                }
                Some(Prepared::Work(prepared)) => {
                    let (work, shown) = *prepared;
                    let next = Bound::Work(Box::new(Order {
                        work,
                        shown: shown.clone(),
                        review,
                        review_until,
                        sent: false,
                    }));
                    (MobileDefenseResult::WorkReview { work: shown }, next)
                }
                Some(
                    Prepared::Order { .. }
                    | Prepared::Open(_)
                    | Prepared::Control(_)
                    | Prepared::Settle { .. },
                )
                | None => return Err(Status::Unavailable),
            };
            (shown, Some(next), expires.min(review_until))
        }
        AssistantDefenseResult::Applied { assignment, replay } => (
            MobileDefenseResult::Applied {
                assignment: assignment.as_deref().map(Into::into),
                replay,
            },
            None,
            expires,
        ),
        AssistantDefenseResult::Overlap { display_name, .. } => {
            (MobileDefenseResult::Overlap { display_name }, None, expires)
        }
        AssistantDefenseResult::Conflict {} => (MobileDefenseResult::Conflict, None, expires),
        AssistantDefenseResult::Protected {} => (MobileDefenseResult::Protected, None, expires),
        AssistantDefenseResult::Work { state } => {
            let (work, next) = match preview {
                // The same work was already open. Its confirmation is not here.
                Some(Prepared::Work(prepared)) => {
                    let (_, shown) = *prepared;
                    (shown, None)
                }
                Some(Prepared::Order { order, .. }) => {
                    let open = matches!(
                        state,
                        AssistantDefenseWorkState::Queued | AssistantDefenseWorkState::Running
                    );
                    let shown = order.shown.clone();
                    (shown, open.then(|| Bound::Work(order)))
                }
                Some(
                    Prepared::Change(_)
                    | Prepared::Open(_)
                    | Prepared::Control(_)
                    | Prepared::Settle { .. },
                )
                | None => return Err(Status::Unavailable),
            };
            let shown = MobileDefenseResult::Work {
                work,
                state: state.into(),
            };
            (shown, next, expires)
        }
        AssistantDefenseResult::Checks { checks } => {
            let Some(Prepared::Open(page)) = preview else {
                return Err(Status::Unavailable);
            };
            let shown = MobileDefenseResult::Checks {
                checks: (&*checks).into(),
            };
            let next = writable.then(|| opened(*page, Rows::Checks(checks)));
            (shown, next, expires)
        }
        AssistantDefenseResult::Learning { learning } => {
            let Some(Prepared::Open(page)) = preview else {
                return Err(Status::Unavailable);
            };
            let shown = MobileDefenseResult::Learning {
                learning: (&*learning).into(),
            };
            let next = writable.then(|| opened(*page, Rows::Learning(learning)));
            (shown, next, expires)
        }
        AssistantDefenseResult::Proposed {
            review,
            review_until,
            until,
            replaces,
            removed,
        } => {
            let Some(Prepared::Control(prepared)) = preview else {
                return Err(Status::Unavailable);
            };
            let (control, change) = *prepared;
            let next = Bound::Control(Box::new(ControlOrder {
                control,
                shown: change.clone(),
                review,
                review_until,
                sent: false,
            }));
            let shown = MobileDefenseResult::ControlReview {
                change,
                until: until.and_then(shown_end),
                replaces,
                removed: removed.into(),
            };
            (shown, Some(next), expires.min(review_until))
        }
        AssistantDefenseResult::Settled { replay } => {
            let Some(Prepared::Settle { order, .. }) = preview else {
                return Err(Status::Unavailable);
            };
            let ControlOrder { shown: change, .. } = *order;
            (
                MobileDefenseResult::Settled { change, replay },
                None,
                expires,
            )
        }
        AssistantDefenseResult::Missing { reasons } => {
            let Some(Prepared::Control(_) | Prepared::Settle { .. }) = preview else {
                return Err(Status::Unavailable);
            };
            let reasons = reasons.into_iter().map(Into::into).collect();
            (MobileDefenseResult::Missing { reasons }, None, expires)
        }
    })
}

/// Whether the answer to confirmed work or a confirmed control may be lost, so
/// that the owner can ask again. A first confirmation that certainly was not
/// sent leaves nothing.
#[cfg(feature = "onion")]
fn may_have_started(status: Status, again: bool) -> bool {
    again || status == Status::Unconfirmed
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    /// The handle for the next step of one page.
    fn defense_review(
        &self,
        grant: NonZeroU64,
        sharing: NonZeroU64,
        until: Instant,
        state: Bound,
    ) -> Arc<MobileDefenseReview> {
        Arc::new(MobileDefenseReview {
            reader: Arc::downgrade(&self.reader),
            page: Mutex::new(Some(Authority {
                grant,
                sharing,
                until,
                state,
            })),
        })
    }

    async fn review_defense(
        &self,
        command: MobileDefenseCommand,
        reviewed: Option<Arc<MobileDefenseReview>>,
    ) -> Result<MobileDefensePage, Status> {
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let (grant_revision, sharing_revision, until, action, preview) = match reviewed {
            None if command == MobileDefenseCommand::Inspect => {
                let permissions = self
                    .exchange_permissions(
                        AssistantPermissionsRequest {
                            instance: self.reader.expected.clone(),
                            definition: self.definition.clone(),
                            config_revision: self.config_revision,
                        },
                        false,
                    )
                    .await?;
                let budget = valid_interval(permissions.checked_at, permissions.expires_at)
                    .min(LEASE_MILLIS);
                (
                    permissions.grant_revision,
                    None,
                    started + Duration::from_millis(budget),
                    AssistantDefenseAction::Inspect {},
                    None,
                )
            }
            Some(review) if review.reader.ptr_eq(&Arc::downgrade(&self.reader)) => {
                // Taken before any suspension.
                let saved = review.take(started, &command)?;
                let (action, preview) = saved.state.action(command)?;
                (
                    saved.grant,
                    Some(saved.sharing),
                    saved.until,
                    action,
                    preview,
                )
            }
            _ => return Err(Status::RefreshRequired),
        };
        let writing = action.writes();
        // A proposal only follows an answer to one of the others, so its host
        // knows it.
        let asking = matches!(
            action,
            AssistantDefenseAction::Ask { .. }
                | AssistantDefenseAction::Checks { .. }
                | AssistantDefenseAction::Learning { .. }
        );
        // A lost answer to a confirmation keeps its handle for the next
        // question of the owner. Nothing is repeated here.
        let sent = match &preview {
            Some(Prepared::Order { order, again }) => Some((Bound::Work(order.clone()), *again)),
            Some(Prepared::Settle { order, again }) => {
                Some((Bound::Control(order.clone()), *again))
            }
            _ => None,
        };
        let lost = |status: Status| {
            let (state, again) = sent?;
            let sharing = sharing_revision?;
            if !may_have_started(status, again) || !self.reader.current() {
                return None;
            }
            let until = started + Duration::from_millis(WORK_CHECK_MILLIS);
            let review = self.defense_review(grant_revision, sharing, until, state);
            Some(MobileDefensePage {
                status,
                valid_for_millis: WORK_CHECK_MILLIS,
                result: None,
                review: Some(review),
                grant_revision: Some(grant_revision.get()),
                sharing_revision: Some(sharing.get()),
            })
        };
        let request = AssistantDefenseRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let read = asking.then(|| AssistantDefenseRequest {
            action: AssistantDefenseAction::Inspect {},
            ..request.clone()
        });
        let reply = match self.exchange_defense(request, (writing, Some(until))).await {
            Ok(reply) => reply,
            Err(status) => {
                // An older host refuses to prepare work or to open these pages,
                // which is visible here only as unavailable. One more read
                // tells it from a lost connection. None of them stores
                // anything.
                if status == Status::Unavailable
                    && let Some(read) = read
                    && self
                        .exchange_defense(read, (false, Some(until)))
                        .await
                        .is_ok()
                {
                    return Err(Status::Unsupported);
                }
                // The host can still answer these after it stored the change.
                let status = match status {
                    Status::Revoked | Status::Denied | Status::Busy if writing => {
                        Status::Unconfirmed
                    }
                    status => status,
                };
                return lost(status).ok_or(status);
            }
        };
        let AssistantDefenseReply {
            grant_revision,
            sharing_revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = reply;
        let (result, next, expires) = project(result, checked_at, expires_at, writable, preview)?;
        let valid_for_millis = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid_for_millis);
        if Instant::now() >= until || !self.reader.current() {
            let status = if writing {
                Status::Unconfirmed
            } else {
                Status::RefreshRequired
            };
            return lost(status).ok_or(status);
        }
        // The state of confirmed work can be asked for longer than one answer
        // lasts, and an opened page stays for its next previews.
        let valid_for_millis = match &next {
            Some(Bound::Work(order)) if order.sent => WORK_CHECK_MILLIS,
            Some(Bound::Detail(_)) => DETAIL_MILLIS,
            _ => valid_for_millis,
        };
        let until = started + Duration::from_millis(valid_for_millis);
        let review =
            next.map(|state| self.defense_review(grant_revision, sharing_revision, until, state));
        Ok(MobileDefensePage {
            status: Status::Ready,
            valid_for_millis,
            result: Some(result),
            review,
            grant_revision: Some(grant_revision.get()),
            sharing_revision: Some(sharing_revision.get()),
        })
    }
}

#[cfg(feature = "onion")]
macro_rules! mirrored {
    ($host:ident, $mobile:ident, $($variant:ident),+) => {
        impl From<$host> for $mobile {
            fn from(item: $host) -> Self {
                match item { $($host::$variant => Self::$variant),+ }
            }
        }

        impl From<$mobile> for $host {
            fn from(item: $mobile) -> Self {
                match item { $($mobile::$variant => Self::$variant),+ }
            }
        }
    };
}

#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseDuty,
    MobileDefenseDuty,
    Orient,
    Recommend,
    Analyze,
    Recover,
    Learn,
    Notify,
    Correlate,
    Diagnose,
    ChatEvidence,
    Custody
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseEvidence,
    MobileDefenseEvidence,
    FindingRecord,
    DefenseAudit
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseWorkState,
    MobileDefenseWorkState,
    Queued,
    Running,
    Done,
    NotStarted,
    Refused,
    Unknown
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantHumanAction,
    MobileDefenseHumanAction,
    AnswerTickets,
    Enforce,
    Sign
);
#[cfg(feature = "onion")]
mirrored!(
    ImpactSeverity,
    MobileDefenseSeverity,
    Info,
    Low,
    Medium,
    High,
    Critical
);

#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseField,
    MobileDefenseField,
    DecisionPattern,
    WorkingStyle,
    ReviewFocus,
    Limitation,
    IncidentLesson,
    PolicyImprovement
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseFieldValue,
    MobileDefenseFieldValue,
    Observed,
    OneOff,
    SummaryFirst,
    EvidenceFirst,
    ExplainUncertainty,
    ExplainImpact
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseDecisionUse,
    MobileDefenseDecisionUse,
    Normal,
    Pin,
    Ignore,
    Forget
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseMissing,
    MobileDefenseMissing,
    Limits,
    DiagnoseDuty,
    LearnDuty,
    DiagnosticPermission,
    PermissionChanged,
    PermissionEnded,
    SourceNotPermitted,
    ReadNotPermitted,
    CaptureNotPermitted,
    QueryLimit,
    OtherDevice,
    FieldNotEnabled,
    FieldAlreadyEnabled,
    FieldPinned,
    FieldFull,
    LeadingRuleOnly,
    SingleSensors,
    AnswerRight,
    AnswerUnknown,
    ProtectionSource,
    StoreUnreadable,
    StoreFull,
    Unchanged
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseChecksState,
    MobileDefenseChecksState,
    NotAllowed,
    Allowed,
    Ended,
    Unknown
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseLessonOrigin,
    MobileDefenseLessonOrigin,
    OperatorDecision,
    SensorCoverage,
    Proposal,
    DefenseReceipt,
    Assessment,
    SecondOpinion,
    RecoveryPlan
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseConfidence,
    MobileDefenseConfidence,
    ConflictingEvidence,
    SingleIncident,
    RepeatedObservation
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantDefenseSuggestionState,
    MobileDefenseSuggestionState,
    Open,
    UpdatesAccepted,
    Declined
);

#[cfg(feature = "onion")]
impl From<&AssistantDefenseCheckLimits> for MobileDefenseCheckLimits {
    fn from(item: &AssistantDefenseCheckLimits) -> Self {
        Self {
            sources: item.sources.iter().copied().map(u32::from).collect(),
            session: item.session,
            status: item.status,
            progress: item.progress,
            max_queries: item.max_queries,
            max_secs: item.max_secs,
            budget: item.budget,
            capture: item.capture,
            escalate: item.escalate,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseCheckSource> for MobileDefenseCheckSource {
    fn from(item: &AssistantDefenseCheckSource) -> Self {
        Self {
            position: item.position.into(),
            phone: item.kind == EndpointKind::Android,
            display_name: item.display_name.clone(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseChecks> for MobileDefenseChecks {
    fn from(item: &AssistantDefenseChecks) -> Self {
        let permitted = item.permitted.as_ref();
        Self {
            state: item.state.into(),
            current: item.current.as_ref().map(|row| MobileDefenseCurrentChecks {
                limits: (&row.limits).into(),
                until: row.until.and_then(shown_end),
                names_shown_sources: permitted
                    .is_some_and(|shown| shown.revision == row.limits.permission),
            }),
            permitted: permitted.map(|row| MobileDefensePermittedChecks {
                sources: row.sources.iter().map(Into::into).collect(),
                session: row.session,
                status: row.status,
                progress: row.progress,
                capture: row.capture,
                until: row.until.and_then(shown_end),
            }),
            started_24h: item.started_24h,
            missing: item.missing.iter().copied().map(Into::into).collect(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantDefenseLessonKind> for MobileDefenseLessonKind {
    fn from(item: AssistantDefenseLessonKind) -> Self {
        use AssistantDefenseLessonKind as Wire;
        match item {
            Wire::KnownGap { gap } => Self::KnownGap { gap: gap.into() },
            Wire::FalseAlarm {} => Self::FalseAlarm,
            Wire::LateCoverage {} => Self::LateCoverage,
            Wire::RecoveryHeld {} => Self::RecoveryHeld,
            Wire::RecoveryReopened {} => Self::RecoveryReopened,
            Wire::ReviewRule {} => Self::ReviewRule,
            Wire::ImproveCoverage {} => Self::ImproveCoverage,
            Wire::CheckRecovery {} => Self::CheckRecovery,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseLessonSource> for MobileDefenseLessonSource {
    fn from(item: &AssistantDefenseLessonSource) -> Self {
        Self {
            origin: item.origin.into(),
            observed_unix: item.observed_unix,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseLesson> for MobileDefenseLesson {
    fn from(item: &AssistantDefenseLesson) -> Self {
        Self {
            incident: reference(&item.incident),
            kind: item.lesson.into(),
            sources: item.sources.iter().map(Into::into).collect(),
            conflicts: item.conflicts.iter().map(Into::into).collect(),
            incomplete: item.incomplete,
            confidence: item.confidence.into(),
            own_text: item.own_text,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseDecision> for MobileDefenseDecision {
    fn from(item: &AssistantDefenseDecision) -> Self {
        Self {
            answer: item.answer.into(),
            decided_unix: item.decided_unix,
            usage: item.usage.into(),
            own_text: item.own_text,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseAnswer> for MobileDefenseAnswer {
    fn from(item: &AssistantDefenseAnswer) -> Self {
        Self {
            answer: item.answer.into(),
            decided_unix: item.decided_unix,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseLearning> for MobileDefenseLearning {
    fn from(item: &AssistantDefenseLearning) -> Self {
        let decision = |receipt: &str| {
            item.decisions
                .as_ref()?
                .iter()
                .position(|row| row.receipt == receipt)
                .and_then(|index| u32::try_from(index).ok())
        };
        Self {
            fields: item
                .fields
                .iter()
                .map(|row| MobileDefenseLearnedField {
                    field: row.field.into(),
                    active: row.active,
                    pinned: row.pinned,
                    until: row.until.and_then(shown_end),
                    observations: row.observations.as_ref().map(|rows| {
                        rows.iter()
                            .map(|row| MobileDefenseObservation {
                                value: row.value.into(),
                                decided_unix: row.decided_unix,
                                decision: decision(&row.receipt),
                            })
                            .collect()
                    }),
                    lessons: row
                        .lessons
                        .as_ref()
                        .map(|rows| rows.iter().map(Into::into).collect()),
                })
                .collect(),
            decisions: item
                .decisions
                .as_ref()
                .map(|rows| rows.iter().map(Into::into).collect()),
            answers: item
                .answers
                .as_ref()
                .map(|rows| rows.iter().map(Into::into).collect()),
            suggestions: item.suggestions.as_ref().map(|rows| {
                rows.iter()
                    .map(|row| MobileDefenseSuggestion {
                        state: row.state.into(),
                        lesson: (&row.lesson).into(),
                    })
                    .collect()
            }),
            omitted: item.omitted,
            others_hidden: item.others_hidden,
            missing: item.missing.iter().copied().map(Into::into).collect(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseScope> for MobileDefenseScope {
    fn from(item: &AssistantDefenseScope) -> Self {
        Self {
            rules: item.rules.clone(),
            classes: item.classes.clone(),
            sources: item.sources.clone(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobileDefenseScope> for AssistantDefenseScope {
    fn from(item: MobileDefenseScope) -> Self {
        Self {
            rules: item.rules,
            classes: item.classes,
            sources: item.sources,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefensePolicy> for MobileDefenseLimits {
    fn from(item: &AssistantDefensePolicy) -> Self {
        Self {
            cadence_secs: item.cadence_secs,
            max_runs: item.max_runs,
            max_tokens: item.max_tokens,
            concurrency: item.concurrency,
            quiet: item.contact.quiet.as_ref().map(|quiet| MobileDefenseQuiet {
                time_zone: quiet.time_zone.clone(),
                from_minute: quiet.from_minute,
                until_minute: quiet.until_minute,
            }),
            min_interval_secs: item.contact.min_interval_secs,
            severity_floor: item.contact.severity_floor.into(),
            retain_secs: item.retain_secs,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobileDefenseLimits> for AssistantDefensePolicy {
    fn from(item: MobileDefenseLimits) -> Self {
        Self {
            cadence_secs: item.cadence_secs,
            max_runs: item.max_runs,
            max_tokens: item.max_tokens,
            concurrency: item.concurrency,
            contact: AssistantDefenseContact {
                quiet: item.quiet.map(|quiet| AssistantQuietHours {
                    time_zone: quiet.time_zone,
                    from_minute: quiet.from_minute,
                    until_minute: quiet.until_minute,
                }),
                min_interval_secs: item.min_interval_secs,
                severity_floor: item.severity_floor.into(),
            },
            retain_secs: item.retain_secs,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseProcessor> for MobileDefenseProcessor {
    fn from(item: &AssistantDefenseProcessor) -> Self {
        Self {
            route: item.route.clone(),
            model: item.model.clone(),
            destination: item.destination.clone(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantDefenseAssignment> for MobileDefenseAssignment {
    fn from(item: &AssistantDefenseAssignment) -> Self {
        Self {
            reference: reference(&item.id),
            revision: item.revision.get(),
            scope: (&item.scope).into(),
            limits: item.policy.as_ref().map(Into::into),
            processor: item.processor.as_ref().map(Into::into),
            expires_at: shown_end(item.expires_at),
            grant: item.grant.as_ref().map(|grant| MobileDefenseGrant {
                duties: grant.duties.iter().copied().map(Into::into).collect(),
                expires_at: shown_end(grant.expires_at),
                revision: Some(grant.revision.get()),
            }),
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_protocol::{
        dod::{TriageAnswer, incident::Uncertainty},
        uia::{
            AssistantDefenseCurrentChecks, AssistantDefenseGrant, AssistantDefenseLearnedField,
            AssistantDefenseObservation, AssistantDefensePermittedChecks,
            AssistantDefenseSuggestion,
        },
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const DAY: u32 = 86_400;

    fn limits() -> MobileDefenseLimits {
        MobileDefenseLimits {
            cadence_secs: 3_600,
            max_runs: 24,
            max_tokens: 0,
            concurrency: 1,
            quiet: None,
            min_interval_secs: 3_600,
            severity_floor: MobileDefenseSeverity::Medium,
            retain_secs: None,
        }
    }

    fn terms(rules: &[&str]) -> MobileDefenseTerms {
        MobileDefenseTerms {
            scope: MobileDefenseScope {
                rules: rules.iter().map(|rule| (*rule).to_owned()).collect(),
                classes: Vec::new(),
                sources: Vec::new(),
            },
            limits: limits(),
            processor: None,
            lifetime_secs: None,
        }
    }

    fn assignment(
        end: Timestamp,
        limits: Option<MobileDefenseLimits>,
    ) -> AssistantDefenseAssignment {
        AssistantDefenseAssignment {
            id: "ef".repeat(32),
            revision: NonZeroU64::MIN.saturating_add(6),
            scope: terms(&["earlier.rule"]).scope.into(),
            policy: limits.map(Into::into),
            processor: None,
            expires_at: end,
            grant: None,
        }
    }

    /// The host clock is deliberately not on a whole second.
    fn shown(rows: Vec<AssistantDefenseAssignment>) -> Result<Shown, Box<dyn std::error::Error>> {
        Ok(Shown {
            checked: Timestamp::from_millisecond(1_000_500)?,
            assignments: rows,
            choices: AssistantDefenseChoices {
                rules: (0..20).map(|index| format!("rule.{index}")).collect(),
                classes: vec!["egress".into()],
                sources: Vec::new(),
                processors: vec![AssistantDefenseProcessor {
                    route: "security".into(),
                    model: "small".into(),
                    destination: "this host".into(),
                    revision: NonZeroU64::MIN,
                }],
            },
        })
    }

    fn assign(terms: MobileDefenseTerms) -> MobileDefenseCommand {
        MobileDefenseCommand::PreviewAssign {
            replace: None,
            terms,
        }
    }

    fn grant(duties: &[MobileDefenseDuty], lifetime_secs: Option<u32>) -> MobileDefenseCommand {
        MobileDefenseCommand::PreviewGrant {
            index: 0,
            duties: duties.to_vec(),
            lifetime_secs,
        }
    }

    /// The shown finding belongs to a grant with this revision.
    const GRANT: NonZeroU64 = NonZeroU64::MIN.saturating_add(2);

    fn granted(duties: &[AssistantDefenseDuty]) -> AssistantDefenseAssignment {
        AssistantDefenseAssignment {
            grant: Some(AssistantDefenseGrant {
                revision: GRANT,
                duties: duties.to_vec(),
                expires_at: Timestamp::MAX,
            }),
            ..assignment(Timestamp::MAX, Some(limits()))
        }
    }

    fn finding() -> MobileDefenseFinding {
        MobileDefenseFinding {
            finding_id: "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b".into(),
            sentinel: "7a2b8c1e-9d4a-4b7e-9a6f-1c2d3e4f5a6b".into(),
            sequence: 9,
            record_digest: "cd".repeat(32),
            rule: "earlier.rule".into(),
            grant_revision: GRANT.get(),
        }
    }

    fn second(max_tokens: u32, wall_secs: u32) -> MobileDefenseWorkKind {
        MobileDefenseWorkKind::SecondReview {
            reviewer: "second".into(),
            max_tokens,
            wall_secs,
        }
    }

    /// The reviewed work on [`finding`], as the page keeps it.
    fn ordered() -> Result<Bound, Box<dyn std::error::Error>> {
        let page = shown(vec![granted(&[AssistantDefenseDuty::Recommend])])?;
        let (_, prepared) = Bound::View(Box::new(page))
            .action(MobileDefenseCommand::PreviewWork {
                index: 0,
                finding: finding(),
                kind: MobileDefenseWorkKind::Recommend,
            })
            .map_err(|_| "ask")?;
        let result = AssistantDefenseResult::Review {
            review: "ab".repeat(32),
            review_until: Timestamp::from_second(1_050)?,
        };
        let (shown, next, until) = project(
            result,
            Timestamp::from_second(1_000)?,
            Timestamp::from_second(1_060)?,
            true,
            prepared,
        )
        .map_err(|_| "review")?;
        assert!(matches!(
            shown,
            MobileDefenseResult::WorkReview { work }
                if work.finding == finding() && work.kind == MobileDefenseWorkKind::Recommend
        ));
        assert_eq!(until, Timestamp::from_second(1_050)?);
        next.ok_or_else(|| "nothing to confirm".into())
    }

    #[test]
    fn a_new_assignment_lasts_until_revoked_unless_an_end_was_chosen() -> TestResult {
        let shown = shown(Vec::new())?;
        let (change, display) = shown
            .change(assign(terms(&["rule.0"])))
            .map_err(|_| "assign")?;
        assert!(matches!(
            change,
            AssistantDefenseChange::Assign { id: None, expected: 0, expires_at, .. }
                if expires_at == Timestamp::MAX
        ));
        assert!(matches!(
            display,
            MobileDefenseChange::Assign {
                replaces: None,
                expires_at: None,
                ..
            }
        ));
        let mut limited = terms(&["rule.0"]);
        limited.lifetime_secs = Some(DAY);
        let (change, _) = shown.change(assign(limited)).map_err(|_| "assign")?;
        assert!(matches!(
            change,
            AssistantDefenseChange::Assign { expires_at, .. }
                if expires_at.as_second() == 1_000 + i64::from(DAY)
                    && expires_at.subsec_nanosecond() == 0
        ));
        Ok(())
    }

    #[test]
    fn only_offered_or_already_assigned_names_are_accepted() -> TestResult {
        let shown = shown(vec![assignment(Timestamp::MAX, Some(limits()))])?;
        let many: Vec<_> = (0..17).map(|index| format!("rule.{index}")).collect();
        let many: Vec<_> = many.iter().map(String::as_str).collect();
        for refused in [
            &["foreign"][..],
            &["earlier.rule"],
            &[],
            &["rule.0", "rule.0"],
            &many,
        ] {
            assert!(shown.change(assign(terms(refused))).is_err(), "{refused:?}");
        }
        assert!(shown.change(assign(terms(&many[..16]))).is_ok());
        let replaced = MobileDefenseCommand::PreviewAssign {
            replace: Some(0),
            terms: terms(&["earlier.rule"]),
        };
        let (change, _) = shown.change(replaced).map_err(|_| "replace")?;
        assert!(matches!(
            change,
            AssistantDefenseChange::Assign { id: Some(id), expected: 7, .. }
                if id == "ef".repeat(32)
        ));
        Ok(())
    }

    #[test]
    fn a_processor_needs_a_token_budget_and_a_shown_position() -> TestResult {
        let shown = shown(Vec::new())?;
        for (tokens, processor, accepted) in [(0, 0, false), (20_000, 0, true), (20_000, 1, false)]
        {
            let mut terms = terms(&["rule.0"]);
            terms.limits.max_tokens = tokens;
            terms.processor = Some(processor);
            assert_eq!(shown.change(assign(terms)).is_ok(), accepted);
        }
        Ok(())
    }

    #[test]
    fn duties_never_outlive_their_assignment() -> TestResult {
        let last = Timestamp::from_second(1_000 + 2 * i64::from(DAY))?;
        let shown = shown(vec![assignment(last, Some(limits()))])?;
        for (lifetime, expected) in [
            (None, last),
            (Some(DAY), Timestamp::from_second(1_000 + i64::from(DAY))?),
            (Some(9 * DAY), last),
        ] {
            let (change, _) = shown
                .change(grant(&[MobileDefenseDuty::Orient], lifetime))
                .map_err(|_| "grant")?;
            assert!(matches!(
                change,
                AssistantDefenseChange::Grant { expires_at, expected: 7, .. }
                    if expires_at == expected
            ));
        }
        assert!(shown.change(grant(&[], Some(0))).is_err());
        assert!(shown.change(grant(&[], None)).is_ok());
        Ok(())
    }

    #[test]
    fn an_older_assignment_refuses_duties_that_need_limits() -> TestResult {
        let shown = shown(vec![assignment(Timestamp::MAX, None)])?;
        assert!(
            shown
                .change(grant(&[MobileDefenseDuty::Notify], None))
                .is_err()
        );
        assert!(
            shown
                .change(grant(&[MobileDefenseDuty::Learn], None))
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn learning_ends_within_the_agreed_retention() -> TestResult {
        let limits = MobileDefenseLimits {
            retain_secs: Some(DAY),
            ..limits()
        };
        let shown = shown(vec![assignment(Timestamp::MAX, Some(limits))])?;
        let learn = [MobileDefenseDuty::Learn];
        assert!(shown.change(grant(&learn, None)).is_err());
        assert!(shown.change(grant(&learn, Some(DAY + 1))).is_err());
        assert!(shown.change(grant(&learn, Some(DAY))).is_ok());
        assert!(
            shown
                .change(grant(&[MobileDefenseDuty::Orient], None))
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn nothing_is_confirmed_without_its_preview_or_beyond_the_page() -> TestResult {
        let mut row = assignment(Timestamp::MAX, Some(limits()));
        let revoke = |index| MobileDefenseCommand::PreviewRevoke { index };
        let page = shown(vec![row.clone()])?;
        // Nothing has been granted yet.
        assert!(page.change(revoke(0)).is_err());
        row.grant = Some(AssistantDefenseGrant {
            revision: NonZeroU64::MIN,
            duties: vec![AssistantDefenseDuty::Orient],
            expires_at: Timestamp::MAX,
        });
        let page = shown(vec![row])?;
        assert!(page.change(revoke(0)).is_ok());
        assert!(page.change(revoke(1)).is_err());
        assert!(
            page.change(MobileDefenseCommand::PreviewUnassign { index: u32::MAX })
                .is_err()
        );
        let (change, _) = page.change(revoke(0)).map_err(|_| "revoke")?;
        assert!(
            Bound::View(Box::new(page))
                .action(MobileDefenseCommand::Confirm)
                .is_err()
        );
        let reviewed = || {
            Bound::Reviewed(Box::new(Reviewed {
                change: change.clone(),
                review: "ab".repeat(32),
                review_until: Timestamp::MAX,
            }))
        };
        assert!(reviewed().action(revoke(0)).is_err());
        assert!(matches!(
            reviewed().action(MobileDefenseCommand::Confirm),
            Ok((AssistantDefenseAction::Apply { change: sent, .. }, None)) if sent == change
        ));
        Ok(())
    }

    #[test]
    fn work_needs_its_duty_the_shown_grant_and_a_covered_rule() -> TestResult {
        use AssistantDefenseDuty as Duty;
        use MobileDefenseWorkKind as Kind;
        let collect = Kind::Collect {
            evidence: MobileDefenseEvidence::DefenseAudit,
        };
        for (kind, allowing) in [
            (Kind::Assess, &[Duty::Orient][..]),
            (Kind::Recommend, &[Duty::Recommend][..]),
            (Kind::Analyze, &[Duty::Analyze][..]),
            (collect, &[Duty::Custody][..]),
            (second(2_048, 10), &[Duty::Orient, Duty::Recommend][..]),
        ] {
            for duty in [
                Duty::Orient,
                Duty::Recommend,
                Duty::Analyze,
                Duty::Recover,
                Duty::Learn,
                Duty::Notify,
                Duty::Correlate,
                Duty::Diagnose,
                Duty::ChatEvidence,
                Duty::Custody,
            ] {
                let mut row = granted(&[duty]);
                row.processor = shown(Vec::new())?.choices.processors.pop();
                let page = shown(vec![row])?;
                assert_eq!(
                    page.work(0, finding(), kind.clone()).is_ok(),
                    allowing.contains(&duty),
                    "{kind:?} {duty:?}"
                );
            }
        }

        // Nobody could assess it without a processor.
        let page = shown(vec![granted(&[Duty::Orient])])?;
        assert!(matches!(
            page.work(0, finding(), Kind::Assess),
            Err(Status::Denied)
        ));
        let other_grant = MobileDefenseFinding {
            grant_revision: GRANT.get() + 1,
            ..finding()
        };
        assert!(matches!(
            page.work(0, other_grant, second(2_048, 10)),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            page.work(1, finding(), second(2_048, 10)),
            Err(Status::RefreshRequired)
        ));
        let other_rule = || MobileDefenseFinding {
            rule: "egress-flow".into(),
            ..finding()
        };
        assert!(matches!(
            page.work(0, other_rule(), second(2_048, 10)),
            Err(Status::Denied)
        ));
        let mut row = granted(&[Duty::Orient]);
        row.scope.classes = vec!["egress".into()];
        let page = shown(vec![row])?;
        assert!(page.work(0, other_rule(), second(2_048, 10)).is_ok());

        assert!(page.work(0, finding(), second(100_000, 3_600)).is_ok());
        for (tokens, secs) in [(2_047, 10), (100_001, 10), (2_048, 9), (2_048, 3_601)] {
            assert!(matches!(
                page.work(0, finding(), second(tokens, secs)),
                Err(Status::Denied)
            ));
        }
        let nobody = Kind::SecondReview {
            reviewer: String::new(),
            max_tokens: 2_048,
            wall_secs: 10,
        };
        assert!(matches!(
            page.work(0, finding(), nobody),
            Err(Status::Denied)
        ));
        let mut malformed = finding();
        malformed.record_digest.truncate(12);
        assert!(matches!(
            page.work(0, malformed, second(2_048, 10)),
            Err(Status::Denied)
        ));
        Ok(())
    }

    #[test]
    fn a_question_names_the_exact_assignment_and_finding() -> TestResult {
        let page = shown(vec![granted(&[AssistantDefenseDuty::Custody])])?;
        let kind = MobileDefenseWorkKind::Collect {
            evidence: MobileDefenseEvidence::FindingRecord,
        };
        let (action, prepared) = Bound::View(Box::new(page))
            .action(MobileDefenseCommand::PreviewWork {
                index: 0,
                finding: finding(),
                kind,
            })
            .map_err(|_| "ask")?;
        assert!(!action.writes());
        let expected = AssistantDefenseWork {
            id: "ef".repeat(32),
            expected: NonZeroU64::MIN.saturating_add(6),
            finding_id: finding().finding_id,
            sentinel: finding().sentinel,
            sequence: 9,
            record_digest: finding().record_digest,
            kind: AssistantDefenseWorkKind::Collect {
                evidence: AssistantDefenseEvidence::FindingRecord,
            },
        };
        assert!(matches!(
            action,
            AssistantDefenseAction::Ask { work } if work == expected
        ));
        assert!(matches!(
            prepared,
            Some(Prepared::Work(prepared)) if prepared.0 == expected
        ));
        Ok(())
    }

    #[test]
    fn confirmed_work_is_only_ever_repeated_exactly() -> TestResult {
        assert!(ordered()?.action(MobileDefenseCommand::CheckWork).is_err());
        assert!(ordered()?.action(MobileDefenseCommand::Inspect).is_err());
        let (first, prepared) = ordered()?
            .action(MobileDefenseCommand::Confirm)
            .map_err(|_| "confirm")?;
        assert!(matches!(
            &first,
            AssistantDefenseAction::Start { work, review, review_until }
                if work.finding_id == finding().finding_id
                    && work.kind == AssistantDefenseWorkKind::Recommend {}
                    && *review == "ab".repeat(32)
                    && review_until.as_second() == 1_050
        ));
        let Some(Prepared::Order { order, again }) = prepared else {
            return Err("no order".into());
        };
        assert!(!again && order.sent);
        assert!(
            Bound::Work(order.clone())
                .action(MobileDefenseCommand::Confirm)
                .is_err()
        );
        let (repeated, prepared) = Bound::Work(order)
            .action(MobileDefenseCommand::CheckWork)
            .map_err(|_| "check")?;
        assert!(repeated == first);
        assert!(matches!(
            prepared,
            Some(Prepared::Order { again: true, .. })
        ));
        Ok(())
    }

    #[test]
    fn only_open_work_can_be_asked_about_again() -> TestResult {
        use AssistantDefenseWorkState as State;
        for (state, open) in [
            (State::Queued, true),
            (State::Running, true),
            (State::Done, false),
            (State::NotStarted, false),
            (State::Refused, false),
            (State::Unknown, false),
        ] {
            let (_, prepared) = ordered()?
                .action(MobileDefenseCommand::Confirm)
                .map_err(|_| "confirm")?;
            let (shown, next, _) = project(
                AssistantDefenseResult::Work { state },
                Timestamp::UNIX_EPOCH,
                Timestamp::MAX,
                true,
                prepared,
            )
            .map_err(|_| "work")?;
            assert!(matches!(
                shown,
                MobileDefenseResult::Work { work, state: told }
                    if work.finding == finding()
                        && told == MobileDefenseWorkState::from(state)
            ));
            assert_eq!(
                matches!(next, Some(Bound::Work(order)) if order.sent),
                open,
                "{state:?}"
            );
        }
        // Only a confirmation that certainly was not sent leaves no question.
        assert!(!may_have_started(Status::Unavailable, false));
        assert!(may_have_started(Status::Unconfirmed, false));
        assert!(may_have_started(Status::Unavailable, true));
        Ok(())
    }

    #[test]
    fn an_answer_without_its_question_is_refused() -> TestResult {
        let state = AssistantDefenseWorkState::Done;
        let answer = |result, prepared| {
            project(
                result,
                Timestamp::UNIX_EPOCH,
                Timestamp::MAX,
                true,
                prepared,
            )
        };
        assert!(answer(AssistantDefenseResult::Work { state }, None).is_err());
        let page = shown(vec![granted(&[])])?;
        let change = page
            .change(MobileDefenseCommand::PreviewRevoke { index: 0 })
            .map_err(|_| "revoke")?;
        let change = Some(Prepared::Change(Box::new(change)));
        assert!(answer(AssistantDefenseResult::Work { state }, change).is_err());

        // The same work was already open under another confirmation.
        let asked = shown(vec![granted(&[AssistantDefenseDuty::Recommend])])?
            .work(0, finding(), MobileDefenseWorkKind::Recommend)
            .map_err(|_| "work")?;
        let asked = Some(Prepared::Work(Box::new(asked)));
        let (_, next, _) =
            answer(AssistantDefenseResult::Work { state }, asked).map_err(|_| "open")?;
        assert!(next.is_none());

        // A confirmation is never answered with a new review.
        let (_, prepared) = ordered()?
            .action(MobileDefenseCommand::Confirm)
            .map_err(|_| "confirm")?;
        let review = AssistantDefenseResult::Review {
            review: "ab".repeat(32),
            review_until: Timestamp::MAX,
        };
        assert!(answer(review, prepared).is_err());
        Ok(())
    }

    #[test]
    fn a_read_only_page_allows_no_next_step() -> TestResult {
        for writable in [false, true] {
            let view = AssistantDefenseView {
                assignments: Vec::new(),
                choices: shown(Vec::new())?.choices,
                human_only: AssistantHumanAction::ALL.to_vec(),
            };
            let result = AssistantDefenseResult::View {
                view: Box::new(view),
            };
            let (shown, next, _) = project(
                result,
                Timestamp::UNIX_EPOCH,
                Timestamp::MAX,
                writable,
                None,
            )
            .map_err(|_| "view")?;
            assert_eq!(next.is_some(), writable);
            assert!(matches!(
                shown,
                MobileDefenseResult::View { human_only, .. } if human_only.len() == 3
            ));
        }
        Ok(())
    }

    /// The revision of the shown diagnostic permission.
    const PERMISSION: NonZeroU64 = NonZeroU64::MIN.saturating_add(4);
    const FIRST: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
    const SECOND: &str = "7a2b8c1e-9d4a-4b7e-9a6f-1c2d3e4f5a6b";
    const OPEN: &str = "1b2b8c1e-9d4a-4b7e-9a6f-1c2d3e4f5a6b";

    /// Two sources without an approved recording, and an earlier choice.
    fn checks(earlier: Option<NonZeroU64>) -> AssistantDefenseChecks {
        AssistantDefenseChecks {
            state: match earlier {
                Some(_) => AssistantDefenseChecksState::Allowed,
                None => AssistantDefenseChecksState::NotAllowed,
            },
            current: earlier.map(|permission| AssistantDefenseCurrentChecks {
                limits: AssistantDefenseCheckLimits {
                    permission,
                    sources: vec![2],
                    session: false,
                    status: true,
                    progress: false,
                    max_queries: 3,
                    max_secs: 45,
                    budget: 4,
                    capture: false,
                    escalate: true,
                },
                until: None,
            }),
            permitted: Some(AssistantDefensePermittedChecks {
                revision: PERMISSION,
                sources: vec![
                    AssistantDefenseCheckSource {
                        position: 1,
                        kind: EndpointKind::Server,
                        display_name: Some("Server".into()),
                    },
                    AssistantDefenseCheckSource {
                        position: 2,
                        kind: EndpointKind::Android,
                        display_name: None,
                    },
                ],
                session: true,
                status: true,
                progress: false,
                capture: false,
                until: None,
            }),
            started_24h: None,
            missing: Vec::new(),
        }
    }

    fn check_limits(sources: &[u32]) -> MobileDefenseCheckLimits {
        MobileDefenseCheckLimits {
            sources: sources.to_vec(),
            session: true,
            status: true,
            progress: false,
            max_queries: 12,
            max_secs: 45,
            budget: 4,
            capture: false,
            escalate: true,
        }
    }

    fn allow(limits: MobileDefenseCheckLimits) -> MobileDefenseControl {
        MobileDefenseControl::AllowChecks { limits }
    }

    fn lesson(
        id: &str,
        lesson: AssistantDefenseLessonKind,
        own_text: bool,
    ) -> AssistantDefenseLesson {
        AssistantDefenseLesson {
            id: id.repeat(32),
            incident: "0c".repeat(32),
            lesson,
            sources: vec![AssistantDefenseLessonSource {
                origin: AssistantDefenseLessonOrigin::OperatorDecision,
                observed_unix: None,
            }],
            conflicts: Vec::new(),
            incomplete: true,
            confidence: AssistantDefenseConfidence::SingleIncident,
            own_text,
        }
    }

    fn enabled(
        field: AssistantDefenseField,
        active: bool,
        pinned: bool,
    ) -> AssistantDefenseLearnedField {
        AssistantDefenseLearnedField {
            field,
            active,
            pinned,
            until: None,
            observations: Some(Vec::new()),
            lessons: Some(Vec::new()),
        }
    }

    /// One observed decision, one ignored decision, one open answer, one
    /// lesson with an own wording, one suggestion of each state. The working
    /// style is protected, the improvements have ended and the review focus
    /// and the limitations are off.
    fn learned() -> AssistantDefenseLearning {
        use AssistantDefenseField as Field;
        use AssistantDefenseLessonKind as Lesson;
        use AssistantDefenseSuggestionState as State;
        let decision = |receipt: &str, usage| AssistantDefenseDecision {
            receipt: receipt.into(),
            answer: TriageAnswer::TreatAsLow,
            decided_unix: 900,
            usage,
            own_text: false,
        };
        let mut pattern = enabled(Field::DecisionPattern, true, false);
        pattern.observations = Some(vec![AssistantDefenseObservation {
            id: "0a".repeat(32),
            value: AssistantDefenseFieldValue::Observed,
            receipt: FIRST.into(),
            decided_unix: 900,
        }]);
        let mut lessons = enabled(Field::IncidentLesson, true, false);
        lessons.lessons = Some(vec![
            lesson("1a", Lesson::FalseAlarm {}, true),
            lesson("1b", Lesson::LateCoverage {}, false),
        ]);
        let suggestion = |id, state| AssistantDefenseSuggestion {
            state,
            lesson: lesson(id, Lesson::RecoveryHeld {}, false),
        };
        AssistantDefenseLearning {
            fields: vec![
                pattern,
                enabled(Field::WorkingStyle, true, true),
                lessons,
                enabled(Field::PolicyImprovement, false, false),
            ],
            decisions: Some(vec![
                decision(SECOND, AssistantDefenseDecisionUse::Ignore),
                decision(FIRST, AssistantDefenseDecisionUse::Normal),
            ]),
            answers: Some(vec![AssistantDefenseAnswer {
                receipt: OPEN.into(),
                answer: TriageAnswer::AllowCurrent,
                decided_unix: 950,
            }]),
            suggestions: Some(vec![
                suggestion("2a", State::Open),
                suggestion("2b", State::UpdatesAccepted),
                suggestion("2c", State::Declined),
            ]),
            omitted: 0,
            others_hidden: false,
            missing: Vec::new(),
        }
    }

    fn detail(rows: Rows) -> Arc<Detail> {
        Arc::new(Detail {
            id: "ef".repeat(32),
            expected: NonZeroU64::MIN.saturating_add(6),
            rows,
        })
    }

    fn checks_page() -> Arc<Detail> {
        detail(Rows::Checks(Box::new(checks(Some(PERMISSION)))))
    }

    fn learning_page() -> Arc<Detail> {
        detail(Rows::Learning(Box::new(learned())))
    }

    /// The control behind [`MobileDefenseControl::WithdrawChecks`] as the page
    /// keeps it before its confirmation.
    fn proposed() -> Result<Bound, Box<dyn std::error::Error>> {
        let (action, prepared) = Bound::Detail(checks_page())
            .action(MobileDefenseCommand::PreviewControl {
                control: MobileDefenseControl::WithdrawChecks,
            })
            .map_err(|_| "propose")?;
        assert!(!action.writes());
        assert!(matches!(action, AssistantDefenseAction::Propose { .. }));
        let result = AssistantDefenseResult::Proposed {
            review: "ab".repeat(32),
            review_until: Timestamp::from_second(1_050)?,
            until: None,
            replaces: true,
            removed: 2,
        };
        let (shown, next, until) = project(
            result,
            Timestamp::from_second(1_000)?,
            Timestamp::from_second(1_060)?,
            true,
            prepared,
        )
        .map_err(|_| "proposed")?;
        assert_eq!(
            shown,
            MobileDefenseResult::ControlReview {
                change: MobileDefenseControlChange::WithdrawChecks,
                until: None,
                replaces: true,
                removed: 2,
            }
        );
        assert_eq!(until, Timestamp::from_second(1_050)?);
        next.ok_or_else(|| "nothing to confirm".into())
    }

    fn handle(state: Bound, until: Instant) -> MobileDefenseReview {
        MobileDefenseReview {
            reader: Weak::new(),
            page: Mutex::new(Some(Authority {
                grant: NonZeroU64::MIN,
                sharing: NonZeroU64::MIN,
                until,
                state,
            })),
        }
    }

    #[test]
    fn a_page_opens_for_the_exact_row_of_a_writable_view() -> TestResult {
        let view = || -> Result<Bound, Box<dyn std::error::Error>> {
            Ok(Bound::View(Box::new(shown(vec![granted(&[])])?)))
        };
        let revision = NonZeroU64::MIN.saturating_add(6);
        let (action, prepared) = view()?
            .action(MobileDefenseCommand::OpenChecks { index: 0 })
            .map_err(|_| "checks")?;
        assert!(matches!(
            action,
            AssistantDefenseAction::Checks { id, expected }
                if id == "ef".repeat(32) && expected == revision
        ));
        assert!(matches!(
            prepared,
            Some(Prepared::Open(page)) if *page == ("ef".repeat(32), revision)
        ));
        let (action, _) = view()?
            .action(MobileDefenseCommand::OpenLearning { index: 0 })
            .map_err(|_| "learning")?;
        assert!(matches!(
            action,
            AssistantDefenseAction::Learning { id, expected }
                if id == "ef".repeat(32) && expected == revision
        ));
        for command in [
            MobileDefenseCommand::OpenChecks { index: 1 },
            MobileDefenseCommand::OpenLearning { index: u32::MAX },
            MobileDefenseCommand::PreviewControl {
                control: MobileDefenseControl::WithdrawChecks,
            },
            MobileDefenseCommand::RepeatControl,
        ] {
            assert!(matches!(
                view()?.action(command),
                Err(Status::RefreshRequired)
            ));
        }
        // A page that may only be read brings no handle for a change.
        for writable in [false, true] {
            let page = Some(Prepared::Open(Box::new(("ef".repeat(32), revision))));
            let result = AssistantDefenseResult::Checks {
                checks: Box::new(checks(None)),
            };
            let (_, next, _) = project(
                result,
                Timestamp::UNIX_EPOCH,
                Timestamp::MAX,
                writable,
                page,
            )
            .map_err(|_| "checks")?;
            assert_eq!(matches!(next, Some(Bound::Detail(_))), writable);
        }
        Ok(())
    }

    #[test]
    fn checks_stay_inside_the_shown_permission() -> TestResult {
        let page = checks_page();
        let (control, shown) = page
            .control(allow(check_limits(&[2, 1])))
            .map_err(|_| "allow")?;
        assert_eq!(control.id, "ef".repeat(32));
        assert_eq!(control.expected.get(), 7);
        assert!(matches!(
            control.kind,
            AssistantDefenseControlKind::AllowChecks { limits }
                if limits.permission == PERMISSION
                    && limits.sources == [2, 1]
                    && limits.max_queries == 12
        ));
        let MobileDefenseControlChange::AllowChecks { limits, sources } = shown else {
            return Err("no checks".into());
        };
        assert_eq!(limits, check_limits(&[2, 1]));
        assert_eq!(
            sources
                .iter()
                .map(|row| (row.position, row.phone))
                .collect::<Vec<_>>(),
            [(2, true), (1, false)]
        );

        let refused = |limits| matches!(page.control(allow(limits)), Err(Status::Denied));
        for sources in [&[][..], &[3], &[0], &[256], &[257], &[1, 1]] {
            assert!(refused(check_limits(sources)), "{sources:?}");
        }
        assert!(refused(MobileDefenseCheckLimits {
            progress: true,
            ..check_limits(&[1])
        }));
        assert!(refused(MobileDefenseCheckLimits {
            capture: true,
            ..check_limits(&[1])
        }));
        assert!(refused(MobileDefenseCheckLimits {
            session: false,
            status: false,
            ..check_limits(&[1])
        }));
        assert!(refused(MobileDefenseCheckLimits {
            max_queries: 13,
            ..check_limits(&[1])
        }));
        let mut without = checks(None);
        without.permitted = None;
        let without = detail(Rows::Checks(Box::new(without)));
        for control in [
            allow(check_limits(&[1])),
            // Nothing was allowed, so nothing can be withdrawn.
            MobileDefenseControl::WithdrawChecks,
            MobileDefenseControl::LearnAnswer { answer: 0 },
        ] {
            assert!(matches!(without.control(control), Err(Status::Denied)));
        }
        assert!(matches!(
            learning_page().control(allow(check_limits(&[1]))),
            Err(Status::Denied)
        ));
        Ok(())
    }

    #[test]
    fn positions_of_an_earlier_permission_name_no_shown_source() {
        for (revision, named) in [
            (PERMISSION, true),
            (PERMISSION.saturating_add(1), false),
            (NonZeroU64::MIN, false),
        ] {
            let shown = MobileDefenseChecks::from(&checks(Some(revision)));
            let current = shown.current.map(|row| row.names_shown_sources);
            assert_eq!(current, Some(named), "{revision}");
        }
        let mut page = checks(Some(PERMISSION));
        page.permitted = None;
        let shown = MobileDefenseChecks::from(&page);
        assert!(shown.current.is_some_and(|row| !row.names_shown_sources));
        // Unknown never turns into zero.
        assert_eq!(shown.started_24h, None);
        page.started_24h = Some(0);
        assert_eq!(MobileDefenseChecks::from(&page).started_24h, Some(0));
    }

    #[test]
    fn a_page_of_learning_keeps_unknown_apart_from_nothing() {
        let mut page = learned();
        let shown = MobileDefenseLearning::from(&page);
        let observed = shown.fields[0].observations.as_deref();
        // Its decision is the second one shown.
        assert_eq!(
            observed.map(|rows| rows.iter().map(|row| row.decision).collect::<Vec<_>>()),
            Some(vec![Some(1)])
        );
        assert_eq!(shown.fields[1].observations.as_deref(), Some(&[][..]));
        assert!(shown.suggestions.is_some_and(|rows| {
            rows.iter()
                .all(|row| row.lesson.incident == "0c0c0c0c0c0c" && row.lesson.incomplete)
        }));
        page.decisions = None;
        page.answers = None;
        page.suggestions = None;
        page.fields[0].observations = None;
        page.fields[2].lessons = None;
        let shown = MobileDefenseLearning::from(&page);
        assert_eq!(
            (shown.decisions, shown.answers, shown.suggestions),
            (None, None, None)
        );
        assert_eq!(shown.fields[0].observations, None);
        assert_eq!(shown.fields[2].lessons, None);
        // What is not shown can carry no change.
        let page = detail(Rows::Learning(Box::new(page)));
        for control in [
            MobileDefenseControl::LearnAnswer { answer: 0 },
            MobileDefenseControl::UseDecision {
                decision: 0,
                usage: MobileDefenseDecisionUse::Forget,
            },
            MobileDefenseControl::DeclineLesson { suggestion: 0 },
            MobileDefenseControl::RemoveLesson {
                field: MobileDefenseField::IncidentLesson,
                lesson: 0,
            },
        ] {
            assert!(matches!(page.control(control), Err(Status::Denied)));
        }
    }

    #[test]
    fn every_learning_control_names_exactly_the_shown_entry() -> TestResult {
        use AssistantDefenseControlKind as Kind;
        use MobileDefenseControl as Wanted;
        use MobileDefenseField as Field;
        use MobileDefenseFieldAction as Action;
        let field = |field, action| Wanted::Field { field, action };
        let pattern = AssistantDefenseField::DecisionPattern;
        for (wanted, expected) in [
            (
                field(Field::Limitation, Action::Enable),
                Kind::EnableField {
                    field: AssistantDefenseField::Limitation,
                },
            ),
            (
                field(Field::DecisionPattern, Action::Disable),
                Kind::DisableField { field: pattern },
            ),
            (
                field(Field::DecisionPattern, Action::Pin),
                Kind::PinField { field: pattern },
            ),
            (
                field(Field::WorkingStyle, Action::Unpin),
                Kind::UnpinField {
                    field: AssistantDefenseField::WorkingStyle,
                },
            ),
            (
                field(Field::DecisionPattern, Action::Clear),
                Kind::ClearField { field: pattern },
            ),
            (
                Wanted::AcceptLesson {
                    suggestion: 1,
                    wording: Some("Ask first.".into()),
                },
                Kind::AcceptLesson {
                    incident: "0c".repeat(32),
                    candidate: "2b".repeat(32),
                    wording: Some("Ask first.".into()),
                },
            ),
            (
                // A declined suggestion can still be accepted.
                Wanted::AcceptLesson {
                    suggestion: 2,
                    wording: None,
                },
                Kind::AcceptLesson {
                    incident: "0c".repeat(32),
                    candidate: "2c".repeat(32),
                    wording: None,
                },
            ),
            (
                Wanted::DeclineLesson { suggestion: 0 },
                Kind::DeclineLesson {
                    incident: "0c".repeat(32),
                    candidate: "2a".repeat(32),
                },
            ),
            (
                Wanted::RewordLesson {
                    field: Field::IncidentLesson,
                    lesson: 0,
                    wording: None,
                },
                Kind::RewordLesson {
                    lesson: "1a".repeat(32),
                    wording: None,
                },
            ),
            (
                Wanted::RemoveLesson {
                    field: Field::IncidentLesson,
                    lesson: 1,
                },
                Kind::RemoveLesson {
                    lesson: "1b".repeat(32),
                },
            ),
            (
                Wanted::UseDecision {
                    decision: 0,
                    usage: MobileDefenseDecisionUse::Forget,
                },
                Kind::UseDecision {
                    receipt: SECOND.into(),
                    usage: AssistantDefenseDecisionUse::Forget,
                },
            ),
            (
                Wanted::LearnAnswer { answer: 0 },
                Kind::LearnAnswer {
                    receipt: OPEN.into(),
                },
            ),
        ] {
            let name = format!("{wanted:?}");
            let (control, _) = learning_page()
                .control(wanted)
                .map_err(|_| format!("refused {name}"))?;
            assert!(control.kind == expected, "{name}");
        }
        Ok(())
    }

    #[test]
    fn learning_offers_only_what_its_page_allows() {
        use MobileDefenseControl as Wanted;
        use MobileDefenseField as Field;
        use MobileDefenseFieldAction as Action;
        let field = |field, action| Wanted::Field { field, action };
        let refused = |wanted: Wanted| {
            let name = format!("{wanted:?}");
            let answer = learning_page().control(wanted);
            assert!(matches!(answer, Err(Status::Denied)), "{name}");
        };
        refused(field(Field::DecisionPattern, Action::Enable));
        // Ended, but still listed.
        refused(field(Field::PolicyImprovement, Action::Enable));
        refused(field(Field::PolicyImprovement, Action::Pin));
        refused(field(Field::ReviewFocus, Action::Clear));
        refused(field(Field::ReviewFocus, Action::Disable));
        for suggestion in [1, 2] {
            refused(Wanted::DeclineLesson { suggestion });
        }
        refused(Wanted::UseDecision {
            decision: 0,
            usage: MobileDefenseDecisionUse::Ignore,
        });
        refused(Wanted::WithdrawChecks);
        let reword = |lesson, wording: Option<String>| Wanted::RewordLesson {
            field: Field::IncidentLesson,
            lesson,
            wording,
        };
        // There is no own wording to take back.
        refused(reword(1, None));
        let long = "a".repeat(241);
        for wording in ["", " edge", "edge ", "two\nlines", long.as_str()] {
            refused(reword(0, Some(wording.into())));
            refused(Wanted::AcceptLesson {
                suggestion: 0,
                wording: Some(wording.into()),
            });
        }
        let longest = reword(0, Some("a".repeat(240)));
        assert!(learning_page().control(longest).is_ok());
        for beyond in [
            reword(2, Some("Ask first.".into())),
            Wanted::AcceptLesson {
                suggestion: 3,
                wording: None,
            },
            Wanted::UseDecision {
                decision: u32::MAX,
                usage: MobileDefenseDecisionUse::Pin,
            },
            Wanted::LearnAnswer { answer: 1 },
        ] {
            assert!(matches!(
                learning_page().control(beyond),
                Err(Status::RefreshRequired)
            ));
        }
    }

    #[test]
    fn a_correction_names_the_shown_observation_it_replaces() -> TestResult {
        use MobileDefenseField as Field;
        use MobileDefenseFieldValue as Value;
        let observe = |decision, field, value| MobileDefenseControl::Observe {
            decision,
            field,
            value,
        };
        let (control, shown) = learning_page()
            .control(observe(1, Field::DecisionPattern, Value::OneOff))
            .map_err(|_| "correct")?;
        assert!(
            control.kind
                == AssistantDefenseControlKind::Observe {
                    receipt: FIRST.into(),
                    field: AssistantDefenseField::DecisionPattern,
                    value: AssistantDefenseFieldValue::OneOff,
                    replaces: Some("0a".repeat(32)),
                }
        );
        assert!(matches!(
            shown,
            MobileDefenseControlChange::Observe {
                earlier: Some(Value::Observed),
                decision,
                ..
            } if decision.decided_unix == 900
        ));
        let mut page = learned();
        page.fields[0].observations = Some(Vec::new());
        let (control, shown) = detail(Rows::Learning(Box::new(page.clone())))
            .control(observe(1, Field::DecisionPattern, Value::OneOff))
            .map_err(|_| "observe")?;
        assert!(matches!(
            control.kind,
            AssistantDefenseControlKind::Observe { replaces: None, .. }
        ));
        assert!(matches!(
            shown,
            MobileDefenseControlChange::Observe { earlier: None, .. }
        ));
        page.fields[0].observations = None;
        let unknown = detail(Rows::Learning(Box::new(page.clone())));
        page.fields[0] = enabled(AssistantDefenseField::DecisionPattern, false, false);
        let ended = detail(Rows::Learning(Box::new(page)));
        for (page, control) in [
            // This decision is ignored.
            (
                learning_page(),
                observe(0, Field::DecisionPattern, Value::OneOff),
            ),
            // Protected against changes.
            (
                learning_page(),
                observe(1, Field::WorkingStyle, Value::SummaryFirst),
            ),
            // Off.
            (
                learning_page(),
                observe(1, Field::ReviewFocus, Value::ExplainImpact),
            ),
            // A value of another field.
            (
                learning_page(),
                observe(1, Field::DecisionPattern, Value::ExplainImpact),
            ),
            (unknown, observe(1, Field::DecisionPattern, Value::OneOff)),
            (ended, observe(1, Field::DecisionPattern, Value::OneOff)),
        ] {
            let name = format!("{control:?}");
            assert!(
                matches!(page.control(control), Err(Status::Denied)),
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn only_a_page_of_checks_or_learning_stays_for_the_next_preview() -> TestResult {
        let now = Instant::now();
        let until = now + Duration::from_secs(60);
        let preview = MobileDefenseCommand::PreviewControl {
            control: MobileDefenseControl::WithdrawChecks,
        };
        let page = handle(Bound::Detail(checks_page()), until);
        for _ in 0..2 {
            assert!(matches!(
                page.take(now, &preview),
                Ok(Authority {
                    state: Bound::Detail(_),
                    ..
                })
            ));
        }
        assert!(matches!(
            page.take(until, &preview),
            Err(Status::RefreshRequired)
        ));
        // An ended page does not come back.
        assert!(page.take(now, &preview).is_err());
        let page = handle(Bound::Detail(checks_page()), until);
        assert!(page.take(now, &MobileDefenseCommand::Confirm).is_ok());
        assert!(page.take(now, &preview).is_err());
        for state in [
            Bound::View(Box::new(shown(Vec::new())?)),
            ordered()?,
            proposed()?,
        ] {
            let page = handle(state, until);
            assert!(page.take(now, &preview).is_ok());
            assert!(page.take(now, &preview).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_confirmed_control_is_only_ever_repeated_exactly() -> TestResult {
        for command in [
            MobileDefenseCommand::RepeatControl,
            MobileDefenseCommand::CheckWork,
            MobileDefenseCommand::Inspect,
        ] {
            assert!(proposed()?.action(command).is_err());
        }
        let (first, prepared) = proposed()?
            .action(MobileDefenseCommand::Confirm)
            .map_err(|_| "confirm")?;
        assert!(first.writes());
        assert!(matches!(
            &first,
            AssistantDefenseAction::Settle { control, review, review_until }
                if control.kind == AssistantDefenseControlKind::WithdrawChecks {}
                    && *review == "ab".repeat(32)
                    && review_until.as_second() == 1_050
        ));
        let Some(Prepared::Settle { order, again }) = prepared else {
            return Err("no order".into());
        };
        assert!(!again && order.sent);
        assert!(
            Bound::Control(order.clone())
                .action(MobileDefenseCommand::Confirm)
                .is_err()
        );
        let (repeated, prepared) = Bound::Control(order)
            .action(MobileDefenseCommand::RepeatControl)
            .map_err(|_| "repeat")?;
        assert!(repeated == first);
        assert!(matches!(
            prepared,
            Some(Prepared::Settle { again: true, .. })
        ));
        Ok(())
    }

    #[test]
    fn an_answer_about_a_control_needs_its_question() -> TestResult {
        let answer = |result, prepared| {
            project(
                result,
                Timestamp::UNIX_EPOCH,
                Timestamp::MAX,
                true,
                prepared,
            )
        };
        let opened = || Some(Prepared::Open(Box::new(("ef".repeat(32), PERMISSION))));
        let asked = || -> Result<Option<Prepared>, Box<dyn std::error::Error>> {
            let control = checks_page()
                .control(MobileDefenseControl::WithdrawChecks)
                .map_err(|_| "control")?;
            Ok(Some(Prepared::Control(Box::new(control))))
        };
        let confirmed = || -> Result<Option<Prepared>, Box<dyn std::error::Error>> {
            let (_, prepared) = proposed()?
                .action(MobileDefenseCommand::Confirm)
                .map_err(|_| "confirm")?;
            Ok(prepared)
        };
        let page = || AssistantDefenseResult::Checks {
            checks: Box::new(checks(None)),
        };
        let learning = || AssistantDefenseResult::Learning {
            learning: Box::new(learned()),
        };
        let proposal = || AssistantDefenseResult::Proposed {
            review: "ab".repeat(32),
            review_until: Timestamp::MAX,
            until: None,
            replaces: false,
            removed: 0,
        };
        let settled = || AssistantDefenseResult::Settled { replay: true };
        let missing = || AssistantDefenseResult::Missing {
            reasons: vec![AssistantDefenseMissing::Unchanged],
        };
        for result in [page(), learning(), proposal(), settled(), missing()] {
            assert!(answer(result, None).is_err());
        }
        for result in [proposal(), settled(), missing()] {
            assert!(answer(result, opened()).is_err());
        }
        for result in [page(), learning(), settled()] {
            assert!(answer(result, asked()?).is_err());
        }
        for result in [page(), learning(), proposal()] {
            assert!(answer(result, confirmed()?).is_err());
        }
        for prepared in [opened(), asked()?, confirmed()?] {
            let review = AssistantDefenseResult::Review {
                review: "ab".repeat(32),
                review_until: Timestamp::MAX,
            };
            assert!(answer(review, prepared).is_err());
        }
        assert!(matches!(
            answer(learning(), opened()),
            Ok((
                MobileDefenseResult::Learning { .. },
                Some(Bound::Detail(_)),
                _
            ))
        ));
        assert!(matches!(
            answer(settled(), confirmed()?),
            Ok((
                MobileDefenseResult::Settled {
                    change: MobileDefenseControlChange::WithdrawChecks,
                    replay: true,
                },
                None,
                _,
            ))
        ));
        for prepared in [asked()?, confirmed()?] {
            assert!(matches!(
                answer(missing(), prepared),
                Ok((MobileDefenseResult::Missing { reasons }, None, _))
                    if reasons == [MobileDefenseMissing::Unchanged]
            ));
        }
        Ok(())
    }

    #[test]
    fn every_name_of_checks_and_learning_keeps_its_meaning_both_ways() {
        macro_rules! both_ways {
            ($host:ident, $mobile:ident, $($variant:ident),+) => {
                for item in [$($host::$variant),+] {
                    let mobile = $mobile::from(item);
                    assert_eq!(format!("{mobile:?}"), format!("{item:?}"));
                    assert_eq!($host::from(mobile), item);
                }
            };
        }
        for field in AssistantDefenseField::ALL {
            let mobile = MobileDefenseField::from(field);
            assert_eq!(format!("{mobile:?}"), format!("{field:?}"));
            assert_eq!(AssistantDefenseField::from(mobile), field);
        }
        both_ways!(
            AssistantDefenseFieldValue,
            MobileDefenseFieldValue,
            Observed,
            OneOff,
            SummaryFirst,
            EvidenceFirst,
            ExplainUncertainty,
            ExplainImpact
        );
        both_ways!(
            AssistantDefenseDecisionUse,
            MobileDefenseDecisionUse,
            Normal,
            Pin,
            Ignore,
            Forget
        );
        both_ways!(
            AssistantDefenseMissing,
            MobileDefenseMissing,
            Limits,
            DiagnoseDuty,
            LearnDuty,
            DiagnosticPermission,
            PermissionChanged,
            PermissionEnded,
            SourceNotPermitted,
            ReadNotPermitted,
            CaptureNotPermitted,
            QueryLimit,
            OtherDevice,
            FieldNotEnabled,
            FieldAlreadyEnabled,
            FieldPinned,
            FieldFull,
            LeadingRuleOnly,
            SingleSensors,
            AnswerRight,
            AnswerUnknown,
            ProtectionSource,
            StoreUnreadable,
            StoreFull,
            Unchanged
        );
        both_ways!(
            AssistantDefenseChecksState,
            MobileDefenseChecksState,
            NotAllowed,
            Allowed,
            Ended,
            Unknown
        );
        both_ways!(
            AssistantDefenseLessonOrigin,
            MobileDefenseLessonOrigin,
            OperatorDecision,
            SensorCoverage,
            Proposal,
            DefenseReceipt,
            Assessment,
            SecondOpinion,
            RecoveryPlan
        );
        both_ways!(
            AssistantDefenseConfidence,
            MobileDefenseConfidence,
            ConflictingEvidence,
            SingleIncident,
            RepeatedObservation
        );
        both_ways!(
            AssistantDefenseSuggestionState,
            MobileDefenseSuggestionState,
            Open,
            UpdatesAccepted,
            Declined
        );
        assert_eq!(
            MobileDefenseLessonKind::from(AssistantDefenseLessonKind::KnownGap {
                gap: Uncertainty::TargetUnknown,
            }),
            MobileDefenseLessonKind::KnownGap {
                gap: MobileDodUncertainty::TargetUnknown,
            }
        );
    }

    #[test]
    fn every_duty_and_severity_keeps_its_meaning_both_ways() {
        for duty in [
            AssistantDefenseDuty::Orient,
            AssistantDefenseDuty::Recommend,
            AssistantDefenseDuty::Analyze,
            AssistantDefenseDuty::Recover,
            AssistantDefenseDuty::Learn,
            AssistantDefenseDuty::Notify,
            AssistantDefenseDuty::Correlate,
            AssistantDefenseDuty::Diagnose,
            AssistantDefenseDuty::ChatEvidence,
            AssistantDefenseDuty::Custody,
        ] {
            let mobile = MobileDefenseDuty::from(duty);
            assert_eq!(format!("{mobile:?}"), format!("{duty:?}"));
            assert_eq!(AssistantDefenseDuty::from(mobile), duty);
        }
        for severity in [
            ImpactSeverity::Info,
            ImpactSeverity::Low,
            ImpactSeverity::Medium,
            ImpactSeverity::High,
            ImpactSeverity::Critical,
        ] {
            let mobile = MobileDefenseSeverity::from(severity);
            assert_eq!(ImpactSeverity::from(mobile), severity);
        }
        for evidence in [
            AssistantDefenseEvidence::FindingRecord,
            AssistantDefenseEvidence::DefenseAudit,
        ] {
            let mobile = MobileDefenseEvidence::from(evidence);
            assert_eq!(format!("{mobile:?}"), format!("{evidence:?}"));
            assert_eq!(AssistantDefenseEvidence::from(mobile), evidence);
        }
        for state in [
            AssistantDefenseWorkState::Queued,
            AssistantDefenseWorkState::Running,
            AssistantDefenseWorkState::Done,
            AssistantDefenseWorkState::NotStarted,
            AssistantDefenseWorkState::Refused,
            AssistantDefenseWorkState::Unknown,
        ] {
            let mobile = MobileDefenseWorkState::from(state);
            assert_eq!(format!("{mobile:?}"), format!("{state:?}"));
            assert_eq!(AssistantDefenseWorkState::from(mobile), state);
        }
    }
}
