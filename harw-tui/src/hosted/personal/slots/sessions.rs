//! Other chats of the owner, as far as the host lets this device see, instruct
//! or stop them through the assistant. Every change is previewed by the host
//! first and confirmed separately. No input here can answer an approval.

use super::super::{Command, clean};
use super::Domain;
use crate::i18n::{tr, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{ASSISTANT_SESSION_TEXT_BYTES, AssistantSessionChange};
use harw_types::SessionId;
use jiff::Timestamp;
use zeroize::Zeroizing;

/// What the owner wants a chat to do.
#[derive(Clone)]
pub enum Order {
    /// One more instruction with exactly this text.
    Tell(String),
    /// End the running reply.
    Stop,
}

impl Order {
    /// The change on the wire for the chat as it was at `expected`.
    #[must_use]
    pub fn change(&self, session: SessionId, expected: u64) -> AssistantSessionChange {
        match self {
            Self::Tell(text) => AssistantSessionChange::Steer {
                session,
                expected,
                text: text.clone(),
            },
            Self::Stop => AssistantSessionChange::Cancel { session, expected },
        }
    }
}

/// One previewed change with everything that its confirmation repeats.
#[derive(Clone)]
pub struct Confirmed {
    /// Made once for this preview.
    pub request_id: String,
    pub change: AssistantSessionChange,
    /// The host's own review of this change and its end.
    pub approval: String,
    pub until: Timestamp,
    /// Belongs to the page that offered the change.
    pub review: String,
}

/// Typed inputs of this function. The driver checks each one against its
/// live selection and its current rights.
#[derive(Clone)]
pub enum Action {
    /// The first page of the chats.
    Open,
    Page {
        offset: u16,
    },
    Show {
        session: SessionId,
        /// Page of the list that showed this chat.
        offset: u16,
    },
    History {
        session: SessionId,
        before: Option<u64>,
    },
    /// A few reads after the cursor. `None` starts at the newest message.
    Follow {
        session: SessionId,
        after: Option<u64>,
    },
    /// Which chats wait for an approval. Nothing here answers one.
    Notices {
        offset: u16,
    },
    Preview {
        session: SessionId,
        /// `None` if the host did not report the revision.
        expected: Option<u64>,
        order: Order,
        review: String,
    },
    /// Sends exactly the previewed change once.
    Apply(Box<Confirmed>),
    /// Reads what became of a change that the host has recorded as requested.
    /// Never offered after a missing answer.
    Check(Box<Confirmed>),
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_sessions.title", "Other chats")
}

/// Local input of one instruction. A finished text only leads to the host's
/// review.
#[derive(Clone)]
pub struct TextInput {
    pub session: SessionId,
    pub expected: Option<u64>,
    /// Filled in again after the chat has changed.
    pub draft: String,
    pub review: String,
}

impl TextInput {
    pub(in crate::hosted::personal) fn prompt(&self) -> &'static str {
        tr(
            "uia_sessions.instruction_prompt",
            "Instruction · Enter Review · Ctrl+J New line · 4096 bytes max",
        )
    }

    pub(in crate::hosted::personal) const fn limit(&self) -> usize {
        ASSISTANT_SESSION_TEXT_BYTES
    }

    pub(in crate::hosted::personal) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        *draft = Zeroizing::new(std::mem::take(&mut self.draft));
        tr(
            "uia_sessions.instruction_heading",
            "What should this chat do next?",
        )
        .to_owned()
    }

    pub(in crate::hosted::personal) fn finish(&self, draft: &str) -> Result<Command, &'static str> {
        if draft.trim().is_empty()
            || draft.len() > ASSISTANT_SESSION_TEXT_BYTES
            || clean(draft) != draft.replace('\t', " ")
            || draft.contains(['\u{2028}', '\u{2029}'])
        {
            return Err(tr(
                "uia_sessions.text_invalid",
                "Check the text. It needs readable text, 4096 bytes max.",
            ));
        }
        Ok(Command::Domain(Domain::Sessions(Action::Preview {
            session: self.session.clone(),
            expected: self.expected,
            order: Order::Tell(draft.to_owned()),
            review: self.review.clone(),
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn input(draft: &str) -> TestResult<TextInput> {
        Ok(TextInput {
            session: SessionId::try_from_str("s-1")?,
            expected: None,
            draft: draft.into(),
            review: "page".into(),
        })
    }

    #[test]
    fn a_finished_text_only_asks_the_host_for_a_review() -> TestResult {
        assert!(matches!(
            input("")?.finish("Run the tests\n\tthen stop"),
            Ok(Command::Domain(Domain::Sessions(Action::Preview {
                session, expected: None, order: Order::Tell(text), review,
            }))) if session.as_str() == "s-1"
                && text == "Run the tests\n\tthen stop"
                && review == "page"
        ));
        let mut known = input("")?;
        known.expected = Some(7);
        assert!(matches!(
            known.finish("Run the tests"),
            Ok(Command::Domain(Domain::Sessions(Action::Preview {
                expected: Some(7),
                ..
            })))
        ));
        for text in [
            String::new(),
            " \n".into(),
            "a".repeat(ASSISTANT_SESSION_TEXT_BYTES + 1),
            "hidden\u{200b}mark".into(),
            "line\u{2028}break".into(),
            "line\u{2029}break".into(),
        ] {
            assert!(input("")?.finish(&text).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_kept_text_is_filled_in_again() -> TestResult {
        let mut draft = Zeroizing::default();
        assert!(!input("Run the tests")?.open(&mut draft).is_empty());
        assert_eq!(draft.as_str(), "Run the tests");
        assert!(!input("")?.open(&mut draft).is_empty());
        assert!(draft.is_empty());
        assert_eq!(input("")?.limit(), ASSISTANT_SESSION_TEXT_BYTES);
        assert!(!input("")?.prompt().is_empty());
        Ok(())
    }

    #[test]
    fn an_order_keeps_its_chat_revision_and_text() -> TestResult {
        let session = SessionId::try_from_str("s-1")?;
        let tell = Order::Tell("Run the tests".into()).change(session.clone(), 4);
        assert!(
            tell == AssistantSessionChange::Steer {
                session: session.clone(),
                expected: 4,
                text: "Run the tests".into(),
            }
        );
        let stop = Order::Stop.change(session.clone(), 4);
        assert!(
            stop == AssistantSessionChange::Cancel {
                session,
                expected: 4,
            }
        );
        Ok(())
    }
}
