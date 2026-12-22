//! Binary Cloud Files messages. The request ID binds a bounded binary message
//! to one outstanding request on the same authenticated WebSocket.
//!
//! - `HCF1`: the response to one v1 pull, from the host only.
//! - `HCF2`: one opaque sealed frame of `cloud_files.v2`, in both directions.
//!   The transport correlates it and never looks inside.

use harw_protocol::cloud_files::{FileChunk, MAX_CHUNK_BYTES};
use harw_protocol::cloud_files_v2::{
    FileWireError, SealedFileFrame, decode_file_frame, encode_file_frame,
};
use tokio_tungstenite::tungstenite::Message;

use crate::codec::CodecError;

const MAGIC: &[u8; 4] = b"HCF1";
const SEALED_MAGIC: &[u8; 4] = b"HCF2";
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

/// Tells a sealed frame apart from a v1 chunk. It does not validate it.
#[must_use]
pub fn is_sealed(data: &[u8]) -> bool {
    data.starts_with(SEALED_MAGIC)
}

/// Encodes one sealed frame, a request or its answer, as a binary message.
pub fn encode_sealed(id: &str, frame: &SealedFileFrame) -> Result<Message, CodecError> {
    let data = encode_file_frame(id, frame).map_err(sealed_error)?;
    Ok(Message::Binary(data.into()))
}

/// Decodes exactly one bounded sealed frame. The caller must independently
/// correlate the ID.
pub fn decode_sealed(data: &[u8]) -> Result<(String, SealedFileFrame), CodecError> {
    decode_file_frame(data).map_err(sealed_error)
}

fn sealed_error(error: FileWireError) -> CodecError {
    match error {
        FileWireError::TooBig => CodecError::TooBig,
        FileWireError::Invalid => CodecError::Malformed("invalid sealed file frame".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::DEFAULT_MAX_MESSAGE_BYTES;
    use harw_protocol::cloud_files_v2::MAX_SEALED_FILE_FRAME;

    #[test]
    fn sealed_frames_round_trip_and_never_mix_with_v1_chunks()
    -> Result<(), Box<dyn std::error::Error>> {
        let frame = SealedFileFrame::new(vec![4, 0, 255])?;
        let Message::Binary(sealed) = encode_sealed("c12", &frame)? else {
            return Err("expected a binary frame".into());
        };
        assert!(is_sealed(&sealed));
        assert_eq!(decode_sealed(&sealed)?, ("c12".into(), frame.clone()));
        assert!(matches!(decode(&sealed), Err(CodecError::Malformed(_))));

        let chunk = FileChunk {
            offset: 0,
            bytes: vec![1],
            final_sha256: None,
        };
        let Message::Binary(chunk) = encode("c12", &chunk)? else {
            return Err("expected a binary frame".into());
        };
        assert!(!is_sealed(&chunk));
        for bad in [&chunk[..], b"", b"HCF2", b"HCF2\x01c", b"HCF2\x00x"] {
            assert!(matches!(decode_sealed(bad), Err(CodecError::Malformed(_))));
        }
        assert!(matches!(
            encode_sealed("", &frame),
            Err(CodecError::Malformed(_))
        ));
        Ok(())
    }

    #[test]
    fn the_largest_sealed_frame_fits_one_message_and_a_larger_one_is_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let frame = SealedFileFrame::new(vec![7; MAX_SEALED_FILE_FRAME])?;
        let Message::Binary(data) = encode_sealed(&"x".repeat(MAX_ID), &frame)? else {
            return Err("expected a binary frame".into());
        };
        assert!(data.len() <= DEFAULT_MAX_MESSAGE_BYTES);
        let mut oversized = data.to_vec();
        oversized.push(7);
        assert_eq!(decode_sealed(&oversized), Err(CodecError::TooBig));
        Ok(())
    }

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
