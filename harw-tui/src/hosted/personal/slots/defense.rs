//! Protection state of the server.

use crate::i18n::tr_for;
use harw_config::UiLanguage;
use harw_protocol::uia::{AssistantDefenseDuty, AssistantDefenseWorkState, AssistantHumanAction};
use harw_types::ImpactSeverity;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
    /// The current findings of this assistant, to ask for work on one.
    Findings,
    /// `review` names the page that offered the step. The driver keeps the
    /// draft, so a step carries positions only.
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
        Duty::Correlate => ("uia_defense.duty_correlate", "Connect related findings"),
        Duty::Diagnose => ("uia_defense.duty_diagnose", "Look for the cause"),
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
