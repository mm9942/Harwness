//! Draft bounded E2EE wire records and canonical commitments.
//! Endpoint proof, authorization, replay admission and transport live in
//! the endpoint implementation. Parsed records are untrusted metadata.

use core::fmt;

use harw_types::ContentDigest;

pub mod child_info;
pub mod context;
pub mod credential;
pub mod object;
pub mod receipt;

/// Draft header version. This is not a negotiated feature.
pub const SEALED_CONTROL_VERSION: u16 = 1;
/// Existing Harw hybrid HPKE profile candidate, not an IANA KEM identifier.
pub const SEALED_CONTROL_PROFILE: u16 = 0x0201;
/// Exact canonical header length.
pub const SEALED_CONTROL_HEADER_BYTES: usize = 149;
/// Conservative inner-envelope bound, leaving room for signature/framing.
pub const MAX_SEALED_CONTROL_INNER_BYTES: u32 = 60 * 1024;
/// Initial profile uses the fixed FIPS 204 ML-DSA-65 signature size.
pub const SEALED_CONTROL_SIGNATURE_BYTES: usize = 3309;
/// Reject larger inputs before decoding any header or copying ciphertext.
pub const MAX_SEALED_CONTROL_FRAME_BYTES: usize = 64 * 1024;
/// Maximum structural lifetime for a control envelope; domain policy can
/// require a much shorter duration and independently enforce lease expiry.
pub const MAX_SEALED_CONTROL_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;

const MAGIC: [u8; 4] = *b"HWE1";
const SIGNATURE_DOMAIN: &[u8] = b"harw:sealed-control:signature:blake3-256:v1\0";
const HPKE_INFO_DOMAIN: &[u8] = b"harw:sealed-control:hpke-info:v1\0";

/// Claimed plane, to be compared to an independently admitted context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealedControlPlane {
    Client,
    AgentInternal,
}

impl SealedControlPlane {
    const fn code(self) -> u8 {
        match self {
            Self::Client => 1,
            Self::AgentInternal => 2,
        }
    }

    fn from_code(code: u8) -> Result<Self, SealedControlShapeError> {
        match code {
            1 => Ok(Self::Client),
            2 => Ok(Self::AgentInternal),
            _ => Err(SealedControlShapeError::UnknownPlane),
        }
    }
}

/// Non-authoritative, redacted shape failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealedControlShapeError {
    WrongLength,
    WrongMagic,
    UnsupportedVersion,
    UnsupportedProfile,
    UnknownPlane,
    ZeroSelector,
    InvalidLifetime,
    InvalidEnvelopeLength,
    InvalidSignatureLength,
}

/// Claimed metadata for a sealed single-recipient control message.
///
/// The three opaque commitments must later be resolved and authenticated
/// against independently pinned credentials and a canonical authorized context.
/// They are not keys or bearer grants. Locator generation is deliberately
/// absent: durable messages address logical endpoints, not Arti keys.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedControlHeader {
    pub plane: SealedControlPlane,
    pub sender_credential: [u8; 32],
    pub recipient_credential: [u8; 32],
    pub context_commitment: [u8; 32],
    pub message_id: [u8; 16],
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    pub sequence: u64,
    pub envelope_len: u32,
}

impl fmt::Debug for SealedControlHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedControlHeader")
            .field("plane", &self.plane)
            .field("envelope_len", &self.envelope_len)
            .finish_non_exhaustive()
    }
}

impl SealedControlHeader {
    /// Ordered, versioned HPKE info. The full header is supplied separately
    /// as AAD. These digests do not confer authority.
    #[must_use]
    pub fn hpke_info(&self) -> Vec<u8> {
        let mut info = Vec::with_capacity(HPKE_INFO_DOMAIN.len() + 96);
        info.extend_from_slice(HPKE_INFO_DOMAIN);
        info.extend_from_slice(&self.sender_credential);
        info.extend_from_slice(&self.recipient_credential);
        info.extend_from_slice(&self.context_commitment);
        info
    }

    /// Structural checks only. The receiver must separately verify freshness
    /// with its trusted clock, current grants, signatures, key versions,
    /// context and replay state before any decryption or domain effect.
    pub fn validate_shape(&self) -> Result<(), SealedControlShapeError> {
        if self.sender_credential == [0; 32]
            || self.recipient_credential == [0; 32]
            || self.context_commitment == [0; 32]
            || self.message_id == [0; 16]
        {
            return Err(SealedControlShapeError::ZeroSelector);
        }
        let lifetime = self
            .expires_at_ms
            .checked_sub(self.issued_at_ms)
            .ok_or(SealedControlShapeError::InvalidLifetime)?;
        if self.issued_at_ms == 0 || lifetime == 0 || lifetime > MAX_SEALED_CONTROL_LIFETIME_MS {
            return Err(SealedControlShapeError::InvalidLifetime);
        }
        if self.envelope_len == 0 || self.envelope_len > MAX_SEALED_CONTROL_INNER_BYTES {
            return Err(SealedControlShapeError::InvalidEnvelopeLength);
        }
        Ok(())
    }

    /// Canonical draft encoding, big-endian integers and fixed-width fields.
    /// No ciphertext, signature or secret enters this method.
    pub fn encode(&self) -> Result<Vec<u8>, SealedControlShapeError> {
        self.validate_shape()?;
        let mut bytes = Vec::with_capacity(SEALED_CONTROL_HEADER_BYTES);
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&SEALED_CONTROL_VERSION.to_be_bytes());
        bytes.extend_from_slice(&SEALED_CONTROL_PROFILE.to_be_bytes());
        bytes.push(self.plane.code());
        bytes.extend_from_slice(&self.sender_credential);
        bytes.extend_from_slice(&self.recipient_credential);
        bytes.extend_from_slice(&self.context_commitment);
        bytes.extend_from_slice(&self.message_id);
        bytes.extend_from_slice(&self.issued_at_ms.to_be_bytes());
        bytes.extend_from_slice(&self.expires_at_ms.to_be_bytes());
        bytes.extend_from_slice(&self.sequence.to_be_bytes());
        bytes.extend_from_slice(&self.envelope_len.to_be_bytes());
        Ok(bytes)
    }

    /// Decode exactly one header; reject unknown version/profile, malformed
    /// lengths and trailing bytes. No allocation based on envelope_len.
    pub fn decode(mut bytes: &[u8]) -> Result<Self, SealedControlShapeError> {
        if bytes.len() != SEALED_CONTROL_HEADER_BYTES {
            return Err(SealedControlShapeError::WrongLength);
        }
        if take::<4>(&mut bytes)? != MAGIC {
            return Err(SealedControlShapeError::WrongMagic);
        }
        if u16::from_be_bytes(take(&mut bytes)?) != SEALED_CONTROL_VERSION {
            return Err(SealedControlShapeError::UnsupportedVersion);
        }
        if u16::from_be_bytes(take(&mut bytes)?) != SEALED_CONTROL_PROFILE {
            return Err(SealedControlShapeError::UnsupportedProfile);
        }
        let [plane] = take::<1>(&mut bytes)?;
        let header = Self {
            plane: SealedControlPlane::from_code(plane)?,
            sender_credential: take(&mut bytes)?,
            recipient_credential: take(&mut bytes)?,
            context_commitment: take(&mut bytes)?,
            message_id: take(&mut bytes)?,
            issued_at_ms: u64::from_be_bytes(take(&mut bytes)?),
            expires_at_ms: u64::from_be_bytes(take(&mut bytes)?),
            sequence: u64::from_be_bytes(take(&mut bytes)?),
            envelope_len: u32::from_be_bytes(take(&mut bytes)?),
        };
        if !bytes.is_empty() {
            return Err(SealedControlShapeError::WrongLength);
        }
        header.validate_shape()?;
        Ok(header)
    }
}

/// Bounded, unauthenticated control-frame view.
///
/// Wire layout is canonical header, exactly `envelope_len` HPKE bytes, then
/// one fixed-size ML-DSA-65 signature. The header has no transport authority.
/// A receiver must resolve and verify the pinned sender signature, exact
/// deployment context, and replay state before any decapsulation or delivery.
pub struct SealedControlFrame<'a> {
    header: SealedControlHeader,
    header_bytes: &'a [u8; SEALED_CONTROL_HEADER_BYTES],
    envelope: &'a [u8],
    signature: &'a [u8; SEALED_CONTROL_SIGNATURE_BYTES],
}

impl<'a> SealedControlFrame<'a> {
    /// Decode the untrusted envelope without allocating or accepting a suffix.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, SealedControlShapeError> {
        if bytes.len() > MAX_SEALED_CONTROL_FRAME_BYTES {
            return Err(SealedControlShapeError::WrongLength);
        }
        let (header_bytes, tail) = bytes
            .split_first_chunk::<SEALED_CONTROL_HEADER_BYTES>()
            .ok_or(SealedControlShapeError::WrongLength)?;
        let header = SealedControlHeader::decode(header_bytes)?;
        let envelope_len = usize::try_from(header.envelope_len)
            .map_err(|_| SealedControlShapeError::InvalidEnvelopeLength)?;
        let (envelope, signature) = tail
            .split_at_checked(envelope_len)
            .ok_or(SealedControlShapeError::InvalidEnvelopeLength)?;
        let signature = signature
            .try_into()
            .map_err(|_| SealedControlShapeError::InvalidSignatureLength)?;
        Ok(Self {
            header,
            header_bytes,
            envelope,
            signature,
        })
    }

    /// Encode exact framing for a caller-supplied cryptographic envelope.
    /// This does not sign it or assert that it uses the intended HPKE suite.
    pub fn encode(
        header: &SealedControlHeader,
        envelope: &[u8],
        signature: &[u8; SEALED_CONTROL_SIGNATURE_BYTES],
    ) -> Result<Vec<u8>, SealedControlShapeError> {
        let header_bytes = header.encode()?;
        if usize::try_from(header.envelope_len).ok() != Some(envelope.len()) {
            return Err(SealedControlShapeError::InvalidEnvelopeLength);
        }
        let len = header_bytes
            .len()
            .checked_add(envelope.len())
            .and_then(|len| len.checked_add(signature.len()))
            .filter(|&len| len <= MAX_SEALED_CONTROL_FRAME_BYTES)
            .ok_or(SealedControlShapeError::WrongLength)?;
        let mut frame = Vec::with_capacity(len);
        frame.extend_from_slice(&header_bytes);
        frame.extend_from_slice(envelope);
        frame.extend_from_slice(signature);
        Ok(frame)
    }

    /// Claimed metadata, not trusted credentials.
    #[must_use]
    pub const fn header(&self) -> &SealedControlHeader {
        &self.header
    }

    /// Exact initial wire bytes for the selected signature and AAD context.
    #[must_use]
    pub const fn header_bytes(&self) -> &[u8; SEALED_CONTROL_HEADER_BYTES] {
        self.header_bytes
    }

    /// Unauthenticated bytes of the encoded inner envelope.
    #[must_use]
    pub const fn envelope(&self) -> &[u8] {
        self.envelope
    }

    /// Reconstruct the exact input to the dedicated sender signature.
    /// This does not resolve a credential or verify that the signature is valid.
    #[must_use]
    pub fn signature_transcript(&self) -> Vec<u8> {
        signature_transcript(self.header_bytes, self.header.envelope_len, self.envelope)
    }

    /// Signature bytes; checking length is not signature verification.
    #[must_use]
    pub const fn signature(&self) -> &[u8; SEALED_CONTROL_SIGNATURE_BYTES] {
        self.signature
    }
}

impl fmt::Debug for SealedControlFrame<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedControlFrame")
            .field("plane", &self.header.plane)
            .field("envelope_len", &self.envelope.len())
            .finish_non_exhaustive()
    }
}

/// Build the identical signature input before assembling the outer frame.
///
/// The caller supplies the finished, encoded HPKE envelope, including its
/// encapsulation, ciphertext and tag. Use the same canonical header as the
/// HPKE AAD. This function does not perform encapsulation or signing.
pub fn sealed_control_signature_transcript(
    header: &SealedControlHeader,
    envelope: &[u8],
) -> Result<Vec<u8>, SealedControlShapeError> {
    let len = header.envelope_len;
    let encoded = header.encode()?;
    if usize::try_from(len).ok() != Some(envelope.len()) {
        return Err(SealedControlShapeError::InvalidEnvelopeLength);
    }
    Ok(signature_transcript(&encoded, len, envelope))
}

fn signature_transcript(header: &[u8], len: u32, envelope: &[u8]) -> Vec<u8> {
    let digest = ContentDigest::of(envelope);
    let mut transcript =
        Vec::with_capacity(SIGNATURE_DOMAIN.len() + SEALED_CONTROL_HEADER_BYTES + 4 + 32);
    transcript.extend_from_slice(SIGNATURE_DOMAIN);
    transcript.extend_from_slice(header);
    transcript.extend_from_slice(&len.to_be_bytes());
    transcript.extend_from_slice(digest.as_bytes());
    transcript
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], SealedControlShapeError> {
    let (head, tail) = (*bytes)
        .split_at_checked(N)
        .ok_or(SealedControlShapeError::WrongLength)?;
    *bytes = tail;
    head.try_into()
        .map_err(|_| SealedControlShapeError::WrongLength)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> SealedControlHeader {
        SealedControlHeader {
            plane: SealedControlPlane::AgentInternal,
            sender_credential: [1; 32],
            recipient_credential: [2; 32],
            context_commitment: [3; 32],
            message_id: [4; 16],
            issued_at_ms: 100,
            expires_at_ms: 200,
            sequence: 0,
            envelope_len: 1024,
        }
    }

    #[test]
    fn signature_transcript_binds_header_and_all_envelope_bytes()
    -> Result<(), SealedControlShapeError> {
        let header = header();
        let envelope = vec![1; 1024];
        let base = sealed_control_signature_transcript(&header, &envelope)?;
        let frame =
            SealedControlFrame::encode(&header, &envelope, &[0; SEALED_CONTROL_SIGNATURE_BYTES])?;
        assert_eq!(
            base,
            SealedControlFrame::decode(&frame)?.signature_transcript()
        );
        let mut changed_header = header.clone();
        changed_header.message_id = [5; 16];
        assert_ne!(
            base,
            sealed_control_signature_transcript(&changed_header, &envelope)?
        );
        assert_ne!(
            base,
            sealed_control_signature_transcript(&header, &vec![2; 1024])?
        );
        assert_eq!(
            sealed_control_signature_transcript(&header, &[]),
            Err(SealedControlShapeError::InvalidEnvelopeLength),
        );
        Ok(())
    }

    #[test]
    fn canonical_roundtrip_and_prefix() -> Result<(), SealedControlShapeError> {
        let original = header();
        let encoded = original.encode()?;
        assert_eq!(encoded.len(), SEALED_CONTROL_HEADER_BYTES);
        assert_eq!(&encoded[..9], b"HWE1\x00\x01\x02\x01\x02");
        assert_eq!(SealedControlHeader::decode(&encoded)?, original);
        Ok(())
    }

    #[test]
    fn rejects_noncanonical_lengths() -> Result<(), SealedControlShapeError> {
        let mut encoded = header().encode()?;
        assert_eq!(
            SealedControlHeader::decode(&encoded[..encoded.len() - 1]),
            Err(SealedControlShapeError::WrongLength)
        );
        encoded.push(0);
        assert_eq!(
            SealedControlHeader::decode(&encoded),
            Err(SealedControlShapeError::WrongLength)
        );
        Ok(())
    }

    #[test]
    fn rejects_unknown_protocol_values() -> Result<(), SealedControlShapeError> {
        for (offset, error) in [
            (0, SealedControlShapeError::WrongMagic),
            (5, SealedControlShapeError::UnsupportedVersion),
            (7, SealedControlShapeError::UnsupportedProfile),
            (8, SealedControlShapeError::UnknownPlane),
        ] {
            let mut encoded = header().encode()?;
            encoded[offset] = 0xff;
            assert_eq!(SealedControlHeader::decode(&encoded), Err(error));
        }
        Ok(())
    }

    #[test]
    fn rejects_zero_selectors_and_invalid_lifetimes() {
        let mut value = header();
        value.recipient_credential = [0; 32];
        assert_eq!(
            value.validate_shape(),
            Err(SealedControlShapeError::ZeroSelector)
        );
        let mut value = header();
        value.expires_at_ms = value.issued_at_ms;
        assert_eq!(
            value.validate_shape(),
            Err(SealedControlShapeError::InvalidLifetime)
        );
        value.expires_at_ms = value.issued_at_ms - 1;
        assert_eq!(
            value.validate_shape(),
            Err(SealedControlShapeError::InvalidLifetime)
        );
        value.expires_at_ms = value.issued_at_ms + MAX_SEALED_CONTROL_LIFETIME_MS + 1;
        assert_eq!(
            value.validate_shape(),
            Err(SealedControlShapeError::InvalidLifetime)
        );
    }

    #[test]
    fn bounds_claimed_envelope_before_allocation() -> Result<(), SealedControlShapeError> {
        let mut encoded = header().encode()?;
        let offset = SEALED_CONTROL_HEADER_BYTES - 4;
        encoded[offset..].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            SealedControlHeader::decode(&encoded),
            Err(SealedControlShapeError::InvalidEnvelopeLength)
        );
        let mut value = header();
        value.envelope_len = MAX_SEALED_CONTROL_INNER_BYTES;
        assert!(value.encode().is_ok());
        value.envelope_len = 0;
        assert_eq!(
            value.encode(),
            Err(SealedControlShapeError::InvalidEnvelopeLength)
        );
        Ok(())
    }

    #[test]
    fn debug_omits_selectors() {
        let debug = format!("{:?}", header());
        for name in [
            "sender_credential",
            "recipient_credential",
            "context_commitment",
            "message_id",
        ] {
            assert!(!debug.contains(name));
        }
    }
}
