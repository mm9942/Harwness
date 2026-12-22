//! Reply and progress of the running turn.

use std::path::Path;

use harwness_sdk::AssistantCapability as Capability;
use serde_json::Value;

use super::super::conversation;
use super::{BrowserAccess, Handled, Session, Slot};

/// Only the opening runs as a command. The page reads, stops and withdraws
/// through the door beside the session, so a running send cannot block it.
pub(super) const SLOT: Slot = Slot {
    available: |session| {
        session
            .permissions
            .as_ref()
            .is_some_and(|grant| grant.capabilities.contains(&Capability::ReadConversation))
    },
    run,
    ..Slot::HIDDEN
};

fn run<'a>(
    session: &'a mut Session,
    _: &'a Path,
    _: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(async move { conversation::open_live(session, operation) })
}
