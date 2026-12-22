//! Calendar rules of one ongoing schedule, evaluated in its IANA zone.
//!
//! Everything here is a pure function of the approved rule and the stored
//! anchor. There is no clock and no random source. A nonexistent local time
//! moves to the first valid instant, an ambiguous one runs once at its first
//! occurrence.

use harw_knowledge::workbench::assistant::valid_text;
use harw_types::{ContentDigest, WorkId};
use jiff::{
    SignedDuration, Timestamp,
    civil::{Date, DateTime, Time},
    tz::{AmbiguousOffset, TimeZone},
};
use serde::{Deserialize, Serialize};

pub const MAX_OCCURRENCES: usize = 366;
pub const MAX_JITTER_SECS: u32 = 3600;

/// The reviewed calendar rule. Changing any part needs a new approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recurrence {
    pub rule: RecurrenceRule,
    /// Local time in whole minutes.
    pub wall_time: Time,
    pub timezone: String,
    pub end: RecurrenceEnd,
    /// Upper bound of the deterministic delay of background checks.
    #[serde(default)]
    pub jitter_seconds: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RecurrenceRule {
    // The braces make serde refuse unknown fields here as well.
    Daily {},
    /// ISO weekdays from 1 (Monday) to 7, strictly ascending.
    Weekly {
        weekdays: Vec<u8>,
    },
    /// Day 1 to 31. A shorter month uses its last day.
    Monthly {
        day: u8,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RecurrenceEnd {
    /// Last local rule date, inclusive.
    Until { date: Date },
    /// Executed runs. Missed occurrences that were merged use none.
    Count { runs: u16 },
}

/// Daily local window without notices that have no exact time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuietHours {
    pub from: Time,
    pub until: Time,
}

/// The occurrence after an executed one and the misses merged into it.
pub(super) struct Following {
    pub next: Option<Timestamp>,
    pub skipped: u32,
}

impl RecurrenceRule {
    fn valid(&self) -> bool {
        match self {
            Self::Daily {} => true,
            Self::Weekly { weekdays } => {
                !weekdays.is_empty()
                    && weekdays.iter().all(|day| (1..=7).contains(day))
                    && weekdays.is_sorted_by(|a, b| a < b)
            }
            Self::Monthly { day } => (1..=31).contains(day),
        }
    }

    fn includes(&self, date: Date) -> bool {
        match self {
            Self::Daily {} => true,
            Self::Weekly { weekdays } => {
                weekdays.contains(&date.weekday().to_monday_one_offset().unsigned_abs())
            }
            Self::Monthly { day } => {
                date.day().unsigned_abs() == (*day).min(date.days_in_month().unsigned_abs())
            }
        }
    }
}

impl Recurrence {
    /// Must pass before any iteration. A rule that matches no date would
    /// otherwise scan to the end of the calendar.
    fn check(&self) -> Result<TimeZone, &'static str> {
        if !whole_minute(self.wall_time)
            || !self.rule.valid()
            || self.jitter_seconds > MAX_JITTER_SECS
            || matches!(self.end, RecurrenceEnd::Count { runs }
                if !(2..=MAX_OCCURRENCES).contains(&usize::from(runs)))
        {
            return Err("Die Kalenderregel ist ungültig.");
        }
        if !valid_text(&self.timezone, 80, false) {
            return Err("Ungültige Zeitzone.");
        }
        TimeZone::get(&self.timezone).map_err(|_| "Ungültige Zeitzone.")
    }

    /// Strictly increasing instants from `from` on. The walk covers rule
    /// dates and starts one day early, because a gap at midnight can move an
    /// occurrence onto the next local date.
    fn upcoming<'a>(
        &'a self,
        zone: &'a TimeZone,
        from: Timestamp,
    ) -> impl Iterator<Item = Timestamp> + 'a {
        let start = zone.to_datetime(from).date().yesterday().ok();
        let mut last: Option<Timestamp> = None;
        std::iter::successors(start, |date| date.tomorrow().ok())
            .take_while(move |date| match self.end {
                RecurrenceEnd::Until { date: until } => *date <= until,
                RecurrenceEnd::Count { .. } => true,
            })
            .filter(move |date| self.rule.includes(*date))
            .filter_map(move |date| resolve(zone, date.to_datetime(self.wall_time)))
            .filter(move |at| {
                let fresh = *at >= from && last.is_none_or(|previous| *at > previous);
                if fresh {
                    last = Some(*at);
                }
                fresh
            })
    }

    /// First occurrence at or after `from`, the only valid first due time.
    pub fn first(&self, from: Timestamp) -> Result<Timestamp, &'static str> {
        let zone = self.check()?;
        self.upcoming(&zone, from)
            .next()
            .ok_or("Die Kalenderregel ergibt keinen Termin.")
    }

    /// All planned instants including `first`, before any miss is merged.
    pub fn occurrences(&self, first: Timestamp) -> Result<Vec<Timestamp>, &'static str> {
        let zone = self.check()?;
        let limit = match self.end {
            RecurrenceEnd::Until { .. } => MAX_OCCURRENCES + 1,
            RecurrenceEnd::Count { runs } => usize::from(runs),
        };
        let planned = self.upcoming(&zone, first).take(limit).collect::<Vec<_>>();
        if !(2..=MAX_OCCURRENCES).contains(&planned.len())
            || matches!(self.end, RecurrenceEnd::Count { .. }) && planned.len() != limit
        {
            return Err("Eine Kalenderregel umfasst 2 bis 366 Termine.");
        }
        Ok(planned)
    }

    /// The first occurrence strictly after `now`. Everything due since
    /// `anchor` is merged into the run that was just completed.
    pub(super) fn following(
        &self,
        anchor: Timestamp,
        now: Timestamp,
        completed: usize,
    ) -> Result<Following, &'static str> {
        let zone = self.check()?;
        let mut following = Following {
            next: None,
            skipped: 0,
        };
        if matches!(self.end, RecurrenceEnd::Count { runs } if completed >= usize::from(runs)) {
            return Ok(following);
        }
        for at in self.upcoming(&zone, anchor).filter(|at| *at > anchor) {
            if at > now {
                following.next = Some(at);
                break;
            }
            following.skipped = following.skipped.saturating_add(1);
        }
        Ok(following)
    }

    /// Bounded delay derived only from the schedule and its anchor, so a
    /// restart or a repeated calculation never moves an occurrence.
    pub(super) fn delay(&self, id: &WorkId, anchor: Timestamp) -> SignedDuration {
        if self.jitter_seconds == 0 {
            return SignedDuration::ZERO;
        }
        let seed = format!(
            "harw.agenda.jitter/v1\n{}\n{}",
            id.as_str(),
            anchor.as_second()
        );
        let value = ContentDigest::of(seed.as_bytes())
            .as_bytes()
            .iter()
            .take(8)
            .fold(0_u64, |value, byte| (value << 8) | u64::from(*byte));
        let seconds = value % (u64::from(self.jitter_seconds) + 1);
        SignedDuration::from_secs(i64::try_from(seconds).unwrap_or(0))
    }
}

impl QuietHours {
    pub(super) fn valid(self) -> bool {
        self.from != self.until && whole_minute(self.from) && whole_minute(self.until)
    }

    pub(super) fn contains(self, local: Time) -> bool {
        if self.from < self.until {
            (self.from..self.until).contains(&local)
        } else {
            local >= self.from || local < self.until
        }
    }

    /// End of the window around `at`, which must lie inside it.
    pub(super) fn end_after(self, zone: &TimeZone, at: Timestamp) -> Option<Timestamp> {
        let local = zone.to_datetime(at);
        let date = if local.time() < self.until {
            local.date()
        } else {
            local.date().tomorrow().ok()?
        };
        let end = date.to_datetime(self.until);
        // During the second pass of a repeated hour the first one is over.
        resolve(zone, end)
            .filter(|end| *end > at)
            .or_else(|| zone.to_ambiguous_timestamp(end).later().ok())
            .filter(|end| *end > at)
    }
}

fn whole_minute(time: Time) -> bool {
    time.second() == 0 && time.subsec_nanosecond() == 0
}

/// The first occurrence of an ambiguous local time. A nonexistent one
/// becomes the transition itself, the first valid instant after the gap.
fn resolve(zone: &TimeZone, local: DateTime) -> Option<Timestamp> {
    let choice = zone.to_ambiguous_timestamp(local);
    let later = choice.compatible().ok()?;
    if !matches!(choice.offset(), AmbiguousOffset::Gap { .. }) {
        return Some(later);
    }
    let before = choice.earlier().ok()?;
    let transition = zone
        .following(before)
        .next()
        .map(|change| change.timestamp())
        .filter(|at| *at <= later);
    Some(transition.unwrap_or(later))
}

#[cfg(test)]
mod tests;
