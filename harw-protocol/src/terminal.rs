//! Draft terminal vocabulary. No transport route or feature is advertised yet.
//! Identity and authority come from the authenticated connection, never these frames.
//! Binary I/O framing belongs to the later transport adapter; this module owns
//! bounded dimensions and monotonic byte offsets only.

use serde::{Deserialize, Serialize};

/// Proposed feature identifier; do not advertise until admission is wired.
pub const TERMINAL_FEATURE: &str = "terminal_v1";
/// Maximum decoded bytes in a single input/output block.
pub const MAX_TERMINAL_BLOCK_BYTES: usize = 16 * 1024;
/// Maximum rows or columns of the virtual terminal.
pub const MAX_TERMINAL_DIMENSION: u16 = 512;

/// Untrusted requested terminal dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSize {
    pub rows: u16,
    pub cols: u16,
}

/// A validation refusal, not an authorization decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalFrameError {
    InvalidSize,
    InvalidBlock,
    UnexpectedOffset,
    OffsetOverflow,
}

impl TerminalSize {
    /// Validate dimensions before allocating an emulator or resizing a PTY.
    ///
    /// # Errors
    /// Zero or excessive dimensions are rejected.
    pub fn validate(self) -> Result<Self, TerminalFrameError> {
        if self.rows == 0
            || self.cols == 0
            || self.rows > MAX_TERMINAL_DIMENSION
            || self.cols > MAX_TERMINAL_DIMENSION
        {
            return Err(TerminalFrameError::InvalidSize);
        }
        Ok(self)
    }
}

/// Validate a decoded binary block against the receiver's expected offset.
/// Does not mutate state; advance only after the actual write/accept succeeds.
///
/// # Errors
/// Rejects empty/oversized blocks, gaps, replays and integer overflow.
pub fn next_block_offset(
    expected: u64,
    offset: u64,
    len: usize,
) -> Result<u64, TerminalFrameError> {
    if len == 0 || len > MAX_TERMINAL_BLOCK_BYTES {
        return Err(TerminalFrameError::InvalidBlock);
    }
    if expected != offset {
        return Err(TerminalFrameError::UnexpectedOffset);
    }
    let len = u64::try_from(len).map_err(|_| TerminalFrameError::OffsetOverflow)?;
    offset.checked_add(len).ok_or(TerminalFrameError::OffsetOverflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dimensions_are_bounded() {
        let valid = TerminalSize { rows: 24, cols: 80 };
        assert_eq!(valid.validate(), Ok(valid));
        for invalid in [
            TerminalSize { rows: 0, cols: 80 },
            TerminalSize { rows: 24, cols: 0 },
            TerminalSize { rows: 513, cols: 80 },
            TerminalSize { rows: 24, cols: 513 },
        ] {
            assert_eq!(invalid.validate(), Err(TerminalFrameError::InvalidSize));
        }
    }

    #[test]
    fn stream_offsets_reject_replay_gap_and_overflow() {
        assert_eq!(next_block_offset(10, 10, 8), Ok(18));
        assert_eq!(
            next_block_offset(18, 10, 8),
            Err(TerminalFrameError::UnexpectedOffset)
        );
        assert_eq!(
            next_block_offset(18, 19, 8),
            Err(TerminalFrameError::UnexpectedOffset)
        );
        assert_eq!(
            next_block_offset(u64::MAX, u64::MAX, 1),
            Err(TerminalFrameError::OffsetOverflow)
        );
        for len in [0, MAX_TERMINAL_BLOCK_BYTES + 1] {
            assert_eq!(
                next_block_offset(0, 0, len),
                Err(TerminalFrameError::InvalidBlock)
            );
        }
    }

    #[test]
    fn wire_size_refuses_identity_fields() {
        assert!(serde_json::from_str::<TerminalSize>(
            r#"{"rows":24,"cols":80,"uid":0}"#
        ).is_err());
    }
}
