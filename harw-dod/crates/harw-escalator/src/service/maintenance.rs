//! Bounded work between independent approvals. One owner uses monotonic
//! deadlines even under a steady stream of refused or aborted connections.

use std::{
    io,
    os::fd::AsFd,
    time::{Duration, Instant},
};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

const RECEIPT_INTERVAL: Duration = Duration::from_secs(3);
const AUDIT_REFRESH: Duration = Duration::from_secs(15);

pub(super) struct Schedule {
    next: Instant,
    refresh: Instant,
}

impl Schedule {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            next: now,
            refresh: now + AUDIT_REFRESH,
        }
    }

    pub(super) fn due(&self, now: Instant) -> Option<bool> {
        (now >= self.next).then_some(now >= self.refresh)
    }

    pub(super) fn expedite(&mut self, now: Instant) {
        self.next = now;
    }

    pub(super) fn completed(&mut self, now: Instant, republished: bool) {
        if republished {
            self.refresh = now + AUDIT_REFRESH;
        }
        // Never replay missed passes after an extended review.
        self.next = self.refresh.min(now + RECEIPT_INTERVAL);
    }

    pub(super) fn ready(&self, socket: &impl AsFd) -> io::Result<bool> {
        let wait = self.next.saturating_duration_since(Instant::now());
        let timeout = Timespec {
            tv_sec: wait.as_secs().min(RECEIPT_INTERVAL.as_secs()) as i64,
            tv_nsec: wait.subsec_nanos().into(),
        };
        let mut fds = [PollFd::new(socket, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => Ok(false),
            Err(error) => Err(error.into()),
            Ok(_) if fds[0].revents().contains(PollFlags::IN) => Ok(true),
            Ok(_) => Err(io::Error::other("Escalator listener unavailable")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Write as _, os::unix::net::UnixStream};

    use super::*;

    #[test]
    fn idle_or_busy_owner_refreshes_without_replaying_missed_passes() {
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        assert_eq!(schedule.due(start), Some(false));
        schedule.completed(start, false);
        assert_eq!(schedule.due(start + Duration::from_secs(2)), None);
        let immediate = start + Duration::from_secs(1);
        schedule.expedite(immediate);
        assert_eq!(schedule.due(immediate), Some(false));
        schedule.completed(immediate, false);
        let late = start + Duration::from_secs(100);
        assert_eq!(schedule.due(late), Some(true));
        schedule.completed(late, true);
        assert_eq!(schedule.due(late), None);
        assert_eq!(schedule.due(late + RECEIPT_INTERVAL), Some(false));
        assert_eq!(schedule.due(late + AUDIT_REFRESH), Some(true));
    }

    #[test]
    fn expired_poll_checks_only_pending_input() -> io::Result<()> {
        let (reader, mut writer) = UnixStream::pair()?;
        let schedule = Schedule::new(Instant::now());
        assert!(!schedule.ready(&reader)?);
        writer.write_all(b"1")?;
        assert!(schedule.ready(&reader)?);
        Ok(())
    }
}
