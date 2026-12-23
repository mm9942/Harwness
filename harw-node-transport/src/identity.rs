//! Node identities, the signer seam and the pinned-key verifier.
//!
//! The long-term node key is an ML-DSA-65 key held by the Auth/Crypto Hub
//! (masterplan §13, §28). This crate never sees the private half: it asks a
//! [`NodeSigner`] to sign a handshake transcript and checks the peer's
//! signature with a [`NodeVerifier`]. The production adapter implements
//! [`NodeSigner`] on top of the AuthHub client; [`PinnedPeers`] is the
//! verifier over an explicit trust store of pinned public keys.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use aws_lc_rs::signature::{ML_DSA_65, UnparsedPublicKey};
use harw_types::{ContentDigest, NodeId};
use serde::{Deserialize, Serialize};

use crate::authhub_signer::wrap;
use crate::error::{PinError, SignerError, TransportError, VerifyError};
use crate::transport_class::{ObservedTransport, TransportClass};
use harw_dod_encrypt::SignPurpose;

/// Length of a raw (FIPS 204) ML-DSA-65 public key.
pub const ML_DSA_65_PUBLIC_KEY_LEN: usize = 1952;

/// Length of an ML-DSA-65 signature.
pub const ML_DSA_65_SIGNATURE_LEN: usize = 3309;

/// Canonical full fingerprint of an enrolled raw ML-DSA-65 public key.
/// Rejects malformed length and the all-zero placeholder. A digest of
/// supplied bytes is an expected comparison value, not channel evidence.
#[must_use]
pub fn node_key_fingerprint(public_key: &[u8]) -> Option<[u8; 32]> {
    (public_key.len() == ML_DSA_65_PUBLIC_KEY_LEN && public_key.iter().any(|&b| b != 0))
        .then(|| *ContentDigest::of(public_key).as_bytes())
}

/// The public identity of one node.
///
/// `public_key` is the raw FIPS 204 ML-DSA-65 public key (1952 bytes);
/// `key_ref` names the private key inside the AuthHub (never the key itself).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeIdentity {
    /// The node this key belongs to.
    pub node_id: NodeId,
    /// Raw ML-DSA-65 public key.
    pub public_key: Vec<u8>,
    /// AuthHub key reference of the private half.
    pub key_ref: String,
}

impl fmt::Debug for NodeIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeIdentity")
            .field("node_id", &self.node_id)
            .field("public_key_len", &self.public_key.len())
            .field("key_ref", &self.key_ref)
            .finish()
    }
}

/// Future returned by [`NodeSigner::sign`].
pub type SignFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, SignerError>> + Send + 'a>>;

/// Domain tag of the admin enrollment proof of possession (never a handshake
/// transcript: it differs from [`crate::TRANSCRIPT_DOMAIN`]).
pub const ENROLLMENT_PROOF_DOMAIN: &[u8] = b"harw-admin-enroll/v1\0";

/// The exact bytes a device signs with its ML-DSA-65 node key to prove
/// possession of the key it asks to enroll, bound to a server-issued `nonce`.
/// Every variable field is length-prefixed (u32 big endian), so no two
/// different field tuples share an encoding. Phone and admin service both
/// build the message with this one function.
#[must_use]
pub fn enrollment_proof_message(
    nonce: &[u8],
    node_id: &str,
    public_key: &[u8],
    label: &str,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        ENROLLMENT_PROOF_DOMAIN.len()
            + 16
            + nonce.len()
            + public_key.len()
            + node_id.len()
            + label.len(),
    );
    out.extend_from_slice(ENROLLMENT_PROOF_DOMAIN);
    for field in [nonce, node_id.as_bytes(), public_key, label.as_bytes()] {
        out.extend_from_slice(&(u32::try_from(field.len()).unwrap_or(u32::MAX)).to_be_bytes());
        out.extend_from_slice(field);
    }
    out
}

/// Signs node-transport handshake transcripts with the node's long-term key.
///
/// Every payload handed to [`NodeSigner::sign`] starts with
/// [`crate::TRANSCRIPT_DOMAIN`]. An AuthHub adapter should enforce that
/// prefix in its key-usage policy so the node-identity key can not be used
/// as a general signing oracle (masterplan §5).
pub trait NodeSigner: Send + Sync {
    /// Signs `transcript` and returns the ML-DSA-65 signature.
    fn sign<'a>(&'a self, transcript: &'a [u8]) -> SignFuture<'a>;
}

/// Verifies a peer's transcript signature against a trust store.
pub trait NodeVerifier: Send + Sync {
    /// Whether `node` has a pinned key at all. Used to refuse unknown
    /// clients before the server spends a signature on them.
    fn is_known(&self, node: &NodeId) -> bool;

    /// Verifies `signature` over `transcript` under the key pinned for `node`.
    fn verify(&self, node: &NodeId, transcript: &[u8], signature: &[u8])
    -> Result<(), VerifyError>;

    /// Supply the transport's sealed verifier rather than attesting to an
    /// external verification result. Custom verifiers normally leave this
    /// unsupported; they may still authenticate ordinary connections.
    /// Returning a sealed verifier selects its actual verification rules
    /// for the pinned handshake, not any custom `verify` implementation.
    #[doc(hidden)]
    fn sealed_peer_verifier(&self) -> Option<SealedPeerVerifier<'_>> {
        None
    }
}

/// A borrowed library verifier whose key selection and ML-DSA verification
/// are both performed inside this crate. There is no public constructor
/// that accepts a verdict or a fingerprint.
#[doc(hidden)]
pub struct SealedPeerVerifier<'a> {
    pins: SealedPins<'a>,
    purpose: Option<SignPurpose>,
}

#[derive(Clone, Copy)]
enum SealedPins<'a> {
    Fixed(&'a PinnedPeers),
    Live(&'a LivePinnedPeers),
}

impl SealedPeerVerifier<'_> {
    /// Checks that a descriptor's expected key agrees with the configured
    /// pin. This comparison conveys no live authentication or enrollment.
    #[must_use]
    pub fn matches_pin(&self, node: &NodeId, expected: &[u8]) -> bool {
        match self.pins {
            SealedPins::Fixed(pins) => pins.keys.get(node).is_some_and(|key| key == expected),
            SealedPins::Live(pins) => pins
                .pins
                .read()
                .is_ok_and(|pins| pins.keys.get(node).is_some_and(|key| key == expected)),
        }
    }

    pub(crate) fn with_transcript_wrapper(mut self, purpose: SignPurpose) -> Option<Self> {
        // A wrapper recognises the raw handshake domain. Do not collapse
        // arbitrarily nested wrappers to a different verification policy.
        if self.purpose.is_some() {
            return None;
        }
        self.purpose = Some(purpose);
        Some(self)
    }

    pub(crate) fn verify_and_fingerprint(
        &self,
        node: &NodeId,
        transcript: &[u8],
        signature: &[u8],
    ) -> Result<[u8; 32], VerifyError> {
        let wrapped;
        let input = if let Some(purpose) = self.purpose {
            wrapped = wrap(transcript, purpose)
                .map_err(|_| VerifyError::BadSignature(node.clone()))?
                .into_bytes();
            wrapped.as_slice()
        } else {
            transcript
        };
        let fingerprint = |pins: &PinnedPeers| {
            let verifying_key = pins.verify_key(node, input, signature)?;
            // Hold the same pin snapshot through verification and hashing.
            node_key_fingerprint(verifying_key)
                .ok_or_else(|| VerifyError::BadSignature(node.clone()))
        };
        match self.pins {
            SealedPins::Fixed(pins) => fingerprint(pins),
            SealedPins::Live(pins) => {
                let pins = pins
                    .pins
                    .read()
                    .map_err(|_| VerifyError::UnknownPeer(node.clone()))?;
                fingerprint(&pins)
            }
        }
    }
}

/// Verify once and, only on the sealed path, remember the exact verifying key.
pub(crate) fn verify_peer_signature(
    verifier: &dyn NodeVerifier,
    node: &NodeId,
    transcript: &[u8],
    signature: &[u8],
) -> Result<Option<[u8; 32]>, VerifyError> {
    if let Some(sealed) = verifier.sealed_peer_verifier() {
        // A refusal here is definitive; never try an alternate verifier.
        sealed
            .verify_and_fingerprint(node, transcript, signature)
            .map(Some)
    } else {
        // Preserve ordinary handshake use with a custom verifier, but such
        // a verification result cannot mint an owner-process witness.
        verifier.verify(node, transcript, signature)?;
        Ok(None)
    }
}

/// The local node: its public identity plus the signer for its private key.
#[derive(Clone)]
pub struct LocalNode {
    /// Public identity.
    pub identity: NodeIdentity,
    /// Signer for the private key named by `identity.key_ref`.
    pub signer: Arc<dyn NodeSigner>,
    /// Minimum class of every connection of this node, both directions.
    required_transport: Option<TransportClass>,
}

impl LocalNode {
    /// Bundles an identity with its signer. No transport class is required.
    #[must_use]
    pub fn new(identity: NodeIdentity, signer: Arc<dyn NodeSigner>) -> Self {
        Self {
            identity,
            signer,
            required_transport: None,
        }
    }

    /// Requires at least `required` for every connection this node dials or
    /// accepts. This only ever raises the requirement: a lower class or
    /// `None` (which sorts below every class) keeps the current one.
    #[must_use]
    pub fn with_required_transport(mut self, required: Option<TransportClass>) -> Self {
        self.required_transport = self.required_transport.max(required);
        self
    }

    /// The minimum class of this node's connections, if one is required.
    #[must_use]
    pub fn required_transport(&self) -> Option<TransportClass> {
        self.required_transport
    }

    /// Checks an authenticated connection against the requirement.
    pub(crate) fn admit_transport(
        &self,
        observed: ObservedTransport,
    ) -> Result<(), TransportError> {
        match self.required_transport {
            Some(required) if observed.class() < required => {
                Err(TransportError::InsufficientTransport {
                    required,
                    observed: observed.class(),
                })
            }
            _ => Ok(()),
        }
    }

    /// This node's id.
    #[must_use]
    pub fn node_id(&self) -> &NodeId {
        &self.identity.node_id
    }
}

impl fmt::Debug for LocalNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalNode")
            .field("identity", &self.identity)
            .field("required_transport", &self.required_transport)
            .finish_non_exhaustive()
    }
}

/// Trust store: node id → pinned ML-DSA-65 public key.
///
/// Identity comes only from this map. Neither the peer's IP address nor
/// the (ephemeral, unauthenticated) TLS key is ever used as identity
/// (masterplan §28, H11 exit criterion).
#[derive(Clone, Default)]
pub struct PinnedPeers {
    keys: HashMap<NodeId, Vec<u8>>,
}

impl PinnedPeers {
    /// An empty trust store: every peer is unknown.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pins `public_key` for `node`, replacing an earlier pin.
    ///
    /// # Errors
    /// [`PinError`] when the key is not an ML-DSA-65 public key by length.
    pub fn pin(&mut self, node: NodeId, public_key: Vec<u8>) -> Result<(), PinError> {
        if public_key.len() != ML_DSA_65_PUBLIC_KEY_LEN {
            return Err(PinError {
                node,
                expected: ML_DSA_65_PUBLIC_KEY_LEN,
                actual: public_key.len(),
            });
        }
        self.keys.insert(node, public_key);
        Ok(())
    }

    /// Pins the public key of `identity`.
    ///
    /// # Errors
    /// See [`Self::pin`].
    pub fn pin_identity(&mut self, identity: &NodeIdentity) -> Result<(), PinError> {
        self.pin(identity.node_id.clone(), identity.public_key.clone())
    }

    /// Removes the pin for `node` (revocation). Returns whether one existed.
    pub fn unpin(&mut self, node: &NodeId) -> bool {
        self.keys.remove(node).is_some()
    }

    /// Number of pinned nodes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether no node is pinned.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn verify_key(
        &self,
        node: &NodeId,
        transcript: &[u8],
        signature: &[u8],
    ) -> Result<&[u8], VerifyError> {
        let Some(key) = self.keys.get(node) else {
            return Err(VerifyError::UnknownPeer(node.clone()));
        };
        if signature.len() != ML_DSA_65_SIGNATURE_LEN {
            return Err(VerifyError::BadSignature(node.clone()));
        }
        UnparsedPublicKey::new(&ML_DSA_65, key.as_slice())
            .verify(transcript, signature)
            .map_err(|_| VerifyError::BadSignature(node.clone()))?;
        Ok(key.as_slice())
    }
}

impl fmt::Debug for PinnedPeers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut nodes: Vec<&str> = self.keys.keys().map(NodeId::as_str).collect();
        nodes.sort_unstable();
        f.debug_struct("PinnedPeers")
            .field("nodes", &nodes)
            .finish()
    }
}

impl NodeVerifier for PinnedPeers {
    fn is_known(&self, node: &NodeId) -> bool {
        self.keys.contains_key(node)
    }

    fn verify(
        &self,
        node: &NodeId,
        transcript: &[u8],
        signature: &[u8],
    ) -> Result<(), VerifyError> {
        self.verify_key(node, transcript, signature).map(|_| ())
    }

    fn sealed_peer_verifier(&self) -> Option<SealedPeerVerifier<'_>> {
        Some(SealedPeerVerifier {
            pins: SealedPins::Fixed(self),
            purpose: None,
        })
    }
}

/// Owner-updated pins with the same sealed verification as fixed pins.
/// A key cannot replace an admitted identity or alias another one.
#[derive(Clone)]
pub struct LivePinnedPeers {
    pins: Arc<RwLock<PinnedPeers>>,
}

impl LivePinnedPeers {
    #[must_use]
    pub fn new(pins: PinnedPeers) -> Self {
        Self {
            pins: Arc::new(RwLock::new(pins)),
        }
    }

    pub fn pin_new(&self, node: NodeId, key: Vec<u8>) -> bool {
        let Some(fingerprint) = node_key_fingerprint(&key) else {
            return false;
        };
        let Ok(mut pins) = self.pins.write() else {
            return false;
        };
        if pins.keys.contains_key(&node)
            || pins
                .keys
                .values()
                .any(|key| node_key_fingerprint(key) == Some(fingerprint))
        {
            return false;
        }
        pins.keys.insert(node, key);
        true
    }

    pub fn unpin_exact(&self, node: &NodeId, fingerprint: [u8; 32]) -> bool {
        let Ok(mut pins) = self.pins.write() else {
            return false;
        };
        if pins
            .keys
            .get(node)
            .and_then(|key| node_key_fingerprint(key))
            != Some(fingerprint)
        {
            return false;
        }
        pins.keys.remove(node).is_some()
    }
}

impl NodeVerifier for LivePinnedPeers {
    fn is_known(&self, node: &NodeId) -> bool {
        self.pins.read().is_ok_and(|pins| pins.is_known(node))
    }

    fn verify(
        &self,
        node: &NodeId,
        transcript: &[u8],
        signature: &[u8],
    ) -> Result<(), VerifyError> {
        let pins = self
            .pins
            .read()
            .map_err(|_| VerifyError::UnknownPeer(node.clone()))?;
        pins.verify(node, transcript, signature)
    }

    fn sealed_peer_verifier(&self) -> Option<SealedPeerVerifier<'_>> {
        Some(SealedPeerVerifier {
            pins: SealedPins::Live(self),
            purpose: None,
        })
    }
}

#[cfg(test)]
mod live_pin_tests {
    use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};

    use super::*;

    #[test]
    fn live_pin_produces_only_the_fingerprint_of_the_verified_key()
    -> Result<(), Box<dyn std::error::Error>> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[7; 32])?;
        let public = key.public_key().as_ref();
        let fingerprint = node_key_fingerprint(public).ok_or("key fingerprint unavailable")?;
        let pinned = LivePinnedPeers::new(PinnedPeers::new());
        let node = NodeId::try_from_str("live-peer")?;
        let alias = NodeId::try_from_str("alias")?;
        let message = b"sealed verifier proof";
        let mut signature = [0; ML_DSA_65_SIGNATURE_LEN];
        assert_eq!(key.sign(message, &mut signature)?, signature.len());
        assert!(pinned.pin_new(node.clone(), public.to_vec()));
        assert!(!pinned.pin_new(alias, public.to_vec()));
        assert_eq!(
            verify_peer_signature(&pinned, &node, message, &signature)?,
            Some(fingerprint)
        );
        assert!(!pinned.unpin_exact(&node, [9; 32]));
        assert!(pinned.unpin_exact(&node, fingerprint));
        assert!(verify_peer_signature(&pinned, &node, message, &signature).is_err());
        Ok(())
    }
}
