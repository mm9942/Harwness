//! Memory profile of the hosted conversation. The app reads and pins it with
//! the owner reviews; this module only says whether there is something to ask.

use super::MobilePersonalUiaVisit;
#[cfg(feature = "onion")]
use harw_protocol::uia::AssistantCapability;

/// Only the right to read the conversation counts here. An older host is
/// noticed only on the first read.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        visit
            .verified_presentation
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}
