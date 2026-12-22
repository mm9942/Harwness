//! Adding or retiring an assistant.

use std::num::NonZeroU64;

use crate::i18n::tr_for;
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantDefinitionChoice, AssistantOpenWorkState, AssistantProvisioningChange,
    AssistantProvisioningRefusal, AssistantProvisioningSubject, AssistantRetirementArea,
    AssistantRetirementInventory,
};
use jiff::Timestamp;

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
    /// Host preview of a new assistant with the name of its definition.
    Create {
        definition: AssistantDefinitionChoice,
        name: String,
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
    },
    /// Continues exactly the stored change of an interrupted request.
    Resume {
        request_id: String,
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

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_provisioning.title", "Add or retire a UIA")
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
    }
}
