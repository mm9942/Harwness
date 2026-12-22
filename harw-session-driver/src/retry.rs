//! Announces provider rate-limit waits of a running leg as live events.
//!
//! The core only offers an observer that is read, not a callback, so the leg
//! pump asks it at a short interval. The announcement carries the wait time
//! and nothing else: no provider name, account or response content.

use std::sync::Arc;
use std::time::{Duration, Instant};

use harw_core::model::ModelRetryProgress;
use harw_session_host::driver::{DriverEvent, EventSink};

/// How often a running leg looks for a rate-limit wait.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// A long wait is repeated at this interval: the frame is live-only, so a
/// client that attaches during the wait learns of it from the repetition.
const REFRESH_INTERVAL: Duration = Duration::from_secs(10);

/// Rate-limit announcements of one leg.
pub(crate) struct RetryNotices {
    progress: ModelRetryProgress,
    /// When the last wait was announced and how long it still had to run.
    announced: Option<(Instant, Duration)>,
}

impl RetryNotices {
    pub(crate) fn new(progress: ModelRetryProgress) -> Self {
        Self {
            progress,
            announced: None,
        }
    }

    /// Announce a new, extended or long-running wait, or its end.
    pub(crate) fn poll(&mut self, sink: &Arc<dyn EventSink>) {
        let Some(remaining) = self.progress.remaining() else {
            self.clear(sink);
            return;
        };
        if let Some((at, announced)) = self.announced {
            let elapsed = at.elapsed();
            // A later retry time than announced is the next wait.
            let known = remaining <= announced.saturating_sub(elapsed) + POLL_INTERVAL;
            if known && elapsed < REFRESH_INTERVAL {
                return;
            }
        }
        self.announced = Some((Instant::now(), remaining));
        sink.emit(DriverEvent::RateLimit {
            retry_after_ms: Some(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX)),
        });
    }

    /// Withdraw an announced wait; silent when none is announced.
    pub(crate) fn clear(&mut self, sink: &Arc<dyn EventSink>) {
        if self.announced.take().is_some() {
            sink.emit(DriverEvent::RateLimit {
                retry_after_ms: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use harw_core::model::begin_rate_limit_wait;

    use super::*;

    #[derive(Default)]
    struct Waits(Mutex<Vec<Option<u64>>>);

    impl EventSink for Waits {
        fn emit(&self, event: DriverEvent) {
            if let (DriverEvent::RateLimit { retry_after_ms }, Ok(mut waits)) =
                (event, self.0.lock())
            {
                waits.push(retry_after_ms);
            }
        }
    }

    impl Waits {
        fn seen(&self) -> Vec<Option<u64>> {
            self.0
                .lock()
                .map_or_else(|_| Vec::new(), |waits| waits.clone())
        }
    }

    #[tokio::test]
    async fn each_wait_is_announced_once_and_withdrawn_when_it_ends() {
        let progress = ModelRetryProgress::default();
        let mut notices = RetryNotices::new(progress.clone());
        let waits = Arc::new(Waits::default());
        let sink: Arc<dyn EventSink> = waits.clone();
        notices.poll(&sink);
        assert!(waits.seen().is_empty());

        progress
            .observe(async {
                let first = begin_rate_limit_wait(Duration::from_secs(20));
                notices.poll(&sink);
                notices.poll(&sink);
                assert!(
                    matches!(waits.seen().as_slice(), [Some(ms)] if (15_000..=20_000).contains(ms))
                );
                // The next attempt is limited again before anyone looked.
                drop(first);
                let _second = begin_rate_limit_wait(Duration::from_secs(60));
                notices.poll(&sink);
                assert!(
                    matches!(waits.seen().as_slice(), [_, Some(ms)] if (55_000..=60_000).contains(ms))
                );
            })
            .await;
        notices.poll(&sink);
        notices.poll(&sink);
        assert_eq!(waits.seen().len(), 3);
        assert_eq!(waits.seen().last(), Some(&None));
    }

    #[tokio::test]
    async fn a_long_wait_is_repeated_and_a_due_retry_stays_distinct_from_none() {
        let progress = ModelRetryProgress::default();
        let mut notices = RetryNotices::new(progress.clone());
        let waits = Arc::new(Waits::default());
        let sink: Arc<dyn EventSink> = waits.clone();
        progress
            .observe(async {
                let _wait = begin_rate_limit_wait(Duration::ZERO);
                notices.poll(&sink);
                assert_eq!(waits.seen(), [Some(0)]);
                notices.announced = Instant::now()
                    .checked_sub(REFRESH_INTERVAL)
                    .map(|at| (at, Duration::ZERO));
                notices.poll(&sink);
            })
            .await;
        assert_eq!(waits.seen(), [Some(0), Some(0)]);
        notices.clear(&sink);
        notices.clear(&sink);
        assert_eq!(waits.seen(), [Some(0), Some(0), None]);
    }
}
