//! Seal and open the pinned single-recipient control profile.

use core::num::NonZeroU32;

use aws_lc_rs::signature::UnparsedPublicKey;
use crypt_guard::pq_hpke::{
    Aead, HpkeEnvelope, Kdf, Kem, RecipientKeyPair, RecipientPrivateKey, RecipientPublicKey, Suite,
    derive_recipient_key_pair,
};
use harw_protocol::e2ee::{
    MAX_SEALED_CONTROL_INNER_BYTES, SEALED_CONTROL_SIGNATURE_BYTES, SealedControlFrame,
    SealedControlHeader,
    context::{ControlFence, SealedControlContext},
    sealed_control_signature_transcript,
};
use harw_types::ContentDigest;
use zeroize::Zeroizing;

use super::{
    ChildInfoTranscriptReference, EndpointCredentialError, EndpointRole, EndpointUse, ML_DSA_65,
    SealedDeliveryLedger, VerifiedEndpointCredential,
};

pub(super) const CONTROL_SUITE: Suite =
    Suite::new(Kem::MlKem1024P384, Kdf::Shake256, Aead::ChaCha20Poly1305);
// The pinned CryptGuard CGH3 record has a 20-byte header. ML-KEM-1024/P-384
// enc is 1568 + 97 bytes; ChaCha20-Poly1305 adds a 16-byte tag.
const CGH3_HEADER_BYTES: usize = 20;
const CONTROL_ENCAPSULATION_BYTES: usize = 1665;
const CONTROL_TAG_BYTES: usize = 16;

/// Endpoint-owned material for one exact recipient key version.
pub struct SealedRecipientKey {
    version: NonZeroU32,
    key_pair: RecipientKeyPair,
    public_key_digest: ContentDigest,
}

impl SealedRecipientKey {
    /// Public KEM material for owner-issued endpoint credentials.
    #[must_use]
    pub fn public_key(&self) -> &[u8] {
        self.key_pair.public_key().as_bytes()
    }

    /// Restore the exact sealed-control key from its original private
    /// derivation input. Custody and zeroization of the input stay with
    /// the recipient.
    pub fn from_seed(
        version: NonZeroU32,
        seed: &[u8; 32],
    ) -> Result<Self, EndpointCredentialError> {
        let pair = derive_recipient_key_pair(CONTROL_SUITE.kem(), seed)
            .map_err(|_| EndpointCredentialError::Invalid)?;
        Self::from_key_pair(version, pair)
    }

    #[must_use]
    pub fn matches_credential(&self, credential: &VerifiedEndpointCredential<'_>) -> bool {
        credential.purpose == EndpointUse::SealedControl
            && credential.credential().recipient_version == u64::from(self.version.get())
            && ContentDigest::of(&credential.credential().recipient_public_key)
                == self.public_key_digest
    }

    /// The private key, only for an object credential of this exact version.
    pub(super) fn object_private_key(
        &self,
        credential: &VerifiedEndpointCredential<'_>,
    ) -> Option<&RecipientPrivateKey> {
        (credential.purpose == EndpointUse::SealedObject
            && credential.credential().recipient_version == u64::from(self.version.get())
            && ContentDigest::of(&credential.credential().recipient_public_key)
                == self.public_key_digest)
            .then(|| self.key_pair.private_key())
    }

    pub fn from_key_pair(
        version: NonZeroU32,
        key_pair: RecipientKeyPair,
    ) -> Result<Self, EndpointCredentialError> {
        if key_pair.public_key().kem() != CONTROL_SUITE.kem() {
            return Err(EndpointCredentialError::NotAdmitted);
        }
        let public_key_digest = ContentDigest::of(key_pair.public_key().as_bytes());
        Ok(Self {
            version,
            key_pair,
            public_key_digest,
        })
    }
}

/// Encrypted frame awaiting the endpoint's dedicated message signature.
pub struct PreparedSealedControl {
    header: SealedControlHeader,
    envelope: Vec<u8>,
}

impl PreparedSealedControl {
    pub fn signature_transcript(&self) -> Result<Vec<u8>, EndpointCredentialError> {
        sealed_control_signature_transcript(&self.header, &self.envelope)
            .map_err(|_| EndpointCredentialError::Invalid)
    }

    pub fn finish(
        self,
        signature: &[u8; SEALED_CONTROL_SIGNATURE_BYTES],
    ) -> Result<Vec<u8>, EndpointCredentialError> {
        SealedControlFrame::encode(&self.header, &self.envelope, signature)
            .map_err(|_| EndpointCredentialError::Invalid)
    }
}

/// Encrypt once with precomputed framing for the admitted recipient. The
/// caller signs the resulting transcript with its dedicated versioned key.
pub fn prepare_sealed_control(
    mut header: SealedControlHeader,
    sender: &VerifiedEndpointCredential<'_>,
    recipient: &VerifiedEndpointCredential<'_>,
    context: &SealedControlContext<'_>,
    now_ms: u64,
    plaintext: &[u8],
) -> Result<PreparedSealedControl, EndpointCredentialError> {
    use EndpointCredentialError::Invalid;
    let overhead = CGH3_HEADER_BYTES + CONTROL_ENCAPSULATION_BYTES + CONTROL_TAG_BYTES;
    header.envelope_len = plaintext
        .len()
        .checked_add(overhead)
        .and_then(|len| u32::try_from(len).ok())
        .filter(|&len| len <= MAX_SEALED_CONTROL_INNER_BYTES)
        .ok_or(Invalid)?;
    let aad = header.encode().map_err(|_| Invalid)?;
    check_context(&header, sender, recipient, context, now_ms)?;
    let recipient_key = RecipientPublicKey::from_bytes(
        CONTROL_SUITE.kem(),
        &recipient.credential().recipient_public_key,
    )
    .map_err(|_| Invalid)?;
    let envelope = HpkeEnvelope::seal(
        CONTROL_SUITE,
        &recipient_key,
        &header.hpke_info(),
        &aad,
        plaintext,
    )
    .map_err(|_| Invalid)?
    .try_to_bytes()
    .map_err(|_| Invalid)?;
    if u32::try_from(envelope.len()).ok() != Some(header.envelope_len) {
        return Err(Invalid);
    }
    Ok(PreparedSealedControl { header, envelope })
}

/// Signature-checked ciphertext tied to one admitted recipient key.
pub struct AuthenticatedSealedControl<'wire> {
    frame: SealedControlFrame<'wire>,
    wire: &'wire [u8],
    valid_until_ms: u64,
    recipient_version: NonZeroU32,
    recipient_key_digest: ContentDigest,
}

/// Non-cloneable plaintext, with memory wiped by CryptGuard's zeroizing owner.
pub struct SealedControlPlaintext(Zeroizing<Vec<u8>>);

/// Whether this opening attempt durably reserved the exact frame before it
/// stopped. An ambiguous journal write does not prove a reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealedControlOpenError {
    ReservationUnconfirmed(EndpointCredentialError),
    ReservationUnavailable(super::SealedDeliveryError),
    RejectedAfterReservation(EndpointCredentialError),
}

impl SealedControlOpenError {
    fn reason(self) -> EndpointCredentialError {
        match self {
            Self::ReservationUnconfirmed(reason) | Self::RejectedAfterReservation(reason) => reason,
            Self::ReservationUnavailable(_) => EndpointCredentialError::NotAdmitted,
        }
    }
}

impl SealedControlPlaintext {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl<'wire> AuthenticatedSealedControl<'wire> {
    #[must_use]
    pub fn frame(&self) -> &SealedControlFrame<'wire> {
        &self.frame
    }

    pub(super) fn wire(&self) -> &'wire [u8] {
        self.wire
    }

    /// Open with the provisioned exact key after the journal and its
    /// independent floor commit the reservation.
    pub fn open(
        self,
        key: &SealedRecipientKey,
        now_ms: u64,
        current_grant: impl Fn() -> bool,
        deliveries: &SealedDeliveryLedger,
    ) -> Result<SealedControlPlaintext, EndpointCredentialError> {
        self.open_with_reservation(key, now_ms, current_grant, deliveries)
            .map_err(SealedControlOpenError::reason)
    }

    /// Open with an explicit distinction between a definite pre-enqueue
    /// rejection and an attempt without a confirmed new reservation.
    pub fn open_with_reservation(
        self,
        key: &SealedRecipientKey,
        now_ms: u64,
        current_grant: impl Fn() -> bool,
        deliveries: &SealedDeliveryLedger,
    ) -> Result<SealedControlPlaintext, SealedControlOpenError> {
        let wire = self.wire;
        self.open_exact(key, now_ms, current_grant, |header| {
            deliveries.reserve(header, ContentDigest::of(wire), now_ms)
        })
    }

    /// Open child information with a crash-recoverable ciphertext slot.
    /// Recovery accepts only the current exact reservation and does not
    /// allocate a sequence. Both paths use the original authenticated frame.
    pub fn open_staged_child_info(
        self,
        key: &SealedRecipientKey,
        now_ms: u64,
        current_grant: impl Fn() -> bool,
        deliveries: &SealedDeliveryLedger,
        recover: bool,
    ) -> Result<SealedControlPlaintext, SealedControlOpenError> {
        let wire = self.wire;
        self.open_exact(key, now_ms, current_grant, |header| {
            if recover {
                deliveries.check_staged_child_info(header, wire, now_ms)
            } else {
                deliveries.reserve_child_info(header, wire, now_ms)
            }
        })
    }

    /// Reopen only an exact, correlated information frame from the local
    /// recovery queue. This does not allocate or advance a replay slot.
    pub fn open_for_child_info_recovery(
        self,
        key: &SealedRecipientKey,
        now_ms: u64,
        current_grant: impl Fn() -> bool,
        deliveries: &SealedDeliveryLedger,
        reference: &ChildInfoTranscriptReference,
    ) -> Result<SealedControlPlaintext, EndpointCredentialError> {
        let wire = self.wire;
        self.open_exact(key, now_ms, current_grant, |header| {
            deliveries.check_child_info_recovery(header, wire, reference, now_ms)
        })
        .map_err(SealedControlOpenError::reason)
    }

    pub(super) fn open_exact(
        self,
        key: &SealedRecipientKey,
        now_ms: u64,
        current_grant: impl Fn() -> bool,
        check_reservation: impl FnOnce(&SealedControlHeader) -> Result<(), super::SealedDeliveryError>,
    ) -> Result<SealedControlPlaintext, SealedControlOpenError> {
        use EndpointCredentialError::{Invalid, NotAdmitted};
        use SealedControlOpenError::{RejectedAfterReservation, ReservationUnconfirmed};
        let header = self.frame.header();
        if now_ms < header.issued_at_ms
            || now_ms >= self.valid_until_ms
            || key.version != self.recipient_version
            || key.public_key_digest != self.recipient_key_digest
        {
            return Err(ReservationUnconfirmed(NotAdmitted));
        }
        let envelope = HpkeEnvelope::from_bytes(self.frame.envelope())
            .map_err(|_| ReservationUnconfirmed(Invalid))?;
        if envelope.suite() != CONTROL_SUITE
            || envelope.encapsulation().len() != CONTROL_ENCAPSULATION_BYTES
            || envelope.ciphertext().len() < CONTROL_TAG_BYTES
        {
            return Err(ReservationUnconfirmed(Invalid));
        }
        if !current_grant() {
            return Err(ReservationUnconfirmed(NotAdmitted));
        }
        check_reservation(header).map_err(SealedControlOpenError::ReservationUnavailable)?;
        if !current_grant() {
            return Err(RejectedAfterReservation(NotAdmitted));
        }
        let plaintext = envelope
            .open_zeroizing(
                key.key_pair.private_key(),
                &header.hpke_info(),
                self.frame.header_bytes(),
            )
            .map_err(|_| RejectedAfterReservation(Invalid))?;
        if !current_grant() {
            return Err(RejectedAfterReservation(NotAdmitted));
        }
        Ok(SealedControlPlaintext(plaintext))
    }
}

/// Verify against independently resolved credentials and the admitted
/// operation context. The recipient record must be this destination's
/// provisioned credential for the intended operation.
pub fn authenticate_sealed_control<'wire>(
    bytes: &'wire [u8],
    sender: &VerifiedEndpointCredential<'_>,
    recipient: &VerifiedEndpointCredential<'_>,
    context: &SealedControlContext<'_>,
    now_ms: u64,
) -> Result<AuthenticatedSealedControl<'wire>, EndpointCredentialError> {
    let frame = SealedControlFrame::decode(bytes).map_err(|_| EndpointCredentialError::Invalid)?;
    authenticate_parsed_sealed_control(bytes, frame, sender, recipient, context, now_ms)
}

pub(super) fn authenticate_parsed_sealed_control<'wire>(
    bytes: &'wire [u8],
    frame: SealedControlFrame<'wire>,
    sender: &VerifiedEndpointCredential<'_>,
    recipient: &VerifiedEndpointCredential<'_>,
    context: &SealedControlContext<'_>,
    now_ms: u64,
) -> Result<AuthenticatedSealedControl<'wire>, EndpointCredentialError> {
    use EndpointCredentialError::Invalid;
    let header = frame.header();
    check_context(header, sender, recipient, context, now_ms)?;
    UnparsedPublicKey::new(&ML_DSA_65, &sender.credential().signing_public_key)
        .verify(&frame.signature_transcript(), frame.signature())
        .map_err(|_| Invalid)?;
    let valid_until_ms = header
        .expires_at_ms
        .min(sender.valid_until_ms)
        .min(recipient.valid_until_ms);
    Ok(AuthenticatedSealedControl {
        frame,
        wire: bytes,
        valid_until_ms,
        recipient_version: context.recipient_kem_version,
        recipient_key_digest: ContentDigest::of(&recipient.credential().recipient_public_key),
    })
}

fn check_context(
    header: &SealedControlHeader,
    sender: &VerifiedEndpointCredential<'_>,
    recipient: &VerifiedEndpointCredential<'_>,
    context: &SealedControlContext<'_>,
    now_ms: u64,
) -> Result<(), EndpointCredentialError> {
    use EndpointCredentialError::NotAdmitted;
    let context_digest = context.commitment().map_err(|_| NotAdmitted)?;
    if header.plane != context.plane
        || &header.sender_credential != context.sender_credential.as_bytes()
        || &header.recipient_credential != context.recipient_credential.as_bytes()
        || &header.context_commitment != context_digest.as_bytes()
        || !admits_pair(
            EndpointUse::SealedControl,
            sender,
            recipient,
            context,
            header.issued_at_ms,
            header.expires_at_ms,
            now_ms,
        )
    {
        return Err(NotAdmitted);
    }
    Ok(())
}

/// Every check of two credentials, their context and the time that does not
/// depend on a wire header. The caller compares the claimed selectors itself.
pub(super) fn admits_pair(
    purpose: EndpointUse,
    sender: &VerifiedEndpointCredential<'_>,
    recipient: &VerifiedEndpointCredential<'_>,
    context: &SealedControlContext<'_>,
    issued_at_ms: u64,
    expires_at_ms: u64,
    now_ms: u64,
) -> bool {
    let source = sender.credential();
    let target = recipient.credential();
    sender.purpose == purpose
        && recipient.purpose == purpose
        && source.plane == context.plane
        && target.plane == context.plane
        && source.deployment == context.deployment
        && target.deployment == context.deployment
        && source.tenant == context.tenant
        && target.tenant == context.tenant
        && sender.digest == context.sender_credential
        && recipient.digest == context.recipient_credential
        && source.signing_public_key != target.signing_public_key
        && source.recipient_public_key != target.recipient_public_key
        && source.signing_version == u64::from(context.sender_signing_version.get())
        && target.recipient_version == u64::from(context.recipient_kem_version.get())
        && matches_fence(context.fence, &source.role, &target.role)
        && issued_at_ms <= now_ms
        && issued_at_ms >= source.not_before_ms.max(target.not_before_ms)
        && now_ms < expires_at_ms
        && now_ms < sender.valid_until_ms.min(recipient.valid_until_ms)
        && expires_at_ms <= source.not_after_ms.min(target.not_after_ms)
}

pub(super) fn matches_fence(
    fence: ControlFence<'_>,
    source: &EndpointRole,
    target: &EndpointRole,
) -> bool {
    // Work operations target the recipient runtime when there is one.
    // For replies to an owner, the runtime's work and the owner's epoch
    // both bind the context.
    let work = match (source, target) {
        (_, role @ EndpointRole::Runtime { .. }) | (role @ EndpointRole::Runtime { .. }, _) => {
            Some(role)
        }
        _ => None,
    };
    if let Some(EndpointRole::Runtime {
        work_id,
        attempt,
        owner_epoch,
        ..
    }) = work
        && !matches!(fence, ControlFence::Work {
            work_id: expected, attempt: expected_attempt, owner_epoch: expected_epoch,
        } if expected == work_id.as_str() && expected_attempt.get() == *attempt && expected_epoch.get() == *owner_epoch)
    {
        return false;
    }
    let expected_epoch = match fence {
        ControlFence::Unfenced => None,
        ControlFence::Owner(epoch)
        | ControlFence::Work {
            owner_epoch: epoch, ..
        } => Some(epoch.get()),
    };
    [source, target].into_iter().all(|role| match role {
        EndpointRole::Owner { epoch } => Some(*epoch) == expected_epoch,
        _ => true,
    })
}
