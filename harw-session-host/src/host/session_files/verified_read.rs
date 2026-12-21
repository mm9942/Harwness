//! A single verified resume index is bounded by the 256 MiB file limit
//! (1024 chunk digests). A replaced file cannot feed unchecked bytes to an
//! existing reader, even if its length and modification time did not change.
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use super::{
    ContentDigest, File, HostError, MAX_SESSION_FILE_BYTES, SESSION_FILE_CHUNK_BYTES,
    SessionFileRef, Sha256, digest_hex, protocol,
};
use sha2::Digest;

pub(super) type Index = Arc<[ContentDigest]>;

fn verified_index(data: &mut File, file: &SessionFileRef) -> Result<Index, HostError> {
    let mut sha = Sha256::new();
    let mut remaining = file.size_bytes;
    let mut entries = Vec::new();
    let mut chunk = vec![0; SESSION_FILE_CHUNK_BYTES];
    data.rewind()?;
    while remaining > 0 {
        let n = remaining.min(SESSION_FILE_CHUNK_BYTES as u64) as usize;
        data.read_exact(&mut chunk[..n])?;
        sha.update(&chunk[..n]);
        entries.push(ContentDigest::of(&chunk[..n]));
        remaining -= n as u64;
    }
    if digest_hex(&sha.finalize()) != file.sha256 {
        return Err(HostError::Storage("session file digest mismatch".into()));
    }
    Ok(entries.into())
}

pub(super) fn verified_bytes(
    data: &mut File,
    file: &SessionFileRef,
    offset: u64,
    cached: Option<Index>,
) -> Result<(Vec<u8>, Index), HostError> {
    if offset > file.size_bytes
        || file.size_bytes > MAX_SESSION_FILE_BYTES
        || data.metadata()?.len() != file.size_bytes
    {
        return Err(protocol("invalid file offset or size"));
    }
    let index = match cached {
        Some(index) => index,
        None => verified_index(data, file)?,
    };
    let block = SESSION_FILE_CHUNK_BYTES as u64;
    let first = offset / block;
    let end = (offset + block).min(file.size_bytes);
    let mut result = Vec::with_capacity((end - offset) as usize);
    if offset < end {
        data.seek(SeekFrom::Start(first * block))?;
        let mut bytes = vec![0; SESSION_FILE_CHUNK_BYTES];
        // Nonaligned offsets can span two canonical chunks.
        for number in first..end.div_ceil(block) {
            let start = number * block;
            let n = (file.size_bytes - start).min(block) as usize;
            data.read_exact(&mut bytes[..n])?;
            if index.get(number as usize) != Some(&ContentDigest::of(&bytes[..n])) {
                return Err(HostError::Storage(
                    "session file changed during download".into(),
                ));
            }
            result.extend_from_slice(
                &bytes[offset.saturating_sub(start) as usize..(end - start).min(block) as usize],
            );
        }
    }
    Ok((result, index))
}
