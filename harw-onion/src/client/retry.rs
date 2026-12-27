//! Deadline and retry policy for establishing an Onion stream.

use std::future::{Future, poll_fn};
use std::task::Poll;
use std::time::Duration;

use arti_client::ErrorKind;
use tokio::time::Instant;

use crate::OnionError;

// Timeout polls its inner future first. After suspension both the timeout
// and a delayed circuit retry may be ready. Fence each poll so the retry
// cannot start on that wake. Keep the timer for work that never wakes us.
async fn run_before<T>(
    deadline: Instant,
    operation: impl Future<Output = Result<T, OnionError>>,
    expired: impl Fn() -> OnionError,
    now: impl Fn() -> Instant,
) -> Result<T, OnionError> {
    let mut operation = std::pin::pin!(operation);
    let guarded = poll_fn(|cx| {
        if now() >= deadline {
            Poll::Ready(Err(expired()))
        } else {
            operation.as_mut().poll(cx)
        }
    });
    tokio::time::timeout_at(deadline, guarded)
        .await
        .map_err(|_| expired())?
}

pub(super) async fn dial_before_deadline<T>(
    deadline: Instant,
    total: Duration,
    bootstrap: impl Future<Output = Result<(), OnionError>>,
    dial: impl Future<Output = Result<T, OnionError>>,
) -> Result<T, OnionError> {
    // Tokio can poll a ready future even when the timer has expired.
    // A queued dial must not start bootstrap after its caller's deadline.
    if Instant::now() >= deadline {
        return Err(OnionError::ConnectTimeout(total));
    }
    run_before(
        deadline,
        bootstrap,
        || OnionError::BootstrapTimeout(total),
        Instant::now,
    )
    .await?;
    run_before(
        deadline,
        dial,
        || OnionError::ConnectTimeout(total),
        Instant::now,
    )
    .await
}

// Unlike dial_with_budgets, this path has two independent stage limits.
// The circuit receives its full allowance only after bootstrap succeeds.
pub(super) async fn dial_separate<T, F: Future<Output = Result<T, OnionError>>>(
    bootstrap_deadline: Instant,
    bootstrap_timeout: Duration,
    dial_timeout: Duration,
    bootstrap: impl Future<Output = Result<(), OnionError>>,
    dial: impl FnOnce(Instant) -> F,
) -> Result<T, OnionError> {
    if dial_timeout.is_zero() {
        return Err(OnionError::ConnectTimeout(dial_timeout));
    }
    run_before(
        bootstrap_deadline,
        bootstrap,
        || OnionError::BootstrapTimeout(bootstrap_timeout),
        Instant::now,
    )
    .await?;
    let deadline = Instant::now() + dial_timeout;
    run_before(
        deadline,
        dial(deadline),
        || OnionError::ConnectTimeout(dial_timeout),
        Instant::now,
    )
    .await
}

// A shared caller deadline can shorten either phase. In particular the
// circuit's fresh-attempt timer must start from the remaining dial time
// after bootstrap, even if an earlier phase finished immediately.
fn remaining_budget(now: Instant, budget: Duration, until: Instant) -> Duration {
    budget.min(until.saturating_duration_since(now))
}

pub(super) fn initial_circuit_budget(now: Instant, deadline: Instant) -> Duration {
    deadline.saturating_duration_since(now) / 2
}

pub(super) async fn dial_with_budgets<T, F: Future<Output = Result<T, OnionError>>>(
    until: Instant,
    bootstrap_timeout: Duration,
    dial_timeout: Duration,
    bootstrap: impl Future<Output = Result<(), OnionError>>,
    dial: impl FnOnce(Instant) -> F,
) -> Result<T, OnionError> {
    let now = Instant::now();
    if now >= until {
        return Err(OnionError::BootstrapTimeout(Duration::ZERO));
    }
    let bootstrap_budget = remaining_budget(now, bootstrap_timeout, until);
    run_before(
        now + bootstrap_budget,
        bootstrap,
        || OnionError::BootstrapTimeout(bootstrap_budget),
        Instant::now,
    )
    .await?;
    let now = Instant::now();
    let budget = remaining_budget(now, dial_timeout, until);
    if budget.is_zero() {
        return Err(OnionError::ConnectTimeout(budget));
    }
    let deadline = now + budget;
    run_before(
        deadline,
        dial(deadline),
        || OnionError::ConnectTimeout(budget),
        Instant::now,
    )
    .await
}

pub(super) fn circuit_retry_delay(kind: ErrorKind) -> Option<Duration> {
    match kind {
        // Onion directory bootstrap and circuit refusals can clear after
        // a short wait. Retry once within the existing dial budget.
        ErrorKind::BootstrapRequired | ErrorKind::CircuitRefused => Some(Duration::from_secs(2)),
        ErrorKind::TorNetworkTimeout
        | ErrorKind::RemoteNetworkTimeout
        | ErrorKind::OnionServiceConnectionFailed => Some(Duration::ZERO),
        _ => None,
    }
}

// None means the caller's absolute deadline closed admission. A single
// poll can complete the first attempt and go straight into the retry.
// The outer timer still bounds work that is already pending.
pub(super) async fn retry_circuit<T, E, F: Future<Output = Result<T, E>>>(
    initial_budget: Duration,
    admitted: impl Fn() -> bool,
    mut connect: impl FnMut(bool) -> F,
    retry_delay: impl FnOnce(&E) -> Option<Duration>,
) -> Option<Result<T, E>> {
    if !admitted() {
        return None;
    }
    match tokio::time::timeout(initial_budget, connect(false)).await {
        Ok(Ok(stream)) => return Some(Ok(stream)),
        Ok(Err(error)) => {
            let Some(delay) = retry_delay(&error) else {
                return Some(Err(error));
            };
            if !delay.is_zero() {
                if !admitted() {
                    return None;
                }
                tokio::time::sleep(delay).await;
            }
        }
        Err(_) => {}
    }
    if !admitted() {
        return None;
    }
    Some(connect(true).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, ready};

    #[test]
    fn isolated_circuit_retry_fits_the_dial_time_after_bootstrap() {
        let start = Instant::now();
        let seconds = Duration::from_secs;
        let until = start + seconds(90);
        // Same budget as the signed Client cutover. A warm client must
        // never spend the unused 240 s bootstrap allowance on a circuit.
        assert_eq!(remaining_budget(start, seconds(240), until), seconds(90));
        for (elapsed, remaining, first) in [(0, 60, 30), (74, 16, 8), (92, 0, 0)] {
            let now = start + seconds(elapsed);
            let budget = remaining_budget(now, seconds(60), until);
            assert_eq!(budget, seconds(remaining));
            assert_eq!(initial_circuit_budget(now, now + budget), seconds(first));
        }
    }

    #[tokio::test]
    async fn separate_stage_deadlines_skip_unusable_dials() -> Result<(), OnionError> {
        let total = Duration::from_secs(30);
        for (deadline, budget) in [
            (Instant::now(), total),
            (Instant::now() + total, Duration::ZERO),
        ] {
            let result = dial_separate::<(), _>(
                deadline,
                total,
                budget,
                async { panic!("unusable stages polled bootstrap") },
                |_| async { panic!("unusable stages polled dial") },
            )
            .await;
            if budget.is_zero() {
                assert!(matches!(result, Err(OnionError::ConnectTimeout(t)) if t.is_zero()));
            } else {
                assert!(matches!(result, Err(OnionError::BootstrapTimeout(t)) if t == total));
            }
        }

        let start = Instant::now();
        let dial_deadline = dial_separate(
            start + total,
            total,
            total * 2,
            ready(Ok(())),
            |until| ready(Ok(until)),
        )
        .await?;
        assert!(dial_deadline >= start + total * 2);
        Ok(())
    }

    #[tokio::test]
    async fn immediate_retry_rechecks_admission_in_the_same_poll() {
        let admitted = std::cell::Cell::new(true);
        let result = retry_circuit(
            Duration::from_secs(30),
            || admitted.get(),
            |fresh| {
                assert!(!fresh, "retry began after the first attempt used the budget");
                admitted.set(false);
                ready(Err::<(), _>(ErrorKind::TorNetworkTimeout))
            },
            |kind| circuit_retry_delay(*kind),
        )
        .await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn resumed_retry_cannot_start_a_fresh_circuit_at_expiry() {
        use std::cell::Cell;

        let total = Duration::from_secs(60);
        let start = Instant::now();
        let deadline = start + total;
        let clock = Cell::new(start);
        let polls = Cell::new(0);
        let attempt = retry_circuit(
            total / 2,
            || clock.get() < deadline,
            |fresh| {
                assert!(!fresh, "started a new circuit after suspension");
                poll_fn(|cx| {
                    polls.set(polls.get() + 1);
                    if polls.get() == 1 {
                        clock.set(deadline);
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    } else {
                        Poll::Ready(Err::<(), _>(OnionError::RelayNetworkUnavailable))
                    }
                })
            },
            |_| Some(Duration::ZERO),
        );
        let result = run_before(
            deadline,
            async { attempt.await.ok_or(OnionError::ConnectTimeout(total))? },
            || OnionError::ConnectTimeout(total),
            || clock.get(),
        )
        .await;
        assert!(matches!(result, Err(OnionError::ConnectTimeout(t)) if t == total));
        assert_eq!(polls.get(), 1);
    }

    #[tokio::test]
    async fn zero_bootstrap_budget_does_not_start_an_isolated_dial() {
        let budget = Duration::from_secs(30);
        let result = dial_with_budgets::<(), _>(
            Instant::now() + budget,
            Duration::ZERO,
            budget,
            async { panic!("zero budget started bootstrap") },
            |_| async { panic!("zero bootstrap budget reached dial") },
        )
        .await;
        assert!(matches!(result, Err(OnionError::BootstrapTimeout(t)) if t.is_zero()));
    }

    #[tokio::test]
    async fn expired_shared_deadline_skips_bootstrap_and_dial() {
        let total = Duration::from_secs(5);
        let result = dial_before_deadline::<()>(
            Instant::now(),
            total,
            async { panic!("expired dial polled bootstrap") },
            async { panic!("expired dial polled connect") },
        )
        .await;
        assert!(matches!(result, Err(OnionError::ConnectTimeout(t)) if t == total));
    }

    #[tokio::test]
    async fn live_shared_deadline_returns_the_stream() -> Result<(), OnionError> {
        let total = Duration::from_secs(30);
        let stream =
            dial_before_deadline(Instant::now() + total, total, ready(Ok(())), ready(Ok(42)))
                .await?;
        assert_eq!(stream, 42);
        Ok(())
    }

    #[tokio::test]
    async fn isolated_dial_keeps_the_callers_deadline_and_skips_expired_work()
    -> Result<(), OnionError> {
        let until = Instant::now() + Duration::from_secs(8);
        let bootstrap = Duration::from_secs(240);
        let dial = Duration::from_secs(60);
        let observed = dial_with_budgets(until, bootstrap, dial, ready(Ok(())), |deadline| {
            ready(Ok(deadline))
        })
        .await?;
        assert_eq!(observed, until);

        let expired = dial_with_budgets::<(), _>(
            Instant::now(),
            bootstrap,
            dial,
            async { panic!("expired operation started bootstrap") },
            |_| pending(),
        )
        .await;
        assert!(matches!(expired, Err(OnionError::BootstrapTimeout(_))));
        let no_dial = dial_with_budgets::<(), _>(
            until,
            bootstrap,
            Duration::ZERO,
            ready(Ok(())),
            |_| async { panic!("exhausted circuit budget started a dial") },
        )
        .await;
        assert!(matches!(no_dial, Err(OnionError::ConnectTimeout(_))));
        Ok(())
    }
}
