//! Draft E2EE sealed-control header shape. No cryptography, credentials,
//! authorization, replay ledger, transport or feature advertisement here.
//! A parsed header is untrusted metadata, never a verified endpoint identity.

use core::fmt;

/// Draft header version. This is not a negotiated feature.
pub const SEALED_CONTROL_VERSION: u16 = 1;
/// Existing Harw hybrid HPKE profile candidate, not an IANA KEM identifier.
pub const SEALED_CONTROL_PROFILE: u16 = 0x0201;
/// Exact canonical header length; the final envelope codec is still pending.
pub const SEALED_CONTROL_HEADER_BYTES: usize = 149;
/// Conservative inner-envelope bound, leaving room for signature/framing.
/// The final codec must independently enforce a 64 KiB whole-wire limit.
pub const MAX_SEALED_CONTROL_INNER_BYTES: u32 = 60 * 1024;
/// Maximum structural lifetime for a control envelope; domain policy can
/// require a much shorter duration and independently enforce lease expiry.
pub const MAX_SEALED_CONTROL_LIFETIME_MS: u64 = 24 * 60 * 60 * 1000;

const MAGIC: [u8; 4] = *b"HWE1";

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
        if self.issued_at_ms == 0
            || lifetime == 0
            || lifetime > MAX_SEALED_CONTROL_LIFETIME_MS
        {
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

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], SealedControlShapeError> {
    let (head, tail) = (*bytes)
        .split_at_checked(N)
        .ok_or(SealedControlShapeError::WrongLength)?;
    *bytes = tail;
    head.try_into().map_err(|_| SealedControlShapeError::WrongLength)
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
        assert_eq!(value.validate_shape(), Err(SealedControlShapeError::ZeroSelector));
        let mut value = header();
        value.expires_at_ms = value.issued_at_ms;
        assert_eq!(value.validate_shape(), Err(SealedControlShapeError::InvalidLifetime));
        value.expires_at_ms = value.issued_at_ms - 1;
        assert_eq!(value.validate_shape(), Err(SealedControlShapeError::InvalidLifetime));
        value.expires_at_ms = value.issued_at_ms + MAX_SEALED_CONTROL_LIFETIME_MS + 1;
        assert_eq!(value.validate_shape(), Err(SealedControlShapeError::InvalidLifetime));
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
        assert_eq!(value.encode(), Err(SealedControlShapeError::InvalidEnvelopeLength));
        Ok(())
    }

    #[test]
    fn debug_omits_selectors() {
        let debug = format!("{:?}", header());
        for name in ["sender_credential", "recipient_credential", "context_commitment", "message_id"] {
            assert!(!debug.contains(name));
        }
    }
}
