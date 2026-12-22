//! Parts of a transfer, sealed under a key of that transfer alone.

use std::fmt;

use chacha20poly1305::{AeadInOut, KeyInit, XChaCha20Poly1305, XNonce};
use harw_protocol::cloud_files_v2::{TransferKey, TransferManifest, part_count, part_len};
use harw_types::ContentDigest;
use zeroize::Zeroizing;

use crate::derive_key;

const MANIFEST: &[u8] = b"harw:cloud-files:transfer-manifest:v1\0";
const PART_KEY: &[u8] = b"harw:cloud-files:part-key:v1\0";
const PART: &[u8] = b"harw:cloud-files:part:v1\0";
const NONCE_BYTES: usize = 24;
const TAG_BYTES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PartError {
    /// A manifest, size, index or length outside the transfer.
    #[error("invalid transfer part")]
    Invalid,
    #[error("transfer part refused")]
    Refused,
    #[error("no random data available")]
    Random,
}

/// Working copy of a transfer's content key, wiped when dropped.
pub struct ContentKey(Zeroizing<[u8; 32]>);

impl ContentKey {
    pub fn generate() -> Result<Self, PartError> {
        let mut key = Zeroizing::new([0_u8; 32]);
        getrandom::fill(key.as_mut_slice()).map_err(|_| PartError::Random)?;
        Ok(Self(key))
    }

    #[must_use]
    pub fn from_transfer_key(key: &TransferKey) -> Self {
        Self(Zeroizing::new(*key.as_bytes()))
    }

    /// The form that travels inside a sealed record. It is not wiped by itself.
    #[must_use]
    pub fn to_transfer_key(&self) -> TransferKey {
        TransferKey::new(*self.0)
    }
}

/// BLAKE3 of the canonical manifest: every part belongs to exactly one file,
/// revision, size and transfer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PartBinding([u8; 32]);

hide_content!(ContentKey, PartBinding);

impl PartBinding {
    pub fn from_manifest(manifest: &TransferManifest) -> Result<Self, PartError> {
        if !manifest.is_valid() {
            return Err(PartError::Invalid);
        }
        let mut bytes = MANIFEST.to_vec();
        for text in [
            &manifest.transfer_id,
            &manifest.origin.export,
            &manifest.origin.path,
            &manifest.revision,
        ] {
            let len = u32::try_from(text.len()).map_err(|_| PartError::Invalid)?;
            bytes.extend_from_slice(&len.to_be_bytes());
            bytes.extend_from_slice(text.as_bytes());
        }
        bytes.extend_from_slice(&manifest.size.to_be_bytes());
        bytes.extend_from_slice(&manifest.part_size.to_be_bytes());
        bytes.extend_from_slice(&manifest.parts.to_be_bytes());
        Ok(Self(*ContentDigest::of(&bytes).as_bytes()))
    }

    /// The binding as the target of an upload receives it.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Seals and opens the parts of one transfer.
pub struct PartSeal {
    cipher: XChaCha20Poly1305,
    binding: PartBinding,
    size: u64,
    part_size: u32,
    total: u32,
}

impl fmt::Debug for PartSeal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PartSeal")
            .field("total", &self.total)
            .finish_non_exhaustive()
    }
}

impl PartSeal {
    pub fn new(
        content: &ContentKey,
        binding: &PartBinding,
        size: u64,
        part_size: u32,
    ) -> Result<Self, PartError> {
        let total = part_count(size, part_size).ok_or(PartError::Invalid)?;
        let key = derive_key(&binding.0, &content.0, &[PART_KEY]).ok_or(PartError::Invalid)?;
        Ok(Self {
            cipher: XChaCha20Poly1305::new_from_slice(key.as_slice())
                .map_err(|_| PartError::Invalid)?,
            binding: *binding,
            size,
            part_size,
            total,
        })
    }

    /// Returns `nonce | ciphertext | tag`.
    ///
    /// The nonce is random and never the index: the same part may be sealed
    /// again, and a local program may have changed the file without a new
    /// revision, which would put different content under a repeated nonce.
    pub fn seal_part(&self, index: u32, plain: &[u8]) -> Result<Vec<u8>, PartError> {
        let clear_len = self.clear_len(index)?;
        if u32::try_from(plain.len()).ok() != Some(clear_len) {
            return Err(PartError::Invalid);
        }
        let mut nonce = [0; NONCE_BYTES];
        getrandom::fill(&mut nonce).map_err(|_| PartError::Random)?;
        let mut sealed = Vec::with_capacity(NONCE_BYTES + plain.len() + TAG_BYTES);
        sealed.extend_from_slice(&nonce);
        sealed.extend_from_slice(plain);
        let tag = self
            .cipher
            .encrypt_inout_detached(
                &XNonce::from(nonce),
                &self.aad(index, clear_len),
                (&mut sealed[NONCE_BYTES..]).into(),
            )
            .map_err(|_| PartError::Refused)?;
        sealed.extend_from_slice(tag.as_slice());
        Ok(sealed)
    }

    pub fn open_part(&self, index: u32, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, PartError> {
        let clear_len = self.clear_len(index)?;
        let (nonce, body) = sealed
            .split_first_chunk::<NONCE_BYTES>()
            .ok_or(PartError::Invalid)?;
        let body_len = body.len().checked_sub(TAG_BYTES);
        if body_len.and_then(|len| u32::try_from(len).ok()) != Some(clear_len) {
            return Err(PartError::Invalid);
        }
        let mut clear = Zeroizing::new(body.to_vec());
        self.cipher
            .decrypt_in_place(
                &XNonce::from(*nonce),
                &self.aad(index, clear_len),
                &mut *clear,
            )
            .map_err(|_| PartError::Refused)?;
        Ok(clear)
    }

    fn clear_len(&self, index: u32) -> Result<u32, PartError> {
        part_len(self.size, self.part_size, index).ok_or(PartError::Invalid)
    }

    fn aad(&self, index: u32, clear_len: u32) -> Vec<u8> {
        [
            PART,
            &self.binding.0,
            &index.to_be_bytes(),
            &self.total.to_be_bytes(),
            &clear_len.to_be_bytes(),
        ]
        .concat()
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::cloud_files_v2::FileOrigin;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const PART_SIZE: u32 = 65536;

    fn manifest(transfer_id: &str) -> TransferManifest {
        TransferManifest {
            transfer_id: transfer_id.into(),
            origin: FileOrigin {
                export: "home".into(),
                path: "docs/a.txt".into(),
            },
            revision: "r-1".into(),
            size: 65537,
            part_size: PART_SIZE,
            parts: 2,
        }
    }

    fn seal(transfer_id: &str, size: u64) -> TestResult<PartSeal> {
        let content = ContentKey::from_transfer_key(&TransferKey::new([5; 32]));
        let binding = PartBinding::from_manifest(&manifest(transfer_id))?;
        Ok(PartSeal::new(&content, &binding, size, PART_SIZE)?)
    }

    #[test]
    fn canonical_manifest_has_a_fixed_binding() -> TestResult {
        let binding = PartBinding::from_manifest(&manifest("t-1"))?;
        assert_eq!(
            ContentDigest::of(b"").to_string().len(),
            2 * binding.as_bytes().len()
        );
        let text: String = binding
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            text,
            "97b1bee1698c7499f81a62c98e5bdf0c0da9e589a51e604042e4936ce47b1402"
        );
        assert!(PartBinding::from_bytes(*binding.as_bytes()) == binding);
        let mut wrong_total = manifest("t-1");
        wrong_total.parts = 3;
        assert_eq!(
            PartBinding::from_manifest(&wrong_total).err(),
            Some(PartError::Invalid)
        );
        assert_eq!(format!("{binding:?}"), "PartBinding(..)");
        Ok(())
    }

    #[test]
    fn a_part_sealed_twice_differs_and_both_open() -> TestResult {
        let seal = seal("t-1", 65537)?;
        let plain = vec![7; 65536];
        let first = seal.seal_part(0, &plain)?;
        let second = seal.seal_part(0, &plain)?;
        assert_ne!(first, second);
        assert_eq!(first.len(), 24 + 65536 + 16);
        assert_eq!(*seal.open_part(0, &first)?, plain);
        assert_eq!(*seal.open_part(0, &second)?, plain);
        let last = seal.seal_part(1, b"z")?;
        assert_eq!(seal.open_part(1, &last)?.as_slice(), b"z");
        Ok(())
    }

    #[test]
    fn swapped_part_transfer_total_and_size_are_refused() -> TestResult {
        let plain = vec![7; 65536];
        let three = seal("t-1", 3 * 65536)?;
        let part = three.seal_part(0, &plain)?;
        assert_eq!(three.open_part(1, &part).err(), Some(PartError::Refused));
        // Same content and key, but another transfer.
        let other = seal("t-2", 3 * 65536)?;
        assert_eq!(other.open_part(0, &part).err(), Some(PartError::Refused));
        // Same binding, but another number of parts.
        let four = seal("t-1", 4 * 65536)?;
        assert_eq!(four.open_part(0, &part).err(), Some(PartError::Refused));
        let mut changed = part.clone();
        changed[30] ^= 1;
        assert_eq!(three.open_part(0, &changed).err(), Some(PartError::Refused));
        Ok(())
    }

    #[test]
    fn only_the_last_part_may_be_shorter() -> TestResult {
        let seal = seal("t-1", 65537)?;
        for (index, len) in [(0, 65535), (0, 65537), (1, 0), (1, 2), (2, 1)] {
            assert_eq!(
                seal.seal_part(index, &vec![0; len]).err(),
                Some(PartError::Invalid)
            );
            assert_eq!(
                seal.open_part(index, &vec![0; 24 + len + 16]).err(),
                Some(PartError::Invalid)
            );
        }
        assert_eq!(seal.open_part(1, &[0; 24]).err(), Some(PartError::Invalid));
        Ok(())
    }

    #[test]
    fn an_empty_file_has_no_part() -> TestResult {
        let seal = seal("t-1", 0)?;
        assert_eq!(seal.seal_part(0, b"").err(), Some(PartError::Invalid));
        assert_eq!(
            seal.open_part(0, &[0; 40]).err(),
            Some(PartError::Invalid)
        );
        Ok(())
    }

    #[test]
    fn keys_are_random_and_hidden() -> TestResult {
        let key = ContentKey::generate()?;
        assert!(key.to_transfer_key() != ContentKey::generate()?.to_transfer_key());
        assert!(ContentKey::from_transfer_key(&key.to_transfer_key()).0 == key.0);
        assert_eq!(format!("{key:?}"), "ContentKey(..)");
        Ok(())
    }
}
