//! The tool inventory of the selected assistant. It describes tools and never
//! grants one: each call of a tool is still admitted on its own.

use super::reviews::review_call;

review_call!(
    /// Read one page of the tools of this assistant, and why a tool is not
    /// available. A row grants nothing. Later pages need the inventory digest of
    /// the first page. After `Changed`, start again at offset zero.
    read_only capabilities, capabilities_if_current, connect_assistant_capabilities,
    AssistantCapabilitiesRequest, AssistantCapabilitiesAction, AssistantCapabilitiesReply,
    []
);
