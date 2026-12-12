//! Authenticated Client Onion publication identifiers.

pub const CLIENT_ONION_SERVICE: &str = "harw-session";
pub const ONION_SERVICE_HEADER: &str = "x-harw-onion-service";
pub const ONION_LOCATOR_GENERATION_HEADER: &str = "x-harw-locator-generation";
pub const ONION_PUBLICATION_GENERATION_HEADER: &str = "x-harw-publication-generation";
pub const CLIENT_FILES_PATH: &str = "/harw/files/v1";
pub const CLIENT_FILES_SUBPROTOCOL: &str = "harw.files.v1";
pub const CLIENT_DOD_PATH: &str = "/harw/dod/v1";
pub const CLIENT_DOD_SUBPROTOCOL: &str = "harw.dod.v1";

/// A typed application channel selected before transport admission.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ChannelFamily {
    Client(ClientChannel),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ClientChannel {
    Session,
    Files,
    Dod,
    Terminal,
}

impl ClientChannel {
    /// Session-wire framing and handshake for this application channel.
    #[must_use]
    pub const fn session_wire_route(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Session => Some((
                crate::session_wire::SESSION_WS_PATH,
                crate::session_wire::SESSION_WS_SUBPROTOCOL,
            )),
            Self::Files => Some((CLIENT_FILES_PATH, CLIENT_FILES_SUBPROTOCOL)),
            Self::Dod => Some((CLIENT_DOD_PATH, CLIENT_DOD_SUBPROTOCOL)),
            Self::Terminal => None,
        }
    }

    #[must_use]
    pub fn session_method_allowed(self, method: &str) -> bool {
        match self {
            Self::Session => true,
            Self::Files => method == crate::methods::METHOD_SESSION_HELLO || is_files_method(method),
            Self::Dod => method == crate::methods::METHOD_SESSION_HELLO || is_dod_method(method),
            Self::Terminal => false,
        }
    }
}

/// The application methods exclusive to the dedicated managed Files channel.
#[must_use]
pub fn is_files_method(method: &str) -> bool {
    matches!(
        method,
        crate::methods::METHOD_CLOUD_FILES | crate::methods::METHOD_CLOUD_FILE_CHUNK
    )
}

/// The application methods exclusive to the dedicated managed DoD channel.
#[must_use]
pub fn is_dod_method(method: &str) -> bool {
    matches!(
        method,
        crate::methods::METHOD_DOD_SNAPSHOT
            | crate::methods::METHOD_DOD_ASK_ANSWER
            | crate::methods::METHOD_DOD_ASK_RECEIPT
    )
}

pub const INTERNAL_SEALED_CHILD_INFO_PATH: &str = "/harw/agent-internal/v1/child-info";
pub const INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE: &str = "application/vnd.harw.sealed-child-info";
pub const INTERNAL_CHILD_INFO_RECEIPT_PATH: &str = "/harw/agent-internal/v1/child-info/receipt";
pub const INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE: &str = "application/vnd.harw.child-info-receipt";
pub const INTERNAL_CHILD_INFO_BROKER_DEPOSIT: &str =
    "/harw/agent-internal/v1/child-info/broker/deposit";
pub const INTERNAL_CHILD_INFO_BROKER_FETCH: &str =
    "/harw/agent-internal/v1/child-info/broker/fetch";
pub const INTERNAL_CHILD_INFO_BROKER_SETTLE: &str =
    "/harw/agent-internal/v1/child-info/broker/settle";
pub const INTERNAL_CHILD_INFO_BROKER_RECEIPT: &str =
    "/harw/agent-internal/v1/child-info/broker/receipt";
pub const INTERNAL_CHILD_INFO_BROKER_CONTENT_TYPE: &str = "application/vnd.harw.child-info-broker";
pub const INTERNAL_CHILD_INFO_BROKER_PROOF_SOURCE_CONTENT_TYPE: &str =
    "application/vnd.harw.child-info-proof-source";
pub const INTERNAL_CHILD_INFO_BROKER_ROUTE_BYTES: usize = 32;
