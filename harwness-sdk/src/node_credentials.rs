use std::fmt;
use std::sync::Arc;

use harw_node_transport::{
    AuthHubNodeSigner, AuthHubSign, LocalNode, NodeIdentity, SignFuture, SignerError,
    node_key_fingerprint,
};
use harw_types::NodeId;

use crate::{BoxFuture, Result, SdkError};

/// An asynchronous custodian of an enrolled ML-DSA-65 node key.
///
/// The SDK calls this signer only for authenticated node handshakes. Each call
/// contains the canonical `NodeHandshake` signing transcript for the key at
/// `harw.node-identity/<key_id>`. The transcript wraps the full TLS-bound
/// transport transcript as its `transport` field. Sign the supplied bytes as
/// the complete ML-DSA-65 message, with an empty context, and return the raw
/// 3309-byte signature. The SDK checks it against the published public key.
///
/// The custodian retains the private key and can enforce its own signing
/// policy. One custodian can be called concurrently by multiple connections.
pub trait NodeSigner: Send + Sync + 'static {
    /// Signs an SDK-supplied node handshake message with the named key.
    fn sign<'a>(
        &'a self,
        key_id: &'a str,
        message: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>, SigningError>>;
}

/// The custodian could not sign the message with the requested key.
///
/// This error carries no key, transcript or internal custodian diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SigningError;

impl fmt::Display for SigningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("node handshake signature unavailable from its custodian")
    }
}

impl std::error::Error for SigningError {}

/// The public identity and signing callback of an enrolled local node.
#[derive(Clone)]
pub struct NodeCredentials(pub(crate) LocalNode);

impl NodeCredentials {
    /// Configures the enrolled node's ID, raw 1952-byte ML-DSA-65 public key
    /// and signing custodian.
    ///
    /// The ID must be 1–64 bytes of ASCII letters, digits, dot, underscore or
    /// hyphen, and must not start with a dot. The public key must be nonzero.
    ///
    /// # Errors
    /// [`SdkError::InvalidInput`] for an invalid node ID or public key.
    pub fn new(node_id: &str, public_key: Vec<u8>, signer: impl NodeSigner) -> Result<Self> {
        fn invalid_id() -> SdkError {
            SdkError::invalid(
                "node_id",
                "must be an ASCII node identity key ID of 1–64 bytes without a leading dot",
            )
        }
        fn invalid_key() -> SdkError {
            SdkError::invalid("public_key", "must be a nonzero raw ML-DSA-65 public key")
        }

        let node_id = NodeId::try_from_str(node_id).map_err(|_| invalid_id())?;
        let signer = AuthHubNodeSigner::new(Arc::new(SignerAdapter(signer)), &node_id)
            .map_err(|_| invalid_id())?;
        if node_key_fingerprint(&public_key).is_none() {
            return Err(invalid_key());
        }
        let identity = NodeIdentity {
            node_id,
            key_ref: signer.key().to_string(),
            public_key: public_key.clone(),
        };
        let signer = signer
            .with_self_check(public_key)
            .map_err(|_| invalid_key())?;
        Ok(Self(LocalNode::new(identity, Arc::new(signer))))
    }

    /// Requires at least this transport class for connections of this node.
    /// It can only raise the requirement.
    #[doc(hidden)]
    #[must_use]
    pub fn with_required_transport(
        self,
        required: Option<harw_node_transport::TransportClass>,
    ) -> Self {
        Self(self.0.with_required_transport(required))
    }

    /// The enrolled local node ID.
    #[must_use]
    pub fn node_id(&self) -> &str {
        self.0.node_id().as_str()
    }
}

impl fmt::Debug for NodeCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeCredentials")
            .field("node_id", &self.node_id())
            .finish_non_exhaustive()
    }
}

struct SignerAdapter<S>(S);

impl<S: NodeSigner> AuthHubSign for SignerAdapter<S> {
    fn sign_with_key<'a>(
        &'a self,
        _namespace: &'a str,
        key_id: &'a str,
        message: Vec<u8>,
    ) -> SignFuture<'a> {
        Box::pin(async move {
            self.0
                .sign(key_id, &message)
                .await
                .map_err(|_| SignerError::new("SDK node signer failed"))
        })
    }
}
