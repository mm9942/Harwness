//! Preserve incomplete UTF-8 at command block boundaries before inert rendering.

use harwness_sdk::operator_command_text;

#[derive(Default)]
pub(super) struct OutputText {
    tail: [u8; 3],
    pending: usize,
}

impl OutputText {
    pub(super) fn push(&mut self, bytes: &[u8]) -> String {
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
        operator_command_text(&joined[..joined.len() - self.pending])
    }

    pub(super) fn finish(&mut self) -> String {
        let pending = std::mem::take(&mut self.pending);
        operator_command_text(&self.tail[..pending])
    }
}

#[cfg(test)]
mod tests;
