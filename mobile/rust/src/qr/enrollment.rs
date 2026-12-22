//! Reading of `HARW:ENROLL:1:` phone enrollment QR texts, with the limits of
//! `read_enrollment` in mobile/scripts/phone-qr.

use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};

use super::{MobileQrError, base45};
use crate::types::DeviceEnrollment;

const PREFIX: &str = "HARW:ENROLL:1:";
const PROFILE_PREFIX: &str = "HARW:PROFILE:";
const MAX_TEXT_LEN: usize = 4096;
const FIELD_LEN: std::ops::RangeInclusive<usize> = 1..=128;

/// The public identity of a new phone, read from its enrollment code. Reading it
/// grants nothing.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ScannedEnrollment {
    pub enrollment: DeviceEnrollment,
    /// See [`device_key_code`].
    pub key_code: String,
}

/// Decodes an enrollment QR text. Only one line ending is removed: spaces are digits.
#[uniffi::export]
pub fn decode_enrollment_code(text: String) -> Result<ScannedEnrollment, MobileQrError> {
    if text.len() > MAX_TEXT_LEN {
        return Err(MobileQrError::TooLong);
    }
    let text = text.strip_suffix('\n').unwrap_or(&text);
    let text = text.strip_suffix('\r').unwrap_or(text);
    let Some(payload) = text.strip_prefix(PREFIX) else {
        return Err(if text.starts_with(PROFILE_PREFIX) {
            MobileQrError::ServerProfileCode
        } else {
            MobileQrError::UnknownCode
        });
    };
    let raw = base45::decode(payload).map_err(|_| MobileQrError::InvalidEncoding)?;
    let [label_len, node_len, rest @ ..] = raw.as_slice() else {
        return Err(MobileQrError::Incomplete);
    };
    if rest.len() < ML_DSA_65_PUBLIC_KEY_LEN {
        return Err(MobileQrError::Incomplete);
    }
    let (label_len, node_len) = (usize::from(*label_len), usize::from(*node_len));
    if !FIELD_LEN.contains(&label_len) || !FIELD_LEN.contains(&node_len) {
        return Err(MobileQrError::InvalidFields);
    }
    if rest.len() != label_len + node_len + ML_DSA_65_PUBLIC_KEY_LEN {
        return Err(MobileQrError::InvalidLength);
    }
    let (label, rest) = rest
        .split_at_checked(label_len)
        .ok_or(MobileQrError::InvalidLength)?;
    let (node, key) = rest
        .split_at_checked(node_len)
        .ok_or(MobileQrError::InvalidLength)?;
    let label = String::from_utf8(label.to_vec()).map_err(|_| MobileQrError::InvalidFields)?;
    let node_id = String::from_utf8(node.to_vec()).map_err(|_| MobileQrError::InvalidFields)?;
    if label.trim().is_empty()
        || label.chars().any(char::is_control)
        || !node_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(MobileQrError::InvalidFields);
    }
    let fingerprint = node_key_fingerprint(key).ok_or(MobileQrError::InvalidFields)?;
    // Same rule as `restore_identity`.
    if node_id != format!("phone-{}", hex::encode(&fingerprint[..16])) {
        return Err(MobileQrError::IdentityMismatch);
    }
    Ok(ScannedEnrollment {
        enrollment: DeviceEnrollment {
            version: 1,
            node_id,
            public_key_hex: hex::encode(key),
            label,
        },
        key_code: key_code(&fingerprint),
    })
}

/// "blake3:" and 16 hex characters of the key fingerprint, to compare a device key
/// by eye. The server shows the same code for the same key.
#[uniffi::export]
pub fn device_key_code(public_key_hex: String) -> Result<String, MobileQrError> {
    // The fingerprint refuses every length but the one of an ML-DSA-65 key.
    hex::decode(public_key_hex)
        .ok()
        .and_then(|key| node_key_fingerprint(&key))
        .map(|fingerprint| key_code(&fingerprint))
        .ok_or(MobileQrError::InvalidFields)
}

fn key_code(fingerprint: &[u8; 32]) -> String {
    format!("blake3:{}", hex::encode(&fingerprint[..8]))
}
