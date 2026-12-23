//! A local focus lease is narrower than the server's writer epoch.

pub(super) struct WriterGate {
    writer: Option<u64>,
    replay_through: u64,
    sequence: u64,
    focus: Option<(u64, bool)>,
}

impl WriterGate {
    pub(super) fn new(epoch: u64, replay_through: u64) -> Self {
        Self {
            writer: (epoch != 0).then_some(epoch),
            replay_through,
            sequence: 0,
            focus: None,
        }
    }

    pub(super) fn focus(&mut self, epoch: u64) -> Option<u64> {
        if self.writer != Some(epoch) {
            return None;
        }
        self.sequence = self.sequence.checked_add(1)?;
        self.focus = Some((self.sequence, false));
        Some(self.sequence)
    }

    pub(super) fn replay_through(&self) -> u64 {
        self.replay_through
    }

    pub(super) fn displayed(&mut self, lease: u64, epoch: u64, output_end: u64) -> bool {
        if self.writer != Some(epoch)
            || output_end < self.replay_through
            || !self.focus.is_some_and(|(current, _)| current == lease)
        {
            return false;
        }
        self.focus = Some((lease, true));
        true
    }

    pub(super) fn permits(&self, lease: u64, epoch: u64) -> bool {
        self.writer == Some(epoch) && self.focus == Some((lease, true))
    }

    pub(super) fn blur(&mut self) {
        self.focus = None;
    }

    /// Moves to the writer generation of a renewed connection. The old lease
    /// ends. The sequence continues, so no lease number is ever used twice.
    pub(super) fn renew(&mut self, epoch: u64, replay_through: u64) -> bool {
        if !self.writer.is_some_and(|current| epoch > current) {
            return false;
        }
        self.blur();
        self.writer = Some(epoch);
        self.replay_through = replay_through;
        true
    }

    pub(super) fn retire(&mut self) {
        self.blur();
        self.writer = None;
    }
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
