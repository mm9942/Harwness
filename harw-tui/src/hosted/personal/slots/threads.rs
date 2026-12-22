//! Separate conversations with one assistant. A conversation is named by the
//! ID of the last list, and names are display only. Every change is previewed
//! by the host, confirmed and sent once.

use std::num::NonZeroU64;

use super::super::Command;
use super::Domain;
use crate::i18n::{tr, tr_args_for, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantThreadChange, AssistantThreadId, AssistantThreadRefusal, is_safe_display_name,
};
use jiff::Timestamp;
use zeroize::Zeroizing;

/// A name has at most 80 characters.
const NAME_BYTES: usize = 320;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
    Archived,
    /// `None` is the main conversation.
    Switch {
        thread: Option<AssistantThreadId>,
    },
    Preview {
        change: AssistantThreadChange,
    },
    /// Sends exactly the previewed change once.
    Apply(Box<Confirmed>),
}

/// One previewed change with everything that its confirmation repeats.
#[derive(Clone)]
pub struct Confirmed {
    pub change: AssistantThreadChange,
    pub review: String,
    pub review_until: Timestamp,
    /// Made once for this preview.
    pub request_id: String,
    pub grant: NonZeroU64,
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_threads.title", "Conversations")
}

/// Editor for one name. The host previews it before anything changes.
#[derive(Clone)]
pub struct Input {
    /// `None` creates a conversation.
    target: Option<Target>,
}

#[derive(Clone)]
struct Target {
    thread: AssistantThreadId,
    /// Revision of this one row.
    expected: u64,
    name: String,
}

impl Input {
    #[must_use]
    pub const fn create() -> Self {
        Self { target: None }
    }

    #[must_use]
    pub const fn rename(thread: AssistantThreadId, expected: u64, name: String) -> Self {
        Self {
            target: Some(Target {
                thread,
                expected,
                name,
            }),
        }
    }

    pub(in super::super) fn prompt(&self) -> &'static str {
        tr("uia_threads.input", "Single line · Enter Review")
    }

    pub(in super::super) const fn limit(&self) -> usize {
        NAME_BYTES
    }

    pub(in super::super) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        let label = match &self.target {
            Some(target) => {
                *draft = Zeroizing::new(target.name.clone());
                tr("uia_threads.input_rename", "New name of this conversation")
            }
            None => tr("uia_threads.input_create", "Name of the new conversation"),
        };
        let hint = tr("uia_threads.input_hint", "Up to 80 characters");
        format!("{label}\n{hint}")
    }

    pub(in super::super) fn finish(&self, draft: &str) -> Option<Command> {
        let name = draft.trim();
        if !is_safe_display_name(name) {
            return None;
        }
        let name = name.to_owned();
        let change = match &self.target {
            Some(target) if target.name == name => return None,
            Some(target) => AssistantThreadChange::Rename {
                thread: target.thread.clone(),
                expected: target.expected,
                name,
            },
            None => AssistantThreadChange::Create { name },
        };
        Some(Command::Domain(Domain::Threads(Action::Preview { change })))
    }
}

/// Name of one conversation. Only the main one has none.
#[must_use]
pub fn name(language: UiLanguage, name: Option<&str>) -> String {
    name.unwrap_or_else(|| tr_for(language, "uia_threads.main", "Main conversation"))
        .to_owned()
}

/// One listed conversation with what this device knows about it.
#[must_use]
pub fn row(language: UiLanguage, title: Option<&str>, shown: bool, pending: bool) -> String {
    let mut row = name(language, title);
    if shown {
        row.push_str(" · ");
        row.push_str(tr_for(language, "uia_threads.shown", "On display"));
    }
    if pending {
        row.push_str(" · ");
        row.push_str(tr_for(language, "uia_threads.receipt", "Receipt open"));
    }
    row
}

/// What the owner confirms. `current` is the name before the change.
#[must_use]
pub fn question(language: UiLanguage, change: &AssistantThreadChange, current: &str) -> String {
    let (key, english, args) = match change {
        AssistantThreadChange::Create { name } => (
            "uia_threads.ask_create",
            "Create and open “{name}”?",
            vec![("name", name.as_str())],
        ),
        AssistantThreadChange::Rename { name, .. } => (
            "uia_threads.ask_rename",
            "Rename “{old}” to “{name}”?",
            vec![("old", current), ("name", name.as_str())],
        ),
        AssistantThreadChange::SetArchived { archived: true, .. } => (
            "uia_threads.ask_archive",
            "Archive “{name}”? Nothing is deleted. You can restore it later.",
            vec![("name", current)],
        ),
        AssistantThreadChange::SetArchived { .. } => (
            "uia_threads.ask_restore",
            "Restore “{name}”?",
            vec![("name", current)],
        ),
    };
    tr_args_for(language, key, english, &args)
}

/// How one step ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Open here, but the host did not keep it for the next start.
    NotRemembered,
    Created,
    Renamed,
    Archived,
    Restored,
    /// The receipt of this conversation is still open.
    Pending,
    Changed,
    Protected,
    Expired,
    /// The change may be stored. It is never sent again.
    Unconfirmed,
    /// No answer to a request that changes nothing.
    Unanswered,
    Unavailable,
    NotOffered,
    /// The shown page is no longer the same.
    Moved,
    Refused(AssistantThreadRefusal),
}

impl Outcome {
    #[must_use]
    pub const fn status(self) -> &'static str {
        match self {
            Self::NotRemembered => "not_remembered",
            Self::Created => "created",
            Self::Renamed => "renamed",
            Self::Archived => "archived",
            Self::Restored => "restored",
            Self::Pending => "pending",
            Self::Changed => "changed",
            Self::Protected => "protected",
            Self::Expired => "expired",
            Self::Unconfirmed => "unconfirmed",
            Self::Unanswered => "unanswered",
            Self::Unavailable => "unavailable",
            Self::NotOffered => "not_offered",
            Self::Moved => "moved",
            Self::Refused(_) => "refused",
        }
    }
}

#[must_use]
pub fn outcome(language: UiLanguage, outcome: Outcome) -> &'static str {
    let (key, english) = match outcome {
        Outcome::NotRemembered => (
            "uia_threads.not_remembered",
            "The conversation is open. The server did not keep this choice.",
        ),
        Outcome::Created => ("uia_threads.created", "The conversation was created."),
        Outcome::Renamed => ("uia_threads.renamed", "The new name was saved."),
        Outcome::Archived => ("uia_threads.archived", "The conversation was archived."),
        Outcome::Restored => ("uia_threads.restored", "The conversation was restored."),
        Outcome::Pending => (
            "uia_threads.pending",
            "This conversation still has an open receipt. Settle it first.",
        ),
        Outcome::Changed => (
            "uia_threads.changed",
            "The conversations have changed on the server. This change was not saved.",
        ),
        Outcome::Protected => (
            "uia_threads.protected",
            "This device can only read conversations. Nothing was saved.",
        ),
        Outcome::Expired => (
            "uia_threads.expired",
            "The time for this confirmation is over. Nothing was sent.",
        ),
        Outcome::Unconfirmed => (
            "uia_threads.unconfirmed",
            "The change is not confirmed. It may already be saved. Check the list. It is not sent again.",
        ),
        Outcome::Unanswered => (
            "uia_threads.unanswered",
            "The server did not answer. Nothing was changed.",
        ),
        Outcome::Unavailable => (
            "uia_threads.unavailable",
            "The list of conversations is unavailable at the moment.",
        ),
        Outcome::NotOffered => (
            "uia_threads.not_offered",
            "This server offers only the main conversation.",
        ),
        Outcome::Moved => (
            "uia_threads.moved",
            "The conversation has new messages. This is the newest page.",
        ),
        Outcome::Refused(reason) => return refusal(language, reason),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn refusal(language: UiLanguage, reason: AssistantThreadRefusal) -> &'static str {
    let (key, english) = match reason {
        AssistantThreadRefusal::TooMany => (
            "uia_threads.too_many",
            "There are already too many conversations. Nothing was saved.",
        ),
        AssistantThreadRefusal::Unknown => (
            "uia_threads.gone",
            "The server no longer has this conversation.",
        ),
        AssistantThreadRefusal::Archived => (
            "uia_threads.closed",
            "This conversation is archived. Restore it first.",
        ),
    };
    tr_for(language, key, english)
}

/// Always shown in a named conversation.
#[must_use]
pub fn no_files(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_threads.no_files",
        "This conversation takes no files yet and uses no tools.",
    )
}

/// Beside an open receipt that the host never confirms.
#[must_use]
pub fn no_receipt(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_threads.no_receipt",
        "The server cannot confirm a message in this conversation. Read the history, then remove the receipt.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn created(draft: &str) -> Option<String> {
        match Input::create().finish(draft)? {
            Command::Domain(Domain::Threads(Action::Preview {
                change: AssistantThreadChange::Create { name },
            })) => Some(name),
            _ => None,
        }
    }

    #[test]
    fn a_name_has_at_most_80_characters_and_one_line() {
        assert_eq!(created(" House ").as_deref(), Some("House"));
        // Characters count, not bytes.
        let longest = "ß".repeat(80);
        assert_eq!(created(&longest), Some(longest));
        assert_eq!(created(&"a".repeat(81)), None);
        for wrong in ["", "   ", "two\nlines", "bell\u{7}"] {
            assert_eq!(created(wrong), None);
        }
        assert!("𝄞".repeat(80).len() <= Input::create().limit());
    }

    #[test]
    fn a_new_name_keeps_the_revision_of_its_row() -> TestResult {
        let thread = AssistantThreadId::parse("house")?;
        let mut input = Input::rename(thread.clone(), 4, "House".into());
        let mut draft = Zeroizing::new(String::new());
        assert!(!input.open(&mut draft).is_empty());
        assert_eq!(draft.as_str(), "House");
        assert!(input.finish("House").is_none());
        assert!(matches!(
            input.finish("Home"),
            Some(Command::Domain(Domain::Threads(Action::Preview {
                change: AssistantThreadChange::Rename { thread: of, expected: 4, name },
            }))) if of == thread && name == "Home"
        ));
        Ok(())
    }

    #[test]
    fn a_row_says_what_is_shown_and_what_is_open() {
        let english = UiLanguage::English;
        assert_eq!(row(english, None, false, false), "Main conversation");
        assert_eq!(
            row(english, Some("House"), true, true),
            "House · On display · Receipt open"
        );
    }
}
