//! When and how the assistant may reach out.

use crate::i18n::tr_for;
use harw_config::UiLanguage;
use harw_protocol::uia::AssistantContactChange;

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
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_contact.title", "Contact rules")
}
