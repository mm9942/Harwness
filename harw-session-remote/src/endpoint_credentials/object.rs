//! Sealed custody of files that one agent forwards to others.
//!
//! The producer encrypts one immutable object version under a fresh one-object
//! HPKE key and wraps the seed of that key for each admitted recipient. Chunks
//! are consecutive messages of one HPKE context, so the library derives every
//! nonce. HPKE does not notice a missing end; the signed sizes and digests and
//! the final marker in the chunk AAD do.
//!
//! [`SealedObjectProtocol::reviewed`] is the only switch. It stays off until
//! the independent protocol review is recorded.

use aws_lc_rs::signature::UnparsedPublicKey;
use crypt_guard::pq_hpke::{
    Encapsulation, HpkeEnvelope, RecipientPublicKey, derive_recipient_key_pair,
    generate_recipient_seed, setup_base_receiver, setup_base_sender,
};
use harw_protocol::e2ee::{
    SealedControlPlane,
    context::{ControlFence, SealedControlContext},
    object::{
        MAX_SEALED_OBJECT_BYTES, MAX_SEALED_OBJECT_RECIPIENTS, SEALED_OBJECT_CHANNEL,
        SEALED_OBJECT_CHUNK_BYTES, SEALED_OBJECT_ENCAPSULATION_BYTES, SEALED_OBJECT_OPERATION,
        SEALED_OBJECT_PROTOCOL_REVIEW, SEALED_OBJECT_TAG_BYTES, SealedObjectHeader,
        SealedObjectManifest, SealedObjectMetadata, SealedObjectWrap, wrap_info,
    },
};
use harw_types::ContentDigest;
use zeroize::Zeroizing;

use super::{
    EndpointCredentialError, EndpointUse, ML_DSA_65, SealedDeliveryError, SealedMessageSigner,
    SealedRecipientKey, VerifiedEndpointCredential,
    sealed::{CONTROL_SUITE, admits_pair},
};

mod store;
pub use store::{PublishedObject, SealedObjectStore};

/// Proof that the object protocol passed its recorded independent review.
/// Nothing is sealed or authenticated without it.
pub struct SealedObjectProtocol(());

impl SealedObjectProtocol {
    /// Refused while [`SEALED_OBJECT_PROTOCOL_REVIEW`] names no review. No
    /// setting, environment variable or feature replaces that constant.
    pub fn reviewed() -> Result<Self, EndpointCredentialError> {
        SEALED_OBJECT_PROTOCOL_REVIEW
            .filter(|reference| !reference.trim().is_empty())
            .map(|_| Self(()))
            .ok_or(EndpointCredentialError::NotAdmitted)
    }
}

/// One recipient of an object, resolved from the current grant. The context
/// comes from local policy and never from the manifest.
pub struct SealedObjectAdmission<'a> {
    pub sender: &'a VerifiedEndpointCredential<'a>,
    pub recipient: &'a VerifiedEndpointCredential<'a>,
    pub context: &'a SealedControlContext<'a>,
}

impl SealedObjectAdmission<'_> {
    fn admits(&self, issued_at_ms: u64, expires_at_ms: u64, now_ms: u64) -> bool {
        self.context.plane == SealedControlPlane::AgentInternal
            && self.context.channel == SEALED_OBJECT_CHANNEL
            && self.context.operation == SEALED_OBJECT_OPERATION
            && matches!(self.context.fence, ControlFence::Work { .. })
            && admits_pair(
                EndpointUse::SealedObject,
                self.sender,
                self.recipient,
                self.context,
                issued_at_ms,
                expires_at_ms,
                now_ms,
            )
    }
}

/// Immutable identity and lifetime of one object version.
pub struct SealedObjectAllocation {
    pub object_id: [u8; 16],
    pub version: u64,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
}

/// Signed manifest and ciphertext chunks. It holds no key and no plaintext.
pub struct SealedObject {
    manifest: Vec<u8>,
    chunks: Vec<Vec<u8>>,
}

impl SealedObject {
    #[must_use]
    pub fn manifest(&self) -> &[u8] {
        &self.manifest
    }

    #[must_use]
    pub fn chunks(&self) -> &[Vec<u8>] {
        &self.chunks
    }
}

/// Seal one file once for one to four admitted recipients.
///
/// Every call makes a new object key. No function seals again under an earlier
/// key or adds a recipient to a finished object; a resend uses the retained
/// ciphertext of [`SealedObjectStore`].
#[allow(clippy::too_many_arguments)]
pub fn seal_object(
    _: &SealedObjectProtocol,
    admissions: &[SealedObjectAdmission<'_>],
    allocation: &SealedObjectAllocation,
    signer: &SealedMessageSigner,
    name: &str,
    plaintext: &[u8],
    now_ms: u64,
    current_grant: impl Fn() -> bool,
) -> Result<SealedObject, EndpointCredentialError> {
    use EndpointCredentialError::{Invalid, NotAdmitted};

    let sender = admissions.first().ok_or(NotAdmitted)?.sender;
    let (issued_at_ms, expires_at_ms) = (allocation.issued_at_ms, allocation.expires_at_ms);
    if admissions.len() > MAX_SEALED_OBJECT_RECIPIENTS
        || !admissions.iter().enumerate().all(|(index, admission)| {
            admission.admits(issued_at_ms, expires_at_ms, now_ms)
                && admission.sender.digest == sender.digest
                && admissions[..index]
                    .iter()
                    .all(|prior| prior.recipient.digest != admission.recipient.digest)
        })
        || !signer.matches_object(sender)
        || !current_grant()
    {
        return Err(NotAdmitted);
    }
    let total_bytes = u32::try_from(plaintext.len())
        .ok()
        .filter(|total| (1..=MAX_SEALED_OBJECT_BYTES).contains(total))
        .ok_or(Invalid)?;
    let metadata =
        SealedObjectMetadata::new(name, ContentDigest::of(plaintext)).map_err(|_| Invalid)?;
    let metadata = Zeroizing::new(metadata.encode().map_err(|_| Invalid)?);

    // The seed leaves this function only inside the wraps below.
    let seed = generate_recipient_seed().map_err(|_| Invalid)?;
    let pair =
        derive_recipient_key_pair(CONTROL_SUITE.kem(), seed.as_slice()).map_err(|_| Invalid)?;
    let header = SealedObjectHeader {
        plane: SealedControlPlane::AgentInternal,
        object_id: allocation.object_id,
        version: allocation.version,
        sender_credential: *sender.digest.as_bytes(),
        object_key: *ContentDigest::of(pair.public_key().as_bytes()).as_bytes(),
        issued_at_ms,
        expires_at_ms,
        total_bytes,
    };
    let info = header.hpke_info().map_err(|_| Invalid)?;
    let (encapsulation, mut messages) =
        setup_base_sender(CONTROL_SUITE, pair.public_key(), &info).map_err(|_| Invalid)?;
    let sealed_metadata = messages
        .seal(
            &header.metadata_aad().map_err(|_| Invalid)?,
            metadata.as_slice(),
        )
        .map_err(|_| Invalid)?;
    let chunk_bytes = usize::try_from(SEALED_OBJECT_CHUNK_BYTES).map_err(|_| Invalid)?;
    let mut chunks = Vec::with_capacity(plaintext.len().div_ceil(chunk_bytes));
    for (index, chunk) in (0..).zip(plaintext.chunks(chunk_bytes)) {
        if !current_grant() {
            return Err(NotAdmitted);
        }
        let aad = header.chunk_aad(index).ok_or(Invalid)?;
        chunks.push(messages.seal(&aad, chunk).map_err(|_| Invalid)?);
    }
    let digests: Vec<_> = chunks
        .iter()
        .map(|chunk| ContentDigest::of(chunk))
        .collect();

    let mut wrapped = admissions
        .iter()
        .map(|admission| wrap_seed(&header, admission, seed.as_slice()))
        .collect::<Result<Vec<_>, _>>()?;
    wrapped.sort_unstable_by_key(|wrap| wrap.recipient);
    let wraps = wrapped
        .iter()
        .map(|wrap| {
            Ok(SealedObjectWrap {
                recipient_credential: wrap.recipient,
                context_commitment: wrap.context,
                wrapped: wrap.bytes.as_slice().try_into().map_err(|_| Invalid)?,
            })
        })
        .collect::<Result<Vec<_>, EndpointCredentialError>>()?;
    let mut manifest = SealedObjectManifest::encode_body(
        &header,
        encapsulation.as_bytes().try_into().map_err(|_| Invalid)?,
        sealed_metadata.as_slice().try_into().map_err(|_| Invalid)?,
        &wraps,
        &digests,
    )
    .map_err(|_| Invalid)?;
    if !current_grant() {
        return Err(NotAdmitted);
    }
    let signature = signer.sign(&SealedObjectManifest::signature_transcript(&manifest))?;
    manifest.extend_from_slice(&signature);
    let finished = SealedObjectManifest::decode(&manifest).map_err(|_| Invalid)?;
    if finished.header() != &header {
        return Err(Invalid);
    }
    Ok(SealedObject { manifest, chunks })
}

struct WrappedSeed {
    recipient: [u8; 32],
    context: [u8; 32],
    bytes: Vec<u8>,
}

fn wrap_seed(
    header: &SealedObjectHeader,
    admission: &SealedObjectAdmission<'_>,
    seed: &[u8],
) -> Result<WrappedSeed, EndpointCredentialError> {
    use EndpointCredentialError::{Invalid, NotAdmitted};
    let recipient = *admission.recipient.digest.as_bytes();
    let context = *admission
        .context
        .commitment()
        .map_err(|_| NotAdmitted)?
        .as_bytes();
    let key = RecipientPublicKey::from_bytes(
        CONTROL_SUITE.kem(),
        &admission.recipient.credential().recipient_public_key,
    )
    .map_err(|_| Invalid)?;
    let bytes = HpkeEnvelope::seal(
        CONTROL_SUITE,
        &key,
        &wrap_info(&header.sender_credential, &recipient, &context),
        &header.wrap_aad().map_err(|_| Invalid)?,
        seed,
    )
    .map_err(|_| Invalid)?
    .try_to_bytes()
    .map_err(|_| Invalid)?;
    Ok(WrappedSeed {
        recipient,
        context,
        bytes,
    })
}

/// Signature-checked manifest, tied to one admitted recipient and its context.
pub struct AuthenticatedSealedObject<'a> {
    manifest: SealedObjectManifest<'a>,
    wire: &'a [u8],
    recipient: &'a VerifiedEndpointCredential<'a>,
    context: [u8; 32],
    valid_until_ms: u64,
}

/// Check a manifest against the independently resolved admission of this
/// recipient. No key is used before all of it holds.
pub fn authenticate_sealed_object<'a>(
    _: &SealedObjectProtocol,
    wire: &'a [u8],
    admission: &SealedObjectAdmission<'a>,
    now_ms: u64,
) -> Result<AuthenticatedSealedObject<'a>, EndpointCredentialError> {
    use EndpointCredentialError::{Invalid, NotAdmitted};
    let manifest = SealedObjectManifest::decode(wire).map_err(|_| Invalid)?;
    let header = manifest.header();
    let context = *admission
        .context
        .commitment()
        .map_err(|_| NotAdmitted)?
        .as_bytes();
    let wrap = manifest
        .wrap_for(admission.recipient.digest.as_bytes())
        .ok_or(NotAdmitted)?;
    if &header.sender_credential != admission.sender.digest.as_bytes()
        || wrap.context_commitment != context
        || !admission.admits(header.issued_at_ms, header.expires_at_ms, now_ms)
    {
        return Err(NotAdmitted);
    }
    UnparsedPublicKey::new(
        &ML_DSA_65,
        &admission.sender.credential().signing_public_key,
    )
    .verify(
        &SealedObjectManifest::signature_transcript(manifest.body()),
        manifest.signature(),
    )
    .map_err(|_| Invalid)?;
    let valid_until_ms = header
        .expires_at_ms
        .min(admission.sender.valid_until_ms)
        .min(admission.recipient.valid_until_ms);
    Ok(AuthenticatedSealedObject {
        manifest,
        wire,
        recipient: admission.recipient,
        context,
        valid_until_ms,
    })
}

impl AuthenticatedSealedObject<'_> {
    #[must_use]
    pub const fn header(&self) -> &SealedObjectHeader {
        self.manifest.header()
    }

    fn is_live(&self, now: &dyn Fn() -> Option<u64>, current: &dyn Fn() -> bool) -> bool {
        now().is_some_and(|now| {
            now >= self.header().issued_at_ms && now < self.valid_until_ms && current()
        })
    }

    /// Exact ciphertext size and digest of one chunk.
    fn matches_chunk(&self, index: u32, bytes: &[u8]) -> bool {
        matches_chunk(&self.manifest, index, bytes)
    }

    /// Decrypt the whole object in memory. The first failure ends the opening;
    /// a message of the context is never skipped or tried again.
    fn open(
        &self,
        key: &SealedRecipientKey,
        mut chunks: impl FnMut(u32) -> Result<Vec<u8>, SealedDeliveryError>,
        now: &dyn Fn() -> Option<u64>,
        current: &dyn Fn() -> bool,
    ) -> Result<(String, Zeroizing<Vec<u8>>), SealedDeliveryError> {
        use SealedDeliveryError::{Conflict, NotAdmitted};
        let header = self.header();
        let private_key = key.object_private_key(self.recipient).ok_or(NotAdmitted)?;
        let recipient = self.recipient.digest;
        let wrap = self
            .manifest
            .wrap_for(recipient.as_bytes())
            .ok_or(NotAdmitted)?;
        if !self.is_live(now, current) {
            return Err(NotAdmitted);
        }
        let envelope = HpkeEnvelope::from_bytes(wrap.wrapped).map_err(|_| Conflict)?;
        if envelope.suite() != CONTROL_SUITE
            || envelope.encapsulation().len() != SEALED_OBJECT_ENCAPSULATION_BYTES
        {
            return Err(Conflict);
        }
        let seed = envelope
            .open_zeroizing(
                private_key,
                &wrap_info(
                    &header.sender_credential,
                    recipient.as_bytes(),
                    &self.context,
                ),
                &header.wrap_aad().map_err(|_| Conflict)?,
            )
            .map_err(|_| Conflict)?;
        if seed.len() != 32 {
            return Err(Conflict);
        }
        let pair = derive_recipient_key_pair(CONTROL_SUITE.kem(), seed.as_slice())
            .map_err(|_| Conflict)?;
        // Every recipient must have received the key that sealed this content.
        if ContentDigest::of(pair.public_key().as_bytes()).as_bytes() != &header.object_key {
            return Err(Conflict);
        }
        let encapsulation =
            Encapsulation::from_bytes(CONTROL_SUITE.kem(), self.manifest.encapsulation())
                .map_err(|_| Conflict)?;
        let mut messages = setup_base_receiver(
            CONTROL_SUITE,
            pair.private_key(),
            &encapsulation,
            &header.hpke_info().map_err(|_| Conflict)?,
        )
        .map_err(|_| Conflict)?;
        let metadata = messages
            .open_zeroizing(
                &header.metadata_aad().map_err(|_| Conflict)?,
                self.manifest.metadata(),
            )
            .map_err(|_| Conflict)?;
        let metadata = SealedObjectMetadata::decode(&metadata).map_err(|_| Conflict)?;
        let total = usize::try_from(header.total_bytes).map_err(|_| Conflict)?;
        // Never grows, so no unwiped copy of the content is left behind.
        let mut plaintext = Zeroizing::new(Vec::with_capacity(total));
        for index in 0..header.chunk_count() {
            if !self.is_live(now, current) {
                return Err(NotAdmitted);
            }
            let sealed = chunks(index)?;
            if !self.matches_chunk(index, &sealed) {
                return Err(Conflict);
            }
            let aad = header.chunk_aad(index).ok_or(Conflict)?;
            let chunk = messages
                .open_zeroizing(&aad, &sealed)
                .map_err(|_| Conflict)?;
            if chunk.len() > total.saturating_sub(plaintext.len()) {
                return Err(Conflict);
            }
            plaintext.extend_from_slice(&chunk);
        }
        if plaintext.len() != total
            || ContentDigest::of(&plaintext).as_bytes() != metadata.plaintext()
        {
            return Err(Conflict);
        }
        if !self.is_live(now, current) {
            return Err(NotAdmitted);
        }
        Ok((metadata.name().to_owned(), plaintext))
    }
}

fn matches_chunk(manifest: &SealedObjectManifest<'_>, index: u32, bytes: &[u8]) -> bool {
    let len = manifest
        .header()
        .chunk_len(index)
        .and_then(|len| usize::try_from(len).ok())
        .and_then(|len| len.checked_add(SEALED_OBJECT_TAG_BYTES));
    len == Some(bytes.len())
        && manifest
            .chunk_digest(index)
            .is_some_and(|digest| digest == ContentDigest::of(bytes).as_bytes())
}

#[cfg(test)]
mod tests;
