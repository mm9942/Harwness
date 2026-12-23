//! Reminders, results and proposals.

use crate::i18n::tr_for;
use harw_config::UiLanguage;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    /// Newest notices of every state.
    Open,
    /// `review` comes from the page before and is required with `after`.
    Page {
        after: Option<String>,
        unread_only: bool,
        review: Option<String>,
    },
    /// Marks one notice as read for every device of the owner.
    Acknowledge {
        id: String,
        revision: u64,
        review: String,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_notices.title", "Reminders and results")
}
