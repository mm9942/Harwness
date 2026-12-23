//! Producer for the bounded, informational child-to-parent operation.

use core::num::NonZeroU32;
use std::sync::Arc;

use aws_lc_rs::signature::{KeyPair, ML_DSA_65, ML_DSA_65_SIGNING, ParsedPublicKey, PqdsaKeyPair};
use harw_protocol::e2ee::{
    SEALED_CONTROL_SIGNATURE_BYTES, SealedControlHeader, SealedControlPlane,
    child_info::{
        CHILD_INFO_MAX_LIFETIME_MS, SEALED_CHILD_INFO_CHANNEL, SEALED_CHILD_INFO_OPERATION,
        SealedChildInfo,
    },
    context::SealedControlContext,
    credential::MESSAGE_PUBLIC_KEY_BYTES,
};
use harw_types::{NodeId, SessionId};
use zeroize::Zeroizing;

use super::{
    AuthenticatedSealedControl, EndpointCredentialError, EndpointRole, EndpointUse,
    SealedMessageKey, VerifiedEndpointCredential, prepare_sealed_control,
    sealed::authenticate_parsed_sealed_control,
};

/// Endpoint-owned signing material for one credential key version.
pub struct SealedMessageSigner {
    version: NonZeroU32,
    key: SigningKey,
}

enum SigningKey {
    Local(PqdsaKeyPair),
    /// Held elsewhere. It signs only sealed messages and their receipts.
    Service {
        public_key: Box<[u8; MESSAGE_PUBLIC_KEY_BYTES]>,
        key: Arc<dyn SealedMessageKey>,
    },
}

impl SealedMessageSigner {
    /// Public verification material for owner-issued endpoint credentials.
    #[must_use]
    pub fn public_key(&self) -> &[u8] {
        match &self.key {
            SigningKey::Local(key) => key.public_key().as_ref(),
            SigningKey::Service { public_key, .. } => public_key.as_slice(),
        }
    }

    pub fn from_seed(
        version: NonZeroU32,
        seed: &[u8; 32],
    ) -> Result<Self, EndpointCredentialError> {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed)
            .map_err(|_| EndpointCredentialError::Invalid)?;
        Ok(Self {
            version,
            key: SigningKey::Local(key),
        })
    }

    /// Use one version-pinned key held elsewhere, on the sealed route only.
    pub fn from_service(
        version: NonZeroU32,
        public_key: [u8; MESSAGE_PUBLIC_KEY_BYTES],
        key: Arc<dyn SealedMessageKey>,
    ) -> Result<Self, EndpointCredentialError> {
        ParsedPublicKey::new(&ML_DSA_65, &public_key)
            .map_err(|_| EndpointCredentialError::Invalid)?;
        Ok(Self {
            version,
            key: SigningKey::Service {
                public_key: Box::new(public_key),
                key,
            },
        })
    }

    pub fn matches_credential(&self, sender: &VerifiedEndpointCredential<'_>) -> bool {
        sender.purpose == EndpointUse::SealedControl
            && sender.credential().signing_version == u64::from(self.version.get())
            && self.public_key() == sender.credential().signing_public_key.as_slice()
    }

    /// Direct proofs are outside the key service's allowlist.
    pub(super) fn matches_direct(&self, sender: &VerifiedEndpointCredential<'_>) -> bool {
        matches!(self.key, SigningKey::Local(_))
            && sender.purpose == EndpointUse::Direct
            && sender.credential().signing_version == u64::from(self.version.get())
            && self.public_key() == sender.credential().signing_public_key.as_slice()
    }

    /// Object manifests are outside the key service's allowlist too.
    pub(super) fn matches_object(&self, sender: &VerifiedEndpointCredential<'_>) -> bool {
        matches!(self.key, SigningKey::Local(_))
            && sender.purpose == EndpointUse::SealedObject
            && sender.credential().signing_version == u64::from(self.version.get())
            && self.public_key() == sender.credential().signing_public_key.as_slice()
    }

    pub(super) fn sign(
        &self,
        transcript: &[u8],
    ) -> Result<[u8; SEALED_CONTROL_SIGNATURE_BYTES], EndpointCredentialError> {
        use EndpointCredentialError::Invalid;
        match &self.key {
            SigningKey::Local(key) => {
                let mut signature = [0; SEALED_CONTROL_SIGNATURE_BYTES];
                if key.sign(transcript, &mut signature).map_err(|_| Invalid)? != signature.len() {
                    return Err(Invalid);
                }
                Ok(signature)
            }
            SigningKey::Service { public_key, key } => {
                let signature: [u8; SEALED_CONTROL_SIGNATURE_BYTES] = key
                    .sign(transcript)
                    .ok_or(Invalid)?
                    .try_into()
                    .map_err(|_| Invalid)?;
                ParsedPublicKey::new(&ML_DSA_65, public_key.as_slice())
                    .map_err(|_| Invalid)?
                    .verify_sig(transcript, &signature)
                    .map_err(|_| Invalid)?;
                Ok(signature)
            }
        }
    }
}

/// Exact child/parent and credentials resolved by the sender's current grant.
pub struct ChildInfoDestination<'a> {
    pub child: &'a SessionId,
    pub parent: &'a SessionId,
    pub sender: &'a VerifiedEndpointCredential<'a>,
    pub recipient: &'a VerifiedEndpointCredential<'a>,
    pub context: &'a SealedControlContext<'a>,
}

impl ChildInfoDestination<'_> {
    pub(super) fn admits(&self, issued_at_ms: u64, expires_at_ms: u64) -> bool {
        let source = self.sender.credential();
        let target = self.recipient.credential();
        self.child != self.parent
            && source.logical_id == self.child.as_str()
            && target.logical_id == self.parent.as_str()
            && matches!(&source.role, EndpointRole::Runtime { .. })
            && matches!(
                &target.role,
                EndpointRole::Owner { .. } | EndpointRole::Runtime { .. }
            )
            && self.context.plane == SealedControlPlane::AgentInternal
            && self.context.channel == SEALED_CHILD_INFO_CHANNEL
            && self.context.operation == SEALED_CHILD_INFO_OPERATION
            && expires_at_ms.saturating_sub(issued_at_ms) <= CHILD_INFO_MAX_LIFETIME_MS
            && expires_at_ms
                <= self
                    .sender
                    .valid_until_ms
                    .min(self.recipient.valid_until_ms)
    }
}

/// Immutable allocation supplied by the producer's delivery state.
pub struct ChildInfoAllocation {
    pub message_id: [u8; 16],
    pub sequence: u64,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
}

/// Ciphertext and the exact transport endpoints that may carry it.
pub struct SignedChildInfo {
    wire: bytes::Bytes,
    pub(crate) sender_node: NodeId,
    pub(crate) sender_transport_key: [u8; 32],
    pub(crate) recipient_node: NodeId,
    pub(crate) recipient_transport_key: [u8; 32],
    pub(crate) issued_at_ms: u64,
    pub(crate) expires_at_ms: u64,
}

impl SignedChildInfo {
    /// Only ciphertext can be persisted by an outbound delivery queue.
    #[must_use]
    pub fn ciphertext(&self) -> &bytes::Bytes {
        &self.wire
    }

    /// Recover the original immutable ciphertext after a process restart.
    /// Current enrollment and policy must authorize it again before use.
    pub fn from_admitted_ciphertext(
        wire: bytes::Bytes,
        destination: &ChildInfoDestination<'_>,
        now_ms: u64,
    ) -> Result<Self, EndpointCredentialError> {
        let authenticated = authenticate_child_info(&wire, destination, now_ms)?;
        let header = authenticated.frame().header();
        let (issued_at_ms, expires_at_ms) = (header.issued_at_ms, header.expires_at_ms);
        Self::with_endpoints(wire, destination, issued_at_ms, expires_at_ms)
    }

    fn with_endpoints(
        wire: bytes::Bytes,
        destination: &ChildInfoDestination<'_>,
        issued_at_ms: u64,
        expires_at_ms: u64,
    ) -> Result<Self, EndpointCredentialError> {
        use EndpointCredentialError::Invalid;
        let source = destination.sender.credential();
        let target = destination.recipient.credential();
        Ok(Self {
            wire,
            sender_node: NodeId::try_from(source.node_id.as_str()).map_err(|_| Invalid)?,
            sender_transport_key: source.transport_fingerprint,
            recipient_node: NodeId::try_from(target.node_id.as_str()).map_err(|_| Invalid)?,
            recipient_transport_key: target.transport_fingerprint,
            issued_at_ms,
            expires_at_ms,
        })
    }
}

/// Authenticate the sealed informational operation against the same grant
/// and lifetime constraints used by its producer.
pub fn authenticate_child_info<'wire>(
    wire: &'wire [u8],
    destination: &ChildInfoDestination<'_>,
    now_ms: u64,
) -> Result<AuthenticatedSealedControl<'wire>, EndpointCredentialError> {
    let frame = harw_protocol::e2ee::SealedControlFrame::decode(wire)
        .map_err(|_| EndpointCredentialError::Invalid)?;
    let header = frame.header();
    if !destination.admits(header.issued_at_ms, header.expires_at_ms) {
        return Err(EndpointCredentialError::NotAdmitted);
    }
    authenticate_parsed_sealed_control(
        wire,
        frame,
        destination.sender,
        destination.recipient,
        destination.context,
        now_ms,
    )
}

/// Build one signed, encrypted informational frame without issuing a request.
/// The delivery state supplies the sequence, message ID, and original domain
/// operation ID. It must keep the original frame for delayed submission.
pub fn seal_child_info(
    destination: &ChildInfoDestination<'_>,
    allocation: ChildInfoAllocation,
    signer: &SealedMessageSigner,
    info: &SealedChildInfo<'_>,
    now_ms: u64,
) -> Result<SignedChildInfo, EndpointCredentialError> {
    use EndpointCredentialError::NotAdmitted;

    let ChildInfoDestination {
        sender,
        recipient,
        context,
        ..
    } = destination;
    if !destination.admits(allocation.issued_at_ms, allocation.expires_at_ms)
        || !signer.matches_credential(sender)
    {
        return Err(NotAdmitted);
    }
    let header = SealedControlHeader {
        plane: context.plane,
        sender_credential: *context.sender_credential.as_bytes(),
        recipient_credential: *context.recipient_credential.as_bytes(),
        context_commitment: *context.commitment().map_err(|_| NotAdmitted)?.as_bytes(),
        message_id: allocation.message_id,
        issued_at_ms: allocation.issued_at_ms,
        expires_at_ms: allocation.expires_at_ms,
        sequence: allocation.sequence,
        envelope_len: 0,
    };
    let plaintext = Zeroizing::new(info.encode());
    let frame = prepare_sealed_control(header, sender, recipient, context, now_ms, &plaintext)?;
    let signature = signer.sign(&frame.signature_transcript()?)?;
    SignedChildInfo::with_endpoints(
        bytes::Bytes::from(frame.finish(&signature)?),
        destination,
        allocation.issued_at_ms,
        allocation.expires_at_ms,
    )
}
