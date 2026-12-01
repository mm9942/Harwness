//! Byte-offset validation for a single live attachment.

use harw_protocol::terminal::TerminalFrameError;

pub(super) fn consumed(start: u64, sent_end: u64, next: u64) -> Result<usize, TerminalFrameError> {
    if next <= start || next > sent_end {
        return Err(TerminalFrameError::UnexpectedOffset);
    }
    usize::try_from(next - start).map_err(|_| TerminalFrameError::OffsetOverflow)
}

pub(super) fn gap(cursor: u64, from: u64, to: u64) -> Result<u64, TerminalFrameError> {
    if from != cursor || to <= from {
        return Err(TerminalFrameError::UnexpectedOffset);
    }
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_acknowledgment_advances_only_the_consumed_prefix() {
        assert_eq!(consumed(10, 20, 14), Ok(4));
        assert_eq!(consumed(10, 20, 20), Ok(10));
        for invalid in [9, 10, 21] {
            assert_eq!(
                consumed(10, 20, invalid),
                Err(TerminalFrameError::UnexpectedOffset)
            );
        }
    }

    #[test]
    fn a_gap_must_start_at_the_current_output_cursor_and_advance_it() {
        assert_eq!(gap(15, 15, 20), Ok(20));
        for (from, to) in [(14, 20), (16, 20), (15, 15), (15, 14)] {
            assert_eq!(gap(15, from, to), Err(TerminalFrameError::UnexpectedOffset));
        }
    }
}
