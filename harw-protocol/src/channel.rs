//! Closed transport channel families. Each application endpoint grants its
//! own operations after authenticated admission to the selected family.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ChannelFamily {
    Client(ClientChannel),
    Internal(InternalChannel),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ClientChannel {
    Control,
    Session,
    SessionQuery,
    Files,
    Attachments,
    Terminal,
    OperatorCommand,
    JobControl,
    JobEvents,
    Dod,
    DodAction,
    Assistant,
    Library,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum InternalChannel {
    PeerControl,
    AgentControl,
    AgentMessages,
    AgentEvents,
    AgentHandoff,
    RemoteTools,
    WorkControl,
    Artifacts,
    OwnerCoordination,
}

pub const INTERNAL_PROBE_PATH: &str = "/harw/agent-internal/v1/probe";
pub const INTERNAL_REMOTE_TOOLS_PATH: &str = "/harw/agent-internal/v1/tools";
pub const INTERNAL_REMOTE_TOOLS_SUBPROTOCOL: &str = "harw.agent-tools.v1";
pub const MAX_INTERNAL_PROBE_RESPONSE: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InternalProbeReply {
    pub service: String,
    pub locator_generation: u64,
    pub publication_generation: u64,
}
