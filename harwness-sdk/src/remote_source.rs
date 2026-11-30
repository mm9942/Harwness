use std::sync::Arc;

use crate::SessionId;

/// The originating client scope of a remote session or observation.
///
/// Clones of one connected client share a scope. A separately connected client
/// has its own scope, even when it authenticates the same node and key. This
/// is an in-process scope, with no authenticated tenant or caller claim.
#[derive(Clone, Debug)]
pub struct RemoteSource(Arc<Option<AuthenticatedNode>>);

#[derive(Debug)]
struct AuthenticatedNode {
    id: String,
    key_fingerprint: [u8; 32],
}

impl RemoteSource {
    pub(crate) fn local() -> Self {
        Self(Arc::new(None))
    }

    pub(crate) fn authenticated(id: String, key_fingerprint: [u8; 32]) -> Self {
        Self(Arc::new(Some(AuthenticatedNode {
            id,
            key_fingerprint,
        })))
    }

    /// Whether this scope comes from a Unix-socket connection.
    #[must_use]
    pub fn is_local(&self) -> bool {
        self.0.is_none()
    }

    /// ID of the server node authenticated by the pinned handshake.
    ///
    /// Unix connections return `None`.
    #[must_use]
    pub fn node_id(&self) -> Option<&str> {
        self.0.as_ref().as_ref().map(|node| node.id.as_str())
    }

    /// Full 256-bit fingerprint of the exact key authenticated by the node
    /// handshake. Unix connections return `None`.
    #[must_use]
    pub fn key_fingerprint(&self) -> Option<&[u8; 32]> {
        self.0.as_ref().as_ref().map(|node| &node.key_fingerprint)
    }
}

impl PartialEq for RemoteSource {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RemoteSource {}

/// A session ID bound to its originating remote client scope.
///
/// Use this with [`crate::RemoteHarwness::attach_ref`] for checked attachment.
/// The handle can be cloned within the process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSessionRef {
    id: SessionId,
    source: RemoteSource,
}

impl RemoteSessionRef {
    pub(crate) fn new(id: SessionId, source: RemoteSource) -> Self {
        Self { id, source }
    }

    /// Host-local session ID.
    #[must_use]
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// Scope in which the session ID was observed.
    #[must_use]
    pub fn source(&self) -> &RemoteSource {
        &self.source
    }
}
