//! Limits and models of the conversation. An offered change is plain data and
//! carries no right. Only the driver turns it into a request, which the host
//! previews first. The limits are shown here and changed in the policy.

use crate::i18n::{tr_args_for, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantChatBudget, AssistantChatBudgetResource, AssistantChatBudgetRow,
    AssistantChatDisclosure, AssistantChatDisclosureKind, AssistantChatRoute,
    AssistantChatSettingsChange, AssistantChatSettingsRefusal, AssistantChatToolClass,
    AssistantModelChoice, AssistantTurnPurpose, AssistantTurnRestriction, AssistantWorkingContext,
};
use jiff::Timestamp;
use std::num::NonZeroU64;

const MICRO: u64 = 1_000_000;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    /// The current settings.
    Open,
    /// Host preview of exactly this change.
    Preview {
        /// Binds the change to one assistant. The driver compares it.
        owner: String,
        expected: u64,
        change: AssistantChatSettingsChange,
    },
    /// Sends exactly the previewed change once. After a lost answer the owner
    /// can send the same value again.
    Apply(Box<Confirmed>),
}

/// One host preview with the request ID that names it forever.
#[derive(Clone)]
pub struct Confirmed {
    pub owner: String,
    pub expected: u64,
    pub change: AssistantChatSettingsChange,
    pub review: String,
    pub review_until: Timestamp,
    pub request_id: String,
    pub grant: NonZeroU64,
}

/// Purposes which the host resolves for an ordinary message.
pub const PURPOSES: [AssistantTurnPurpose; 5] = [
    AssistantTurnPurpose::Converse,
    AssistantTurnPurpose::Explain,
    AssistantTurnPurpose::ExploreIdea,
    AssistantTurnPurpose::Draft,
    AssistantTurnPurpose::Plan,
];

pub const RESTRICTIONS: [AssistantTurnRestriction; 3] = [
    AssistantTurnRestriction::ReadOnly,
    AssistantTurnRestriction::NoTools,
    AssistantTurnRestriction::DiscussOnly,
];

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_chat_settings.title", "Limits and models")
}

/// None lets the local rules of the host choose.
#[must_use]
pub fn purpose(language: UiLanguage, purpose: Option<AssistantTurnPurpose>) -> &'static str {
    use AssistantTurnPurpose as P;
    let (key, english) = match purpose {
        None => ("uia_chat_settings.purpose_auto", "Automatic"),
        Some(P::Converse) => ("uia_chat_settings.purpose_converse", "Conversation"),
        Some(P::Explain) => ("uia_chat_settings.purpose_explain", "Explain"),
        Some(P::ExploreIdea) => ("uia_chat_settings.purpose_explore", "Explore an idea"),
        Some(P::Draft) => ("uia_chat_settings.purpose_draft", "Write a draft"),
        Some(P::Plan) => ("uia_chat_settings.purpose_plan", "Make a plan"),
        Some(
            P::Research | P::Recall | P::Execute | P::FollowUp | P::Reflect | P::Report | P::Setup,
        ) => ("uia_chat_settings.purpose_other", "Another purpose"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn restriction(
    language: UiLanguage,
    restriction: Option<AssistantTurnRestriction>,
) -> &'static str {
    use AssistantTurnRestriction as R;
    let (key, english) = match restriction {
        None => ("uia_chat_settings.restriction_none", "No restriction"),
        Some(R::ReadOnly) => ("uia_chat_settings.restriction_read", "Read only"),
        Some(R::NoTools) => ("uia_chat_settings.restriction_tools", "No tools"),
        Some(R::DiscussOnly) => ("uia_chat_settings.restriction_discuss", "Discuss only"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn working_context(language: UiLanguage, state: AssistantWorkingContext) -> &'static str {
    let (key, english) = match state {
        AssistantWorkingContext::NotGranted => {
            ("uia_chat_settings.context_missing", "Not approved")
        }
        AssistantWorkingContext::Off => ("uia_chat_settings.context_off", "Off"),
        AssistantWorkingContext::On => ("uia_chat_settings.context_on", "On"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn model(choice: &AssistantModelChoice) -> String {
    let mut name = format!("{} / {}", choice.provider, choice.model);
    if let Some(effort) = &choice.effort {
        name.push_str(" · ");
        name.push_str(effort);
    }
    name
}

#[must_use]
pub fn route(language: UiLanguage, route: &AssistantChatRoute) -> String {
    match route {
        AssistantChatRoute::FollowAssistant {} => tr_for(
            language,
            "uia_chat_settings.follow",
            "Same as the assistant",
        )
        .to_owned(),
        AssistantChatRoute::Model { choice } => model(choice),
    }
}

/// One setting with a value, as in the list and in a confirmation.
fn setting(language: UiLanguage, key: &str, english: &'static str, value: &str) -> String {
    format!("{}: {value}", tr_for(language, key, english))
}

#[must_use]
pub fn purpose_line(language: UiLanguage, value: Option<AssistantTurnPurpose>) -> String {
    let value = purpose(language, value);
    setting(
        language,
        "uia_chat_settings.purpose",
        "Default purpose",
        value,
    )
}

#[must_use]
pub fn restriction_line(language: UiLanguage, value: Option<AssistantTurnRestriction>) -> String {
    let value = restriction(language, value);
    setting(
        language,
        "uia_chat_settings.restriction",
        "Restriction",
        value,
    )
}

#[must_use]
pub fn context_line(language: UiLanguage, value: AssistantWorkingContext) -> String {
    let value = working_context(language, value);
    setting(
        language,
        "uia_chat_settings.context",
        "Working context",
        value,
    )
}

/// One class of tools and whether it is enabled.
#[must_use]
pub fn tool_line(language: UiLanguage, class: AssistantChatToolClass, enabled: bool) -> String {
    use AssistantChatToolClass as T;
    let (key, english) = match class {
        T::Status => ("uia_chat_settings.tool_status", "Tool: see its own work"),
        T::Sessions => (
            "uia_chat_settings.tool_sessions",
            "Tool: look at your sessions",
        ),
        T::Web => (
            "uia_chat_settings.tool_web",
            "Tool: search the web and read web pages",
        ),
        T::Work => ("uia_chat_settings.tool_work", "Tool: start background work"),
        T::Proposals => ("uia_chat_settings.tool_proposals", "Tool: make proposals"),
        T::HostFiles => (
            "uia_chat_settings.tool_host_files",
            "Tool: work with files on your computers",
        ),
        T::HostCommands => (
            "uia_chat_settings.tool_host_commands",
            "Tool: run fixed commands on your computers",
        ),
    };
    let state = if enabled {
        AssistantWorkingContext::On
    } else {
        AssistantWorkingContext::Off
    };
    setting(language, key, english, working_context(language, state))
}

#[must_use]
pub fn tool_note(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_chat_settings.tool_note",
        "The assistant may use this in its replies until you turn it off. The rights of each device still apply.",
    )
}

#[must_use]
pub fn tools_unknown(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_chat_settings.tools_unknown",
        "The server does not report which tools are on.",
    )
}

/// Work which is already approved keeps the model of its approval.
#[must_use]
pub fn worker_line(language: UiLanguage, value: &AssistantChatRoute) -> String {
    setting(
        language,
        "uia_chat_settings.worker",
        "Model for newly approved jobs",
        &route(language, value),
    )
}

#[must_use]
pub fn reflection_line(language: UiLanguage, value: &AssistantChatRoute) -> String {
    setting(
        language,
        "uia_chat_settings.reflection",
        "Model for reflection",
        &route(language, value),
    )
}

#[must_use]
pub fn disclosure(language: UiLanguage, row: &AssistantChatDisclosure) -> String {
    let (key, english) = match row.kind {
        AssistantChatDisclosureKind::Persona => (
            "uia_chat_settings.kind_persona",
            "Personality in every message",
        ),
        AssistantChatDisclosureKind::WorkingContext => {
            ("uia_chat_settings.kind_context", "Working context")
        }
        AssistantChatDisclosureKind::Memory => ("uia_chat_settings.kind_memory", "Memories"),
    };
    let mut text = tr_for(language, key, english).to_owned();
    let purposes: Vec<_> = row
        .purposes
        .iter()
        .map(|value| purpose(language, Some(*value)))
        .collect();
    if !purposes.is_empty() {
        text.push_str(" · ");
        text.push_str(&purposes.join(", "));
    }
    if let Some(choice) = &row.route {
        text.push_str(" · ");
        text.push_str(&model(choice));
    }
    text.push_str(" · ");
    match row.expires_at {
        Some(time) => text.push_str(&tr_args_for(
            language,
            "uia_chat_settings.until",
            "until {time}",
            &[("time", &time.to_string())],
        )),
        None => text.push_str(tr_for(
            language,
            "uia_chat_settings.until_revoked",
            "until revoked",
        )),
    }
    if !row.current {
        text.push_str(" · ");
        text.push_str(tr_for(
            language,
            "uia_chat_settings.outdated",
            "not in use, made for an earlier state",
        ));
    }
    text
}

fn resource(language: UiLanguage, resource: AssistantChatBudgetResource) -> &'static str {
    use AssistantChatBudgetResource as B;
    let (key, english) = match resource {
        B::Tokens => ("uia_chat_settings.resource_tokens", "tokens"),
        B::WallSeconds => ("uia_chat_settings.resource_time", "working time"),
        B::Cost => ("uia_chat_settings.resource_cost", "cost"),
        B::WebRequests => ("uia_chat_settings.resource_web", "web requests"),
        B::Wakes => ("uia_chat_settings.resource_wakes", "automatic starts"),
        B::Concurrency => (
            "uia_chat_settings.resource_parallel",
            "jobs at the same time",
        ),
    };
    tr_for(language, key, english)
}

/// Unknown is a word of its own and never a zero.
fn amount(
    language: UiLanguage,
    resource: AssistantChatBudgetResource,
    currency: Option<&str>,
    value: Option<u64>,
) -> String {
    let Some(value) = value else {
        return tr_for(language, "uia_chat_settings.unknown", "unknown").to_owned();
    };
    match resource {
        AssistantChatBudgetResource::WallSeconds => format!("{value} s"),
        AssistantChatBudgetResource::Cost => {
            let digits = format!("{:06}", value % MICRO);
            let digits = digits.trim_end_matches('0');
            let whole = value / MICRO;
            // An unknown currency stays visible as such.
            let currency = currency.unwrap_or("?");
            format!("{whole}.{digits:0<2} {currency}")
        }
        _ => value.to_string(),
    }
}

fn budget_row(
    language: UiLanguage,
    currency: Option<&str>,
    row: &AssistantChatBudgetRow,
) -> String {
    let show = |value| amount(language, row.resource, currency, value);
    let name = resource(language, row.resource);
    let (used, reserved) = (show(row.used), show(row.reserved));
    if row.limit.is_none() {
        return tr_args_for(
            language,
            "uia_chat_settings.unlimited",
            "{resource}: no limit set · used {used} · reserved {reserved}",
            &[("resource", name), ("used", &used), ("reserved", &reserved)],
        );
    }
    tr_args_for(
        language,
        "uia_chat_settings.limited",
        "{resource}: limit {limit} · used {used} · reserved {reserved} · remaining {remaining}",
        &[
            ("resource", name),
            ("limit", &show(row.limit)),
            ("used", &used),
            ("reserved", &reserved),
            ("remaining", &show(row.remaining)),
        ],
    )
}

/// The limits of this day. A missing budget is not an empty one.
#[must_use]
pub fn budget(language: UiLanguage, budget: Option<&AssistantChatBudget>) -> Vec<String> {
    let Some(budget) = budget else {
        return vec![
            tr_for(
                language,
                "uia_chat_settings.no_budget",
                "No daily limits are set, or they cannot be read now.",
            )
            .to_owned(),
        ];
    };
    let mut rows = vec![
        tr_for(
            language,
            "uia_chat_settings.before_start",
            "Daily limits. They only decide before a reply starts. A running reply is never cut off.",
        )
        .to_owned(),
    ];
    rows.extend(
        budget
            .rows
            .iter()
            .map(|row| budget_row(language, budget.currency.as_deref(), row)),
    );
    rows.push(match budget.resets_at {
        Some(time) => tr_args_for(
            language,
            "uia_chat_settings.resets",
            "The next day starts at {time}.",
            &[("time", &time.to_string())],
        ),
        None => tr_for(
            language,
            "uia_chat_settings.resets_unknown",
            "It is unknown when the next day starts.",
        )
        .to_owned(),
    });
    rows
}

#[must_use]
pub fn refusal(language: UiLanguage, reason: AssistantChatSettingsRefusal) -> &'static str {
    let (key, english) = match reason {
        AssistantChatSettingsRefusal::ChoiceNotOffered => (
            "uia_chat_settings.refused_choice",
            "This model is not in the approved list, or its provider has changed.",
        ),
        AssistantChatSettingsRefusal::NotGranted => (
            "uia_chat_settings.refused_grant",
            "There is no such approval any more.",
        ),
        AssistantChatSettingsRefusal::NotSupported => (
            "uia_chat_settings.refused_value",
            "The server does not support this value yet.",
        ),
    };
    tr_for(language, key, english)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        resource: AssistantChatBudgetResource,
        limit: Option<u64>,
        used: Option<u64>,
        remaining: Option<u64>,
    ) -> AssistantChatBudgetRow {
        AssistantChatBudgetRow {
            resource,
            limit,
            used,
            reserved: Some(0),
            remaining,
        }
    }

    #[test]
    fn unknown_use_is_a_word_and_a_missing_limit_is_named() {
        let language = UiLanguage::English;
        let shown = budget(
            language,
            Some(&AssistantChatBudget {
                resets_at: None,
                currency: Some("USD".into()),
                rows: vec![
                    row(
                        AssistantChatBudgetResource::Tokens,
                        Some(100),
                        Some(30),
                        Some(70),
                    ),
                    row(
                        AssistantChatBudgetResource::Cost,
                        Some(1_250_000),
                        None,
                        None,
                    ),
                    row(
                        AssistantChatBudgetResource::WallSeconds,
                        None,
                        Some(5),
                        None,
                    ),
                ],
            }),
        );
        assert_eq!(shown.len(), 5);
        assert!(shown[1].contains("limit 100") && shown[1].contains("remaining 70"));
        assert!(shown[2].contains("limit 1.25 USD") && shown[2].contains("used unknown"));
        assert!(shown[2].contains("remaining unknown") && !shown[2].contains("used 0"));
        assert!(shown[3].contains("no limit set") && shown[3].contains("used 5 s"));
        assert_eq!(budget(language, None).len(), 1);
    }

    #[test]
    fn small_costs_keep_their_digits() {
        let cost = |value| {
            amount(
                UiLanguage::English,
                AssistantChatBudgetResource::Cost,
                None,
                Some(value),
            )
        };
        assert_eq!(cost(0), "0.00 ?");
        assert_eq!(cost(7), "0.000007 ?");
        assert_eq!(cost(3_100_000), "3.10 ?");
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_value_is_translated() {
        let (german, english) = (UiLanguage::German, UiLanguage::English);
        for value in PURPOSES.map(Some).into_iter().chain([None]) {
            assert_ne!(purpose(german, value), purpose(english, value));
        }
        for value in RESTRICTIONS.map(Some).into_iter().chain([None]) {
            assert_ne!(restriction(german, value), restriction(english, value));
        }
        for value in [
            AssistantChatSettingsRefusal::ChoiceNotOffered,
            AssistantChatSettingsRefusal::NotGranted,
            AssistantChatSettingsRefusal::NotSupported,
        ] {
            assert_ne!(refusal(german, value), refusal(english, value));
        }
        assert_ne!(budget(german, None), budget(english, None));
        let follow = AssistantChatRoute::FollowAssistant {};
        assert_ne!(worker_line(german, &follow), worker_line(english, &follow));
    }
}
