//! Execute a bounded KILL, wait, KILL retry sequence against stable process handles.
//!
//! [`terminate`] borrows pidfds and returns owned per-target reports. The private
//! [`SignalTarget`] boundary separates sequencing from kernel effects for pure
//! tests. Errors stay local to the affected target. Runtime waiting blocks the
//! calling thread in at most 20 ms polling intervals; no threads or locks are
//! created. [`terminate_until`] stops sending once its caller cancels, but still
//! reports every signal already sent. Structured diagnostics go through tracing,
//! never stdout.
//!
//! # Examples
//!
//! ```no_run
//! let status = std::process::Command::new("killer")
//!     .args(["--pid", "1234", "--timeout", "3", "--kill-wait", "1", "--yes"])
//!     .status()?;
//! assert!(status.success());
//! # Ok::<(), std::io::Error>(())
//! ```

use crate::error::Result;
use crate::pidfd::PidFd;
use crate::types::{Completion, Outcome};
use rustix::process::Signal;
use std::thread;
use std::time::{Duration, Instant};

/// Longest observation without any further signal once the caller cancelled.
const CANCEL_OBSERVE: Duration = Duration::from_secs(1);

// Keep kernel effects behind a narrow statically dispatched test boundary.
trait SignalTarget {
    // Send one signal to the held identity, preserving typed failures.
    fn send(&self, signal: Signal) -> Result<()>;
    // Observe exit without blocking or reaping the process.
    fn exited(&self) -> Result<bool>;
}

// Delegate production operations to the existing safe pidfd wrapper.
impl SignalTarget for PidFd {
    // Preserve the descriptor's signal and error contracts.
    fn send(&self, signal: Signal) -> Result<()> {
        PidFd::send(self, signal)
    }

    // Preserve nonblocking exit observation on the same held identity.
    fn exited(&self) -> Result<bool> {
        PidFd::exited(self)
    }
}

// Retain each borrowed target until a terminal report is assigned.
struct Pending<'a, T> {
    // Original numeric identifier is used only in reporting.
    pid: u32,
    // The borrowed signal backend remains alive throughout termination.
    target: &'a T,
    // Successfully sent signals; zero means an exit was not caused by this run.
    signals: u8,
    // None means the target still participates in the current phase.
    result: Option<Outcome>,
}

// Classify an exit by the signals this target actually received.
impl<T> Pending<'_, T> {
    // A target never signalled here ended on its own.
    fn exit(&self) -> Outcome {
        Outcome {
            pid: self.pid,
            outcome: match self.signals {
                0 => Completion::AlreadyExited,
                1 => Completion::Killed,
                _ => Completion::KilledAfterRetry,
            },
            detail: None,
        }
    }
}

// Observe only unresolved targets and keep failures isolated per target.
fn check<T: SignalTarget>(items: &mut [Pending<'_, T>]) {
    for item in items.iter_mut().filter(|item| item.result.is_none()) {
        match item.target.exited() {
            Ok(true) => {
                tracing::debug!(
                    pid = item.pid,
                    signals = item.signals,
                    "process exit observed"
                );
                item.result = Some(item.exit());
            }
            Ok(false) => {}
            Err(error) if error.is_gone() => item.result = Some(item.exit()),
            Err(error) => {
                tracing::error!(pid = item.pid, %error, "exit observation failed");
                item.result = Some(Outcome::error(item.pid, &error));
            }
        }
    }
}

// Poll against elapsed time, avoiding Instant overflow for a large duration.
// After a stop request only signalled targets are observed, for a short time.
fn wait<T: SignalTarget>(
    items: &mut [Pending<'_, T>],
    timeout: Duration,
    should_stop: &dyn Fn() -> bool,
) {
    let started = Instant::now();
    let mut stopped: Option<Instant> = None;
    loop {
        check(items);
        if stopped.is_none() && should_stop() {
            stopped = Some(Instant::now());
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        let remaining = stopped.map_or(remaining, |since| {
            remaining.min(CANCEL_OBSERVE.saturating_sub(since.elapsed()))
        });
        let settled = items
            .iter()
            .all(|item| item.result.is_some() || (stopped.is_some() && item.signals == 0));
        if settled || remaining.is_zero() {
            break;
        }
        thread::sleep(Duration::from_millis(20).min(remaining));
    }
}

// Send a typed signal to every unresolved target before beginning its shared wait.
// A stop request ends the round before the next target is signalled.
fn send<T: SignalTarget>(
    items: &mut [Pending<'_, T>],
    signal: Signal,
    should_stop: &dyn Fn() -> bool,
) {
    for item in items.iter_mut().filter(|item| item.result.is_none()) {
        if should_stop() {
            break;
        }
        tracing::debug!(pid = item.pid, ?signal, "sending process signal");
        match item.target.send(signal) {
            Ok(()) => item.signals = item.signals.saturating_add(1),
            // Gone after an earlier delivery means that delivery ended the process.
            Err(error) if error.is_gone() => item.result = Some(item.exit()),
            Err(error) => {
                tracing::error!(pid = item.pid, %error, "signal delivery failed");
                item.result = Some(Outcome::error(item.pid, &error));
            }
        }
    }
}

/// Terminate the borrowed target identities and return reports in input order.
///
/// `targets` borrows PID labels and held pidfds without taking ownership. Sends
/// KILL to all live targets, waits `timeout`, and sends KILL again to unresolved
/// targets followed by `kill_wait`. Both durations may be zero.
/// Waiting blocks only the calling thread; no locks or worker threads are used.
///
/// # Errors
/// Per-target signal and polling failures are captured as [`Completion::Error`]
/// with diagnostic details. Missing processes count as already exited. A timeout
/// becomes [`Completion::Survived`], not a claim that KILL was ignored.
///
/// # Examples
///
/// ```no_run
/// let status = std::process::Command::new("killer")
///     .args(["--pid", "1234", "--timeout", "0", "--yes"])
///     .status()?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub(crate) fn terminate(
    targets: &[(u32, &PidFd)],
    timeout: Duration,
    kill_wait: Duration,
) -> Vec<Outcome> {
    terminate_until(targets, timeout, kill_wait, &|| false)
}

/// Terminate like [`terminate`] until the caller asks to stop.
///
/// `should_stop` is polled before every single signal and while waiting; once it
/// returns true it must stay true. From then on no signal is sent. Targets that
/// already received one are observed for at most one more second, bounded by the
/// phase timeout, so the reports of delivered signals are never lost.
///
/// # Errors
/// As for [`terminate`]. Targets without any signal are reported as
/// [`Completion::NotSignalled`].
///
/// # Examples
///
/// ```ignore
/// let reports = crate::engine::terminate_until(&[], timeout, kill_wait, &|| true);
/// assert!(reports.is_empty());
/// ```
pub(crate) fn terminate_until(
    targets: &[(u32, &PidFd)],
    timeout: Duration,
    kill_wait: Duration,
    should_stop: &dyn Fn() -> bool,
) -> Vec<Outcome> {
    run_phases(targets, timeout, kill_wait, should_stop)
}

// Share the production state machine with pure in-memory signal backends.
fn run_phases<T: SignalTarget>(
    targets: &[(u32, &T)],
    timeout: Duration,
    kill_wait: Duration,
    should_stop: &dyn Fn() -> bool,
) -> Vec<Outcome> {
    let span = tracing::info_span!("termination", count = targets.len());
    let _entered = span.enter();
    let mut pending: Vec<_> = targets
        .iter()
        .map(|(pid, target)| Pending {
            pid: *pid,
            target: *target,
            signals: 0,
            result: None,
        })
        .collect();
    check(&mut pending);
    tracing::info!(
        timeout_seconds = timeout.as_secs_f64(),
        "starting first KILL phase"
    );
    send(&mut pending, Signal::KILL, should_stop);
    wait(&mut pending, timeout, should_stop);
    // Credit exits up to this moment to the first KILL, not to the retry.
    check(&mut pending);
    if should_stop() {
        tracing::info!("cancelled; no further signals are sent");
    } else {
        tracing::info!(
            wait_seconds = kill_wait.as_secs_f64(),
            "starting KILL retry phase"
        );
        send(&mut pending, Signal::KILL, should_stop);
        wait(&mut pending, kill_wait, should_stop);
    }
    pending.into_iter().map(finish).collect()
}

// Assign the final report and leave one durable log line for every ended process.
fn finish<T>(item: Pending<'_, T>) -> Outcome {
    let (completion, detail) = match (item.result, item.signals) {
        (Some(outcome), _) => {
            if outcome.success() {
                tracing::info!(
                    pid = outcome.pid,
                    outcome = ?outcome.outcome,
                    "process termination result"
                );
            }
            return outcome;
        }
        (None, 0) => (Completion::NotSignalled, "Cancelled before the first KILL"),
        (None, 1) => (
            Completion::Survived,
            "Exit not observed; cancelled before the second KILL",
        ),
        (None, _) => (
            Completion::Survived,
            "Exit not observed after repeated KILL (possibly uninterruptible sleep)",
        ),
    };
    if completion == Completion::Survived {
        tracing::warn!(
            pid = item.pid,
            signals = item.signals,
            "process exit not observed within wait bounds"
        );
    }
    Outcome {
        pid: item.pid,
        outcome: completion,
        detail: Some(detail.to_owned()),
    }
}

// Test sequencing and error isolation without processes, files or actual waits.
#[cfg(test)]
mod tests {
    use super::{SignalTarget, run_phases};
    use crate::error::{Error, Result};
    use crate::types::{Completion, Outcome};
    use rustix::process::Signal;
    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    // Run the sequence without a stop request, as the CLI does.
    fn terminate_with<T: SignalTarget>(
        targets: &[(u32, &T)],
        timeout: Duration,
        kill_wait: Duration,
    ) -> Vec<Outcome> {
        run_phases(targets, timeout, kill_wait, &|| false)
    }

    // Enumerate deterministic process reactions used by the stub backend.
    enum Reaction {
        // Exit before any signal is sent.
        AlreadyExited,
        // Exit immediately on the first signal.
        ExitOnFirst,
        // Exit only after receiving a second signal.
        ExitAfterSecond,
        // Remain alive after every signal.
        Survive,
        // Deny signal delivery.
        SendError,
        // Report that the target vanished during signal delivery.
        GoneOnSend,
        // Accept the first signal, then report the target as vanished.
        GoneOnSecondSend,
        // Fail exit observation before a signal can be delivered.
        PollError,
    }

    // Store signal observations and simulated exit without external resources.
    struct Stub {
        // Fixed behavior for this test target.
        reaction: Reaction,
        // Mutable exit state mirrors effects of successful signals.
        exited: Cell<bool>,
        // Ordered signal history verifies retry and skipped targets.
        signals: RefCell<Vec<Signal>>,
    }

    // Construct fresh independent target states for each test case.
    impl Stub {
        // Take ownership of the requested deterministic reaction.
        fn new(reaction: Reaction) -> Self {
            Self {
                reaction,
                exited: Cell::new(false),
                signals: RefCell::new(Vec::new()),
            }
        }
    }

    // Replace kernel calls with deterministic in-memory outcomes.
    impl SignalTarget for Stub {
        // Record all signal attempts, then apply this target's configured reaction.
        fn send(&self, signal: Signal) -> Result<()> {
            self.signals.borrow_mut().push(signal);
            match self.reaction {
                Reaction::ExitOnFirst => {
                    self.exited.set(true);
                    Ok(())
                }
                Reaction::ExitAfterSecond => {
                    if self.signals.borrow().len() >= 2 {
                        self.exited.set(true);
                    }
                    Ok(())
                }
                Reaction::SendError => Err(Error::Permission {
                    reason: "stub denied",
                }),
                Reaction::GoneOnSend => Err(Error::io(
                    "stub send",
                    None,
                    std::io::Error::from_raw_os_error(3),
                )),
                Reaction::GoneOnSecondSend if self.signals.borrow().len() >= 2 => Err(Error::io(
                    "stub send",
                    None,
                    std::io::Error::from_raw_os_error(3),
                )),
                Reaction::AlreadyExited
                | Reaction::Survive
                | Reaction::GoneOnSecondSend
                | Reaction::PollError => Ok(()),
            }
        }

        // Report simulated exit, or inject an observation failure.
        fn exited(&self) -> Result<bool> {
            match self.reaction {
                Reaction::AlreadyExited => Ok(true),
                Reaction::PollError => Err(Error::Permission {
                    reason: "stub poll denied",
                }),
                Reaction::ExitOnFirst
                | Reaction::ExitAfterSecond
                | Reaction::Survive
                | Reaction::SendError
                | Reaction::GoneOnSend
                | Reaction::GoneOnSecondSend => Ok(self.exited.get()),
            }
        }
    }

    // A still-running target receives a second KILL and reports exit after retry.
    #[test]
    fn test_terminate_kill_retry() {
        let target = Stub::new(Reaction::ExitAfterSecond);
        let result = terminate_with(&[(42, &target)], Duration::ZERO, Duration::ZERO);
        assert_eq!(
            target.signals.borrow().as_slice(),
            &[Signal::KILL, Signal::KILL]
        );
        assert!(matches!(result.as_slice(), [outcome]
            if outcome.pid == 42 && outcome.outcome == Completion::KilledAfterRetry));
    }

    // An exit observed after the first KILL skips the second signal.
    #[test]
    fn test_terminate_first_kill_exit() {
        let target = Stub::new(Reaction::ExitOnFirst);
        let result = terminate_with(&[(42, &target)], Duration::ZERO, Duration::ZERO);
        assert_eq!(target.signals.borrow().as_slice(), &[Signal::KILL]);
        assert!(matches!(result.as_slice(), [outcome] if outcome.outcome == Completion::Killed));
    }

    // Delivery is not equivalent to observed exit even after KILL.
    #[test]
    fn test_terminate_survives_kill_wait() {
        let target = Stub::new(Reaction::Survive);
        let result = terminate_with(&[(42, &target)], Duration::ZERO, Duration::ZERO);
        assert_eq!(
            target.signals.borrow().as_slice(),
            &[Signal::KILL, Signal::KILL]
        );
        assert!(matches!(result.as_slice(), [outcome] if outcome.outcome == Completion::Survived));
    }

    // An exit found during initial inspection causes no signal attempts.
    #[test]
    fn test_terminate_already_exited() {
        let target = Stub::new(Reaction::AlreadyExited);
        let result = terminate_with(&[(42, &target)], Duration::ZERO, Duration::ZERO);
        assert!(target.signals.borrow().is_empty());
        assert!(
            matches!(result.as_slice(), [outcome] if outcome.outcome == Completion::AlreadyExited)
        );
    }

    // A delivery race ending in ESRCH counts as exit, not an authorization failure.
    #[test]
    fn test_terminate_gone_during_send() {
        let target = Stub::new(Reaction::GoneOnSend);
        let result = terminate_with(&[(42, &target)], Duration::ZERO, Duration::ZERO);
        assert_eq!(target.signals.borrow().as_slice(), &[Signal::KILL]);
        assert!(
            matches!(result.as_slice(), [outcome] if outcome.outcome == Completion::AlreadyExited)
        );
    }

    // Vanishing after a delivered KILL is the effect of that KILL, not a prior exit.
    #[test]
    fn test_terminate_gone_after_first_kill_is_killed() {
        let target = Stub::new(Reaction::GoneOnSecondSend);
        let result = terminate_with(&[(42, &target)], Duration::ZERO, Duration::ZERO);
        assert_eq!(
            target.signals.borrow().as_slice(),
            &[Signal::KILL, Signal::KILL]
        );
        assert!(matches!(result.as_slice(), [outcome] if outcome.outcome == Completion::Killed));
    }

    // A stop request before the first signal leaves every target untouched.
    #[test]
    fn test_terminate_stopped_from_start_sends_nothing() {
        let target = Stub::new(Reaction::ExitOnFirst);
        let gone = Stub::new(Reaction::AlreadyExited);
        let result = run_phases(
            &[(42, &target), (43, &gone)],
            Duration::from_secs(60),
            Duration::from_secs(60),
            &|| true,
        );
        assert!(target.signals.borrow().is_empty() && gone.signals.borrow().is_empty());
        assert!(
            matches!(result.as_slice(), [first, second] if first.outcome == Completion::NotSignalled
            && first.detail.is_some() && !first.success()
            && second.outcome == Completion::AlreadyExited)
        );
    }

    // A stop request after the first KILL skips the retry and keeps the report.
    #[test]
    fn test_terminate_stopped_after_first_kill_skips_retry() {
        let target = Stub::new(Reaction::Survive);
        let result = run_phases(&[(42, &target)], Duration::ZERO, Duration::ZERO, &|| {
            !target.signals.borrow().is_empty()
        });
        assert_eq!(target.signals.borrow().as_slice(), &[Signal::KILL]);
        assert!(
            matches!(result.as_slice(), [outcome] if outcome.outcome == Completion::Survived
            && outcome.detail.as_deref()
                == Some("Exit not observed; cancelled before the second KILL"))
        );
    }

    // Cancellation also applies between two targets of the same phase.
    #[test]
    fn test_terminate_stops_between_targets() {
        let first = Stub::new(Reaction::ExitOnFirst);
        let second = Stub::new(Reaction::ExitOnFirst);
        let result = run_phases(
            &[(42, &first), (43, &second)],
            Duration::ZERO,
            Duration::ZERO,
            &|| !first.signals.borrow().is_empty(),
        );
        assert_eq!(first.signals.borrow().as_slice(), &[Signal::KILL]);
        assert!(second.signals.borrow().is_empty());
        assert!(
            matches!(result.as_slice(), [killed, spared] if killed.outcome == Completion::Killed
            && spared.outcome == Completion::NotSignalled)
        );
    }

    // One target's failure must not suppress a different target's observed exit.
    #[test]
    fn test_terminate_send_error_isolated() {
        let denied = Stub::new(Reaction::SendError);
        let cooperative = Stub::new(Reaction::ExitOnFirst);
        let result = terminate_with(
            &[(42, &denied), (43, &cooperative)],
            Duration::ZERO,
            Duration::ZERO,
        );
        assert_eq!(denied.signals.borrow().as_slice(), &[Signal::KILL]);
        assert_eq!(cooperative.signals.borrow().as_slice(), &[Signal::KILL]);
        assert!(
            matches!(result.as_slice(), [first, second] if first.pid == 42
            && first.outcome == Completion::Error && first.detail.is_some()
            && second.pid == 43 && second.outcome == Completion::Killed)
        );
    }

    // Poll errors stop signalling that target and retain its diagnostic.
    #[test]
    fn test_terminate_poll_error() {
        let target = Stub::new(Reaction::PollError);
        let result = terminate_with(&[(42, &target)], Duration::ZERO, Duration::ZERO);
        assert!(target.signals.borrow().is_empty());
        assert!(
            matches!(result.as_slice(), [outcome] if outcome.outcome == Completion::Error && outcome.detail.is_some())
        );
    }

    // Empty selection yields an empty report without an artificial error target.
    #[test]
    fn test_terminate_empty_targets() {
        let result = terminate_with::<Stub>(&[], Duration::ZERO, Duration::ZERO);
        assert!(result.is_empty());
    }
}
