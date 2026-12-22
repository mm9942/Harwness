//! Reading and writing of `HARW:PROFILE:` server profile QR texts. The reader is a
//! port of `decodeProfileQr`; the writer matches `profile_text` in mobile/scripts/phone-qr.

use std::ops::RangeInclusive;

use super::{MobileQrError, base45};
use crate::types::ServerProfile;

const PREFIX_V1: &str = "HARW:PROFILE:1:";
const PREFIX_V2: &str = "HARW:PROFILE:2:";
const ENROLL_PREFIX: &str = "HARW:ENROLL:";
const PUBLIC_KEY_SIZE: usize = 1952;
const ENDPOINT_LEN: RangeInclusive<usize> = 1..=63;
const ONION_LEN: RangeInclusive<usize> = 62..=68;

fn printable_ascii(bytes: &[u8]) -> Result<String, MobileQrError> {
    if bytes.iter().all(|b| (0x21..=0x7e).contains(b)) {
        String::from_utf8(bytes.to_vec()).map_err(|_| MobileQrError::InvalidFields)
    } else {
        Err(MobileQrError::InvalidFields)
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Decodes a server profile QR text. Performs no IP/key validation.
pub(crate) fn decode_profile_text(text: &str) -> Result<ServerProfile, MobileQrError> {
    if text.starts_with(ENROLL_PREFIX) {
        return Err(MobileQrError::EnrollmentCode);
    }
    let (payload, v2) = if let Some(rest) = text.strip_prefix(PREFIX_V1) {
        (rest, false)
    } else if let Some(rest) = text.strip_prefix(PREFIX_V2) {
        (rest, true)
    } else {
        return Err(MobileQrError::UnknownCode);
    };
    let bytes = base45::decode(payload).map_err(|_| MobileQrError::InvalidEncoding)?;
    let header = if v2 { 4 } else { 3 };
    if bytes.len() < PUBLIC_KEY_SIZE + header {
        return Err(MobileQrError::Incomplete);
    }
    let label_len = bytes[0] as usize;
    let node_len = bytes[1] as usize;
    let endpoint_len = bytes[2] as usize;
    let onion_len = if v2 { bytes[3] as usize } else { 0 };
    if !(1..=128).contains(&label_len)
        || !(1..=128).contains(&node_len)
        || !ENDPOINT_LEN.contains(&endpoint_len)
        || (v2 && !ONION_LEN.contains(&onion_len))
    {
        return Err(MobileQrError::InvalidFields);
    }
    let total = header + label_len + node_len + endpoint_len + onion_len + PUBLIC_KEY_SIZE;
    if bytes.len() != total {
        return Err(MobileQrError::InvalidLength);
    }
    let mut at = header;
    let mut take = |n: usize| {
        let slice = &bytes[at..at + n];
        at += n;
        slice
    };
    let label = String::from_utf8(take(label_len).to_vec())
        .map_err(|_| MobileQrError::InvalidFields)?;
    let server_node_id = printable_ascii(take(node_len))?;
    let endpoint = printable_ascii(take(endpoint_len))?;
    let onion = if v2 {
        Some(printable_ascii(take(onion_len))?)
    } else {
        None
    };
    let server_public_key_hex = hex_lower(take(PUBLIC_KEY_SIZE));
    Ok(ServerProfile {
        version: 1,
        label,
        endpoint,
        server_node_id,
        server_public_key_hex,
        onion,
        admin_url: None,
        owner_status_hub: None,
    })
}

/// Writes the QR text of a server profile. `admin_url` and `owner_status_hub` are
/// not part of the code and are left out. The format needs a direct endpoint, so
/// a profile without one is refused.
#[uniffi::export]
pub fn server_profile_code(profile: ServerProfile) -> Result<String, MobileQrError> {
    let profile = crate::identity::ValidatedProfile::new(profile)
        .map_err(|_| MobileQrError::InvalidServer)?
        .profile;
    let onion = profile.onion.as_deref();
    if !ENDPOINT_LEN.contains(&profile.endpoint.len())
        || onion.is_some_and(|onion| !ONION_LEN.contains(&onion.len()))
    {
        return Err(MobileQrError::InvalidFields);
    }
    let key =
        hex::decode(&profile.server_public_key_hex).map_err(|_| MobileQrError::InvalidFields)?;
    let mut fields = vec![
        profile.label.as_str(),
        profile.server_node_id.as_str(),
        profile.endpoint.as_str(),
    ];
    fields.extend(onion);
    let mut bytes = Vec::new();
    for field in &fields {
        bytes.push(u8::try_from(field.len()).map_err(|_| MobileQrError::InvalidFields)?);
    }
    for field in &fields {
        bytes.extend_from_slice(field.as_bytes());
    }
    bytes.extend_from_slice(&key);
    let prefix = if onion.is_some() {
        PREFIX_V2
    } else {
        PREFIX_V1
    };
    Ok(format!("{prefix}{}", base45::encode(&bytes)))
}
