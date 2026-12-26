//! Deadline and retry policy for establishing an Onion stream.

use std::future::Future;
use std::time::Duration;

use arti_client::ErrorKind;
use tokio::time::Instant;

use crate::OnionError;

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
    tokio::time::timeout_at(deadline, bootstrap)
        .await
        .map_err(|_| OnionError::BootstrapTimeout(total))??;
    if Instant::now() >= deadline {
        return Err(OnionError::ConnectTimeout(total));
    }
    tokio::time::timeout_at(deadline, dial)
        .await
        .map_err(|_| OnionError::ConnectTimeout(total))?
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
    tokio::time::timeout_at(now + bootstrap_budget, bootstrap)
        .await
        .map_err(|_| OnionError::BootstrapTimeout(bootstrap_budget))??;
    let now = Instant::now();
    let budget = remaining_budget(now, dial_timeout, until);
    if budget.is_zero() {
        return Err(OnionError::ConnectTimeout(budget));
    }
    let deadline = now + budget;
    tokio::time::timeout_at(deadline, dial(deadline))
        .await
        .map_err(|_| OnionError::ConnectTimeout(budget))?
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

pub(super) async fn retry_circuit<T, E, F: Future<Output = Result<T, E>>>(
    initial_budget: Duration,
    mut connect: impl FnMut(bool) -> F,
    retry_delay: impl FnOnce(&E) -> Option<Duration>,
) -> Result<T, E> {
    match tokio::time::timeout(initial_budget, connect(false)).await {
        Ok(Ok(stream)) => return Ok(stream),
        Ok(Err(error)) => {
            let Some(delay) = retry_delay(&error) else {
                return Err(error);
            };
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
        Err(_) => {}
    }
    connect(true).await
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
