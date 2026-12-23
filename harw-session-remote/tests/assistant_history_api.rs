//! Check the original page API from outside the crate, including exhaustive patterns.
#![cfg(feature = "onion-files")]

use harw_session_remote::{AssistantConversationPage, AssistantHistoryPage};

#[test]
fn legacy_assistant_pages_support_literals_and_exhaustive_patterns() {
    let page = AssistantConversationPage {
        history: AssistantHistoryPage {
            messages: Vec::new(),
            next: None,
        },
        can_submit: false,
    };
    let AssistantConversationPage {
        history: AssistantHistoryPage { messages, next },
        can_submit,
    } = page;
    assert!(messages.is_empty());
    assert!(next.is_none());
    assert!(!can_submit);
}
