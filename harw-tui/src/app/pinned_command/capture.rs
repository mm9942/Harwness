const MAX_BYTES: usize = 64 * 1024;
const MAX_DISPLAY_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct Capture {
    pub(super) text: String,
    pub(super) offset: u64,
    pub(super) truncated: bool,
    tail: [u8; 3],
    pending: usize,
}

impl Capture {
    pub(super) fn push(&mut self, offset: u64, bytes: &[u8]) -> Result<(), ()> {
        let end = offset.checked_add(bytes.len() as u64).ok_or(())?;
        if offset != self.offset || bytes.is_empty() || end > MAX_BYTES as u64 {
            return Err(());
        }
        self.offset = end;
        if self.truncated {
            return Ok(());
        }

        let mut joined = Vec::with_capacity(self.pending + bytes.len());
        joined.extend_from_slice(&self.tail[..self.pending]);
        joined.extend_from_slice(bytes);
        let suffix = joined
            .utf8_chunks()
            .last()
            .map_or(&[][..], |chunk| chunk.invalid());
        let incomplete =
            std::str::from_utf8(suffix).is_err_and(|error| error.error_len().is_none());
        self.pending = if incomplete { suffix.len() } else { 0 };
        self.tail[..self.pending].copy_from_slice(&suffix[..self.pending]);
        self.append(&crate::sanitize::sanitize_reveal(&String::from_utf8_lossy(
            &joined[..joined.len() - self.pending],
        )));
        Ok(())
    }

    pub(super) fn finish(&mut self) {
        if std::mem::take(&mut self.pending) != 0 && !self.truncated {
            self.append("�");
        }
    }

    fn append(&mut self, text: &str) {
        let room = MAX_DISPLAY_BYTES - self.text.len();
        if text.len() <= room {
            self.text.push_str(text);
            return;
        }

        // Truncate before a complete rendered character or escape marker.
        let mut end = text.floor_char_boundary(room);
        if let Some(marker) = text[..end].rfind('⟨')
            && text[marker..].starts_with("⟨U+")
            && !text[marker..end].contains('⟩')
        {
            end = marker;
        }
        self.text.push_str(&text[..end]);
        self.truncated = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_contiguous_output_including_split_utf8() -> Result<(), ()> {
        let mut capture = Capture::default();
        capture.push(0, b"hello \xe2")?;
        assert_eq!(capture.text, "hello ");
        capture.push(7, b"\x82\xac\n\x1b]52;\x07")?;
        assert_eq!(capture.text, "hello €\n⟨U+001B⟩]52;⟨U+0007⟩");
        assert_eq!(capture.offset, 16);
        Ok(())
    }

    #[test]
    fn rejects_gaps_overlaps_and_bytes_beyond_capture_limit() -> Result<(), ()> {
        let mut capture = Capture::default();
        assert_eq!(capture.push(1, b"x"), Err(()));
        capture.push(0, b"first")?;
        assert_eq!(capture.push(4, b"overlap"), Err(()));
        assert_eq!(capture.push(5, &vec![b'x'; MAX_BYTES]), Err(()));
        assert_eq!(capture.text, "first");
        assert_eq!(capture.offset, 5);
        Ok(())
    }

    #[test]
    fn bounds_sanitized_expansion_and_preserves_wire_offsets() -> Result<(), ()> {
        let mut capture = Capture::default();
        capture.push(0, &vec![b'\x1b'; MAX_BYTES - 1])?;
        assert!(capture.truncated);
        assert!(capture.text.len() <= MAX_DISPLAY_BYTES);
        assert!(capture.text.ends_with('⟩'));
        capture.push((MAX_BYTES - 1) as u64, b"x")?;
        assert_eq!(capture.offset, MAX_BYTES as u64);
        Ok(())
    }

    #[test]
    fn finishes_incomplete_utf8_as_visible_replacement() -> Result<(), ()> {
        let mut capture = Capture::default();
        capture.push(0, b"\xf0\x9f")?;
        assert_eq!(capture.text, "");
        capture.finish();
        assert_eq!(capture.text, "�");
        Ok(())
    }
}
