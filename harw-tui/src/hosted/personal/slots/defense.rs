//! Protection state of the server.

use super::super::{Command, clean};
use super::Domain;
use crate::i18n::{tr, tr_args_for, tr_for};
use harw_config::UiLanguage;
use harw_protocol::{
    dod::{TriageAnswer, incident::Uncertainty},
    uia::{
        ASSISTANT_DEFENSE_WORDING_BYTES, AssistantDefenseConfidence, AssistantDefenseControlKind,
        AssistantDefenseDecisionUse, AssistantDefenseDuty, AssistantDefenseField,
        AssistantDefenseFieldValue, AssistantDefenseLessonKind, AssistantDefenseLessonOrigin,
        AssistantDefenseMissing, AssistantDefenseSuggestionState, AssistantDefenseWorkState,
        AssistantHumanAction,
    },
};
use harw_types::ImpactSeverity;
use zeroize::Zeroizing;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
    /// The current findings of this assistant, to ask for work on one.
    Findings,
    /// `review` names the page that offered the step. The driver keeps the
    /// draft, so a step carries positions and at most an own wording.
    Step {
        review: String,
        step: Step,
    },
}

/// Every position refers to the page before. A field step moves on to the next
/// offered value.
#[derive(Clone)]
pub enum Step {
    /// Form for a new assignment.
    New,
    /// Form that replaces the terms of one assignment.
    Terms(usize),
    /// Form that replaces the duties of one assignment.
    Duties(usize),
    /// Preview of the end of all duties.
    Withdraw(usize),
    /// Preview of the end of the assignment.
    End(usize),
    Rule(usize),
    Class(usize),
    Source(usize),
    Duty(AssistantDefenseDuty),
    Cadence,
    Runs,
    Tokens,
    Parallel,
    Interval,
    Severity,
    Quiet,
    Retention,
    Processor,
    Lifetime,
    /// Fresh read and host preview of the form.
    Check,
    /// Sends exactly the previewed change or order once.
    Confirm,
    /// The kinds of work on one listed finding.
    Finding(usize),
    /// The form of a second review, or the host preview of any other kind.
    Ask(Work),
    Reviewer(usize),
    ReviewTokens,
    ReviewTime,
    /// Asks only how far the sent order is. It never sends it again.
    State,
    /// Automatic checks of one assignment.
    Checks(usize),
    /// What was learned under one assignment.
    Learning(usize),
    /// Reads the same part again. It never sends a change again.
    Again,
    /// Form for the permission of automatic checks.
    AllowChecks,
    /// Position of a source in the diagnostic permission.
    CheckSource(u8),
    CheckSession,
    CheckStatus,
    CheckProgress,
    CheckQueries,
    CheckSecs,
    CheckBudget,
    CheckCapture,
    CheckEscalate,
    /// One part of what was learned.
    Entry(Entry),
    /// Host preview of one change this page offered, by its position.
    Propose(usize),
    /// The same with an own wording of the lesson.
    Wording {
        at: usize,
        text: String,
    },
}

/// One part of what was learned, by its position in the shown list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Entry {
    Field(AssistantDefenseField),
    Decision(usize),
    Answer(usize),
    Suggestion(usize),
}

/// Work on one finding that the owner can ask for. None of it changes a
/// target or answers a question.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Work {
    Assess,
    Recommend,
    Analyze,
    /// Preserves the record of the finding.
    FindingRecord,
    /// Preserves the record of protective actions.
    DefenseAudit,
    SecondReview,
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_defense.title", "Server protection")
}

/// Name of a duty.
#[must_use]
pub fn duty(language: UiLanguage, duty: AssistantDefenseDuty) -> &'static str {
    use AssistantDefenseDuty as Duty;
    let (key, english) = match duty {
        Duty::Orient => ("uia_defense.duty_orient", "Explain the situation"),
        Duty::Recommend => ("uia_defense.duty_recommend", "Recommend next steps"),
        Duty::Analyze => (
            "uia_defense.duty_analyze",
            "Analyze findings (first rule only)",
        ),
        Duty::Recover => ("uia_defense.duty_recover", "Prepare the recovery"),
        Duty::Learn => (
            "uia_defense.duty_learn",
            "Learn from findings (first rule only)",
        ),
        Duty::Notify => ("uia_defense.duty_notify", "Send optional messages"),
        Duty::Correlate => (
            "uia_defense.duty_correlate",
            "Link incidents to your chats, jobs and terminals",
        ),
        Duty::Diagnose => (
            "uia_defense.duty_diagnose",
            "Run read-only checks you allowed",
        ),
        Duty::ChatEvidence => (
            "uia_defense.duty_chat_evidence",
            "Discuss evidence in the chat (if the chosen model is also the chat model, it receives ids, times, sensor, service, container and port)",
        ),
        Duty::Custody => ("uia_defense.duty_custody", "Keep the evidence record"),
    };
    tr_for(language, key, english)
}

/// Name of an action that stays with the owner.
#[must_use]
pub fn human(language: UiLanguage, action: AssistantHumanAction) -> &'static str {
    let (key, english) = match action {
        AssistantHumanAction::AnswerTickets => {
            ("uia_defense.human_answer", "Answer decision requests")
        }
        AssistantHumanAction::Enforce => {
            ("uia_defense.human_enforce", "Carry out protective measures")
        }
        AssistantHumanAction::Sign => ("uia_defense.human_sign", "Sign decisions"),
    };
    tr_for(language, key, english)
}

/// Name of a severity.
#[must_use]
pub fn severity(language: UiLanguage, severity: ImpactSeverity) -> &'static str {
    let (key, english) = match severity {
        ImpactSeverity::Info => ("uia_defense.severity_info", "Information"),
        ImpactSeverity::Low => ("uia_defense.severity_low", "Low"),
        ImpactSeverity::Medium => ("uia_defense.severity_medium", "Medium"),
        ImpactSeverity::High => ("uia_defense.severity_high", "High"),
        ImpactSeverity::Critical => ("uia_defense.severity_critical", "Critical"),
    };
    tr_for(language, key, english)
}

/// Name of requested work.
#[must_use]
pub fn work(language: UiLanguage, work: Work) -> &'static str {
    let (key, english) = match work {
        Work::Assess => (
            "uia_defense.work_ask_assess",
            "Assessment by the chosen model",
        ),
        Work::Recommend => ("uia_defense.work_ask_recommend", "Recommendation"),
        Work::Analyze => (
            "uia_defense.work_ask_analyze",
            "Isolated analysis (first rule only)",
        ),
        Work::FindingRecord => ("uia_defense.work_ask_record", "Preserve the finding record"),
        Work::DefenseAudit => (
            "uia_defense.work_ask_audit",
            "Preserve the record of protective actions",
        ),
        Work::SecondReview => (
            "uia_defense.work_ask_review",
            "Second review by another assistant",
        ),
    };
    tr_for(language, key, english)
}

/// What requested work does, for the review before it is sent.
#[must_use]
pub fn work_effect(language: UiLanguage, work: Work) -> &'static str {
    let (key, english) = match work {
        Work::Assess => (
            "uia_defense.work_effect_assess",
            "The chosen model assesses this finding once. Its answer stays unconfirmed.",
        ),
        Work::Recommend => (
            "uia_defense.work_effect_recommend",
            "The assistant stores one recommendation for this finding. It carries out nothing.",
        ),
        Work::Analyze => (
            "uia_defense.work_effect_analyze",
            "One separate job analyzes this finding without access to the target. The server accepts it only for the first rule of the assignment.",
        ),
        Work::FindingRecord => (
            "uia_defense.work_effect_record",
            "The server keeps one sealed copy of the finding record.",
        ),
        Work::DefenseAudit => (
            "uia_defense.work_effect_audit",
            "The server keeps one sealed copy of the record of protective actions.",
        ),
        Work::SecondReview => (
            "uia_defense.work_effect_review",
            "Another assistant of yours looks at this finding without the first opinion. It uses tokens up to the shown limit.",
        ),
    };
    tr_for(language, key, english)
}

/// How far requested work is. It never says what came out of it.
#[must_use]
pub fn work_state(language: UiLanguage, state: AssistantDefenseWorkState) -> &'static str {
    use AssistantDefenseWorkState as State;
    let (key, english) = match state {
        State::Queued => (
            "uia_defense.work_state_queued",
            "Waiting for the limits of the assignment.",
        ),
        State::Running => (
            "uia_defense.work_state_running",
            "Running. There is no result yet.",
        ),
        State::Done => (
            "uia_defense.work_state_done",
            "Ended. The result is part of the finding.",
        ),
        State::NotStarted => (
            "uia_defense.work_state_not_started",
            "It certainly did not begin.",
        ),
        State::Refused => (
            "uia_defense.work_state_refused",
            "Refused. The assignment, its duty or the finding does not allow it any more.",
        ),
        State::Unknown => (
            "uia_defense.work_state_unknown",
            "Begun, but the end is unknown. It is not repeated.",
        ),
    };
    tr_for(language, key, english)
}

/// Editor for an own wording of one lesson. It only leads to a host preview.
#[derive(Clone)]
pub struct Input {
    /// Position of the change on the page that offered it.
    pub at: usize,
    pub review: String,
}

impl Input {
    pub(in super::super) fn prompt(&self) -> &'static str {
        tr(
            "uia_defense.learn_input",
            "Single line · Enter Check on the server · 240 bytes max",
        )
    }

    pub(in super::super) const fn limit(&self) -> usize {
        ASSISTANT_DEFENSE_WORDING_BYTES
    }

    /// The server never returns a stored wording, so the draft starts empty.
    pub(in super::super) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        *draft = Zeroizing::default();
        tr(
            "uia_defense.learn_input_heading",
            "Write the lesson in your own words. An own text that is already stored stays on the server and is not shown here.",
        )
        .to_owned()
    }

    /// None keeps the editor open, so nothing the owner wrote is lost.
    pub(in super::super) fn finish(&self, draft: &str) -> Option<Command> {
        let text = draft.trim();
        let allowed = (1..=self.limit()).contains(&text.len())
            && !text.contains(|ch: char| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
            && clean(text) == text;
        allowed.then(|| {
            Command::Domain(Domain::Defense(Action::Step {
                review: self.review.clone(),
                step: Step::Wording {
                    at: self.at,
                    text: text.to_owned(),
                },
            }))
        })
    }
}

/// Name of a field that can learn.
#[must_use]
pub fn field(language: UiLanguage, field: AssistantDefenseField) -> &'static str {
    use AssistantDefenseField as Field;
    let (key, english) = match field {
        Field::DecisionPattern => (
            "uia_defense.learn_field_pattern",
            "Examples from your answers",
        ),
        Field::WorkingStyle => (
            "uia_defense.learn_field_style",
            "How findings are presented",
        ),
        Field::ReviewFocus => ("uia_defense.learn_field_focus", "What is explained"),
        Field::Limitation => ("uia_defense.learn_field_limitation", "Known gaps"),
        Field::IncidentLesson => ("uia_defense.learn_field_lesson", "Lessons from incidents"),
        Field::PolicyImprovement => ("uia_defense.learn_field_policy", "Suggestions for rules"),
    };
    tr_for(language, key, english)
}

/// What a field can hold.
#[must_use]
pub fn field_detail(language: UiLanguage, field: AssistantDefenseField) -> &'static str {
    use AssistantDefenseField as Field;
    let (key, english) = match field {
        Field::DecisionPattern => (
            "uia_defense.learn_detail_pattern",
            "Which of your answers may serve as an example for similar findings.",
        ),
        Field::WorkingStyle => (
            "uia_defense.learn_detail_style",
            "Whether the summary or the evidence comes first.",
        ),
        Field::ReviewFocus => (
            "uia_defense.learn_detail_focus",
            "Whether uncertainty or effects are explained in more detail.",
        ),
        Field::Limitation => (
            "uia_defense.learn_detail_limitation",
            "What the observation of this rule repeatedly could not see.",
        ),
        Field::IncidentLesson => (
            "uia_defense.learn_detail_lesson",
            "What stored incidents of this rule showed.",
        ),
        Field::PolicyImprovement => (
            "uia_defense.learn_detail_policy",
            "Ideas as text only. No rule is changed.",
        ),
    };
    tr_for(language, key, english)
}

/// Value of an observation.
#[must_use]
pub fn value(language: UiLanguage, value: AssistantDefenseFieldValue) -> &'static str {
    use AssistantDefenseFieldValue as Value;
    let (key, english) = match value {
        Value::Observed => ("uia_defense.learn_value_observed", "counts as an example"),
        Value::OneOff => (
            "uia_defense.learn_value_one_off",
            "one-off case, not an example",
        ),
        Value::SummaryFirst => ("uia_defense.advice_pref_summary", "summary first"),
        Value::EvidenceFirst => ("uia_defense.advice_pref_evidence", "evidence first"),
        Value::ExplainUncertainty => ("uia_defense.advice_pref_uncertainty", "explain uncertainty"),
        Value::ExplainImpact => ("uia_defense.advice_pref_impact", "explain effects"),
    };
    tr_for(language, key, english)
}

/// How a stored decision may be shown again. It is never an answer.
#[must_use]
pub fn usage(language: UiLanguage, usage: AssistantDefenseDecisionUse) -> &'static str {
    use AssistantDefenseDecisionUse as Use;
    let (key, english) = match usage {
        Use::Normal => ("uia_defense.learn_use_normal", "Show with similar findings"),
        Use::Pin => ("uia_defense.learn_use_pin", "Show first"),
        Use::Ignore => ("uia_defense.learn_use_ignore", "Do not use"),
        Use::Forget => ("uia_defense.learn_use_forget", "Forget"),
    };
    tr_for(language, key, english)
}

/// What the owner once answered.
#[must_use]
pub fn answer(language: UiLanguage, answer: TriageAnswer) -> &'static str {
    let (key, english) = match answer {
        TriageAnswer::AllowCurrent => ("uia_defense.advice_ans_allow", "Allowed, check skipped"),
        TriageAnswer::TreatAsLow => ("uia_defense.advice_ans_low", "Treated as low"),
        TriageAnswer::TreatNormally => ("uia_defense.advice_ans_normal", "Checked normally"),
    };
    tr_for(language, key, english)
}

fn gap(language: UiLanguage, gap: Uncertainty) -> &'static str {
    let (key, english) = match gap {
        Uncertainty::SourceGap => ("uia_defense.advice_un_gap", "gap in the source"),
        Uncertainty::SensorUnbound => ("uia_defense.advice_un_sensor", "sensor not confirmed"),
        Uncertainty::CoverageIncomplete => {
            ("uia_defense.advice_un_coverage", "coverage incomplete")
        }
        Uncertainty::IndirectBasis => ("uia_defense.advice_un_basis", "not observed directly"),
        Uncertainty::TargetUnknown => ("uia_defense.advice_un_target", "target unknown"),
        Uncertainty::ReceiptUnresolved => ("uia_defense.advice_un_receipt", "receipt unresolved"),
    };
    tr_for(language, key, english)
}

/// Text of a lesson. The server only names its kind.
#[must_use]
pub fn lesson(language: UiLanguage, kind: AssistantDefenseLessonKind) -> String {
    use AssistantDefenseLessonKind as Kind;
    let (key, english) = match kind {
        Kind::KnownGap { gap: named } => {
            return tr_args_for(
                language,
                "uia_defense.learn_lesson_gap",
                "This came up repeatedly for this rule: {gap}.",
                &[("gap", gap(language, named))],
            );
        }
        Kind::FalseAlarm {} => (
            "uia_defense.learn_lesson_false_alarm",
            "For this rule the all-clear was given repeatedly in the same checked context. This holds only there and suppresses no warning.",
        ),
        Kind::LateCoverage {} => (
            "uia_defense.learn_lesson_late",
            "For this rule the sensor coverage was incomplete at first and complete only later.",
        ),
        Kind::RecoveryHeld {} => (
            "uia_defense.learn_lesson_held",
            "For this rule the checked recovery still held at the last comparison.",
        ),
        Kind::RecoveryReopened {} => (
            "uia_defense.learn_lesson_reopened",
            "For this rule the incident was opened again after the checked recovery.",
        ),
        Kind::ReviewRule {} => (
            "uia_defense.learn_lesson_review",
            "Suggestion: review this rule. This changes no rule.",
        ),
        Kind::ImproveCoverage {} => (
            "uia_defense.learn_lesson_coverage",
            "Suggestion: improve the sensor coverage for this rule. This changes no rule.",
        ),
        Kind::CheckRecovery {} => (
            "uia_defense.learn_lesson_recovery",
            "Suggestion: review the recovery steps for this rule. This changes no rule.",
        ),
    };
    tr_for(language, key, english).to_owned()
}

/// Kind of an entry on which a lesson rests.
#[must_use]
pub fn origin(language: UiLanguage, origin: AssistantDefenseLessonOrigin) -> &'static str {
    use AssistantDefenseLessonOrigin as Origin;
    let (key, english) = match origin {
        Origin::OperatorDecision => ("uia_defense.learn_origin_decision", "Decision by a person"),
        Origin::SensorCoverage => ("uia_defense.learn_origin_coverage", "Sensor coverage"),
        Origin::Proposal => (
            "uia_defense.learn_origin_proposal",
            "Proposal of the assistant",
        ),
        Origin::DefenseReceipt => (
            "uia_defense.learn_origin_receipt",
            "Record of a protective action",
        ),
        Origin::Assessment => ("uia_defense.learn_origin_assessment", "Assessment"),
        Origin::SecondOpinion => ("uia_defense.learn_origin_opinion", "Second opinion"),
        Origin::RecoveryPlan => ("uia_defense.learn_origin_recovery", "Recovery plan"),
    };
    tr_for(language, key, english)
}

/// How well a lesson is supported.
#[must_use]
pub fn confidence(language: UiLanguage, confidence: AssistantDefenseConfidence) -> &'static str {
    use AssistantDefenseConfidence as Confidence;
    let (key, english) = match confidence {
        Confidence::ConflictingEvidence => (
            "uia_defense.learn_conf_conflict",
            "Evidence contradicts itself",
        ),
        Confidence::SingleIncident => ("uia_defense.learn_conf_single", "From one incident"),
        Confidence::RepeatedObservation => ("uia_defense.learn_conf_repeated", "Seen repeatedly"),
    };
    tr_for(language, key, english)
}

/// Where a suggestion stands with the owner.
#[must_use]
pub fn standing(language: UiLanguage, state: AssistantDefenseSuggestionState) -> &'static str {
    use AssistantDefenseSuggestionState as State;
    let (key, english) = match state {
        State::Open => ("uia_defense.learn_state_open", "Open"),
        State::UpdatesAccepted => (
            "uia_defense.learn_state_updates",
            "New support for an accepted lesson",
        ),
        State::Declined => ("uia_defense.learn_state_declined", "Declined"),
    };
    tr_for(language, key, english)
}

/// Why something is not possible now, as one sentence.
#[must_use]
pub fn missing(language: UiLanguage, missing: AssistantDefenseMissing) -> &'static str {
    use AssistantDefenseMissing as Missing;
    let (key, english) = match missing {
        Missing::Limits => (
            "uia_defense.miss_limits",
            "The assignment has no stored limits. Save new terms first.",
        ),
        Missing::DiagnoseDuty => (
            "uia_defense.miss_diagnose_duty",
            "The duty for read-only checks is not granted.",
        ),
        Missing::LearnDuty => (
            "uia_defense.miss_learn_duty",
            "The duty to learn from findings is not granted.",
        ),
        Missing::DiagnosticPermission => (
            "uia_defense.miss_permission",
            "The server has not given a diagnostic permission yet.",
        ),
        Missing::PermissionChanged => (
            "uia_defense.miss_permission_changed",
            "The diagnostic permission was changed. Choose the sources again.",
        ),
        Missing::PermissionEnded => (
            "uia_defense.miss_permission_ended",
            "The diagnostic permission has ended.",
        ),
        Missing::SourceNotPermitted => (
            "uia_defense.miss_source",
            "A chosen source is not part of the diagnostic permission.",
        ),
        Missing::ReadNotPermitted => (
            "uia_defense.miss_read",
            "Something you chose to read is not allowed or does not fit the source. A phone shares no chat state.",
        ),
        Missing::CaptureNotPermitted => (
            "uia_defense.miss_capture",
            "There is no unused approved recording.",
        ),
        Missing::QueryLimit => (
            "uia_defense.miss_query_limit",
            "Your choice needs more reads than one check may do.",
        ),
        Missing::OtherDevice => (
            "uia_defense.miss_other_device",
            "The assignment belongs to another of your devices.",
        ),
        Missing::FieldNotEnabled => ("uia_defense.miss_field_off", "This field is not turned on."),
        Missing::FieldAlreadyEnabled => (
            "uia_defense.miss_field_on",
            "This field is already turned on. Turn it off first.",
        ),
        Missing::FieldPinned => (
            "uia_defense.miss_field_pinned",
            "This field is pinned. Release it first.",
        ),
        Missing::FieldFull => ("uia_defense.miss_field_full", "This field is full."),
        Missing::LeadingRuleOnly => (
            "uia_defense.miss_leading_rule",
            "Only the first rule of an assignment can learn.",
        ),
        Missing::SingleSensors => (
            "uia_defense.miss_single_sensors",
            "An assignment for single sensors gives no lessons.",
        ),
        Missing::AnswerRight => (
            "uia_defense.miss_answer_right",
            "This device may not answer security questions. Your answers are therefore not shown.",
        ),
        Missing::AnswerUnknown => (
            "uia_defense.miss_answer_unknown",
            "It is not certain that this is your own answer to a current finding.",
        ),
        Missing::ProtectionSource => (
            "uia_defense.miss_source_unverified",
            "The server cannot verify its protection data right now.",
        ),
        Missing::StoreUnreadable => (
            "uia_defense.miss_unreadable",
            "Stored data cannot be read right now. It is unknown, not empty.",
        ),
        Missing::StoreFull => (
            "uia_defense.miss_store_full",
            "The storage for learned content is full.",
        ),
        Missing::Unchanged => ("uia_defense.miss_unchanged", "It is already set this way."),
    };
    tr_for(language, key, english)
}

/// Name of a change of the checks or of what was learned.
#[must_use]
pub fn control(language: UiLanguage, control: &AssistantDefenseControlKind) -> &'static str {
    use AssistantDefenseControlKind as Kind;
    let (key, english) = match control {
        Kind::AllowChecks { .. } => ("uia_defense.checks_allow", "Allow automatic checks"),
        Kind::WithdrawChecks {} => ("uia_defense.checks_withdraw", "Withdraw automatic checks"),
        Kind::EnableField { .. } => ("uia_defense.ctl_enable", "Turn on this field"),
        Kind::DisableField { .. } => ("uia_defense.ctl_disable", "Turn off this field"),
        Kind::PinField { .. } => ("uia_defense.ctl_pin", "Pin this field"),
        Kind::UnpinField { .. } => ("uia_defense.ctl_unpin", "Release this field"),
        Kind::ClearField { .. } => ("uia_defense.ctl_clear", "Clear this field"),
        Kind::Observe { .. } => ("uia_defense.ctl_observe", "Set this for one answer"),
        Kind::AcceptLesson { .. } => ("uia_defense.ctl_accept", "Accept this suggestion"),
        Kind::DeclineLesson { .. } => ("uia_defense.ctl_decline", "Decline this suggestion"),
        Kind::RewordLesson {
            wording: Some(_), ..
        } => (
            "uia_defense.ctl_reword",
            "Write this lesson in your own words",
        ),
        Kind::RewordLesson { wording: None, .. } => {
            ("uia_defense.ctl_reword_none", "Remove your own words")
        }
        Kind::RemoveLesson { .. } => ("uia_defense.ctl_remove", "Remove this lesson"),
        Kind::UseDecision { .. } => ("uia_defense.ctl_use", "Change the use of this decision"),
        Kind::LearnAnswer { .. } => ("uia_defense.ctl_learn", "Learn from this answer"),
    };
    tr_for(language, key, english)
}

/// What a change means, for the review before it is sent.
#[must_use]
pub fn control_effect(language: UiLanguage, control: &AssistantDefenseControlKind) -> &'static str {
    use AssistantDefenseControlKind as Kind;
    use AssistantDefenseDecisionUse as Use;
    let (key, english) = match control {
        Kind::AllowChecks { .. } => (
            "uia_defense.ctl_effect_allow",
            "For a new finding the assistant may read exactly these sources once by itself. The diagnostic permission is not widened.",
        ),
        Kind::WithdrawChecks {} => (
            "uia_defense.ctl_effect_withdraw",
            "No further check starts by itself. The diagnostic permission on the server stays.",
        ),
        Kind::EnableField { .. } => (
            "uia_defense.ctl_effect_enable",
            "This field may now hold what you choose. Nothing is learned by this step alone.",
        ),
        Kind::DisableField { .. } => (
            "uia_defense.ctl_effect_disable",
            "The field is turned off and everything in it goes away. Answers used here cannot be used for this field again.",
        ),
        Kind::PinField { .. } => (
            "uia_defense.ctl_effect_pin",
            "The field keeps what it holds and takes nothing new until you release it.",
        ),
        Kind::UnpinField { .. } => (
            "uia_defense.ctl_effect_unpin",
            "The field can take new entries again.",
        ),
        Kind::ClearField { .. } => (
            "uia_defense.ctl_effect_clear",
            "Everything in this field goes away. Answers used here cannot be used for this field again.",
        ),
        Kind::Observe { .. } => (
            "uia_defense.ctl_effect_observe",
            "This only changes how similar findings are compared and presented.",
        ),
        Kind::AcceptLesson { .. } => (
            "uia_defense.ctl_effect_accept",
            "The lesson is stored. Own words you saved earlier stay unless you write new ones.",
        ),
        Kind::DeclineLesson { .. } => (
            "uia_defense.ctl_effect_decline",
            "The suggestion is marked as declined. You can still accept it later.",
        ),
        Kind::RewordLesson {
            wording: Some(_), ..
        } => (
            "uia_defense.ctl_effect_reword",
            "Your words are stored on the server with the lesson. The lesson itself does not change.",
        ),
        Kind::RewordLesson { wording: None, .. } => (
            "uia_defense.ctl_effect_reword_none",
            "Your own words are deleted. The lesson stays.",
        ),
        Kind::RemoveLesson { .. } => (
            "uia_defense.ctl_effect_remove",
            "The lesson goes away and counts as declined.",
        ),
        Kind::UseDecision { usage, .. } => match usage {
            Use::Normal => (
                "uia_defense.ctl_effect_use_normal",
                "The decision may be shown again with similar findings.",
            ),
            Use::Pin => (
                "uia_defense.ctl_effect_use_pin",
                "The decision is shown first with similar findings.",
            ),
            Use::Ignore => (
                "uia_defense.ctl_effect_use_ignore",
                "The decision stays stored but is not used. Everything learned from it goes away.",
            ),
            Use::Forget => (
                "uia_defense.ctl_effect_use_forget",
                "The decision and everything learned from it are deleted. Nothing can be learned from this answer again.",
            ),
        },
        Kind::LearnAnswer { .. } => (
            "uia_defense.ctl_effect_learn",
            "This answer is stored as a decision. It may be shown again with similar findings.",
        ),
    };
    tr_for(language, key, english)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::uia::AssistantDefenseCheckLimits;
    use std::num::NonZeroU64;

    const GAPS: [Uncertainty; 6] = [
        Uncertainty::SourceGap,
        Uncertainty::SensorUnbound,
        Uncertainty::CoverageIncomplete,
        Uncertainty::IndirectBasis,
        Uncertainty::TargetUnknown,
        Uncertainty::ReceiptUnresolved,
    ];

    fn controls() -> Vec<AssistantDefenseControlKind> {
        use AssistantDefenseControlKind as Kind;
        use AssistantDefenseDecisionUse as Use;
        let field = AssistantDefenseField::WorkingStyle;
        let (incident, candidate) = ("ab".repeat(32), "cd".repeat(32));
        let receipt = || "00000000-0000-4000-8000-000000000001".to_owned();
        let mut rows = vec![
            Kind::AllowChecks {
                limits: AssistantDefenseCheckLimits {
                    permission: NonZeroU64::MIN,
                    sources: vec![1],
                    session: false,
                    status: true,
                    progress: false,
                    max_queries: 1,
                    max_secs: 20,
                    budget: 1,
                    capture: false,
                    escalate: true,
                },
            },
            Kind::WithdrawChecks {},
            Kind::EnableField { field },
            Kind::DisableField { field },
            Kind::PinField { field },
            Kind::UnpinField { field },
            Kind::ClearField { field },
            Kind::Observe {
                receipt: receipt(),
                field,
                value: AssistantDefenseFieldValue::SummaryFirst,
                replaces: None,
            },
            Kind::AcceptLesson {
                incident: incident.clone(),
                candidate: candidate.clone(),
                wording: None,
            },
            Kind::DeclineLesson {
                incident,
                candidate: candidate.clone(),
            },
            Kind::RewordLesson {
                lesson: candidate.clone(),
                wording: Some("Own words".into()),
            },
            Kind::RewordLesson {
                lesson: candidate.clone(),
                wording: None,
            },
            Kind::RemoveLesson { lesson: candidate },
            Kind::LearnAnswer { receipt: receipt() },
        ];
        rows.extend(
            [Use::Normal, Use::Pin, Use::Ignore, Use::Forget].map(|usage| Kind::UseDecision {
                receipt: receipt(),
                usage,
            }),
        );
        rows
    }

    /// A key missing from the catalog would silently stay English.
    #[test]
    fn every_word_about_checks_and_learning_is_translated() {
        use AssistantDefenseConfidence as Confidence;
        use AssistantDefenseDecisionUse as Use;
        use AssistantDefenseFieldValue as Value;
        use AssistantDefenseLessonKind as Lesson;
        use AssistantDefenseLessonOrigin as Origin;
        use AssistantDefenseMissing as Missing;
        use AssistantDefenseSuggestionState as State;
        let words = |language| {
            let mut words: Vec<String> = Vec::new();
            let mut add = |text: &str| words.push(text.to_owned());
            for item in AssistantDefenseField::ALL {
                add(field(language, item));
                add(field_detail(language, item));
            }
            for item in [
                Value::Observed,
                Value::OneOff,
                Value::SummaryFirst,
                Value::EvidenceFirst,
                Value::ExplainUncertainty,
                Value::ExplainImpact,
            ] {
                add(value(language, item));
            }
            for item in [Use::Normal, Use::Pin, Use::Ignore, Use::Forget] {
                add(usage(language, item));
            }
            for item in [
                TriageAnswer::AllowCurrent,
                TriageAnswer::TreatAsLow,
                TriageAnswer::TreatNormally,
            ] {
                add(answer(language, item));
            }
            for gap in GAPS {
                add(&lesson(language, Lesson::KnownGap { gap }));
            }
            for item in [
                Lesson::FalseAlarm {},
                Lesson::LateCoverage {},
                Lesson::RecoveryHeld {},
                Lesson::RecoveryReopened {},
                Lesson::ReviewRule {},
                Lesson::ImproveCoverage {},
                Lesson::CheckRecovery {},
            ] {
                add(&lesson(language, item));
            }
            for item in [
                Origin::OperatorDecision,
                Origin::SensorCoverage,
                Origin::Proposal,
                Origin::DefenseReceipt,
                Origin::Assessment,
                Origin::SecondOpinion,
                Origin::RecoveryPlan,
            ] {
                add(origin(language, item));
            }
            for item in [
                Confidence::ConflictingEvidence,
                Confidence::SingleIncident,
                Confidence::RepeatedObservation,
            ] {
                add(confidence(language, item));
            }
            for item in [State::Open, State::UpdatesAccepted, State::Declined] {
                add(standing(language, item));
            }
            for item in [
                Missing::Limits,
                Missing::DiagnoseDuty,
                Missing::LearnDuty,
                Missing::DiagnosticPermission,
                Missing::PermissionChanged,
                Missing::PermissionEnded,
                Missing::SourceNotPermitted,
                Missing::ReadNotPermitted,
                Missing::CaptureNotPermitted,
                Missing::QueryLimit,
                Missing::OtherDevice,
                Missing::FieldNotEnabled,
                Missing::FieldAlreadyEnabled,
                Missing::FieldPinned,
                Missing::FieldFull,
                Missing::LeadingRuleOnly,
                Missing::SingleSensors,
                Missing::AnswerRight,
                Missing::AnswerUnknown,
                Missing::ProtectionSource,
                Missing::StoreUnreadable,
                Missing::StoreFull,
                Missing::Unchanged,
            ] {
                add(missing(language, item));
            }
            for item in controls() {
                add(control(language, &item));
                add(control_effect(language, &item));
            }
            words
        };
        let english = words(UiLanguage::English);
        for language in [UiLanguage::German, UiLanguage::Japanese] {
            let translated = words(language);
            assert_eq!(english.len(), translated.len());
            for (known, translated) in english.iter().zip(translated) {
                assert_ne!(*known, translated);
                assert!(!translated.contains('{'), "{translated}");
            }
        }
    }

    #[test]
    fn an_own_wording_only_leads_to_a_preview() {
        let mut input = Input {
            at: 3,
            review: "page".into(),
        };
        let mut draft = Zeroizing::new("left over".to_owned());
        assert!(!input.open(&mut draft).is_empty() && draft.is_empty());
        assert_eq!(input.limit(), 240);
        for refused in [
            String::new(),
            "  ".into(),
            "a".repeat(241),
            "é".repeat(121),
            "two\nlines".into(),
            "a\u{7}b".into(),
            "a\tb".into(),
            "a\u{200b}b".into(),
            "a\u{202e}b".into(),
            "a\u{2028}b".into(),
        ] {
            assert!(input.finish(&refused).is_none(), "{refused:?}");
        }
        assert!(input.finish(&"a".repeat(240)).is_some());
        assert!(matches!(
            input.finish("  Known maintenance window "),
            Some(Command::Domain(Domain::Defense(Action::Step {
                review,
                step: Step::Wording { at: 3, text },
            }))) if review == "page" && text == "Known maintenance window"
        ));
    }
}
