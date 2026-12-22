//! Bounded manifest of one immutable file that is sealed for its recipients.
//!
//! These are wire shapes only. Encryption, signatures, admission and custody
//! belong to the endpoint implementation. A decoded manifest stays untrusted
//! until its sender signature and context are checked.

use core::fmt;

use harw_types::ContentDigest;

use super::{
    MAX_SEALED_CONTROL_LIFETIME_MS, SEALED_CONTROL_SIGNATURE_BYTES, SealedControlPlane, take,
};

/// Reference of the recorded independent protocol review. While it is `None`,
/// no endpoint seals or opens objects.
pub const SEALED_OBJECT_PROTOCOL_REVIEW: Option<&str> = None;

pub const SEALED_OBJECT_CHANNEL: &str = "agent-objects";
pub const SEALED_OBJECT_OPERATION: &str = "object.deliver";
/// Plaintext bytes of every chunk but the last one.
pub const SEALED_OBJECT_CHUNK_BYTES: u32 = 64 * 1024;
pub const MAX_SEALED_OBJECT_BYTES: u32 = 16 * 1024 * 1024;
pub const MAX_SEALED_OBJECT_RECIPIENTS: usize = 4;
/// Authentication tag of each encrypted part.
pub const SEALED_OBJECT_TAG_BYTES: usize = 16;
/// Encapsulation of the existing hybrid KEM: ML-KEM-1024 bytes, then SEC1.
pub const SEALED_OBJECT_ENCAPSULATION_BYTES: usize = 1665;
/// One single-message HPKE record that carries the 32-byte object seed.
pub const SEALED_OBJECT_WRAP_BYTES: usize =
    20 + SEALED_OBJECT_ENCAPSULATION_BYTES + 32 + SEALED_OBJECT_TAG_BYTES;
/// Fixed plaintext size of the metadata, so that a name length does not leak.
pub const SEALED_OBJECT_METADATA_BYTES: usize = 4 + 32 + 2 + MAX_NAME_BYTES;
/// Encrypted metadata as it is carried in the manifest.
pub const SEALED_OBJECT_METADATA_CIPHERTEXT_BYTES: usize =
    SEALED_OBJECT_METADATA_BYTES + SEALED_OBJECT_TAG_BYTES;
/// Exact canonical header length.
pub const SEALED_OBJECT_HEADER_BYTES: usize = 4 + 2 + 2 + 1 + 16 + 8 + 32 + 32 + 8 + 8 + 4 + 4 + 4;
/// The largest manifest, for all recipients and an object at the total cap.
pub const MAX_SEALED_OBJECT_MANIFEST_BYTES: usize = SEALED_OBJECT_HEADER_BYTES
    + SEALED_OBJECT_ENCAPSULATION_BYTES
    + SEALED_OBJECT_METADATA_CIPHERTEXT_BYTES
    + 1
    + MAX_SEALED_OBJECT_RECIPIENTS * WRAP_ENTRY_BYTES
    + MAX_CHUNKS * DIGEST_BYTES
    + SEALED_CONTROL_SIGNATURE_BYTES;

const MAGIC: [u8; 4] = *b"HWO1";
const VERSION: u16 = 1;
const PROFILE: u16 = 0x0301;
const METADATA_MAGIC: [u8; 4] = *b"HWOM";
const MAX_NAME_BYTES: usize = 255;
const DIGEST_BYTES: usize = 32;
const WRAP_ENTRY_BYTES: usize = 32 + 32 + SEALED_OBJECT_WRAP_BYTES;
const MAX_CHUNKS: usize = MAX_SEALED_OBJECT_BYTES.div_ceil(SEALED_OBJECT_CHUNK_BYTES) as usize;

const MANIFEST_DOMAIN: &[u8] = b"harw:sealed-object:manifest:blake3-256:v1\0";
const HPKE_INFO_DOMAIN: &[u8] = b"harw:sealed-object:hpke-info:v1\0";
const METADATA_AAD_DOMAIN: &[u8] = b"harw:sealed-object:metadata-aad:v1\0";
const CHUNK_AAD_DOMAIN: &[u8] = b"harw:sealed-object:chunk-aad:v1\0";
const WRAP_INFO_DOMAIN: &[u8] = b"harw:sealed-object:key-wrap:hpke-info:v1\0";
const WRAP_AAD_DOMAIN: &[u8] = b"harw:sealed-object:key-wrap-aad:v1\0";

/// Non-authoritative, redacted shape failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealedObjectShapeError {
    WrongLength,
    WrongMagic,
    UnsupportedVersion,
    UnsupportedProfile,
    WrongPlane,
    ZeroSelector,
    InvalidLifetime,
    InvalidSize,
    InvalidRecipients,
    InvalidMetadata,
}

use SealedObjectShapeError as Error;

/// Claimed public metadata of one immutable object version.
///
/// `object_key` is the digest of the public key made for this object alone. It
/// binds every recipient to the same content. The file name and the plaintext
/// digest are only in the encrypted metadata.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedObjectHeader {
    pub plane: SealedControlPlane,
    pub object_id: [u8; 16],
    pub version: u64,
    pub sender_credential: [u8; 32],
    pub object_key: [u8; 32],
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    pub total_bytes: u32,
}

impl fmt::Debug for SealedObjectHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedObjectHeader")
            .field("plane", &self.plane)
            .field("total_bytes", &self.total_bytes)
            .finish_non_exhaustive()
    }
}

impl SealedObjectHeader {
    /// Structural checks only. The endpoint separately checks the signature,
    /// credentials, current grant and its trusted clock.
    pub fn validate_shape(&self) -> Result<(), Error> {
        if self.plane != SealedControlPlane::AgentInternal {
            return Err(Error::WrongPlane);
        }
        if self.object_id == [0; 16]
            || self.version == 0
            || self.sender_credential == [0; 32]
            || self.object_key == [0; 32]
        {
            return Err(Error::ZeroSelector);
        }
        let lifetime = self
            .expires_at_ms
            .checked_sub(self.issued_at_ms)
            .ok_or(Error::InvalidLifetime)?;
        if self.issued_at_ms == 0 || lifetime == 0 || lifetime > MAX_SEALED_CONTROL_LIFETIME_MS {
            return Err(Error::InvalidLifetime);
        }
        if self.total_bytes == 0 || self.total_bytes > MAX_SEALED_OBJECT_BYTES {
            return Err(Error::InvalidSize);
        }
        Ok(())
    }

    /// Canonical encoding, big-endian integers and fixed-width fields.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate_shape()?;
        let mut bytes = Vec::with_capacity(SEALED_OBJECT_HEADER_BYTES);
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&VERSION.to_be_bytes());
        bytes.extend_from_slice(&PROFILE.to_be_bytes());
        bytes.push(self.plane.code());
        bytes.extend_from_slice(&self.object_id);
        bytes.extend_from_slice(&self.version.to_be_bytes());
        bytes.extend_from_slice(&self.sender_credential);
        bytes.extend_from_slice(&self.object_key);
        bytes.extend_from_slice(&self.issued_at_ms.to_be_bytes());
        bytes.extend_from_slice(&self.expires_at_ms.to_be_bytes());
        bytes.extend_from_slice(&self.total_bytes.to_be_bytes());
        bytes.extend_from_slice(&SEALED_OBJECT_CHUNK_BYTES.to_be_bytes());
        bytes.extend_from_slice(&self.chunk_count().to_be_bytes());
        Ok(bytes)
    }

    /// Decode exactly one header. The chunk size and count are fixed by the
    /// total size and never select an allocation.
    pub fn decode(mut bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() != SEALED_OBJECT_HEADER_BYTES {
            return Err(Error::WrongLength);
        }
        if field::<4>(&mut bytes)? != MAGIC {
            return Err(Error::WrongMagic);
        }
        if u16::from_be_bytes(field(&mut bytes)?) != VERSION {
            return Err(Error::UnsupportedVersion);
        }
        if u16::from_be_bytes(field(&mut bytes)?) != PROFILE {
            return Err(Error::UnsupportedProfile);
        }
        let [plane] = field::<1>(&mut bytes)?;
        let header = Self {
            plane: SealedControlPlane::from_code(plane).map_err(|_| Error::WrongPlane)?,
            object_id: field(&mut bytes)?,
            version: u64::from_be_bytes(field(&mut bytes)?),
            sender_credential: field(&mut bytes)?,
            object_key: field(&mut bytes)?,
            issued_at_ms: u64::from_be_bytes(field(&mut bytes)?),
            expires_at_ms: u64::from_be_bytes(field(&mut bytes)?),
            total_bytes: u32::from_be_bytes(field(&mut bytes)?),
        };
        let chunk_bytes = u32::from_be_bytes(field(&mut bytes)?);
        let chunk_count = u32::from_be_bytes(field(&mut bytes)?);
        if !bytes.is_empty() {
            return Err(Error::WrongLength);
        }
        header.validate_shape()?;
        if chunk_bytes != SEALED_OBJECT_CHUNK_BYTES || chunk_count != header.chunk_count() {
            return Err(Error::InvalidSize);
        }
        Ok(header)
    }

    #[must_use]
    pub const fn chunk_count(&self) -> u32 {
        self.total_bytes.div_ceil(SEALED_OBJECT_CHUNK_BYTES)
    }

    /// Exact plaintext length of one chunk, `None` past the last one.
    #[must_use]
    pub fn chunk_len(&self, index: u32) -> Option<u32> {
        let offset = index.checked_mul(SEALED_OBJECT_CHUNK_BYTES)?;
        let rest = self.total_bytes.checked_sub(offset)?;
        (rest != 0).then(|| rest.min(SEALED_OBJECT_CHUNK_BYTES))
    }

    /// Setup info of the one multi-message context that seals the object.
    pub fn hpke_info(&self) -> Result<Vec<u8>, Error> {
        self.prefixed(HPKE_INFO_DOMAIN)
    }

    /// AAD of message 0, the encrypted metadata.
    pub fn metadata_aad(&self) -> Result<Vec<u8>, Error> {
        self.prefixed(METADATA_AAD_DOMAIN)
    }

    /// AAD of every wrapped object seed.
    pub fn wrap_aad(&self) -> Result<Vec<u8>, Error> {
        self.prefixed(WRAP_AAD_DOMAIN)
    }

    /// AAD of chunk `index`, which is message `index + 1` of the context. HPKE
    /// alone does not detect a truncated object; the final marker does.
    #[must_use]
    pub fn chunk_aad(&self, index: u32) -> Option<Vec<u8>> {
        let len = self.chunk_len(index)?;
        let offset = index.checked_mul(SEALED_OBJECT_CHUNK_BYTES)?;
        let last = index.checked_add(1)? == self.chunk_count();
        let mut aad = self.prefixed(CHUNK_AAD_DOMAIN).ok()?;
        for value in [index, offset, len] {
            aad.extend_from_slice(&value.to_be_bytes());
        }
        aad.push(u8::from(last));
        Some(aad)
    }

    fn prefixed(&self, domain: &[u8]) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::from(domain);
        bytes.extend_from_slice(&self.encode()?);
        Ok(bytes)
    }
}

/// Setup info of one wrapped object seed. The digests confer no authority.
#[must_use]
pub fn wrap_info(sender: &[u8; 32], recipient: &[u8; 32], context: &[u8; 32]) -> Vec<u8> {
    let mut info = Vec::with_capacity(WRAP_INFO_DOMAIN.len() + 96);
    info.extend_from_slice(WRAP_INFO_DOMAIN);
    info.extend_from_slice(sender);
    info.extend_from_slice(recipient);
    info.extend_from_slice(context);
    info
}

/// The object seed, encrypted for one exact recipient credential and context.
#[derive(Clone, Copy)]
pub struct SealedObjectWrap<'a> {
    pub recipient_credential: [u8; 32],
    pub context_commitment: [u8; 32],
    pub wrapped: &'a [u8; SEALED_OBJECT_WRAP_BYTES],
}

/// Bounded, unauthenticated manifest view.
///
/// Wire layout is the header, the encapsulation, the encrypted metadata, a
/// recipient count, the wraps in strictly ascending recipient order, one
/// digest per ciphertext chunk and one ML-DSA-65 signature.
pub struct SealedObjectManifest<'a> {
    header: SealedObjectHeader,
    encapsulation: &'a [u8; SEALED_OBJECT_ENCAPSULATION_BYTES],
    metadata: &'a [u8; SEALED_OBJECT_METADATA_CIPHERTEXT_BYTES],
    wraps: Vec<SealedObjectWrap<'a>>,
    chunk_digests: &'a [u8],
    body: &'a [u8],
    signature: &'a [u8; SEALED_CONTROL_SIGNATURE_BYTES],
}

impl fmt::Debug for SealedObjectManifest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedObjectManifest")
            .field("header", &self.header)
            .field("recipients", &self.wraps.len())
            .finish_non_exhaustive()
    }
}

impl<'a> SealedObjectManifest<'a> {
    /// Encode everything the sender signs. The signature follows it directly.
    pub fn encode_body(
        header: &SealedObjectHeader,
        encapsulation: &[u8; SEALED_OBJECT_ENCAPSULATION_BYTES],
        metadata: &[u8; SEALED_OBJECT_METADATA_CIPHERTEXT_BYTES],
        wraps: &[SealedObjectWrap<'_>],
        chunk_digests: &[ContentDigest],
    ) -> Result<Vec<u8>, Error> {
        let mut body = header.encode()?;
        check_wraps(header, wraps)?;
        if u32::try_from(chunk_digests.len()).ok() != Some(header.chunk_count()) {
            return Err(Error::InvalidSize);
        }
        body.extend_from_slice(encapsulation);
        body.extend_from_slice(metadata);
        body.push(u8::try_from(wraps.len()).map_err(|_| Error::InvalidRecipients)?);
        for wrap in wraps {
            body.extend_from_slice(&wrap.recipient_credential);
            body.extend_from_slice(&wrap.context_commitment);
            body.extend_from_slice(wrap.wrapped);
        }
        for digest in chunk_digests {
            body.extend_from_slice(digest.as_bytes());
        }
        Ok(body)
    }

    /// Input of the dedicated sender signature.
    #[must_use]
    pub fn signature_transcript(body: &[u8]) -> Vec<u8> {
        let mut transcript = Vec::with_capacity(MANIFEST_DOMAIN.len() + DIGEST_BYTES);
        transcript.extend_from_slice(MANIFEST_DOMAIN);
        transcript.extend_from_slice(ContentDigest::of(body).as_bytes());
        transcript
    }

    /// Decode one complete manifest. The total cap and the exact remaining
    /// length are checked before anything is allocated.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_SEALED_OBJECT_MANIFEST_BYTES {
            return Err(Error::WrongLength);
        }
        let mut rest = bytes;
        let header =
            SealedObjectHeader::decode(part::<SEALED_OBJECT_HEADER_BYTES>(&mut rest)?.as_slice())?;
        let encapsulation = part(&mut rest)?;
        let metadata = part(&mut rest)?;
        let [recipients] = *part::<1>(&mut rest)?;
        let recipients = usize::from(recipients);
        if recipients == 0 || recipients > MAX_SEALED_OBJECT_RECIPIENTS {
            return Err(Error::InvalidRecipients);
        }
        let digests_len = usize::try_from(header.chunk_count())
            .ok()
            .and_then(|chunks| chunks.checked_mul(DIGEST_BYTES))
            .ok_or(Error::InvalidSize)?;
        let expected = recipients
            .checked_mul(WRAP_ENTRY_BYTES)
            .and_then(|len| len.checked_add(digests_len))
            .and_then(|len| len.checked_add(SEALED_CONTROL_SIGNATURE_BYTES));
        if expected != Some(rest.len()) {
            return Err(Error::WrongLength);
        }
        let mut wraps = Vec::with_capacity(recipients);
        for _ in 0..recipients {
            wraps.push(SealedObjectWrap {
                recipient_credential: *part(&mut rest)?,
                context_commitment: *part(&mut rest)?,
                wrapped: part(&mut rest)?,
            });
        }
        check_wraps(&header, &wraps)?;
        let (chunk_digests, _) = rest
            .split_at_checked(digests_len)
            .ok_or(Error::WrongLength)?;
        let (body, signature) = bytes
            .split_last_chunk::<SEALED_CONTROL_SIGNATURE_BYTES>()
            .ok_or(Error::WrongLength)?;
        Ok(Self {
            header,
            encapsulation,
            metadata,
            wraps,
            chunk_digests,
            body,
            signature,
        })
    }

    /// Claimed metadata, not a trusted credential or grant.
    #[must_use]
    pub const fn header(&self) -> &SealedObjectHeader {
        &self.header
    }

    #[must_use]
    pub const fn encapsulation(&self) -> &'a [u8; SEALED_OBJECT_ENCAPSULATION_BYTES] {
        self.encapsulation
    }

    #[must_use]
    pub const fn metadata(&self) -> &'a [u8; SEALED_OBJECT_METADATA_CIPHERTEXT_BYTES] {
        self.metadata
    }

    /// The exact signed bytes, for [`Self::signature_transcript`].
    #[must_use]
    pub const fn body(&self) -> &'a [u8] {
        self.body
    }

    /// Signature bytes; checking length is not signature verification.
    #[must_use]
    pub const fn signature(&self) -> &'a [u8; SEALED_CONTROL_SIGNATURE_BYTES] {
        self.signature
    }

    /// BLAKE3 digest of one ciphertext chunk, tag included.
    #[must_use]
    pub fn chunk_digest(&self, index: u32) -> Option<&'a [u8; 32]> {
        let start = usize::try_from(index).ok()?.checked_mul(DIGEST_BYTES)?;
        self.chunk_digests.get(start..)?.first_chunk()
    }

    #[must_use]
    pub fn wrap_for(&self, recipient: &[u8; 32]) -> Option<&SealedObjectWrap<'a>> {
        self.wraps
            .iter()
            .find(|wrap| &wrap.recipient_credential == recipient)
    }
}

/// Encrypted name and plaintext digest. The name is untrusted display text
/// and must never select a path. `Debug` is omitted because it names a file.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedObjectMetadata {
    name: String,
    plaintext: [u8; 32],
}

impl SealedObjectMetadata {
    pub fn new(name: &str, plaintext: ContentDigest) -> Result<Self, Error> {
        validate_name(name)?;
        Ok(Self {
            name: name.to_owned(),
            plaintext: *plaintext.as_bytes(),
        })
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn plaintext(&self) -> &[u8; 32] {
        &self.plaintext
    }

    /// Fixed length for every name. The caller owns wiping these bytes.
    pub fn encode(&self) -> Result<[u8; SEALED_OBJECT_METADATA_BYTES], Error> {
        validate_name(&self.name)?;
        let len = u16::try_from(self.name.len()).map_err(|_| Error::InvalidMetadata)?;
        let mut bytes = [0; SEALED_OBJECT_METADATA_BYTES];
        bytes[..4].copy_from_slice(&METADATA_MAGIC);
        bytes[4..36].copy_from_slice(&self.plaintext);
        bytes[36..38].copy_from_slice(&len.to_be_bytes());
        bytes[38..]
            .get_mut(..self.name.len())
            .ok_or(Error::InvalidMetadata)?
            .copy_from_slice(self.name.as_bytes());
        Ok(bytes)
    }

    pub fn decode(mut bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() != SEALED_OBJECT_METADATA_BYTES {
            return Err(Error::WrongLength);
        }
        if field::<4>(&mut bytes)? != METADATA_MAGIC {
            return Err(Error::WrongMagic);
        }
        let plaintext = field(&mut bytes)?;
        let len = usize::from(u16::from_be_bytes(field(&mut bytes)?));
        let (name, padding) = bytes.split_at_checked(len).ok_or(Error::InvalidMetadata)?;
        if padding.iter().any(|byte| *byte != 0) {
            return Err(Error::InvalidMetadata);
        }
        let name = core::str::from_utf8(name).map_err(|_| Error::InvalidMetadata)?;
        validate_name(name)?;
        Ok(Self {
            name: name.to_owned(),
            plaintext,
        })
    }
}

fn validate_name(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || name.trim() != name
        || name
            .chars()
            .any(|letter| letter.is_control() || matches!(letter, '/' | '\\'))
        || matches!(name, "." | "..")
    {
        return Err(Error::InvalidMetadata);
    }
    Ok(())
}

fn check_wraps(header: &SealedObjectHeader, wraps: &[SealedObjectWrap<'_>]) -> Result<(), Error> {
    if wraps.is_empty()
        || wraps.len() > MAX_SEALED_OBJECT_RECIPIENTS
        || wraps.iter().any(|wrap| {
            wrap.recipient_credential == [0; 32]
                || wrap.context_commitment == [0; 32]
                || wrap.recipient_credential == header.sender_credential
        })
        || !wraps
            .windows(2)
            .all(|pair| pair[0].recipient_credential < pair[1].recipient_credential)
    {
        return Err(Error::InvalidRecipients);
    }
    Ok(())
}

fn field<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], Error> {
    take(bytes).map_err(|_| Error::WrongLength)
}

fn part<'a, const N: usize>(rest: &mut &'a [u8]) -> Result<&'a [u8; N], Error> {
    let bytes: &'a [u8] = *rest;
    let (head, tail) = bytes.split_first_chunk().ok_or(Error::WrongLength)?;
    *rest = tail;
    Ok(head)
}

#[cfg(test)]
mod tests;
