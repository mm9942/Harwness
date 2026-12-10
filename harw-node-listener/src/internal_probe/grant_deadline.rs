use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::{Instant, sleep_until};

/// Observe the configured wall deadline once per mount. Live authority
/// expires on either clock, so a wall-clock rollback cannot extend a grant.
pub(super) struct GrantDeadline {
    unix_ms: u64,
    monotonic: Instant,
    observed_at: Instant,
    wall_offset_ms: AtomicU64,
}

impl GrantDeadline {
    pub(super) fn observe(unix_ms: u64) -> Self {
        let observed_at = Instant::now();
        Self::at_mount(unix_ms, now_ms(), observed_at)
    }

    fn at_mount(unix_ms: u64, wall_now: Option<u64>, instant: Instant) -> Self {
        let monotonic = wall_now
            .and_then(|now| instant.checked_add(Duration::from_millis(unix_ms.saturating_sub(now))))
            .unwrap_or(instant);
        Self {
            unix_ms,
            monotonic,
            observed_at: instant,
            wall_offset_ms: AtomicU64::new(wall_now.unwrap_or_default()),
        }
    }

    pub(super) fn is_live(&self) -> bool {
        self.is_live_at(now_ms(), Instant::now())
    }

    fn is_live_at(&self, wall_now: Option<u64>, instant: Instant) -> bool {
        instant < self.monotonic
            && self
                .effective_time_at(wall_now, instant)
                .is_some_and(|now| now < self.unix_ms)
    }

    /// Use monotonic elapsed time for per-frame retention as well as the
    /// grant itself. An observed forward adjustment advances this timeline.
    pub(super) fn effective_time(&self) -> Option<u64> {
        self.effective_time_at(now_ms(), Instant::now())
    }

    fn effective_time_at(&self, wall_now: Option<u64>, instant: Instant) -> Option<u64> {
        let wall_now = wall_now?;
        let elapsed = u64::try_from(
            instant
                .saturating_duration_since(self.observed_at)
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let observed_offset = wall_now.saturating_sub(elapsed);
        let prior = self
            .wall_offset_ms
            .fetch_max(observed_offset, Ordering::AcqRel);
        Some(prior.max(observed_offset).saturating_add(elapsed))
    }

    pub(super) async fn until_next_check(&self, interval: Duration) {
        sleep_until(self.no_later_than(Instant::now() + interval)).await;
    }

    pub(super) fn no_later_than(&self, deadline: Instant) -> Instant {
        self.monotonic.min(deadline)
    }
}

fn now_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_clock_can_end_an_observed_grant() {
        let start = Instant::now();
        let grant = GrantDeadline::at_mount(1_000, Some(900), start);
        assert!(grant.is_live_at(Some(850), start + Duration::from_millis(99)));
        assert!(!grant.is_live_at(Some(850), start + Duration::from_millis(100)));
        assert!(!grant.is_live_at(Some(1_000), start));
        assert!(!grant.is_live_at(None, start));
        assert!(!GrantDeadline::at_mount(1_000, None, start).is_live_at(Some(900), start));
    }

    #[test]
    fn frame_time_keeps_advancing_after_a_wall_clock_rollback() {
        let start = Instant::now();
        let grant = GrantDeadline::at_mount(2_000, Some(1_000), start);
        assert_eq!(
            grant.effective_time_at(Some(1_120), start + Duration::from_millis(20)),
            Some(1_120)
        );
        assert_eq!(
            grant.effective_time_at(Some(900), start + Duration::from_millis(30)),
            Some(1_130)
        );
    }
}
