//! Meldet am Turn-Ende ausschließlich den Text der belegbar zugehörigen
//! Nutzernachricht und vollständigen Assistentenantwort an den [`crate::capture::ToolOutcomeObserver`].
//!
//! Grundlage der Rückmeldung zu gelieferten Gedächtnisfakten (genutzt oder
//! korrigiert). Nur Text; leere Texte werden nicht gemeldet.

use harw_protocol::items::{ContentPart, TurnItem};

use crate::session::AgentSession;

fn text_of(parts: &[ContentPart]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(text.as_str()),
            ContentPart::ImageUrl { .. } | ContentPart::Media { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Exact persisted item identity and content revision, not a second copy
/// of the user or assistant text. Only live in the original turn control.
#[derive(Clone)]
pub(crate) struct FeedbackAnchor {
    id: harw_types::ItemId,
    revision: harw_types::ContentDigest,
}

impl FeedbackAnchor {
    pub(crate) fn capture(item: &TurnItem) -> Option<Self> {
        if !matches!(item, TurnItem::UserMessage(_) | TurnItem::AssistantMessage(_)) {
            return None;
        }
        let bytes = serde_json::to_vec(item).ok()?;
        Some(Self { id: item.id().clone(), revision: harw_types::ContentDigest::of(&bytes) })
    }

    fn matches(&self, item: &TurnItem) -> bool {
        &self.id == item.id() && serde_json::to_vec(item).ok()
            .is_some_and(|bytes| harw_types::ContentDigest::of(&bytes) == self.revision)
    }
}

/// A compacted, missing, ambiguous or changed item cannot be recovered by
/// searching backward into another turn.
fn item_text(items: &[TurnItem], anchor: Option<&FeedbackAnchor>, user: bool) -> Option<String> {
    let anchor = anchor?;
    let mut hits = items.iter().filter(|item| item.id() == &anchor.id);
    let item = hits.next()?;
    if hits.next().is_some() || !anchor.matches(item) { return None; }
    let text = match item {
        TurnItem::UserMessage(message) if user => text_of(&message.content),
        TurnItem::AssistantMessage(message) if !user => text_of(&message.content),
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

pub(crate) fn notify_turn_texts(
    session: &AgentSession, user: Option<&FeedbackAnchor>,
    assistant: Option<&FeedbackAnchor>,
) {
    let Some(observer) = session.tool_outcome_observer() else { return };
    let items = session.history().items();
    if let Some(text) = item_text(items, user, true) {
        observer.on_user_message(session.id(), &text);
    }
    if let Some(text) = item_text(items, assistant, false) {
        observer.on_assistant_message(session.id(), &text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::items::{AssistantMessageItem, UserMessageItem};
    use harw_types::ItemId;

    fn user(text: &str) -> TurnItem {
        TurnItem::UserMessage(UserMessageItem {
            files: Vec::new(),
            file_context: String::new(),
            id: ItemId::new(),
            content: vec![ContentPart::Text {
                text: text.to_owned(),
            }],
        })
    }

    fn assistant(text: &str) -> TurnItem {
        TurnItem::AssistantMessage(AssistantMessageItem {
            id: ItemId::new(),
            content: vec![ContentPart::Text {
                text: text.to_owned(),
            }],
            phase: None,
        })
    }

    #[test]
    fn only_explicit_current_item_ids_and_revisions_are_observed() {
        let items = [user("first"), assistant("old answer"), user("second"), assistant("new answer")];
        let u = FeedbackAnchor::capture(&items[2]);
        let a = FeedbackAnchor::capture(&items[3]);
        assert_eq!(item_text(&items, u.as_ref(), true).as_deref(), Some("second"));
        assert_eq!(item_text(&items, a.as_ref(), false).as_deref(), Some("new answer"));
        assert_eq!(item_text(&items, None, true), None);
        assert_eq!(item_text(&items, None, false), None);
        assert_eq!(item_text(&items, u.as_ref(), false), None);
        let missing = FeedbackAnchor::capture(&user("missing"));
        assert_eq!(item_text(&items, missing.as_ref(), true), None);
        let duplicate = [items[2].clone(), items[2].clone()];
        assert_eq!(item_text(&duplicate, u.as_ref(), true), None);
        let empty = user("  ");
        assert_eq!(item_text(std::slice::from_ref(&empty), FeedbackAnchor::capture(&empty).as_ref(), true), None);
        let mut changed = items[3].clone();
        if let TurnItem::AssistantMessage(message) = &mut changed {
            message.content.push(ContentPart::Text { text: "different".into() });
        }
        assert_eq!(item_text(&[changed], a.as_ref(), false), None);
    }
}
