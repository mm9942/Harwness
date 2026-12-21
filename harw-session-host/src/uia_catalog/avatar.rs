//! Single owner-approved, metadata-free still image per exact conversation.
//! No URLs, external lookups, animation or paths from untrusted clients.

use std::{
    io::{self, Read, Write},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Path,
};

use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};
use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath, same_file_at};
use harw_protocol::{
    ImageFormat,
    uia::{MAX_INBOX_AVATAR_BYTES, MAX_INBOX_AVATAR_EDGE},
};
use harw_types::ContentDigest;

use super::{PersonalUiaCatalog, PersonalUiaRecord};
use crate::HostError;

const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
pub const MAX_AVATAR_INPUT_BYTES: usize = 256 * 1024;

/// Sanitized local proposal. Its digest commits the exact reviewed pixels,
/// dimensions and canonical encoding.
pub struct PersonalAvatar(Vec<u8>);

fn invalid() -> HostError {
    HostError::Protocol("invalid personal UIA avatar".into())
}

fn number(value: &[u8]) -> Result<u32, HostError> {
    Ok(u32::from_be_bytes(value.try_into().map_err(|_| invalid())?))
}

fn chunk(out: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) -> Result<(), HostError> {
    let len = u32::try_from(data.len()).map_err(|_| invalid())?;
    out.extend_from_slice(&len.to_be_bytes());
    let start = out.len();
    out.extend_from_slice(name);
    out.extend_from_slice(data);
    let crc = crc32fast::hash(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
    Ok(())
}

impl PersonalAvatar {
    /// Normalize one bounded, 8-bit, non-interlaced RGB or RGBA PNG.
    ///
    /// # Errors
    /// Malformed, animated, overly large or unsupported images are refused.
    pub fn from_png(bytes: &[u8]) -> Result<Self, HostError> {
        if bytes.len() > MAX_AVATAR_INPUT_BYTES || !bytes.starts_with(SIGNATURE) {
            return Err(invalid());
        }
        let sanitized = harw_media::sanitize(bytes, ImageFormat::Png).map_err(|_| invalid())?;
        let mut input = sanitized.get(8..).ok_or_else(invalid)?;
        let mut header = None;
        let mut compressed = Vec::new();
        let mut chunks = 0_u16;
        loop {
            chunks = chunks.checked_add(1).ok_or_else(invalid)?;
            if chunks > 512 || input.len() < 12 {
                return Err(invalid());
            }
            let length = usize::try_from(number(&input[..4])?).map_err(|_| invalid())?;
            if length > input.len() - 12 {
                return Err(invalid());
            }
            let body = &input[8..8 + length];
            if number(&input[8 + length..12 + length])? != crc32fast::hash(&input[4..8 + length]) {
                return Err(invalid());
            }
            match &input[4..8] {
                b"IHDR"
                    if chunks == 1 && length == 13 && matches!(&body[8..], [8, 2 | 6, 0, 0, 0]) =>
                {
                    header = Some(body);
                }
                b"IDAT" if header.is_some() => compressed.extend_from_slice(body),
                b"IEND" if length == 0 && !compressed.is_empty() => break,
                // Exclude animations and transparency that would change the
                // interpretation of the pixels if their ancillary chunks vanished.
                b"acTL" | b"fcTL" | b"fdAT" | b"tRNS" => return Err(invalid()),
                b"PLTE" => {} // Optional palette is immaterial for truecolor.
                kind if kind[0].is_ascii_lowercase() => {}
                _ => return Err(invalid()),
            }
            input = &input[12 + length..];
        }
        let header = header.ok_or_else(invalid)?;
        let width = number(&header[..4])?;
        let height = number(&header[4..8])?;
        if !(1..=MAX_INBOX_AVATAR_EDGE).contains(&width)
            || !(1..=MAX_INBOX_AVATAR_EDGE).contains(&height)
        {
            return Err(invalid());
        }
        // Exactly one bounded zlib member. One slack byte distinguishes
        // exact stream end from a filled output buffer or expansion attack.
        let stride = 1 + width as usize * if header[9] == 6 { 4 } else { 3 };
        let expected = height as usize * stride;
        let mut pixels = vec![0_u8; expected + 1];
        let mut stream = Decompress::new(true);
        if stream
            .decompress(&compressed, &mut pixels, FlushDecompress::Finish)
            .map_err(|_| invalid())?
            != Status::StreamEnd
            || stream.total_in() != compressed.len() as u64
            || stream.total_out() != expected as u64
            || pixels[..expected]
                .chunks_exact(stride)
                .any(|line| line[0] > 4)
        {
            return Err(invalid());
        }
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&pixels[..expected])?;
        let data = encoder.finish()?;
        let mut out = SIGNATURE.to_vec();
        chunk(&mut out, b"IHDR", header)?;
        chunk(&mut out, b"IDAT", &data)?;
        chunk(&mut out, b"IEND", &[])?;
        if out.len() > MAX_INBOX_AVATAR_BYTES {
            return Err(invalid());
        }
        Ok(Self(out))
    }

    #[must_use]
    pub fn digest(&self) -> ContentDigest {
        ContentDigest::of(&self.0)
    }

    #[must_use]
    pub fn size(&self) -> usize {
        self.0.len()
    }
}

pub(crate) fn scope(record: &PersonalUiaRecord) -> Result<ContentDigest, HostError> {
    let key = serde_json::to_vec(&(
        "harw.inbox.scope.v1",
        &record.instance,
        &record.canonical_session,
    ))
    .map_err(|_| HostError::Revoked)?;
    Ok(ContentDigest::of(&key))
}

impl PersonalUiaCatalog {
    /// Get the exact owner review state. Version zero denotes an absent entry.
    ///
    /// # Errors
    /// Rejects stale catalog state or an untrusted file.
    pub fn avatar_state(
        &self,
        record: &PersonalUiaRecord,
    ) -> Result<(u64, Option<ContentDigest>), HostError> {
        self.with_exact_records(&[record], || self.avatar_stamp(record))
    }

    pub(crate) fn avatar_stamp(
        &self,
        record: &PersonalUiaRecord,
    ) -> Result<(u64, Option<ContentDigest>), HostError> {
        let (revision, bytes) = self.avatar_bytes(record)?;
        Ok((revision, bytes.as_deref().map(ContentDigest::of)))
    }

    pub(crate) fn avatar_bytes(
        &self,
        record: &PersonalUiaRecord,
    ) -> Result<(u64, Option<Vec<u8>>), HostError> {
        let name = format!(".avatar-{}", scope(record)?);
        let path = Path::new(&name);
        let dir = self.directory.as_fd();
        let file = match open_beneath(dir, path, OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((0, None)),
            Err(error) => return Err(error.into()),
        };
        ensure_private_regular(&file)?;
        let meta = file.metadata()?;
        if meta.nlink() != 1
            || meta.len() < 8
            || meta.len() > MAX_INBOX_AVATAR_BYTES as u64 + 8
            || !same_file_at(dir, path, &file)?
        {
            return Err(HostError::Revoked);
        }
        let mut bytes = Vec::new();
        file.take(meta.len() + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != meta.len() {
            return Err(HostError::Revoked);
        }
        let revision = u64::from_be_bytes(bytes[..8].try_into().map_err(|_| invalid())?);
        if revision == 0 {
            return Err(HostError::Revoked);
        }
        Ok((revision, (bytes.len() > 8).then(|| bytes.split_off(8))))
    }

    /// Replace the reviewed artifact under the same exclusive catalog lock
    /// used by delivery checks. The caller must hold live local Owner authority.
    ///
    /// # Errors
    /// A concurrent record, avatar, permission or durability failure refuses
    /// confirmation. Inspect the new state before attempting another edit.
    pub fn set_avatar(
        &self,
        record: &PersonalUiaRecord,
        expected: (u64, Option<ContentDigest>),
        proposed: Option<&PersonalAvatar>,
    ) -> Result<u64, HostError> {
        let _lock = self.lock(true)?;
        record.require_active()?;
        if self.read(&record.instance)?.as_ref() != Some(record)
            || self.avatar_stamp(record)? != expected
        {
            return Err(HostError::Revoked);
        }
        let revision = expected.0.checked_add(1).ok_or(HostError::Revoked)?;
        let mut bytes = revision.to_be_bytes().to_vec();
        if let Some(image) = proposed {
            bytes.extend_from_slice(&image.0);
        }
        self.write_entry(&format!(".avatar-{}", scope(record)?), &bytes)?;
        Ok(revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, payload: &[u8]) -> Result<Vec<u8>, HostError> {
        let mut header = width.to_be_bytes().to_vec();
        header.extend_from_slice(&[0, 0, 0, 1, 8, 2, 0, 0, 0]);
        let mut image = SIGNATURE.to_vec();
        chunk(&mut image, b"IHDR", &header)?;
        chunk(&mut image, b"tEXt", b"secret")?;
        chunk(&mut image, b"iCCP", b"secret")?;
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(payload)?;
        chunk(&mut image, b"IDAT", &encoder.finish()?)?;
        chunk(&mut image, b"IEND", &[])?;
        image.extend_from_slice(b"trailing secret");
        Ok(image)
    }

    #[test]
    fn avatar_has_a_strict_decoded_size_and_never_retains_metadata() -> Result<(), HostError> {
        let avatar = PersonalAvatar::from_png(&image(1, &[0, 1, 2, 3])?)?;
        assert!(!avatar.0.windows(6).any(|part| part == b"secret"));
        assert_eq!(
            PersonalAvatar::from_png(&avatar.0)?.digest(),
            avatar.digest()
        );
        assert!(PersonalAvatar::from_png(&image(129, &[0; 388])?).is_err());
        assert!(PersonalAvatar::from_png(&image(1, &[0; 1024])?).is_err());
        assert!(PersonalAvatar::from_png(&image(1, &[5; 4])?).is_err());
        assert!(PersonalAvatar::from_png(b"https://example.org/avatar.png").is_err());
        Ok(())
    }
}
