//! Age and traffic budget of one node connection. The state is passive: it
//! tells the owner when a freshly authenticated successor is due and when the
//! connection must end. It never dials, moves or resends anything itself.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use harw_session_ws::limits::RenewalLimits;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::BackoffPolicy;

/// Pause after a failed successor before the next attempt.
const RETRY: BackoffPolicy = BackoffPolicy {
    initial: Duration::from_secs(5),
    max: Duration::from_secs(300),
    jitter_permille: 200,
};

/// Bound for configured delays, so no value can overflow the clock.
const LONGEST: Duration = Duration::from_secs(365 * 24 * 60 * 60);

pub(crate) struct Renewal {
    soft_at: Instant,
    soft_bytes: u64,
    hard_at: Instant,
    hard_bytes: u64,
    /// Application bytes of both directions.
    traffic: AtomicU64,
    /// Latched at the soft limit.
    due: CancellationToken,
    /// Latched at the hard byte limit.
    exhausted: CancellationToken,
    /// Failed attempts and the time before which no new one starts.
    retry: Mutex<(u32, Option<Instant>)>,
    entropy: u64,
}

impl Renewal {
    pub(crate) fn new(limits: RenewalLimits) -> Self {
        // The per-process hasher seed only spreads the schedule of many
        // connections. It protects nothing.
        Self::with_entropy(limits, RandomState::new().build_hasher().finish())
    }

    fn with_entropy(limits: RenewalLimits, entropy: u64) -> Self {
        let jitter_permille = limits.jitter_permille.min(1000);
        let soft = BackoffPolicy {
            initial: limits.renew_after,
            max: limits.renew_after,
            jitter_permille,
        }
        .delay(0, entropy)
        .unwrap_or(limits.renew_after);
        // The same fraction as above: span * entropy / 2^64.
        let span = u128::from(limits.renew_bytes) * u128::from(jitter_permille) / 1000;
        let reduction = u64::try_from((span * u128::from(entropy)) >> 64).unwrap_or(u64::MAX);
        let soft_bytes = limits.renew_bytes.saturating_sub(reduction);
        let now = Instant::now();
        Self {
            soft_at: now + soft.min(LONGEST),
            soft_bytes,
            hard_at: now + limits.max_age.max(soft).min(LONGEST),
            hard_bytes: limits.max_bytes.max(soft_bytes),
            traffic: AtomicU64::new(0),
            due: CancellationToken::new(),
            exhausted: CancellationToken::new(),
            retry: Mutex::new((0, None)),
            entropy,
        }
    }

    /// Count application bytes of either direction.
    pub(crate) fn record(&self, bytes: u64) {
        let previous = self
            .traffic
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
                Some(total.saturating_add(bytes))
            })
            .unwrap_or_else(|total| total);
        let total = previous.saturating_add(bytes);
        if total >= self.soft_bytes {
            self.due.cancel();
        }
        if total >= self.hard_bytes {
            self.exhausted.cancel();
        }
    }

    /// Resolves at the hard limit. Only the connection supervisor runs this;
    /// it also latches the time-based soft limit on the way.
    pub(crate) async fn expired(&self) {
        tokio::select! {
            () = self.due.cancelled() => {}
            () = sleep_until(self.soft_at) => self.due.cancel(),
        }
        tokio::select! {
            () = self.exhausted.cancelled() => {}
            () = sleep_until(self.hard_at) => {}
        }
    }

    /// The soft limit was reached and no retry pause is running.
    pub(crate) fn is_due(&self) -> bool {
        self.due.is_cancelled() && self.paused_until().is_none()
    }

    /// Record a failed successor and pause before the next one.
    pub(crate) fn failed(&self) {
        let mut retry = self.lock_retry();
        let delay = RETRY.delay(retry.0, self.entropy).unwrap_or(RETRY.max);
        *retry = (retry.0.saturating_add(1), Some(Instant::now() + delay));
    }

    /// Wait until [`Self::is_due`]. Cancel-safe: the whole schedule is stored.
    pub(crate) async fn wait(&self) {
        loop {
            self.due.cancelled().await;
            match self.paused_until() {
                Some(retry_at) => sleep_until(retry_at).await,
                None => return,
            }
        }
    }

    fn paused_until(&self) -> Option<Instant> {
        self.lock_retry().1.filter(|at| *at > Instant::now())
    }

    fn lock_retry(&self) -> MutexGuard<'_, (u32, Option<Instant>)> {
        self.retry.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: RenewalLimits = RenewalLimits::DEFAULT;

    #[tokio::test(start_paused = true)]
    async fn jitter_only_shortens_the_soft_limits_by_a_bounded_part() {
        let now = Instant::now();
        for entropy in [0, u64::MAX] {
            let renewal = Renewal::with_entropy(LIMITS, entropy);
            let soft = renewal.soft_at - now;
            assert!(soft <= LIMITS.renew_after);
            assert!(soft >= LIMITS.renew_after * 9 / 10);
            assert!(renewal.soft_bytes <= LIMITS.renew_bytes);
            assert!(renewal.soft_bytes >= LIMITS.renew_bytes / 10 * 9);
            assert_eq!(renewal.hard_at - now, LIMITS.max_age);
            assert_eq!(renewal.hard_bytes, LIMITS.max_bytes);
        }
        assert_eq!(
            Renewal::with_entropy(LIMITS, 0).soft_bytes,
            LIMITS.renew_bytes
        );
        assert!(Renewal::with_entropy(LIMITS, u64::MAX).soft_bytes < LIMITS.renew_bytes);
    }

    #[tokio::test(start_paused = true)]
    async fn soft_limit_is_reached_by_bytes() {
        let renewal = Renewal::with_entropy(LIMITS, 0);
        renewal.record(LIMITS.renew_bytes - 1);
        assert!(!renewal.is_due());
        renewal.record(1);
        assert!(renewal.is_due());
        assert!(!renewal.exhausted.is_cancelled());
        renewal.wait().await;
    }

    #[tokio::test(start_paused = true)]
    async fn soft_limit_is_reached_by_time_before_the_hard_limit() {
        let renewal = Renewal::with_entropy(LIMITS, 0);
        let opened = Instant::now();
        tokio::select! {
            biased;
            () = renewal.expired() => panic!("the hard limit must follow the soft limit"),
            () = renewal.wait() => {}
        }
        assert!(renewal.is_due());
        assert!(opened.elapsed() >= LIMITS.renew_after);
        assert!(opened.elapsed() < LIMITS.max_age);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_attempts_back_off_within_a_bound() {
        let renewal = Renewal::with_entropy(LIMITS, 0);
        renewal.record(LIMITS.renew_bytes);
        for _ in 0..40 {
            assert!(renewal.is_due());
            renewal.failed();
            assert!(!renewal.is_due());
            let failed = Instant::now();
            renewal.wait().await;
            assert!(failed.elapsed() >= Duration::from_secs(4));
            assert!(failed.elapsed() <= Duration::from_secs(301));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hard_limit_ends_by_time_and_by_bytes() {
        let opened = Instant::now();
        Renewal::with_entropy(LIMITS, u64::MAX).expired().await;
        assert!(opened.elapsed() >= LIMITS.max_age);

        let renewal = Renewal::with_entropy(LIMITS, 0);
        let opened = Instant::now();
        renewal.record(LIMITS.max_bytes);
        renewal.expired().await;
        assert!(opened.elapsed() < LIMITS.renew_after);
        assert!(renewal.is_due());
    }
}
