//! Keeps a repeating condition from filling the system log: [`LogGate`].
//!
//! # Contract
//! One gate stands for one condition. It answers for every occurrence whether
//! a log line is due: the first occurrence, then a count at most once per
//! [`REPEAT_INTERVAL`], then the recovery. Per gate and interval there is at
//! most one failure line and one recovery line, even when the condition flips
//! on every poll cycle: [`LogGate::recovered`] does not restart the interval.
//! A failure that returns within the interval is only counted and appears in
//! the next due line. The live state is in `health.json` and in the
//! telemetry; a gate never stands in front of a counter, a metric, an export
//! line or a spool record.
//!
//! # Lifetime
//! A gate must outlive the loop it protects. A gate created inside one cycle
//! always answers [`LogStep::First`].
//!
//! # Shared source
//! Other DoD crates and the three hubs include this file with `#[path]`, so it
//! uses `std` only and names no item of a surrounding crate.
//!
//! # Concurrency
//! Plain values with `&mut self`; callers share a gate behind their own lock.
//! The monotonic time is injected.

use std::time::{Duration, Instant};

/// Shortest time between two failure lines of one gate.
pub const REPEAT_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// What to log for one occurrence ([`LogGate::hit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogStep {
    /// Log the full message.
    First,
    /// Log the message with this number of occurrences since the last line,
    /// this one included.
    Repeat(u64),
    /// Nothing above `debug`; the occurrence is counted.
    Quiet,
}

impl LogStep {
    /// The count for an `occurrences` field; `None` leaves the field out.
    #[must_use]
    pub const fn occurrences(self) -> Option<u64> {
        match self {
            Self::Repeat(count) => Some(count),
            Self::First | Self::Quiet => None,
        }
    }
}

/// Limits the log lines of one repeating condition (see module docs).
#[derive(Debug, Clone, Default)]
pub struct LogGate {
    // Time of the last failure line; a recovery never resets it.
    last_line: Option<Instant>,
    // Occurrences since the last failure line.
    unlogged: u64,
    // A failure line without its recovery line.
    open: bool,
}

impl LogGate {
    /// A gate that has not seen any occurrence.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_line: None,
            unlogged: 0,
            open: false,
        }
    }

    /// Counts one occurrence at `now` and tells what to log for it.
    pub fn hit(&mut self, now: Instant) -> LogStep {
        if !self.is_due(now) {
            self.unlogged = self.unlogged.saturating_add(1);
            return LogStep::Quiet;
        }
        let unlogged = self.open_line(now);
        if unlogged == 0 {
            LogStep::First
        } else {
            LogStep::Repeat(unlogged.saturating_add(1))
        }
    }

    /// Notes that the condition ended.
    ///
    /// # Returns
    /// The occurrences no line has named yet, if a recovery line is due;
    /// `None` when no failure line is waiting for its recovery.
    pub fn recovered(&mut self) -> Option<u64> {
        if !self.open {
            return None;
        }
        self.open = false;
        Some(std::mem::take(&mut self.unlogged))
    }

    /// Hands out counted occurrences once their line is due, for conditions
    /// that may not occur again.
    ///
    /// # Returns
    /// The occurrences since the last line; `None` when there are none or the
    /// interval has not passed.
    pub fn overdue(&mut self, now: Instant) -> Option<u64> {
        (self.unlogged > 0 && self.is_due(now)).then(|| self.open_line(now))
    }

    fn is_due(&self, now: Instant) -> bool {
        self.last_line
            .is_none_or(|last| now.saturating_duration_since(last) >= REPEAT_INTERVAL)
    }

    // Starts a new interval and returns the occurrences counted before it.
    fn open_line(&mut self, now: Instant) -> u64 {
        self.last_line = Some(now);
        self.open = true;
        std::mem::take(&mut self.unlogged)
    }
}

#[cfg(test)]
mod tests {
    use super::{LogGate, LogStep, REPEAT_INTERVAL};
    use std::time::{Duration, Instant};

    #[test]
    fn test_first_then_quiet_then_hourly_count() {
        let start = Instant::now();
        let mut gate = LogGate::new();
        assert_eq!(gate.hit(start), LogStep::First);
        assert_eq!(gate.hit(start), LogStep::Quiet);
        assert_eq!(gate.hit(start + Duration::from_secs(1)), LogStep::Quiet);
        let hourly = gate.hit(start + REPEAT_INTERVAL);
        assert_eq!(hourly, LogStep::Repeat(3));
        assert_eq!(hourly.occurrences(), Some(3));
        assert_eq!(LogStep::First.occurrences(), None);
        assert_eq!(gate.hit(start + REPEAT_INTERVAL), LogStep::Quiet);
        assert_eq!(gate.recovered(), Some(1));
    }

    #[test]
    fn test_flapping_condition_logs_one_failure_and_one_recovery_per_interval() {
        let start = Instant::now();
        let mut gate = LogGate::new();
        let mut failures = 0_u32;
        let mut recoveries = 0_u32;
        for _ in 0..10_000 {
            if gate.hit(start) != LogStep::Quiet {
                failures += 1;
            }
            if gate.recovered().is_some() {
                recoveries += 1;
            }
        }
        assert_eq!((failures, recoveries), (1, 1));
        assert_eq!(gate.hit(start + REPEAT_INTERVAL), LogStep::Repeat(10_000));
        assert_eq!(gate.recovered(), Some(0));
    }

    #[test]
    fn test_overdue_reports_counted_occurrences_once_after_the_interval() {
        let start = Instant::now();
        let mut gate = LogGate::new();
        assert_eq!(gate.overdue(start), None);
        assert_eq!(gate.hit(start), LogStep::First);
        assert_eq!(gate.overdue(start + REPEAT_INTERVAL), None);
        assert_eq!(gate.hit(start), LogStep::Quiet);
        assert_eq!(gate.overdue(start), None);
        assert_eq!(gate.overdue(start + REPEAT_INTERVAL), Some(1));
        assert_eq!(gate.overdue(start + REPEAT_INTERVAL), None);
    }

    #[test]
    fn test_untouched_gate_has_nothing_to_recover() {
        assert_eq!(LogGate::new().recovered(), None);
    }
}
