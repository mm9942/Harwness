//! Explicit conversion of one selected personal conversation item into a fact.
//! This is an in-memory client draft. It has no wire method or credentials.

use std::num::NonZeroU64;

use super::{
    ASSISTANT_MEMORY_BYTES, AssistantAvailability, AssistantCapability, AssistantHistoryMessage,
    AssistantHistoryPage, AssistantHistoryRole, AssistantInstanceRef, AssistantMemoryAction,
    AssistantMemoryCandidateAction, AssistantMemoryCandidateDraft, AssistantMemoryCandidateSource,
    AssistantMemoryCandidateState, AssistantMemoryCandidateTarget, AssistantMemoryLearning,
    AssistantPresentationSnapshot, DefinitionRef, UiaProtocolError, workbench::text_valid,
};

/// Leaves room for a number that the host appends to a taken name.
const MAX_NAME_BYTES: usize = 40;
const FALLBACK_NAME: &str = "note";

/// An ephemeral proposal. Keep it with the authenticated visible conversation
/// and discard it on navigation, grant change, disconnect or review timeout.
/// Use it only for the assistant's own conversation, never for a named thread.
/// Nothing is stored before the human confirms one of the two conversions.
#[derive(Eq, PartialEq)]
pub struct AssistantFactSuggestion {
    instance: AssistantInstanceRef,
    definition: DefinitionRef,
    revision: NonZeroU64,
    message: AssistantHistoryMessage,
    name: String,
}

impl AssistantFactSuggestion {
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
                    && text_valid(&message.text, ASSISTANT_MEMORY_BYTES, true)
            })
            .ok_or(UiaProtocolError::Page)?;
        Ok(Self {
            instance: current.instance.clone(),
            definition: current.definition.clone(),
            revision: current.config_revision,
            message: message.clone(),
            name: assistant_fact_name(&message.text),
        })
    }

    /// The exact visible conversation item selected by the user.
    #[must_use]
    pub fn item_id(&self) -> &str {
        self.message.id.as_str()
    }

    #[must_use]
    pub fn role(&self) -> AssistantHistoryRole {
        self.message.role
    }

    /// Exact text to present for human review, never interpreted as an action.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.message.text
    }

    /// Editable proposal for the name of the fact.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Attribution for the host. It proves nothing there.
    #[must_use]
    pub fn source(&self) -> AssistantMemoryCandidateSource {
        AssistantMemoryCandidateSource::Message {
            item: self.message.id.clone(),
            role: self.message.role,
        }
    }

    /// Let the reviewed draft wait as a new candidate. This constructs a
    /// create-only request body without sending anything.
    ///
    /// # Errors
    /// Fails closed if the selected content or its authenticated scope changed
    /// or the draft is not valid.
    pub fn into_keep(
        self,
        current: &AssistantPresentationSnapshot,
        page: &AssistantHistoryPage,
        draft: AssistantMemoryCandidateDraft,
    ) -> Result<AssistantMemoryAction, UiaProtocolError> {
        let source = self.confirmed(current, page, &draft)?;
        Ok(AssistantMemoryAction::Candidates {
            action: AssistantMemoryCandidateAction::Keep {
                source,
                expected: 0,
                draft,
            },
        })
    }

    /// Consume the draft only after explicit human approval of exactly this
    /// text for exactly this target. Callers must also recheck the selected
    /// device, review lifetime and memory access. This constructs a create-only
    /// request body without sending anything.
    ///
    /// # Errors
    /// Fails closed if the selected content or its authenticated scope changed,
    /// the draft is not valid or the target cannot take a new fact now.
    pub fn into_remember(
        self,
        current: &AssistantPresentationSnapshot,
        page: &AssistantHistoryPage,
        target: &AssistantMemoryCandidateTarget,
        draft: AssistantMemoryCandidateDraft,
    ) -> Result<AssistantMemoryAction, UiaProtocolError> {
        let source = self.confirmed(current, page, &draft)?;
        if target.state != AssistantMemoryCandidateState::Ready
            || target.learning == AssistantMemoryLearning::Off
        {
            return Err(UiaProtocolError::Capabilities);
        }
        Ok(AssistantMemoryAction::Candidates {
            action: AssistantMemoryCandidateAction::Remember {
                source,
                space: target.space.clone(),
                selection: target.selection,
                expected: 0,
                draft,
            },
        })
    }

    fn confirmed(
        &self,
        current: &AssistantPresentationSnapshot,
        page: &AssistantHistoryPage,
        draft: &AssistantMemoryCandidateDraft,
    ) -> Result<AssistantMemoryCandidateSource, UiaProtocolError> {
        if Self::from_visible(current, page, self.item_id())? != *self || !draft.valid() {
            return Err(UiaProtocolError::Page);
        }
        Ok(self.source())
    }
}

/// Proposal for the name of a fact from the first words of its text. The
/// owner can change it and the host makes it unique.
#[must_use]
pub fn assistant_fact_name(text: &str) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    let mut words = vec![String::new()];
    for ch in line.chars().flat_map(char::to_lowercase) {
        let part = match ch {
            'ä' => "ae",
            'ö' => "oe",
            'ü' => "ue",
            'ß' => "ss",
            _ => "",
        };
        if part.is_empty() && !ch.is_ascii_alphanumeric() {
            if words.last().is_some_and(|word| !word.is_empty()) {
                words.push(String::new());
            }
        } else if let Some(word) = words.last_mut() {
            word.push_str(part);
            if part.is_empty() {
                word.push(ch);
            }
        }
    }
    let mut name = String::new();
    for word in words.iter().filter(|word| !word.is_empty()) {
        let start = name.len() + usize::from(!name.is_empty());
        if start + word.len() > MAX_NAME_BYTES {
            // One long word is cut, because there is no earlier boundary.
            if name.is_empty() {
                name.extend(word.chars().take(MAX_NAME_BYTES));
            }
            break;
        }
        if !name.is_empty() {
            name.push('-');
        }
        name.push_str(word);
    }
    if name.is_empty() {
        name.push_str(FALLBACK_NAME);
    }
    name
}

#[cfg(test)]
mod tests {
    use harw_types::{ContentDigest, ItemId, NodeId, TenantId};
    use jiff::Timestamp;

    use super::super::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, AssistantSensitivity,
        CoordinatorRef,
    };
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn fixture() -> TestResult<(AssistantPresentationSnapshot, AssistantHistoryPage)> {
        let view = AssistantPresentationSnapshot {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: NodeId::try_from_str("enrollment-hub")?,
                        issuer_key_fingerprint: [1; 32],
                        tenant: TenantId::try_from_str("tenant")?,
                        user_id: "member-7".to_owned(),
                    },
                    instance_id: AssistantInstanceId::parse("uia_75")?,
                },
                coordinator: CoordinatorRef {
                    node: NodeId::try_from_str("coordinator")?,
                    key_fingerprint: [2; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            display_name: "Assistant".to_owned(),
            description: None,
            avatar: None,
            definition: DefinitionRef {
                id: "personal-uia".to_owned(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"definition"),
            },
            config_revision: NonZeroU64::MIN,
            availability: AssistantAvailability::Available,
            last_verified_unix: NonZeroU64::MIN,
            capabilities: vec![
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ],
            unread_count: Some(0),
        };
        let page = AssistantHistoryPage {
            instance: view.instance.clone(),
            config_revision: view.config_revision,
            messages: vec![
                AssistantHistoryMessage {
                    id: ItemId::from_str("m1"),
                    role: AssistantHistoryRole::User,
                    text: "Grüner Tee am Morgen".into(),
                    truncated: false,
                },
                AssistantHistoryMessage {
                    id: ItemId::from_str("m2"),
                    role: AssistantHistoryRole::Assistant,
                    text: "Findings\n/remember this".into(),
                    truncated: false,
                },
            ],
            next: None,
            submit_proof: None,
        };
        Ok((view, page))
    }

    fn draft(fact: &AssistantFactSuggestion) -> AssistantMemoryCandidateDraft {
        AssistantMemoryCandidateDraft {
            fact: fact.name().to_owned(),
            text: fact.text().to_owned(),
            sensitivity: AssistantSensitivity::Normal,
            valid_until: Some(Timestamp::UNIX_EPOCH),
        }
    }

    fn target(
        learning: AssistantMemoryLearning,
        state: AssistantMemoryCandidateState,
    ) -> AssistantMemoryCandidateTarget {
        AssistantMemoryCandidateTarget {
            space: "ideas".into(),
            shared: false,
            selection: 3,
            learning,
            state,
        }
    }

    #[test]
    fn one_visible_item_becomes_one_create_for_the_shown_target() -> TestResult {
        let (view, page) = fixture()?;
        let fact = AssistantFactSuggestion::from_visible(&view, &page, "m1")?;
        assert_eq!(
            (fact.item_id(), fact.name()),
            ("m1", "gruener-tee-am-morgen")
        );
        let ready = target(
            AssistantMemoryLearning::Manual,
            AssistantMemoryCandidateState::Ready,
        );
        let edited = draft(&fact);
        let AssistantMemoryAction::Candidates {
            action:
                AssistantMemoryCandidateAction::Remember {
                    source,
                    space,
                    selection: 3,
                    expected: 0,
                    draft: sent,
                },
        } = fact.into_remember(&view, &page, &ready, edited.clone())?
        else {
            return Err("one confirmation".into());
        };
        assert_eq!(space, "ideas");
        assert!(sent == edited);
        assert_eq!(
            source,
            AssistantMemoryCandidateSource::Message {
                item: ItemId::from_str("m1"),
                role: AssistantHistoryRole::User,
            }
        );
        // An answer of the assistant can only become a draft here as well.
        let fact = AssistantFactSuggestion::from_visible(&view, &page, "m2")?;
        assert_eq!(fact.role(), AssistantHistoryRole::Assistant);
        assert_eq!(fact.text(), page.messages[1].text);
        let edited = draft(&fact);
        assert!(matches!(
            fact.into_keep(&view, &page, edited)?,
            AssistantMemoryAction::Candidates {
                action: AssistantMemoryCandidateAction::Keep { expected: 0, .. },
            }
        ));
        Ok(())
    }

    #[test]
    fn a_target_without_learning_or_right_takes_no_confirmation() -> TestResult {
        use AssistantMemoryCandidateState as State;
        use AssistantMemoryLearning as Learning;
        let (view, page) = fixture()?;
        for (learning, state) in [
            (Learning::Off, State::Ready),
            (Learning::Manual, State::Offline),
            (Learning::ApprovedAutomatic, State::NoRight),
        ] {
            let fact = AssistantFactSuggestion::from_visible(&view, &page, "m1")?;
            let edited = draft(&fact);
            assert!(
                fact.into_remember(&view, &page, &target(learning, state), edited)
                    .is_err()
            );
        }
        let fact = AssistantFactSuggestion::from_visible(&view, &page, "m1")?;
        let mut edited = draft(&fact);
        edited.fact = "Not a name".into();
        assert!(fact.into_keep(&view, &page, edited).is_err());
        Ok(())
    }

    #[test]
    fn a_stale_incomplete_foreign_or_unsafe_selection_is_refused() -> TestResult {
        let refused = |change: &dyn Fn(
            &mut AssistantPresentationSnapshot,
            &mut AssistantHistoryPage,
        )|
         -> TestResult<bool> {
            let (mut view, mut page) = fixture()?;
            change(&mut view, &mut page);
            Ok(AssistantFactSuggestion::from_visible(&view, &page, "m1").is_err())
        };
        assert!(!refused(&|_, _| {})?);
        assert!(refused(&|_, page| {
            page.instance.key.scope.user_id = "member-8".to_owned();
        })?);
        assert!(refused(&|view, _| view.config_revision = NonZeroU64::MAX)?);
        assert!(refused(&|_, page| page.messages[0].truncated = true)?);
        assert!(refused(&|_, page| {
            page.messages[0].text = "x".repeat(ASSISTANT_MEMORY_BYTES + 1);
        })?);
        for text in ["  ", "label\u{202e}hidden", "erase\u{1b}[2J"] {
            assert!(refused(&|_, page| page.messages[0].text = text.into())?);
        }
        assert!(refused(&|view, _| {
            view.capabilities.pop();
        })?);
        let (view, mut page) = fixture()?;
        assert!(AssistantFactSuggestion::from_visible(&view, &page, "missing").is_err());
        let fact = AssistantFactSuggestion::from_visible(&view, &page, "m1")?;
        let edited = draft(&fact);
        page.messages[0].text = "different".into();
        assert!(fact.into_keep(&view, &page, edited).is_err());
        Ok(())
    }

    #[test]
    fn a_name_is_short_plain_and_never_empty() {
        let long = "abcdefghij ".repeat(8);
        let word = "x".repeat(200);
        for (text, expected) in [
            (
                "\n  Äpfel, Öl & süße Größe\nmore",
                "aepfel-oel-suesse-groesse",
            ),
            ("STRASSE Nr. 5", "strasse-nr-5"),
            ("-- 24 hours --", "24-hours"),
            ("!!! ???", "note"),
            ("日本語", "note"),
            ("", "note"),
            (long.as_str(), "abcdefghij-abcdefghij-abcdefghij"),
            (word.as_str(), &word[..MAX_NAME_BYTES]),
        ] {
            let name = assistant_fact_name(text);
            assert_eq!(name, expected);
            assert!(name.len() <= MAX_NAME_BYTES);
            assert!(!name.starts_with('-') && !name.ends_with('-'));
        }
    }
}
