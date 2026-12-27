//! Optional cache of sealed-owner-approved immutable views. Not durable storage.
use harw_types::ContentDigest;
use std::sync::{Arc, RwLock};

pub(in super::super) struct SnapshotSlot<T> {
    scope: ContentDigest,
    head: RwLock<(u64, Option<Arc<T>>)>,
}

impl<T> SnapshotSlot<T> {
    // Bootstrap generation from the owner, never from a staged candidate.
    pub(in super::super) fn new(scope: ContentDigest, generation: u64) -> Self {
        Self { scope, head: RwLock::new((generation, None)) }
    }

    // Only the background owner may offer an already committed checkpoint.
    pub(in super::super) fn offer(&self, scope: ContentDigest, expected: u64,
                        committed: u64, value: Arc<T>) -> Option<()> {
        if scope != self.scope || expected.checked_add(1)? != committed { return None; }
        let mut head = self.head.try_write().ok()?;
        if head.0 != expected { return None; }
        let old = head.1.replace(value);
        head.0 = committed;
        drop(head);
        drop(old);
        Some(())
    }

    // Background recovery only, under a live owner read gate. Supply the verified
    // current durable head, never a candidate or arbitrary historical snapshot.
    pub(in super::super) fn restore(&self, scope: ContentDigest, current: u64,
                          value: Arc<T>) -> Option<()> {
        if scope != self.scope { return None; }
        let mut head = self.head.try_write().ok()?;
        if current < head.0 || (current == head.0 && head.1.is_some()) { return None; }
        let old = head.1.replace(value);
        head.0 = current;
        drop(head);
        drop(old);
        Some(())
    }

    // Caller obtains this exact fence and generation from the live turn gate.
    // Revalidate the prefix and disclosure separately before every use.
    pub(in super::super) fn try_view(&self, scope: ContentDigest, current: u64) -> Option<Arc<T>> {
        if scope != self.scope { return None; }
        let head = self.head.try_read().ok()?;
        if head.0 != current { return None; }
        head.1.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unavailable_or_competing_head_is_a_miss() {
        let d = ContentDigest::of(b"view");
        let s = SnapshotSlot::new(d, 1);
        assert!(s.offer(d, 1, 2, Arc::new(1)).is_some());
        assert!(s.offer(d, 1, 2, Arc::new(9)).is_none());
        assert_eq!(s.try_view(d, 2).as_deref(), Some(&1));
        assert!(s.try_view(d, 3).is_none());
        assert!(s.try_view(ContentDigest::of(b"revoked"), 2).is_none());
    }

    #[test]
    fn recovery_fills_cold_slot_and_skips_missed_updates() {
        let d = ContentDigest::of(b"view");
        let s = SnapshotSlot::new(d, 3);
        assert!(s.restore(d, 3, Arc::new(3)).is_some());
        assert!(s.restore(d, 3, Arc::new(9)).is_none());
        assert!(s.restore(d, 6, Arc::new(6)).is_some());
        assert!(s.restore(d, 5, Arc::new(5)).is_none());
        assert_eq!(s.try_view(d, 6).as_deref(), Some(&6));
    }

    #[test]
    fn busy_cache_never_required() {
        let d = ContentDigest::of(b"view");
        let s = SnapshotSlot::new(d, 0);
        assert!(s.offer(d, 0, 1, Arc::new(1)).is_some());
        let held = s.head.try_write();
        assert!(held.is_ok());
        assert!(s.try_view(d, 1).is_none());
        drop(held);
        assert!(s.try_view(d, 1).is_some());
    }
}
