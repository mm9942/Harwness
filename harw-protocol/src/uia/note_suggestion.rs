//! Explicit conversion of one selected personal conversation item.
//! This is an in-memory client draft. It has no wire method or credentials.

use std::num::NonZeroU64;

use super::{
    ASSISTANT_NOTE_BYTES, AssistantAvailability, AssistantCapability, AssistantHistoryMessage,
    AssistantHistoryPage, AssistantInstanceRef, AssistantPresentationSnapshot,
    AssistantWorkbenchAction, DefinitionRef, UiaProtocolError, workbench::text_valid,
};

/// An ephemeral proposal. Keep it with the authenticated visible conversation
/// and discard it on navigation, grant change, disconnect or review timeout.
/// The author is always the human who confirms the existing notebook save.
#[derive(Eq, PartialEq)]
pub struct AssistantNoteSuggestion {
    id: String,
    instance: AssistantInstanceRef,
    definition: DefinitionRef,
    revision: NonZeroU64,
    message: AssistantHistoryMessage,
}

impl AssistantNoteSuggestion {
    /// Select exactly one complete, visible user or assistant message. Never
    /// search other pages, extract directives or include invisible metadata.
    /// No freshness or write authorization is inferred from this selection.
    ///
    /// # Errors
    /// Fails if the selection is stale, incomplete or unsafe to render verbatim.
    pub fn from_visible(
        current: &AssistantPresentationSnapshot,
        page: &AssistantHistoryPage,
        item_id: &str,
    ) -> Result<Self, UiaProtocolError> {
        current.validate()?;
        page.validate()?;
        if page.instance != current.instance
            || page.config_revision != current.config_revision
            || current.availability != AssistantAvailability::Available
            || ![
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ]
            .iter()
            .all(|cap| current.capabilities.contains(cap))
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let message = page
            .messages
            .iter()
            .find(|message| message.id.as_str() == item_id)
            .filter(|message| {
                !message.truncated
                    && !message.text.trim().is_empty()
                    && text_valid(&message.text, ASSISTANT_NOTE_BYTES, true)
            })
            .ok_or(UiaProtocolError::Page)?;
        // A missing response, reconnect or migration must not turn a repeated
        // selection of the same stable item into another create with a new ID.
        // Leave the text out of the identifier to avoid a content oracle.
        let key = serde_json::to_vec(&(
            "harw.uia.note-from-item.v1",
            &page.instance.key,
            &message.id,
        ))
        .map_err(|_| UiaProtocolError::Page)?;
        Ok(Self {
            id: format!("turn-{}", blake3::hash(&key).to_hex()),
            instance: current.instance.clone(),
            definition: current.definition.clone(),
            revision: current.config_revision,
            message: message.clone(),
        })
    }

    /// The exact visible conversation item selected by the user.
    #[must_use]
    pub fn item_id(&self) -> &str {
        self.message.id.as_str()
    }

    /// Stable target for the normal notebook lookup before human review.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Exact text to present for human review, never interpreted as an action.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.message.text
    }

    /// Consume the draft only after explicit human approval. Callers must also
    /// recheck the selected device, review lifetime and notebook permissions.
    /// This constructs a create-only request body without sending anything.
    ///
    /// # Errors
    /// Fails closed if the selected content or its authenticated scope changed.
    pub fn into_save(
        self,
        current: &AssistantPresentationSnapshot,
        page: &AssistantHistoryPage,
    ) -> Result<AssistantWorkbenchAction, UiaProtocolError> {
        if Self::from_visible(current, page, self.item_id())? != self {
            return Err(UiaProtocolError::Page);
        }
        Ok(AssistantWorkbenchAction::Save {
            id: self.id,
            expected: 0,
            text: self.message.text,
        })
    }
}
