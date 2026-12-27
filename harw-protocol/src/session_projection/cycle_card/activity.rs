//! Exact in-memory counts for a complete, host-authorized receipt set.
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Interaction,
    AcceptedHandoff,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub id: u64,
    pub source: u64,
    pub target: u64,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Counts {
    pub interactions: usize,
    pub accepted_handoffs: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Activity {
    pub total: Counts,
    pub unseen: Option<Counts>,
}

#[derive(Default)]
pub struct Tracker {
    last: Option<(u128, u64)>,
    attempts: BTreeSet<u64>,
    edges: BTreeMap<u64, Receipt>,
    seen: Counts,
    total: Counts,
}

impl Tracker {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Unique receipts in stable ID order. IDs do not imply time order.
    pub(super) fn links(&self) -> impl Iterator<Item = Receipt> + '_ {
        self.edges.values().copied()
    }

    /// Acknowledge only what was actually displayed.
    pub fn seen(&mut self, visit: u128, revision: u64) {
        if self.last == Some((visit, revision)) {
            self.seen = self.total;
        }
    }

    /// Call in accepted delivery order. On any incomplete or inconsistent
    /// read clear the baseline. A revision belongs to this receipt stream.
    pub fn observe(
        &mut self,
        visit: u128,
        revision: u64,
        attempts: &[u64],
        complete: Option<&[Receipt]>,
    ) -> Option<Activity> {
        let result = complete.and_then(|rows| self.reduce(visit, revision, attempts, rows));
        if result.is_none() {
            self.clear();
        }
        result
    }

    fn reduce(
        &mut self,
        visit: u128,
        revision: u64,
        attempts: &[u64],
        rows: &[Receipt],
    ) -> Option<Activity> {
        if rows.len() > 4096 || attempts.len() > 200 {
            return None;
        }
        let visible: BTreeSet<_> = attempts.iter().copied().collect();
        if visible.len() != attempts.len() {
            return None;
        }
        let mut edges = BTreeMap::new();
        let mut total = Counts::default();
        for row in rows {
            if !visible.contains(&row.source) || !visible.contains(&row.target) {
                return None;
            }
            if let Some(old) = edges.insert(row.id, *row) {
                if old != *row {
                    return None;
                }
                continue;
            }
            match row.kind {
                Kind::Interaction => total.interactions += 1,
                Kind::AcceptedHandoff => total.accepted_handoffs += 1,
            }
        }
        let mut comparable = false;
        if let Some((scope, previous)) = self.last
            && scope == visit
        {
            if revision < previous
                || (previous == revision && (self.edges != edges || self.attempts != visible))
            {
                return None;
            }
            comparable = self.attempts == visible
                && revision - previous <= 1
                && self.edges.iter().all(|(id, row)| edges.get(id) == Some(row));
            if self.attempts == visible && revision - previous <= 1 && !comparable {
                return None;
            }
        }
        if !comparable {
            self.seen = total;
        }
        let unseen = comparable.then(|| Counts {
            interactions: total.interactions - self.seen.interactions,
            accepted_handoffs: total.accepted_handoffs - self.seen.accepted_handoffs,
        });
        self.last = Some((visit, revision));
        self.attempts = visible;
        self.edges = edges;
        self.total = total;
        Some(Activity { total, unseen })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: Receipt = Receipt { id: 8, source: 1, target: 2, kind: Kind::Interaction };
    const B: Receipt = Receipt { id: 9, kind: Kind::AcceptedHandoff, ..A };

    #[test]
    fn replay_and_old_ack_cannot_change_unseen_counts() {
        let mut t = Tracker::default();
        let ids = &[1, 2];
        assert!(t.observe(4, 1, ids, Some(&[])).is_some());
        assert!(t.observe(4, 2, ids, Some(&[A])).is_some());
        t.seen(4, 1);
        let both = Counts { interactions: 1, accepted_handoffs: 1 };
        for _ in 0..2 {
            assert_eq!(t.observe(4, 3, ids, Some(&[B, A, B])), Some(Activity {
                total: both, unseen: Some(both),
            }));
        }
        t.seen(4, 3);
        assert_eq!(t.observe(4, 3, ids, Some(&[A, B])).and_then(|a| a.unseen),
            Some(Counts::default()));
    }

    #[test]
    fn no_delta_across_gap_or_visit() {
        let mut t = Tracker::default();
        for (v, r) in [(1, 2), (1, 4), (2, 5)] {
            assert_eq!(t.observe(v, r, &[1, 2], Some(&[A])).map(|a| a.unseen), Some(None));
        }
    }

    #[test]
    fn rejects_missing_conflicting_and_hidden_receipts() {
        let mut t = Tracker::default();
        assert_eq!(t.observe(1, 1, &[1, 2], None), None);
        assert_eq!(t.observe(1, 1, &[1], Some(&[A])), None);
        assert_eq!(t.observe(1, 1, &[1, 2], Some(&[A, Receipt { id: 8, ..B }])), None);
        assert!(t.observe(1, 1, &[1, 2], Some(&[A])).is_some());
        assert_eq!(t.observe(1, 2, &[1, 2], Some(&[B])), None);
    }
}
