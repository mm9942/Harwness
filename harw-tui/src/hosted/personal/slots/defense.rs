//! Protection state of the server.

use crate::i18n::tr_for;
use harw_config::UiLanguage;
use harw_protocol::uia::{AssistantDefenseDuty, AssistantHumanAction};
use harw_types::ImpactSeverity;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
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
    /// Sends exactly the previewed change once.
    Confirm,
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
