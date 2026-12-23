//! Contact fence for a single owner-requested persona anniversary. Holding
//! the outbox lock serializes pause and mute with the separate reminder inbox.

use super::{HostError, Outbox, PersonalUiaRecord, Timestamp, Timing, Topic, Transaction};
use jiff::civil::Time;
use std::fs::File;

pub(crate) struct CalendarContact<'a> {
    pub zone: &'a str,
    pub quiet_from: Time,
    pub quiet_until: Time,
    pub due: Timestamp,
    pub expires: Timestamp,
}

impl CalendarContact<'_> {
    fn permitted(&self, outbox: &Outbox, now: Timestamp) -> Result<Option<Timestamp>, HostError> {
        let topic = Topic {
            space: "persona".into(),
            fact: "birthday".into(),
        };
        let timing = Timing {
            zone: self.zone.into(),
            quiet_from: self.quiet_from,
            quiet_until: self.quiet_until,
            interval_hours: 24,
            weekly_limit: 1,
            not_before: Some(self.due),
            expires_at: self.expires,
        };
        if !timing.valid()
            || now < self.due
            || now >= self.expires
            || outbox.paused_until.is_some_and(|until| now < until)
            || outbox.muted.contains(&topic.key()?)
            || timing.quiet(now)?
        {
            return Ok(None);
        }
        // Outbox.enabled is solely permission for unsolicited inference.
        // This one approved reminder uses neither inference nor its budget.
        timing.write_deadline(now).map(Some)
    }

    pub(crate) fn with_permission<T>(
        &self,
        directory: &File,
        record: &PersonalUiaRecord,
        action: impl FnOnce(Timestamp) -> Result<T, HostError>,
    ) -> Result<Option<T>, HostError> {
        if !record.is_active() {
            return Err(HostError::Revoked);
        }
        let guard = Transaction::<Outbox>::begin(directory, &record.instance)?;
        match self.permitted(&guard.data, Timestamp::now())? {
            Some(deadline) => action(deadline).map(Some),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anniversary_obeys_pause_topic_and_atomic_quiet_boundary()
    -> Result<(), Box<dyn std::error::Error>> {
        let window = CalendarContact {
            zone: "Europe/Berlin",
            quiet_from: "22:00".parse()?,
            quiet_until: "08:00".parse()?,
            due: "2026-03-29T06:00:00Z".parse()?,
            expires: "2026-03-29T21:59:59Z".parse()?,
        };
        let mut policy = Outbox::default();
        let boundary: Timestamp = "2026-03-29T20:00:00Z".parse()?;
        assert_eq!(
            window.permitted(&policy, "2026-03-29T19:59:59Z".parse()?)?,
            Some(boundary)
        );
        assert_eq!(window.permitted(&policy, boundary)?, None);
        policy.paused_until = Some(boundary);
        assert!(window.permitted(&policy, window.due)?.is_none());
        policy.paused_until = None;
        assert!(window.permitted(&policy, window.due)?.is_some());
        policy.muted.insert(
            Topic {
                space: "persona".into(),
                fact: "birthday".into(),
            }
            .key()?,
        );
        assert!(window.permitted(&policy, window.due)?.is_none());
        Ok(())
    }
}
