//! Counters of the dialling side per channel family. They carry numbers and
//! failure classes only, never a key, peer, locator or diagnostic text.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use harw_protocol::channel::ChannelFamily;

use super::{ChannelManager, ConnectCancellation, ConnectFailureKind, Entry, ReusableChannel};

/// Operator view of one channel family since the manager was created.
/// Operations are never queued in the manager, so it has no pending bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelFamilyStatus {
    pub family: ChannelFamily,
    /// Live connections, including superseded ones that holders still use.
    pub open: usize,
    /// Running negotiations of first connections and successors.
    pub pending: usize,
    /// Dials repeated within one negotiation.
    pub retries: u64,
    /// Failed negotiations by class. A cancelled one is not a refusal. A first
    /// connection whose last caller gives up at its deadline normally ends as
    /// cancelled, so `Timeout` is a lower bound, not the number of all expired
    /// attempts.
    pub refusals: Vec<(ConnectFailureKind, u64)>,
}

#[derive(Default)]
pub(super) struct FamilyCounters {
    pub(super) retries: Arc<AtomicU64>,
    refusals: Vec<(ConnectFailureKind, u64)>,
}

impl FamilyCounters {
    pub(super) fn refused(&mut self, kind: ConnectFailureKind) {
        if kind == ConnectFailureKind::Cancelled {
            return;
        }
        match self.refusals.iter_mut().find(|(known, _)| *known == kind) {
            Some((_, count)) => *count = count.saturating_add(1),
            None => self.refusals.push((kind, 1)),
        }
    }
}

/// Count every call of `dial` after its first one.
pub(super) fn counted<F, Fut>(
    dial: F,
    retries: Arc<AtomicU64>,
) -> impl Fn(ConnectCancellation) -> Fut + Send + 'static
where
    F: Fn(ConnectCancellation) -> Fut + Send + 'static,
    Fut: Future + Send + 'static,
{
    let repeated = AtomicBool::new(false);
    move |cancellation| {
        if repeated.swap(true, Ordering::Relaxed) {
            retries.fetch_add(1, Ordering::Relaxed);
        }
        dial(cancellation)
    }
}

impl<T: ReusableChannel> ChannelManager<T> {
    /// One row for every family with a retained row, a draining connection or
    /// a recorded attempt. A family without a row was never used here.
    #[must_use]
    pub fn status(&self) -> Vec<ChannelFamilyStatus> {
        let state = self.0.lock();
        let mut rows: HashMap<ChannelFamily, ChannelFamilyStatus> = state
            .families
            .iter()
            .map(|(family, counters)| {
                let mut row = empty(*family);
                row.retries = counters.retries.load(Ordering::Relaxed);
                row.refusals.clone_from(&counters.refusals);
                (*family, row)
            })
            .collect();
        for (key, entry) in &state.entries {
            let row = rows.entry(key.family).or_insert_with(|| empty(key.family));
            row.open += usize::from(
                matches!(entry, Entry::Ready(connection, _) if connection.ended().is_none()),
            );
            row.pending += usize::from(entry.running().is_some());
        }
        for (key, connection) in &state.draining {
            if connection.strong_count() > 0 {
                rows.entry(key.family)
                    .or_insert_with(|| empty(key.family))
                    .open += 1;
            }
        }
        rows.into_values().collect()
    }
}

fn empty(family: ChannelFamily) -> ChannelFamilyStatus {
    ChannelFamilyStatus {
        family,
        open: 0,
        pending: 0,
        retries: 0,
        refusals: Vec::new(),
    }
}
