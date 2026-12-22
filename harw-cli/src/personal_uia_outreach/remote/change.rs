//! Changes operate on an existing reviewed opportunity. There is deliberately
//! no way to change the source, deadline, time zone or delivery audience.

use super::*;
use harw_protocol::uia::ASSISTANT_OUTREACH_PAUSE_HOURS;
use jiff::civil::Time;

fn minutes(time: Time) -> u16 {
    (time.hour() as u16) * 60 + time.minute() as u16
}

fn clock(minute: u16) -> Result<Time, HostError> {
    let hour = i8::try_from(minute / 60).map_err(|_| invalid())?;
    Time::new(hour, (minute % 60) as i8, 0, 0).map_err(|_| invalid())
}

impl Share {
    /// The v1 wire format shows at most one day ahead. The stored deadline is
    /// unchanged and a later visit shows the next day.
    fn contact(&self, event: &Opening, now: Timestamp) -> Contact {
        let handle = blake3::keyed_hash(&self.key, event.occurrence.to_string().as_bytes());
        let stored = event.timing.expires_at;
        Contact {
            id: handle.to_hex().to_string(),
            time_zone: event.timing.zone.clone(),
            from_minute: minutes(event.timing.quiet_from),
            until_minute: minutes(event.timing.quiet_until),
            expires_at: now
                .checked_add(SignedDuration::from_hours(24))
                .map_or(stored, |limit| limit.min(stored)),
        }
    }

    fn review(
        &self,
        expected: u64,
        change: &Change,
        until: Timestamp,
    ) -> Result<String, HostError> {
        let bytes = serde_json::to_vec(&(
            "harw.personal-uia.outreach.review/v1",
            self.binding,
            self.revision,
            self.expires_at,
            expected,
            change,
            until,
        ))
        .map_err(|_| invalid())?;
        Ok(blake3::keyed_hash(&self.key, &bytes).to_hex().to_string())
    }
}

enum Update {
    Watch(bool),
    Pause(Timestamp),
    Stop,
    Quiet {
        index: usize,
        from: Time,
        until: Time,
    },
    Withdraw(usize),
}

impl Update {
    fn apply(self, store: &mut Outbox, slot: usize) -> Result<(), HostError> {
        store.advance()?;
        match self {
            Self::Watch(value) => store.sharing[slot].watching = value,
            Self::Pause(until) => store.pause(until),
            Self::Stop => store.stop(),
            Self::Withdraw(index) => store.events[index].suppress(Suppression::Withdrawn),
            Self::Quiet { index, from, until } => {
                let event = &mut store.events[index];
                event.timing.quiet_from = from;
                event.timing.quiet_until = until;
                event.policy_revision = store.revision;
                if matches!(event.state, State::Composing { .. }) {
                    // A dispatch already consumed this opportunity. Discard its
                    // response even when the new quiet interval begins later.
                    event.suppress(Suppression::Paused);
                }
            }
        }
        Ok(())
    }
}

fn active(event: &Opening, catalog: ContentDigest, now: Timestamp) -> bool {
    event.authorization.catalog == catalog
        && event.state.cancellable()
        && now >= event.created_at
        && !event.expired(now)
}

fn allowed(
    store: &Outbox,
    share: &Share,
    catalog: ContentDigest,
    change: &Change,
    now: Timestamp,
    deadline: &mut Timestamp,
) -> Result<Option<Update>, HostError> {
    let update = match change {
        Change::Watch { enabled } if share.can_watch && share.watching != *enabled => {
            Update::Watch(*enabled)
        }
        Change::Stop if store.enabled => Update::Stop,
        Change::Pause { until }
            if store.enabled
                && *until > now
                && until.duration_since(now)
                    <= SignedDuration::from_hours(ASSISTANT_OUTREACH_PAUSE_HOURS)
                && store.paused_until.is_none_or(|prior| prior < *until) =>
        {
            *deadline = (*deadline).min(*until);
            Update::Pause(*until)
        }
        Change::QuietHours { id, .. } | Change::Withdraw { id } if store.enabled => {
            let mut rows = store
                .events
                .iter()
                .enumerate()
                .filter(|(_, row)| active(row, catalog, now))
                .map(|(index, row)| (index, share.contact(row, now)))
                .filter(|(_, contact)| contact.id == *id);
            let Some((index, contact)) = rows.next() else {
                return Ok(None);
            };
            if rows.next().is_some() {
                return Err(invalid());
            }
            *deadline = (*deadline).min(contact.expires_at);
            if let Change::QuietHours {
                from_minute,
                until_minute,
                ..
            } = change
            {
                if !contact.extends_quiet_hours(*from_minute, *until_minute) {
                    return Ok(None);
                }
                Update::Quiet {
                    index,
                    from: clock(*from_minute)?,
                    until: clock(*until_minute)?,
                }
            } else {
                Update::Withdraw(index)
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(update))
}

pub(super) fn evaluate(
    store: &mut Outbox,
    slot: usize,
    catalog: ContentDigest,
    action: &Action,
    now: Timestamp,
    deadline: &mut Timestamp,
) -> Result<Outcome, HostError> {
    let share = store.sharing.get(slot).ok_or(HostError::Revoked)?;
    let (expected, change) = match action {
        Action::Inspect => {
            let paused_until = store.paused_until.filter(|until| *until > now);
            if let Some(end) = paused_until {
                *deadline = (*deadline).min(end);
            }
            let contacts = store
                .events
                .iter()
                .filter(|event| store.enabled && active(event, catalog, now))
                .map(|event| {
                    *deadline = (*deadline).min(event.timing.expires_at);
                    share.contact(event, now)
                })
                .collect();
            return Ok(Outcome::View {
                enabled: store.enabled,
                paused_until,
                contacts,
                watching: share.watching,
                can_watch: share.can_watch,
            });
        }
        Action::Preview { expected, change }
        | Action::Apply {
            expected, change, ..
        } => (*expected, change),
    };
    if !share.writable {
        return Ok(Outcome::Protected);
    }
    if expected != store.revision {
        return Ok(Outcome::Conflict);
    }
    let Some(update) = allowed(store, share, catalog, change, now, deadline)? else {
        return Ok(Outcome::Protected);
    };
    let Action::Apply {
        review,
        review_until,
        ..
    } = action
    else {
        return Ok(Outcome::Review {
            review: share.review(expected, change, *deadline)?,
            review_until: *deadline,
        });
    };
    if *review_until <= now
        || *review_until > *deadline
        || *review != share.review(expected, change, *review_until)?
    {
        return Ok(Outcome::Protected);
    }
    *deadline = *review_until;
    update.apply(store, slot)?;
    Ok(Outcome::Applied {
        revision: store.revision,
    })
}
