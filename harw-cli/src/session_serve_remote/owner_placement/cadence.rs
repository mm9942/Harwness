//! Independent, staggered heartbeats for the fixed set of Owner assignments.
//! A slow local validation must not delay a different session's next report.

use std::future::{Future, poll_fn};
use std::task::Poll;

use harw_cloud_gateway::owner_placement::OwnerPlacementLookupError;
use tokio::sync::watch;
use tokio::task::{AbortHandle, Id, JoinSet};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at};

use super::{MAX_ASSIGNMENTS, REPORT_PERIOD};

struct Slot<T> {
    assignment: T,
    timer: Interval,
    pending: Option<Id>,
}

/// Coarse, non-private class of an unconfirmed report. It never carries
/// addresses, identifiers or error text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReportFailure {
    LocalCheck,
    Connect,
    Timeout,
    Refused,
    Protocol,
    Configuration,
    Unknown,
}

impl ReportFailure {
    fn label(self) -> &'static str {
        match self {
            Self::LocalCheck => "local_check",
            Self::Connect => "connect",
            Self::Timeout => "timeout",
            Self::Refused => "refused",
            Self::Protocol => "protocol",
            Self::Configuration => "configuration",
            Self::Unknown => "unknown",
        }
    }
}

/// Result of one report attempt, reduced to what may be logged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ReportOutcome(Result<(), ReportFailure>);

impl From<bool> for ReportOutcome {
    fn from(confirmed: bool) -> Self {
        // A bare `false` names no cause.
        Self(if confirmed {
            Ok(())
        } else {
            Err(ReportFailure::Unknown)
        })
    }
}

/// `None` means the local check refused, before any dial or before the POST.
impl From<Option<Result<(), OwnerPlacementLookupError>>> for ReportOutcome {
    fn from(attempt: Option<Result<(), OwnerPlacementLookupError>>) -> Self {
        Self(match attempt {
            None => Err(ReportFailure::LocalCheck),
            Some(Ok(())) => Ok(()),
            Some(Err(error)) => Err(match error {
                OwnerPlacementLookupError::Unavailable => ReportFailure::Connect,
                OwnerPlacementLookupError::Deadline => ReportFailure::Timeout,
                OwnerPlacementLookupError::Denied => ReportFailure::Refused,
                OwnerPlacementLookupError::WrongProtocol => ReportFailure::Protocol,
                OwnerPlacementLookupError::Configuration => ReportFailure::Configuration,
            }),
        })
    }
}

/// Report transitions only. The Hub remains authoritative for current status.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReportTransition {
    /// Carries the class of the failure that opened the gap.
    Missing(ReportFailure),
    Confirmed,
}

struct ReportHealth {
    awaiting_confirmation: Vec<bool>,
    outage: bool,
}

impl ReportHealth {
    fn new(count: usize) -> Self {
        Self {
            awaiting_confirmation: vec![true; count],
            outage: false,
        }
    }

    fn record(&mut self, index: usize, outcome: ReportOutcome) -> Option<ReportTransition> {
        let waiting = self.awaiting_confirmation.get_mut(index)?;
        let confirmed = outcome.0.is_ok();
        // Only the opening failure is reported. A later class change within
        // the same gap stays silent, or mixed assignments would flood the log.
        if let Err(failure) = outcome.0
            && !self.outage
        {
            // Require a new confirmation for *every* assignment after a gap.
            self.awaiting_confirmation.fill(true);
            self.outage = true;
            return Some(ReportTransition::Missing(failure));
        }
        let newly_confirmed = *waiting && confirmed;
        *waiting = !confirmed;
        if newly_confirmed && !self.awaiting_confirmation.contains(&true) {
            self.outage = false;
            return Some(ReportTransition::Confirmed);
        }
        None
    }
}

pub(super) fn active(listener: &AbortHandle, stop: &watch::Receiver<bool>) -> bool {
    !listener.is_finished() && !*stop.borrow() && stop.has_changed().is_ok()
}

async fn next_due<T>(slots: &mut [Slot<T>]) -> usize {
    poll_fn(|cx| {
        match slots
            .iter_mut()
            .position(|slot| slot.timer.poll_tick(cx).is_ready())
        {
            Some(index) => Poll::Ready(index),
            None => Poll::Pending,
        }
    })
    .await
}

pub(super) async fn run<T, F, Attempt>(
    assignments: Vec<T>,
    listener: AbortHandle,
    mut stop: watch::Receiver<bool>,
    attempt: F,
) where
    T: Clone,
    F: Fn(T, AbortHandle, watch::Receiver<bool>) -> Attempt,
    Attempt: Future<Output: Into<ReportOutcome>> + Send + 'static,
{
    if assignments.is_empty() || assignments.len() > MAX_ASSIGNMENTS {
        return;
    }
    let start = Instant::now();
    let spacing = REPORT_PERIOD / MAX_ASSIGNMENTS as u32;
    let mut slots: Vec<_> = assignments
        .into_iter()
        .enumerate()
        .map(|(index, assignment)| {
            let mut timer = interval_at(start + spacing * index as u32, REPORT_PERIOD);
            timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
            Slot {
                assignment,
                timer,
                pending: None,
            }
        })
        .collect();
    let mut health = ReportHealth::new(slots.len());
    let mut work = JoinSet::<ReportOutcome>::new();
    loop {
        // Dropping the JoinSet cancels every in-flight report on shutdown.
        let (index, outcome) = tokio::select! {
            biased;
            // Consume the watch reference before select enters another arm.
            _ = async { let _ = stop.wait_for(|stop| *stop).await; } => return,
            Some(result) = work.join_next_with_id(), if !work.is_empty() => {
                let (id, outcome) = match result {
                    Ok((id, outcome)) => (id, outcome),
                    Err(error) => (error.id(), ReportOutcome(Err(ReportFailure::Unknown))),
                };
                let Some((index, slot)) = slots.iter_mut().enumerate()
                    .find(|(_, slot)| slot.pending == Some(id))
                else {
                    return;
                };
                slot.pending = None;
                (index, outcome)
            },
            index = next_due(&mut slots) => {
                if !active(&listener, &stop) {
                    return;
                }
                let Some(slot) = slots.get_mut(index) else { return };
                if slot.pending.is_none() {
                    let report = attempt(slot.assignment.clone(), listener.clone(), stop.clone());
                    slot.pending = Some(work.spawn(async move { report.await.into() }).id());
                    continue;
                }
                // The previous attempt is still running. Consume this tick
                // without a duplicate send or a catch-up queue.
                (index, ReportOutcome(Err(ReportFailure::Timeout)))
            }
        };
        if !active(&listener, &stop) {
            return;
        }
        match health.record(index, outcome) {
            Some(ReportTransition::Missing(failure)) => tracing::warn!(
                target: "harw::owner_status",
                parent: None,
                reason = failure.label(),
                "Owner Hub report confirmation unavailable"
            ),
            Some(ReportTransition::Confirmed) => tracing::info!(
                target: "harw::owner_status",
                parent: None,
                "Owner Hub confirmed all assigned reports"
            ),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::{Notify, mpsc};
    use tokio::time::{advance, timeout};

    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};

    type Events = mpsc::UnboundedReceiver<(usize, Instant)>;

    async fn next_report(events: &mut Events) -> TestResult<(usize, Instant)> {
        let event = timeout(REPORT_PERIOD + Duration::from_secs(1), events.recv())
            .await
            .map_err(ctx("next report deadline"))?;
        some_or(event, "report event")
    }

    #[tokio::test(start_paused = true)]
    async fn one_to_four_assignments_keep_their_own_ten_second_phase() -> TestResult {
        for count in 1..=4 {
            let listener = tokio::spawn(pending::<()>());
            let (stop, receiver) = watch::channel(false);
            let (events, mut observed) = mpsc::unbounded_channel();
            let start = Instant::now();
            let reporter = tokio::spawn(run(
                (0..count).collect(),
                listener.abort_handle(),
                receiver,
                move |index, _, _| {
                    let events = events.clone();
                    async move { events.send((index, Instant::now())).is_ok() }
                },
            ));
            for round in 0..3 {
                for index in 0..count {
                    let (actual, sent) = next_report(&mut observed).await?;
                    assert_eq!(actual, index);
                    let expected = Duration::from_secs(round * 10)
                        + Duration::from_millis(index as u64 * 2_500);
                    assert!(
                        sent.duration_since(start).abs_diff(expected) <= Duration::from_millis(2)
                    );
                }
            }
            stop.send(true).map_err(ctx("stop reporter"))?;
            timeout(Duration::from_secs(1), reporter)
                .await
                .map_err(ctx("reporter stop deadline"))?
                .map_err(ctx("reporter task"))?;
            listener.abort();
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_check_skips_only_its_own_tick_and_never_overlaps() -> TestResult {
        let listener = tokio::spawn(pending::<()>());
        let (stop, receiver) = watch::channel(false);
        let (events, mut observed) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let blocked = Arc::clone(&release);
        let start = Instant::now();
        let reporter = tokio::spawn(run(
            vec![0, 1, 2, 3],
            listener.abort_handle(),
            receiver,
            move |index, _, _| {
                let events = events.clone();
                let blocked = Arc::clone(&blocked);
                async move {
                    let sent = events.send((index, Instant::now())).is_ok();
                    if index == 0 {
                        blocked.notified().await;
                    }
                    sent
                }
            },
        ));
        // Session zero is still in its first local check at t=10.
        for expected in [0, 1, 2, 3, 1] {
            assert_eq!(next_report(&mut observed).await?.0, expected);
        }
        release.notify_one();
        for expected in [2, 3] {
            assert_eq!(next_report(&mut observed).await?.0, expected);
        }
        let (index, sent) = next_report(&mut observed).await?;
        assert_eq!(index, 0);
        assert!(
            sent.duration_since(start).abs_diff(Duration::from_secs(20))
                <= Duration::from_millis(2)
        );
        stop.send(true)
            .map_err(ctx("stop while check is pending"))?;
        timeout(Duration::from_secs(1), reporter)
            .await
            .map_err(ctx("pending check stop deadline"))?
            .map_err(ctx("cancel pending check"))?;
        listener.abort();
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_or_listener_retirement_cancels_pending_and_future_reports() -> TestResult {
        for retire_listener in [false, true] {
            let listener = tokio::spawn(pending::<()>());
            let (stop, receiver) = watch::channel(false);
            let (events, mut observed) = mpsc::unbounded_channel();
            let reporter = tokio::spawn(run(
                vec![0, 1, 2, 3],
                listener.abort_handle(),
                receiver,
                move |index, _, _| {
                    let events = events.clone();
                    async move {
                        let _ = events.send((index, Instant::now()));
                        tokio::time::sleep(Duration::from_secs(6)).await;
                        events.send((index, Instant::now())).is_ok()
                    }
                },
            ));
            assert_eq!(next_report(&mut observed).await?.0, 0);
            if retire_listener {
                listener.abort();
            } else {
                stop.send(true).map_err(ctx("stop before delayed send"))?;
            }
            timeout(Duration::from_secs(3), reporter)
                .await
                .map_err(ctx("report cancellation deadline"))?
                .map_err(ctx("report cancellation"))?;
            advance(REPORT_PERIOD * 2).await;
            let after_stop = timeout(Duration::from_secs(1), observed.recv())
                .await
                .map_err(ctx("report handles released"))?;
            assert_eq!(after_stop, None);
            listener.abort();
        }
        Ok(())
    }

    #[test]
    fn report_confirmation_is_emitted_once_at_startup_and_once_after_a_gap() {
        use ReportTransition::{Confirmed, Missing};

        let mut single = ReportHealth::new(1);
        assert_eq!(single.record(0, true.into()), Some(Confirmed));
        assert_eq!(single.record(0, true.into()), None);
        assert_eq!(
            single.record(0, false.into()),
            Some(Missing(ReportFailure::Unknown))
        );
        assert_eq!(single.record(0, false.into()), None);
        assert_eq!(single.record(0, true.into()), Some(Confirmed));
        assert_eq!(
            single.record(0, false.into()),
            Some(Missing(ReportFailure::Unknown))
        );

        let mut health = ReportHealth::new(4);
        for index in [3, 0, 0, 2] {
            assert_eq!(health.record(index, true.into()), None);
        }
        assert_eq!(health.record(4, false.into()), None);
        assert_eq!(health.record(1, true.into()), Some(Confirmed));
        for index in 0..4 {
            assert_eq!(health.record(index, true.into()), None);
        }
    }

    #[test]
    fn owner_report_warns_once_until_all_reports_are_confirmed() {
        use ReportTransition::{Confirmed, Missing};

        let mut health = ReportHealth::new(4);
        assert_eq!(health.record(3, true.into()), None);
        assert_eq!(
            health.record(2, false.into()),
            Some(Missing(ReportFailure::Unknown))
        );
        for index in [2, 0, 1] {
            // The early success for 3 predates the warning.
            assert_eq!(health.record(index, true.into()), None);
        }
        // Losing confirmation again for 0 blocks recovery even after 3 returns.
        assert_eq!(health.record(0, false.into()), None);
        assert_eq!(health.record(3, true.into()), None);
        assert_eq!(health.record(0, false.into()), None);
        assert_eq!(health.record(0, true.into()), Some(Confirmed));
        assert_eq!(
            health.record(1, false.into()),
            Some(Missing(ReportFailure::Unknown))
        );
    }

    #[test]
    fn a_gap_names_the_class_of_the_failure_that_opened_it() {
        use OwnerPlacementLookupError as Error;
        use ReportTransition::{Confirmed, Missing};

        for (attempt, expected, label) in [
            (None, ReportFailure::LocalCheck, "local_check"),
            (
                Some(Err(Error::Unavailable)),
                ReportFailure::Connect,
                "connect",
            ),
            (
                Some(Err(Error::Deadline)),
                ReportFailure::Timeout,
                "timeout",
            ),
            (Some(Err(Error::Denied)), ReportFailure::Refused, "refused"),
            (
                Some(Err(Error::WrongProtocol)),
                ReportFailure::Protocol,
                "protocol",
            ),
            (
                Some(Err(Error::Configuration)),
                ReportFailure::Configuration,
                "configuration",
            ),
        ] {
            assert_eq!(ReportOutcome::from(attempt), ReportOutcome(Err(expected)));
            assert_eq!(expected.label(), label);
        }
        assert_eq!(ReportOutcome::from(Some(Ok(()))), ReportOutcome(Ok(())));
        assert_eq!(
            ReportOutcome::from(false),
            ReportOutcome(Err(ReportFailure::Unknown))
        );
        assert_eq!(ReportFailure::Unknown.label(), "unknown");

        let refused = ReportOutcome::from(Some(Err(Error::Denied)));
        let late = ReportOutcome::from(Some(Err(Error::Deadline)));
        let mut health = ReportHealth::new(1);
        assert_eq!(
            health.record(0, refused),
            Some(Missing(ReportFailure::Refused))
        );
        assert_eq!(health.record(0, late), None);
        assert_eq!(health.record(0, true.into()), Some(Confirmed));
        assert_eq!(
            health.record(0, late),
            Some(Missing(ReportFailure::Timeout))
        );
    }
}
