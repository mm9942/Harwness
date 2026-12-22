//! Harw QR codes: reading and writing server profiles, reading phone enrollments.

mod base45;
mod enrollment;
mod profile;
#[cfg(test)]
mod tests;

pub use enrollment::{ScannedEnrollment, decode_enrollment_code, device_key_code};
pub use profile::server_profile_code;

use crate::types::{MobileError, ServerProfile};

/// Why a Harw QR code was not accepted. The app shows its own text for each reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum MobileQrError {
    #[error("camera frame has invalid dimensions")]
    InvalidFrame,
    #[error("This is a phone enrollment code, not a server profile.")]
    EnrollmentCode,
    #[error("This is a server profile, not a phone enrollment code.")]
    ServerProfileCode,
    #[error("This is not a supported Harw QR code.")]
    UnknownCode,
    #[error("The QR code is too long.")]
    TooLong,
    #[error("Invalid Harw QR encoding.")]
    InvalidEncoding,
    #[error("The QR code is incomplete.")]
    Incomplete,
    #[error("The QR code has an invalid length.")]
    InvalidLength,
    #[error("The QR code has invalid fields.")]
    InvalidFields,
    #[error("The node ID does not belong to the key.")]
    IdentityMismatch,
    #[error("The server profile is not valid.")]
    InvalidServer,
}

impl From<MobileQrError> for MobileError {
    fn from(error: MobileQrError) -> Self {
        Self::InvalidProfile {
            detail: error.to_string(),
        }
    }
}

/// A server profile read from a pairing QR, validated, with a fingerprint for confirmation.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ScannedProfile {
    pub profile: ServerProfile,
    /// BLAKE3 of the server public key bytes, first 16 bytes, lowercase hex in 8 groups of 4 separated by single spaces.
    pub fingerprint: String,
    /// Canonical profile JSON (`serde_json::to_string(&profile)`) for storage/import.
    pub document_json: String,
}

fn invalid(detail: &str) -> MobileError {
    MobileError::InvalidProfile {
        detail: detail.into(),
    }
}

/// Scans one camera frame (Y plane). Ok(None): no QR code in this frame.
#[uniffi::export]
pub fn scan_pairing_frame(
    luma: Vec<u8>,
    width: u32,
    height: u32,
    row_stride: u32,
) -> Result<Option<ScannedProfile>, MobileError> {
    scan_frame(&luma, width, height, row_stride, decode_pairing_text)
}

/// Like [`scan_pairing_frame`], with a stable reason instead of an English sentence.
#[uniffi::export]
pub fn scan_server_profile_frame(
    luma: Vec<u8>,
    width: u32,
    height: u32,
    row_stride: u32,
) -> Result<Option<ScannedProfile>, MobileQrError> {
    scan_frame(&luma, width, height, row_stride, |text| {
        let profile = profile::decode_profile_text(&text)?;
        scanned_profile(profile).map_err(|_| MobileQrError::InvalidServer)
    })
}

/// Scans one camera frame (Y plane) for the enrollment code of a new phone.
/// Ok(None): no QR code in this frame.
#[uniffi::export]
pub fn scan_enrollment_frame(
    luma: Vec<u8>,
    width: u32,
    height: u32,
    row_stride: u32,
) -> Result<Option<ScannedEnrollment>, MobileQrError> {
    scan_frame(&luma, width, height, row_stride, decode_enrollment_code)
}

/// Reads the first accepted Harw code of a frame. Foreign codes are ignored; the
/// first error counts only when no other code in the frame is valid.
fn scan_frame<T, E: From<MobileQrError>>(
    luma: &[u8],
    width: u32,
    height: u32,
    row_stride: u32,
    read: impl Fn(String) -> Result<T, E>,
) -> Result<Option<T>, E> {
    let (w, h, stride) = (width as usize, height as usize, row_stride as usize);
    if !(1..=4096).contains(&width)
        || !(1..=4096).contains(&height)
        || stride < w
        || luma.len() < (h - 1) * stride + w
    {
        return Err(MobileQrError::InvalidFrame.into());
    }
    let mut img = rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| luma[y * stride + x]);
    let mut first_error = None;
    for grid in img.detect_grids() {
        let Ok((_, text)) = grid.decode() else {
            continue;
        };
        if !text.starts_with("HARW:") {
            continue;
        }
        match read(text) {
            Ok(scanned) => return Ok(Some(scanned)),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

/// Decodes and validates pairing text (e.g. from a pasted code or tests).
#[uniffi::export]
pub fn decode_pairing_text(text: String) -> Result<ScannedProfile, MobileError> {
    scanned_profile(profile::decode_profile_text(&text)?)
}

fn scanned_profile(profile: ServerProfile) -> Result<ScannedProfile, MobileError> {
    let profile = crate::identity::ValidatedProfile::new(profile)?.profile;
    let fingerprint = fingerprint(&profile.server_public_key_hex)?;
    let document_json = serde_json::to_string(&profile).map_err(|error| MobileError::Internal {
        detail: format!("cannot serialize server profile: {error}"),
    })?;
    Ok(ScannedProfile {
        profile,
        fingerprint,
        document_json,
    })
}

pub(crate) fn fingerprint(public_key_hex: &str) -> Result<String, MobileError> {
    let hex = public_key_hex.as_bytes();
    if !hex.len().is_multiple_of(2) {
        return Err(invalid("server public key is not valid hex"));
    }
    let mut key = Vec::with_capacity(hex.len() / 2);
    for pair in hex.chunks_exact(2) {
        let byte = std::str::from_utf8(pair)
            .ok()
            .and_then(|s| u8::from_str_radix(s, 16).ok())
            .ok_or_else(|| invalid("server public key is not valid hex"))?;
        key.push(byte);
    }
    let digest = blake3::hash(&key);
    let groups: Vec<String> = digest.as_bytes()[..16]
        .chunks_exact(2)
        .map(|c| format!("{:02x}{:02x}", c[0], c[1]))
        .collect();
    Ok(groups.join(" "))
}
