//! Positions used for catch-up and submit belong to one attached session.

use harw_protocol::Cursor;
use harw_session_client::StreamTracker;

pub(super) struct Replay {
    epoch: u64,
    attachment_head: Cursor,
    head: Cursor,
    delivered: Option<Cursor>,
    ordered: StreamTracker,
}

impl Replay {
    pub(super) fn new(epoch: u64, head: Cursor, replay_from: Cursor) -> Self {
        Self {
            epoch,
            attachment_head: head,
            head: replay_from,
            delivered: None,
            ordered: StreamTracker::new(replay_from),
        }
    }

    pub(super) fn accept(&mut self, cursor: Cursor, identity: &str) -> bool {
        self.ordered.accept_event(&cursor, identity)
    }

    pub(super) fn delivered(&mut self, cursor: Cursor) {
        if cursor.generation != self.attachment_head.generation {
            return;
        }
        self.delivered = Some(self.delivered.map_or(cursor, |current| current.max(cursor)));
        if cursor.is_durably_ahead_of(&self.head) {
            self.head = cursor;
        }
    }

    pub(super) fn expect_head(&self) -> Option<Cursor> {
        (!self.attachment_head.is_durably_ahead_of(&self.head)).then_some(self.head)
    }

    pub(super) fn resume(&self, epoch: u64) -> Option<Cursor> {
        // A restarted host cannot interpret the live ring position of its predecessor.
        if epoch != self.epoch {
            return None;
        }
        self.delivered
    }

    pub(super) fn generation(&self) -> u32 {
        self.attachment_head.generation
    }

    pub(super) fn reattached(&mut self, epoch: u64, head: Cursor, replay_from: Cursor) -> bool {
        let reset = epoch != self.epoch || head.generation != self.generation();
        if reset {
            *self = Self::new(epoch, head, replay_from);
        } else {
            self.attachment_head = head;
        }
        reset
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(generation: u32, durable: u64, live: u32) -> Cursor {
        Cursor {
            generation,
            durable,
            live,
        }
    }

    #[test]
    fn handshake_head_does_not_authorize_steering_past_unrendered_history() {
        let mut replay = Replay::new(1, at(2, 20, 0), at(2, 18, 0));
        assert_eq!(replay.expect_head(), None);
        replay.delivered(at(2, 19, 0));
        assert_eq!(replay.expect_head(), None);
        replay.delivered(at(2, 20, 0));
        assert_eq!(replay.expect_head(), Some(at(2, 20, 0)));
    }

    #[test]
    fn same_source_redial_uses_delivered_position_and_deduplicates_boundary() {
        let mut replay = Replay::new(7, at(2, 2, 0), at(2, 1, 0));
        let boundary = at(2, 2, 0);
        assert!(replay.accept(boundary, "durable item"));
        assert_eq!(replay.resume(7), None);
        replay.delivered(boundary);
        assert_eq!(replay.resume(7), Some(boundary));
        assert!(!replay.reattached(7, at(2, 3, 0), boundary));
        assert_eq!(replay.expect_head(), None);
        assert!(!replay.accept(boundary, "durable item"));
        assert!(replay.accept(boundary, "different event on the same cursor"));
    }

    #[test]
    fn restarted_host_cannot_receive_old_live_position() {
        let mut replay = Replay::new(7, at(2, 2, 0), at(2, 1, 0));
        replay.delivered(at(2, 2, 17));
        assert_eq!(replay.resume(8), None);
        assert!(replay.reattached(8, at(2, 3, 0), at(2, 1, 0)));
        assert_eq!(replay.expect_head(), None);
        assert_eq!(replay.resume(8), None);
    }

    #[test]
    fn rewritten_transcript_does_not_advance_the_prior_generation() {
        let mut replay = Replay::new(5, at(1, 80, 0), at(1, 79, 0));
        replay.delivered(at(0, 100, 0));
        replay.delivered(at(2, 4, 0));
        assert_eq!(replay.resume(5), None);
        assert!(replay.reattached(5, at(2, 4, 0), at(2, 1, 0)));
        assert_eq!(replay.expect_head(), None);
        assert!(replay.accept(at(2, 2, 0), "new generation"));
    }
}
