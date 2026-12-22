//! Jobs of the assistant and their state.

use crate::i18n::tr_for;
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantPresenceReason as Reason, AssistantPresenceState as Presence,
    AssistantWorkAttribution, AssistantWorkCause as Cause, AssistantWorkFilter as Filter,
    AssistantWorkGap as Gap, AssistantWorkKind as Kind, AssistantWorkParty as Party,
    AssistantWorkResultRef, AssistantWorkState as State, AssistantWorkUsage,
    AssistantWorkWaiting as Waiting,
};

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    /// The first page of every state.
    Open,
    /// `after` is an opaque cursor of the host for the same filter.
    Page {
        state: Option<Filter>,
        after: Option<String>,
    },
    Detail {
        work: String,
    },
    /// Shows the state of one entry in the open chat. Nothing is stored.
    Follow {
        work: String,
        enable: bool,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_work_list.title", "Jobs")
}

#[must_use]
pub fn kind(language: UiLanguage, kind: Kind) -> &'static str {
    let (key, english) = match kind {
        Kind::Wake => ("uia_work_list.kind_wake", "Reminder or check"),
        Kind::Cycle => ("uia_work_list.kind_cycle", "Read-only job"),
        Kind::Job => ("uia_work_list.kind_job", "Job"),
        Kind::Goal => ("uia_work_list.kind_goal", "Goal"),
        Kind::Request => ("uia_work_list.kind_request", "Request"),
        Kind::Contribution => ("uia_work_list.kind_contribution", "Contribution"),
        Kind::PeerWork => (
            "uia_work_list.kind_peer_work",
            "Work with another assistant",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn state(language: UiLanguage, state: State) -> &'static str {
    let (key, english) = match state {
        State::Scheduled => ("uia_work_list.state_scheduled", "Scheduled"),
        State::Pending => ("personal.waiting", "Waiting"),
        State::Ready => ("personal.ready", "Ready"),
        State::Running => ("personal.running", "Running"),
        State::OutcomeUnknown => ("personal.unknown_outcome", "Outcome unknown"),
        State::Blocked => ("personal.blocked", "Blocked"),
        State::Completed => ("personal.completed", "Completed"),
        State::Failed => ("personal.failed", "Failed"),
        State::TimedOut => ("personal.timed_out", "Timed out"),
        State::Cancelled => ("personal.cancelled", "Cancelled"),
        State::Skipped => ("uia_work_list.state_skipped", "Skipped"),
    };
    tr_for(language, key, english)
}

/// Option that limits the list. `None` lists every state.
#[must_use]
pub fn filter(language: UiLanguage, filter: Option<Filter>) -> &'static str {
    let (key, english) = match filter {
        None => ("uia_work_list.all", "Show all"),
        Some(Filter::Running) => ("uia_work_list.filter_running", "Only running"),
        Some(Filter::Waiting) => ("uia_work_list.filter_waiting", "Only waiting"),
        Some(Filter::Finished) => ("uia_work_list.filter_finished", "Only finished"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn cause(language: UiLanguage, cause: Cause) -> &'static str {
    let (key, english) = match cause {
        Cause::Owner => ("uia_work_list.cause_owner", "Started by you"),
        Cause::Message => ("uia_work_list.cause_message", "From a message"),
        Cause::Schedule => ("uia_work_list.cause_schedule", "From the schedule"),
        Cause::Watch => ("uia_work_list.cause_watch", "From a watch"),
        Cause::Assistant => ("uia_work_list.cause_assistant", "Started by the assistant"),
        Cause::Peer => ("uia_work_list.cause_peer", "From another assistant"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn waiting(language: UiLanguage, waiting: Waiting) -> &'static str {
    let (key, english) = match waiting {
        Waiting::Question => ("uia_work_list.wait_question", "Waiting for your answer"),
        Waiting::Approval => ("uia_work_list.wait_approval", "Waiting for your approval"),
        Waiting::Budget => ("uia_work_list.wait_budget", "Budget of this job used up"),
        Waiting::OwnerBudget => (
            "uia_work_list.wait_owner_budget",
            "Your shared budget is used up",
        ),
        Waiting::Capacity => ("uia_work_list.wait_capacity", "Waiting for a free place"),
        Waiting::Paused => ("uia_work_list.wait_paused", "Paused"),
        Waiting::NotDue => ("uia_work_list.wait_not_due", "Not due yet"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn gap(language: UiLanguage, gap: Gap) -> &'static str {
    let (key, english) = match gap {
        Gap::ScanLimit => (
            "uia_work_list.gap_scan_limit",
            "There are too many entries to check them all.",
        ),
        Gap::SchedulesUnreadable => (
            "uia_work_list.gap_schedules",
            "The schedule could not be read.",
        ),
        Gap::JobsUnreadable => ("uia_work_list.gap_jobs", "Some jobs could not be read."),
        Gap::PeersUnreadable => (
            "uia_work_list.gap_peers",
            "Work with other assistants could not be read.",
        ),
        Gap::HistoryIncomplete => ("uia_work_list.gap_history", "The history is incomplete."),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn presence(language: UiLanguage, state: Presence) -> &'static str {
    let (key, english) = match state {
        Presence::Idle => ("uia_work_list.presence_idle", "Nothing to do"),
        Presence::Scheduled => (
            "uia_work_list.presence_scheduled",
            "Waiting for the next job",
        ),
        Presence::Observing => ("uia_work_list.presence_observing", "Checking something"),
        Presence::Reasoning => ("uia_work_list.presence_reasoning", "Thinking"),
        Presence::WaitingForApproval => (
            "uia_work_list.presence_waiting_for_approval",
            "Waiting for you",
        ),
        Presence::Delegated => ("uia_work_list.presence_delegated", "Working on a job"),
        Presence::Blocked => ("uia_work_list.presence_blocked", "Cannot continue"),
        Presence::Paused => ("uia_work_list.presence_paused", "Paused"),
        Presence::Degraded => ("uia_work_list.presence_degraded", "Status incomplete"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn reason(language: UiLanguage, reason: Reason) -> &'static str {
    let (key, english) = match reason {
        Reason::Work => ("uia_work_list.reason_work", "see the job list"),
        Reason::Schedule => ("uia_work_list.reason_schedule", "from the schedule"),
        Reason::Question => ("uia_work_list.reason_question", "a question is open"),
        Reason::InstancePaused => (
            "uia_work_list.reason_instance_paused",
            "the assistant is paused",
        ),
        Reason::WorkPaused => ("uia_work_list.reason_work_paused", "new jobs are paused"),
        Reason::PolicyPaused => ("uia_work_list.reason_policy_paused", "paused by a rule"),
        Reason::BudgetUsed => ("uia_work_list.reason_budget_used", "the budget is used up"),
        Reason::RouteUnavailable => (
            "uia_work_list.reason_route_unavailable",
            "no model is available",
        ),
        Reason::RecordsUnreadable => (
            "uia_work_list.reason_records_unreadable",
            "not everything could be read",
        ),
    };
    tr_for(language, key, english)
}

/// None for a word that this version does not know.
#[must_use]
pub fn purpose(language: UiLanguage, word: &str) -> Option<&'static str> {
    let (key, english) = match word {
        "analysis" => ("uia_work_list.purpose_analysis", "Analysis"),
        "review" => ("uia_work_list.purpose_review", "Review"),
        "verify_artifact" => ("uia_work_list.purpose_verify_artifact", "Check a checksum"),
        "text_review" => ("uia_work_list.purpose_text_review", "Text check"),
        _ => return None,
    };
    Some(tr_for(language, key, english))
}

fn unknown(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_work_list.unknown", "not known")
}

fn party(language: UiLanguage, party: &Party) -> String {
    let (label, parts) = match party {
        Party::Device { label } => (
            tr_for(language, "uia_work_list.party_device", "Device"),
            [label.as_deref(), None, None],
        ),
        Party::Assistant {
            instance,
            name,
            node,
        } => (
            tr_for(language, "uia_work_list.party_assistant", "Assistant"),
            [
                name.as_deref(),
                instance.as_ref().map(|id| id.as_str()),
                node.as_ref().map(|node| node.as_str()),
            ],
        ),
    };
    std::iter::once(label)
        .chain(parts.into_iter().flatten())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Exact to the last recorded digit, so a small price does not read as free.
fn dollars(micro: u64) -> String {
    let text = format!("{}.{:06}", micro / 1_000_000, micro % 1_000_000);
    format!("{} USD", text.trim_end_matches('0').trim_end_matches('.'))
}

fn usage(language: UiLanguage, label: &str, found: Option<&AssistantWorkUsage>) -> Vec<String> {
    let unknown = unknown(language);
    let Some(found) = found else {
        return vec![format!("{label}  ·  {unknown}")];
    };
    [
        (
            "uia_work_list.tokens",
            "Tokens",
            found.tokens.map(|count| count.to_string()),
        ),
        (
            "uia_work_list.cost",
            "Cost",
            found.cost_micro_usd.map(dollars),
        ),
        (
            "uia_work_list.duration",
            "Duration",
            found.wall_seconds.map(|seconds| format!("{seconds} s")),
        ),
        (
            "uia_work_list.web_requests",
            "Web requests",
            found.web_requests.map(|count| count.to_string()),
        ),
    ]
    .into_iter()
    .map(|(key, english, value)| {
        format!(
            "{label}: {}  ·  {}",
            tr_for(language, key, english),
            value.as_deref().unwrap_or(unknown)
        )
    })
    .collect()
}

/// Who did the work, who asked for it and what it used. A missing fact is
/// shown as not known, never as zero.
#[must_use]
pub fn attribution(language: UiLanguage, found: Option<&AssistantWorkAttribution>) -> Vec<String> {
    let field = |key, english, value: Option<String>| {
        let value = value.unwrap_or_else(|| unknown(language).into());
        format!("{}  ·  {value}", tr_for(language, key, english))
    };
    let Some(found) = found else {
        return vec![field("uia_work_list.origin", "Origin and use", None)];
    };
    let name = |found: Option<&Party>| found.map(|found| party(language, found));
    let mut rows = vec![
        field(
            "uia_work_list.executor",
            "Carried out by",
            name(found.executor.as_ref()),
        ),
        field(
            "uia_work_list.initiator",
            "Requested by",
            name(found.initiator.as_ref()),
        ),
        field(
            "uia_work_list.purpose",
            "Purpose",
            found
                .purpose
                .as_deref()
                .map(|word| purpose(language, word).unwrap_or(word).to_owned()),
        ),
    ];
    let budget = tr_for(language, "uia_work_list.budget", "Budget");
    rows.extend(usage(language, budget, found.budget.as_ref()));
    let used = tr_for(language, "uia_work_list.usage", "Use");
    rows.extend(usage(language, used, found.usage.as_ref()));
    if found.parent_work.is_some() {
        rows.push(tr_for(language, "uia_work_list.parent", "Part of other work").into());
    }
    rows
}

/// Names the stored result. Its text is not part of the list.
#[must_use]
pub fn result(language: UiLanguage, result: &AssistantWorkResultRef) -> String {
    format!(
        "{}  ·  {}  ·  {} {}",
        tr_for(language, "uia_work_list.result", "Result"),
        result.digest,
        tr_for(language, "personal.job_revision", "Revision"),
        result.revision
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key missing from the catalogs would silently stay English.
    fn translated<T: Copy + std::fmt::Debug>(
        label: fn(UiLanguage, T) -> &'static str,
        values: &[T],
    ) {
        for value in values {
            assert_ne!(
                label(UiLanguage::English, *value),
                label(UiLanguage::Japanese, *value),
                "{value:?}"
            );
        }
    }

    #[test]
    fn every_label_is_translated() {
        translated(
            kind,
            &[
                Kind::Wake,
                Kind::Cycle,
                Kind::Job,
                Kind::Goal,
                Kind::Request,
                Kind::Contribution,
                Kind::PeerWork,
            ],
        );
        translated(
            state,
            &[
                State::Scheduled,
                State::Pending,
                State::Ready,
                State::Running,
                State::OutcomeUnknown,
                State::Blocked,
                State::Completed,
                State::Failed,
                State::TimedOut,
                State::Cancelled,
                State::Skipped,
            ],
        );
        translated(
            filter,
            &[
                None,
                Some(Filter::Running),
                Some(Filter::Waiting),
                Some(Filter::Finished),
            ],
        );
        translated(
            cause,
            &[
                Cause::Owner,
                Cause::Message,
                Cause::Schedule,
                Cause::Watch,
                Cause::Assistant,
                Cause::Peer,
            ],
        );
        translated(
            waiting,
            &[
                Waiting::Question,
                Waiting::Approval,
                Waiting::Budget,
                Waiting::OwnerBudget,
                Waiting::Capacity,
                Waiting::Paused,
                Waiting::NotDue,
            ],
        );
        translated(
            gap,
            &[
                Gap::ScanLimit,
                Gap::SchedulesUnreadable,
                Gap::JobsUnreadable,
                Gap::PeersUnreadable,
                Gap::HistoryIncomplete,
            ],
        );
        translated(
            presence,
            &[
                Presence::Idle,
                Presence::Scheduled,
                Presence::Observing,
                Presence::Reasoning,
                Presence::WaitingForApproval,
                Presence::Delegated,
                Presence::Blocked,
                Presence::Paused,
                Presence::Degraded,
            ],
        );
        translated(
            reason,
            &[
                Reason::Work,
                Reason::Schedule,
                Reason::Question,
                Reason::InstancePaused,
                Reason::WorkPaused,
                Reason::PolicyPaused,
                Reason::BudgetUsed,
                Reason::RouteUnavailable,
                Reason::RecordsUnreadable,
            ],
        );
        for word in ["analysis", "review", "verify_artifact", "text_review"] {
            let english = purpose(UiLanguage::English, word);
            assert!(english.is_some(), "{word}");
            assert_ne!(english, purpose(UiLanguage::Japanese, word), "{word}");
        }
    }

    #[test]
    fn a_missing_fact_reads_as_not_known_and_never_as_zero() {
        let language = UiLanguage::English;
        assert_eq!(attribution(language, None), ["Origin and use  ·  not known"]);
        let rows = attribution(
            language,
            Some(&AssistantWorkAttribution {
                executor: Some(Party::Device { label: None }),
                initiator: None,
                purpose: Some("later_word".into()),
                budget: None,
                usage: Some(AssistantWorkUsage {
                    tokens: Some(0),
                    cost_micro_usd: Some(1_020_000),
                    ..AssistantWorkUsage::default()
                }),
                parent_work: Some("w-1".into()),
            }),
        );
        assert_eq!(
            rows,
            [
                "Carried out by  ·  Device",
                "Requested by  ·  not known",
                "Purpose  ·  later_word",
                "Budget  ·  not known",
                "Use: Tokens  ·  0",
                "Use: Cost  ·  1.02 USD",
                "Use: Duration  ·  not known",
                "Use: Web requests  ·  not known",
                "Part of other work",
            ]
        );
        assert_eq!(dollars(1), "0.000001 USD");
        assert_eq!(dollars(20_000_000), "20 USD");
        assert_eq!(dollars(0), "0 USD");
    }
}
