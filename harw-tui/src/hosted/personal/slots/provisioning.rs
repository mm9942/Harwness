//! Adding, updating or retiring an assistant.

use std::num::NonZeroU64;

use super::super::Command;
use super::Domain;
use crate::i18n::{tr, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantDefinitionChoice, AssistantOpenWorkState, AssistantProvisioningChange,
    AssistantProvisioningRefusal, AssistantProvisioningSubject, AssistantRetirementArea,
    AssistantRetirementInventory, is_safe_display_name,
};
use jiff::Timestamp;
use zeroize::Zeroizing;

/// Longest typed name in bytes. The host checks its characters again.
const NAME_BYTES: usize = 80 * 4;

/// What a sent change does. The answer to a later check does not name it, so
/// it travels with the request ID. Without it a result stays neutral.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Create,
    Update,
    Retire,
}

impl Kind {
    #[must_use]
    pub const fn of(change: &AssistantProvisioningChange) -> Self {
        match change {
            AssistantProvisioningChange::Create { .. } => Self::Create,
            AssistantProvisioningChange::Migrate { .. } => Self::Update,
            AssistantProvisioningChange::Retire { .. } => Self::Retire,
        }
    }
}

/// Typed inputs of this function. The driver checks each one against its
/// live selection. `right` is the revision of the local right that the page
/// was read under.
#[derive(Clone)]
pub enum Action {
    /// The first page.
    Open,
    Page {
        offset: u16,
        right: NonZeroU64,
    },
    /// Host preview of a new assistant with this name.
    Create {
        definition: AssistantDefinitionChoice,
        name: String,
        right: NonZeroU64,
    },
    /// Host preview of the move to the installed content of its definition.
    Update {
        subject: Box<AssistantProvisioningSubject>,
        target: AssistantDefinitionChoice,
        name: Option<String>,
        right: NonZeroU64,
    },
    /// Everything that the retirement of a paused assistant affects.
    Inventory {
        subject: Box<AssistantProvisioningSubject>,
        name: Option<String>,
        right: NonZeroU64,
    },
    /// Shows the same inventory with other decisions. Nothing is sent.
    Decide(Box<Retirement>),
    /// Host preview of a retirement with these decisions.
    Retire(Box<Retirement>),
    /// Sends exactly the previewed change once.
    Apply(Box<Confirmed>),
    /// Asks for the outcome of a request. It never acts.
    Status {
        request_id: String,
        kind: Option<Kind>,
    },
    /// Continues exactly the stored change of an interrupted request.
    Resume {
        request_id: String,
        kind: Option<Kind>,
        right: NonZeroU64,
    },
}

/// A retirement that is not previewed yet.
#[derive(Clone)]
pub struct Retirement {
    pub subject: AssistantProvisioningSubject,
    pub name: Option<String>,
    pub inventory: AssistantRetirementInventory,
    /// Work to end. All other work stays open.
    pub end: Vec<String>,
    pub right: NonZeroU64,
}

/// One host preview with the request ID that names it forever.
#[derive(Clone)]
pub struct Confirmed {
    pub change: AssistantProvisioningChange,
    pub review: String,
    pub review_until: Timestamp,
    pub request_id: String,
    pub grant: NonZeroU64,
    pub right: NonZeroU64,
}

/// Editor for the name of a new assistant. It only leads to a preview.
#[derive(Clone)]
pub struct Input {
    definition: AssistantDefinitionChoice,
    name: String,
    right: NonZeroU64,
}

impl Input {
    /// `name` is the one of the definition, which the owner can change.
    #[must_use]
    pub fn new(definition: AssistantDefinitionChoice, name: String, right: NonZeroU64) -> Self {
        Self {
            definition,
            name,
            right,
        }
    }

    pub(in super::super) fn prompt(&self) -> &'static str {
        tr(
            "uia_provisioning.name_prompt",
            "Single line · Enter Check on the server",
        )
    }

    pub(in super::super) const fn limit(&self) -> usize {
        NAME_BYTES
    }

    pub(in super::super) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        *draft = Zeroizing::new(self.name.clone());
        tr(
            "uia_provisioning.name_heading",
            "Name of the new UIA. Nothing is added before you confirm it.",
        )
        .to_owned()
    }

    pub(in super::super) fn finish(&self, draft: &str) -> Option<Command> {
        let name = draft.trim();
        is_safe_display_name(name).then(|| {
            Command::Domain(Domain::Provisioning(Action::Create {
                definition: self.definition.clone(),
                name: name.to_owned(),
                right: self.right,
            }))
        })
    }
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_provisioning.title",
        "Add, update or retire a UIA",
    )
}

/// Name of a changed setting. None for a label from a newer host, which is
/// then shown as it is.
#[must_use]
pub fn policy(language: UiLanguage, name: &str) -> Option<&'static str> {
    let (key, english) = match name {
        "reasoning_effort" => (
            "uia_provisioning.policy_reasoning_effort",
            "Reasoning effort",
        ),
        "max_depth" => (
            "uia_provisioning.policy_max_depth",
            "Maximum depth of delegated work",
        ),
        "max_tokens" => ("uia_provisioning.policy_max_tokens", "Token limit"),
        "max_tool_calls" => ("uia_provisioning.policy_max_tool_calls", "Tool call limit"),
        "max_wall_seconds" => (
            "uia_provisioning.policy_max_wall_seconds",
            "Time limit in seconds",
        ),
        "effort_cap" => (
            "uia_provisioning.policy_effort_cap",
            "Highest allowed reasoning effort",
        ),
        "skills" => ("uia_provisioning.policy_skills", "Skills"),
        "delegation_targets" => (
            "uia_provisioning.policy_delegation_targets",
            "Allowed targets for delegated work",
        ),
        "forbidden_tools" => ("uia_provisioning.policy_forbidden_tools", "Forbidden tools"),
        "learning" => ("uia_provisioning.policy_learning", "Learning rules"),
        "evolution" => (
            "uia_provisioning.policy_evolution",
            "Rules for personality changes",
        ),
        "reflection" => ("uia_provisioning.policy_reflection", "Rules for reflection"),
        "instructions" => (
            "uia_provisioning.policy_instructions",
            "Instructions (checksum)",
        ),
        "tools" => ("uia_provisioning.policy_tools", "Tools"),
        "tools_not_listed" => (
            "uia_provisioning.policy_tools_not_listed",
            "Changed tools that are not listed",
        ),
        "persona_not_listed" => (
            "uia_provisioning.policy_persona_not_listed",
            "Personality changes that are not listed",
        ),
        "other_content" => (
            "uia_provisioning.policy_other_content",
            "Other content of the definition (checksum)",
        ),
        _ => return None,
    };
    Some(tr_for(language, key, english))
}

/// Name of an area that a retirement affects.
#[must_use]
pub fn area(language: UiLanguage, area: AssistantRetirementArea) -> &'static str {
    use AssistantRetirementArea as Area;
    let (key, english) = match area {
        Area::DeviceGrants => ("uia_provisioning.area_device_grants", "Device access"),
        Area::PeerGrants => (
            "uia_provisioning.area_peer_grants",
            "Permissions between UIAs",
        ),
        Area::Groups => ("uia_provisioning.area_groups", "Groups"),
        Area::Triggers => ("uia_provisioning.area_triggers", "Schedules and triggers"),
        Area::Outreach => (
            "uia_provisioning.area_outreach",
            "Permission to contact you first",
        ),
        Area::Defense => ("uia_provisioning.area_defense", "Protection duties"),
        Area::Shared => ("uia_provisioning.area_shared", "Shared memories"),
        Area::Exports => ("uia_provisioning.area_exports", "Stored data"),
        Area::Recovery => ("uia_provisioning.area_recovery", "Data for recovery"),
    };
    tr_for(language, key, english)
}

/// State of one piece of open work.
#[must_use]
pub fn work(language: UiLanguage, state: AssistantOpenWorkState) -> &'static str {
    use AssistantOpenWorkState as State;
    let (key, english) = match state {
        State::Queued => ("uia_provisioning.state_queued", "waiting to start"),
        State::Running => ("uia_provisioning.state_running", "running"),
        State::Waiting => ("uia_provisioning.state_waiting", "waiting for an answer"),
        State::Uncertain => ("uia_provisioning.state_uncertain", "outcome unclear"),
    };
    tr_for(language, key, english)
}

/// Why the host does not do it. Nothing was changed.
#[must_use]
pub fn refusal(language: UiLanguage, reason: AssistantProvisioningRefusal) -> &'static str {
    use AssistantProvisioningRefusal as Refusal;
    let (key, english) = match reason {
        Refusal::DefinitionNotInstalled => (
            "uia_provisioning.refused_definition",
            "This definition is no longer installed on the server.",
        ),
        Refusal::NameNotAllowed => ("uia_provisioning.refused_name", "This name is not allowed."),
        Refusal::ModelNotOffered => (
            "uia_provisioning.refused_model",
            "A model cannot be chosen here.",
        ),
        Refusal::NotPaused => (
            "uia_provisioning.refused_not_paused",
            "Only another, paused UIA can be retired.",
        ),
        Refusal::InventoryIncomplete => (
            "uia_provisioning.refused_inventory",
            "The server could not read everything that is affected.",
        ),
        Refusal::TooManyInstances => (
            "uia_provisioning.refused_full",
            "This profile has no room for another UIA.",
        ),
        Refusal::NotSupported => (
            "uia_provisioning.refused_not_supported",
            "The server does not support this change yet.",
        ),
    };
    tr_for(language, key, english)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_area_state_and_refusal_is_translated() {
        let (english, german) = (UiLanguage::English, UiLanguage::German);
        for value in AssistantRetirementArea::ALL {
            assert_ne!(area(english, value), area(german, value), "{value:?}");
        }
        for value in [
            AssistantOpenWorkState::Queued,
            AssistantOpenWorkState::Running,
            AssistantOpenWorkState::Waiting,
            AssistantOpenWorkState::Uncertain,
        ] {
            assert_ne!(work(english, value), work(german, value), "{value:?}");
        }
        for value in [
            AssistantProvisioningRefusal::DefinitionNotInstalled,
            AssistantProvisioningRefusal::NameNotAllowed,
            AssistantProvisioningRefusal::ModelNotOffered,
            AssistantProvisioningRefusal::NotPaused,
            AssistantProvisioningRefusal::InventoryIncomplete,
            AssistantProvisioningRefusal::TooManyInstances,
            AssistantProvisioningRefusal::NotSupported,
        ] {
            assert_ne!(refusal(english, value), refusal(german, value), "{value:?}");
        }
        for name in [
            "reasoning_effort",
            "max_depth",
            "max_tokens",
            "max_tool_calls",
            "max_wall_seconds",
            "effort_cap",
            "skills",
            "delegation_targets",
            "forbidden_tools",
            "learning",
            "evolution",
            "reflection",
            "instructions",
            "tools",
            "tools_not_listed",
            "persona_not_listed",
            "other_content",
        ] {
            assert!(policy(english, name).is_some(), "{name}");
            assert_ne!(policy(english, name), policy(german, name), "{name}");
        }
        assert_eq!(policy(german, "added_later"), None);
    }

    #[test]
    fn a_typed_name_only_asks_for_a_preview() -> serde_json::Result<()> {
        let definition: AssistantDefinitionChoice = serde_json::from_value(
            serde_json::json!({"id": "personal", "digest": "ab".repeat(32)}),
        )?;
        let mut input = Input::new(definition.clone(), "Personal".into(), NonZeroU64::MIN);
        let mut draft = Zeroizing::default();
        assert!(!input.open(&mut draft).is_empty());
        assert_eq!(draft.as_str(), "Personal");
        assert!(matches!(
            input.finish("  Mira "),
            Some(Command::Domain(Domain::Provisioning(Action::Create {
                definition: chosen,
                name,
                ..
            }))) if chosen == definition && name == "Mira"
        ));
        for refused in ["", "   ", "Mira\u{202e}", "two\nlines"] {
            assert!(input.finish(refused).is_none(), "{refused:?}");
        }
        Ok(())
    }
}
