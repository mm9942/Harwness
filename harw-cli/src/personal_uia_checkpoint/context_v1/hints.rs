//! One flag per already-authorized partition. Hints contain no data.
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(in super::super) struct HintMailbox(AtomicBool);

impl HintMailbox {
    pub(in super::super) fn signal(&self) {
        self.0.store(true, Ordering::Release);
    }

    // Consume BEFORE reading authoritative heads. Signal again on failure.
    pub(in super::super) fn try_drain(&self) -> bool {
        self.0.swap(false, Ordering::AcqRel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bursts_coalesce() {
        let m = HintMailbox::default();
        m.signal();
        m.signal();
        assert!(m.try_drain());
        assert!(!m.try_drain());
    }

    #[test]
    fn signal_during_reconciliation_is_retained() {
        let m = HintMailbox::default();
        m.signal();
        assert!(m.try_drain());
        m.signal();
        assert!(m.try_drain());
    }
}
