use aws_lc_rs::digest::{Context, SHA256};
use harw_protocol::cloud_files::{FileChunk, MAX_CHUNK_BYTES};

use super::{CloudFilesError, Result};

/// One bounded block of a file download.
pub struct CloudFileBlock {
    bytes: Vec<u8>,
    hash: Option<[u8; 32]>,
}

impl CloudFileBlock {
    /// Block bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Whether this block completes a verified file.
    #[must_use]
    pub fn is_final(&self) -> bool {
        self.hash.is_some()
    }

    /// Final SHA-256 of the entire file, when this is its verified last block.
    #[must_use]
    pub fn sha256(&self) -> Option<[u8; 32]> {
        self.hash
    }
}

impl std::fmt::Debug for CloudFileBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudFileBlock")
            .field("length", &self.bytes.len())
            .field("complete", &self.is_final())
            .finish()
    }
}

pub(super) struct Transfer {
    pub(super) size: u64,
    pub(super) offset: u64,
    digest: Option<Context>,
}

impl Transfer {
    pub(super) fn new(size: u64) -> Self {
        Self {
            size,
            offset: 0,
            digest: Some(Context::new(&SHA256)),
        }
    }

    pub(super) fn accept(&mut self, block: FileChunk) -> Result<CloudFileBlock> {
        let end = self
            .offset
            .checked_add(block.bytes.len() as u64)
            .ok_or(CloudFilesError::Integrity)?;
        if block.offset != self.offset
            || block.bytes.len() > MAX_CHUNK_BYTES
            || end > self.size
            || (block.bytes.is_empty() && block.final_sha256.is_none())
            || (block.final_sha256.is_some() && end != self.size)
        {
            return Err(CloudFilesError::Integrity);
        }
        self.digest
            .as_mut()
            .ok_or(CloudFilesError::Integrity)?
            .update(&block.bytes);
        if let Some(expected) = block.final_sha256 {
            if self
                .digest
                .take()
                .ok_or(CloudFilesError::Integrity)?
                .finish()
                .as_ref()
                != expected
            {
                return Err(CloudFilesError::Integrity);
            }
        }
        self.offset = end;
        Ok(CloudFileBlock {
            bytes: block.bytes,
            hash: block.final_sha256,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::digest::digest;

    fn block(offset: u64, bytes: &[u8], final_sha256: Option<[u8; 32]>) -> FileChunk {
        FileChunk {
            offset,
            bytes: bytes.to_vec(),
            final_sha256,
        }
    }

    #[test]
    fn cloud_files_reject_wrong_offset_length_hash_and_oversized_block() {
        let mut stream = Transfer::new(3);
        assert!(stream.accept(block(1, b"a", None)).is_err());
        assert!(stream.accept(block(0, b"abcd", None)).is_err());
        assert!(stream.accept(block(0, b"", None)).is_err());
        assert!(stream.accept(block(0, b"a", Some([0; 32]))).is_err());
        assert!(stream.accept(block(0, b"abc", Some([0; 32]))).is_err());
        let mut oversized = Transfer::new(MAX_CHUNK_BYTES as u64 + 1);
        assert!(
            oversized
                .accept(block(0, &vec![0; MAX_CHUNK_BYTES + 1], None))
                .is_err()
        );
    }

    #[test]
    fn cloud_files_finish_only_with_exact_sha256_of_the_complete_file() -> Result<()> {
        let hash: [u8; 32] = digest(&SHA256, b"abc")
            .as_ref()
            .try_into()
            .map_err(|_| CloudFilesError::Integrity)?;
        let mut stream = Transfer::new(3);
        assert!(!stream.accept(block(0, b"a", None))?.is_final());
        let final_block = stream.accept(block(1, b"bc", Some(hash)))?;
        assert_eq!(final_block.bytes(), b"bc");
        assert_eq!(final_block.sha256(), Some(hash));
        assert!(stream.accept(block(3, b"", Some(hash))).is_err());
        let empty: [u8; 32] = digest(&SHA256, b"")
            .as_ref()
            .try_into()
            .map_err(|_| CloudFilesError::Integrity)?;
        assert!(
            Transfer::new(0)
                .accept(block(0, b"", Some(empty)))?
                .is_final()
        );
        Ok(())
    }
}
