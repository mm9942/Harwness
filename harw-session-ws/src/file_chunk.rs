//! Cloud Files binary pull response. The request ID binds a bounded binary
//! message to one outstanding pull on the same authenticated WebSocket.

use harw_protocol::cloud_files::{FileChunk, MAX_CHUNK_BYTES};
use tokio_tungstenite::tungstenite::Message;

use crate::codec::CodecError;

const MAGIC: &[u8; 4] = b"HCF1";
pub(crate) const MAX_ID: usize = 128;

pub(crate) fn encode(id: &str, chunk: &FileChunk) -> Result<Message, CodecError> {
    if id.is_empty() || id.len() > MAX_ID || chunk.bytes.len() > MAX_CHUNK_BYTES {
        return Err(CodecError::TooBig);
    }
    if chunk.bytes.is_empty() && chunk.final_sha256.is_none() {
        return Err(CodecError::Malformed(
            "empty non-final Cloud Files chunk".into(),
        ));
    }
    let length = u8::try_from(id.len()).map_err(|_| CodecError::TooBig)?;
    let mut data = Vec::with_capacity(46 + id.len() + chunk.bytes.len());
    data.extend_from_slice(MAGIC);
    data.push(length);
    data.extend_from_slice(id.as_bytes());
    data.extend_from_slice(&chunk.offset.to_be_bytes());
    data.push(u8::from(chunk.final_sha256.is_some()));
    if let Some(digest) = chunk.final_sha256 {
        data.extend_from_slice(&digest);
    }
    data.extend_from_slice(&chunk.bytes);
    Ok(Message::Binary(data.into()))
}

/// Decodes exactly one bounded response, rejecting malformed headers and
/// empty non-final chunks. The caller must independently correlate the ID.
pub fn decode(data: &[u8]) -> Result<(String, FileChunk), CodecError> {
    fn bad() -> CodecError {
        CodecError::Malformed("invalid Cloud Files chunk".into())
    }
    let header = data.strip_prefix(MAGIC).ok_or_else(bad)?;
    let (&id_len, rest) = header.split_first().ok_or_else(bad)?;
    if id_len == 0 || usize::from(id_len) > MAX_ID {
        return Err(bad());
    }
    let (id, rest) = rest.split_at_checked(usize::from(id_len)).ok_or_else(bad)?;
    let id = std::str::from_utf8(id).map_err(|_| bad())?;
    let (offset, rest) = rest.split_at_checked(8).ok_or_else(bad)?;
    let offset = u64::from_be_bytes(offset.try_into().map_err(|_| bad())?);
    let (flag, rest) = rest.split_first().ok_or_else(bad)?;
    let (final_sha256, bytes) = match flag {
        0 if !rest.is_empty() => (None, rest),
        1 => {
            let (digest, bytes) = rest.split_at_checked(32).ok_or_else(bad)?;
            (Some(digest.try_into().map_err(|_| bad())?), bytes)
        }
        _ => return Err(bad()),
    };
    if bytes.len() > MAX_CHUNK_BYTES {
        return Err(CodecError::TooBig);
    }
    Ok((
        id.to_owned(),
        FileChunk {
            offset,
            bytes: bytes.to_vec(),
            final_sha256,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_chunks_have_strict_size_and_integrity_framing()
    -> Result<(), Box<dyn std::error::Error>> {
        for chunk in [
            FileChunk {
                offset: 0,
                bytes: vec![128; MAX_CHUNK_BYTES],
                final_sha256: None,
            },
            FileChunk {
                offset: 123,
                bytes: vec![],
                final_sha256: Some([7; 32]),
            },
        ] {
            let Message::Binary(data) = encode("c12", &chunk)? else {
                return Err("expected a binary frame".into());
            };
            assert_eq!(decode(&data)?, ("c12".into(), chunk));
            for len in 0..16 {
                assert!(decode(&data[..len]).is_err());
            }
        }
        assert!(decode(b"HCF1\x01c\0\0\0\0\0\0\0\0\x01missing").is_err());
        assert!(
            encode(
                "c",
                &FileChunk {
                    offset: 0,
                    bytes: vec![0; MAX_CHUNK_BYTES + 1],
                    final_sha256: None,
                }
            )
            .is_err()
        );
        Ok(())
    }
}
