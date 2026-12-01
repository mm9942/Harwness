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

pub const CLIENT_ONION_SERVICE: &str = "harw-session";
pub const ONION_SERVICE_HEADER: &str = "x-harw-onion-service";
pub const ONION_LOCATOR_GENERATION_HEADER: &str = "x-harw-locator-generation";
pub const ONION_PUBLICATION_GENERATION_HEADER: &str = "x-harw-publication-generation";

pub const CLIENT_FILES_PATH: &str = "/harw/files/v1";
pub const CLIENT_DOD_PATH: &str = "/harw/dod/v1";
pub const CLIENT_FILES_SUBPROTOCOL: &str = "harw.files.v1";
pub const CLIENT_DOD_SUBPROTOCOL: &str = "harw.dod.v1";

impl ClientChannel {
    /// Existing session-wire framing on newly isolated, versioned channels.
    #[must_use]
    pub const fn session_wire_route(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Session => Some((
                crate::session_wire::SESSION_WS_PATH,
                crate::session_wire::SESSION_WS_SUBPROTOCOL,
            )),
            Self::Files => Some((CLIENT_FILES_PATH, CLIENT_FILES_SUBPROTOCOL)),
            Self::Dod => Some((CLIENT_DOD_PATH, CLIENT_DOD_SUBPROTOCOL)),
            _ => None,
        }
    }

    #[must_use]
    pub fn session_method_allowed(self, method: &str) -> bool {
        use crate::methods::*;
        match self {
            // Legacy session wire retains its existing domain-policy gates.
            Self::Session => true,
            Self::Files => matches!(
                method,
                METHOD_SESSION_HELLO | METHOD_CLOUD_FILES | METHOD_CLOUD_FILE_CHUNK
            ),
            Self::Dod => matches!(
                method,
                METHOD_SESSION_HELLO | METHOD_DOD_SNAPSHOT | METHOD_DOD_ASK_ANSWER
            ),
            _ => false,
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::methods::*;

    #[test]
    fn files_and_dod_cannot_cross_channels_or_own_session_actions() {
        for (channel, permitted) in [
            (ClientChannel::Files, METHOD_CLOUD_FILES),
            (ClientChannel::Dod, METHOD_DOD_SNAPSHOT),
        ] {
            assert!(channel.session_method_allowed(METHOD_SESSION_HELLO));
            assert!(channel.session_method_allowed(permitted));
            assert!(!channel.session_method_allowed(METHOD_SESSION_CREATE));
            assert!(!channel.session_method_allowed(METHOD_TURN_SUBMIT));
            assert!(!channel.session_method_allowed(METHOD_TOOL_CALL));
            assert!(!channel.session_method_allowed(METHOD_APPROVAL_RESP));
        }
        assert!(!ClientChannel::Files.session_method_allowed(METHOD_DOD_ASK_ANSWER));
        assert!(!ClientChannel::Dod.session_method_allowed(METHOD_CLOUD_FILE_CHUNK));
        assert!(ClientChannel::Terminal.session_wire_route().is_none());
        assert!(
            ClientChannel::OperatorCommand
                .session_wire_route()
                .is_none()
        );
    }
}
