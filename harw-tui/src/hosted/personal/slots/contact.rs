//! When and how the assistant may reach out.

use crate::i18n::tr_for;
use harw_config::UiLanguage;
use harw_protocol::uia::{AssistantContactChange, AssistantContactTopicsChange};
use harw_types::ItemId;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
    /// More topics of the same view.
    Page {
        after: String,
        review: String,
    },
    /// `review` comes from the view or from the preview before. Less contact
    /// applies at once. More contact is previewed first.
    Change {
        change: AssistantContactChange,
        review: String,
    },
    /// Starts at a message, not at a view. The driver reads the rules first.
    Message(MessageWish),
    /// The topics that this device may allow or withdraw, and the look back.
    Topics {
        after: Option<String>,
        review: String,
    },
    /// `review` comes from the topics or from the preview before. Every change
    /// is previewed first. `label` is only shown.
    ChangeTopics {
        change: AssistantContactTopicsChange,
        label: Option<String>,
        review: String,
    },
}

/// What the owner wants about a message that the assistant started. The last
/// two can only reduce contact, so they apply at once.
#[derive(Clone)]
pub enum MessageWish {
    Why { item: ItemId },
    Mute { item: ItemId },
    LessOften,
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_contact.title", "Contact rules")
}
