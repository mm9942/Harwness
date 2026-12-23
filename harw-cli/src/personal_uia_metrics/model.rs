//! Counts and distributions per day. Nothing here can hold a text, a name or
//! an ID.

use std::collections::BTreeMap;

use harw_protocol::uia::AssistantTurnPurpose;
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

const VERSION: u8 = 1;
/// The newest days with a value.
pub(super) const MAX_DAYS: usize = 14;
/// Every purpose and the unknown one.
const MAX_PURPOSES: usize = 13;
/// Also holds everything above its lower bound.
const LAST_BUCKET: u8 = 40;

/// Values in buckets of doubling width, so its size does not grow with them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Distribution {
    samples: u64,
    max: u64,
    buckets: BTreeMap<u8, u64>,
}

/// The number of significant bits.
fn bucket(value: u64) -> u8 {
    u8::try_from(u64::BITS - value.leading_zeros())
        .unwrap_or(LAST_BUCKET)
        .min(LAST_BUCKET)
}

impl Distribution {
    pub(super) fn add(&mut self, value: u64) {
        self.samples = self.samples.saturating_add(1);
        self.max = self.max.max(value);
        let count = self.buckets.entry(bucket(value)).or_default();
        *count = count.saturating_add(1);
    }

    fn merge(&mut self, other: &Self) {
        self.samples = self.samples.saturating_add(other.samples);
        self.max = self.max.max(other.max);
        for (bucket, more) in &other.buckets {
            let count = self.buckets.entry(*bucket).or_default();
            *count = count.saturating_add(*more);
        }
    }

    /// The upper bound of the bucket with the sample of this rank.
    fn at_most(&self, rank: u64) -> u64 {
        let mut seen = 0_u64;
        for (bucket, count) in &self.buckets {
            seen = seen.saturating_add(*count);
            if seen >= rank {
                return if *bucket >= LAST_BUCKET {
                    self.max
                } else {
                    ((1_u64 << *bucket) - 1).min(self.max)
                };
            }
        }
        self.max
    }

    /// Null without a sample, because nothing measured is not zero.
    pub(super) fn project(&self) -> Value {
        if self.samples == 0 {
            return Value::Null;
        }
        json!({
            "samples": self.samples,
            "median_at_most": self.at_most(self.samples.div_ceil(2)),
            "p90_at_most": self.at_most(self.samples - self.samples / 10),
            "max": self.max,
        })
    }

    fn valid(&self) -> bool {
        let counted = self.buckets.values().copied();
        self.samples == counted.fold(0, u64::saturating_add)
            && self.buckets.values().all(|count| *count > 0)
            && match self.buckets.last_key_value() {
                Some((last, _)) => *last == bucket(self.max),
                None => self.max == 0,
            }
    }
}

/// Estimated tokens of the model requests with one purpose.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PurposeRow {
    /// None is unknown.
    purpose: Option<AssistantTurnPurpose>,
    /// All that the model saw except the tool schemas.
    pub(super) context: Distribution,
    pub(super) data: Distribution,
    pub(super) history: Distribution,
    pub(super) tool_schemas: Distribution,
    /// Requests whose tool schemas were not seen. That is not zero tokens.
    pub(super) requests_without_tool_schemas: u64,
}

impl PurposeRow {
    fn merge(&mut self, other: &Self) {
        self.context.merge(&other.context);
        self.data.merge(&other.data);
        self.history.merge(&other.history);
        self.tool_schemas.merge(&other.tool_schemas);
        self.requests_without_tool_schemas = self
            .requests_without_tool_schemas
            .saturating_add(other.requests_without_tool_schemas);
    }

    fn valid(&self) -> bool {
        [&self.context, &self.data, &self.history, &self.tool_schemas]
            .into_iter()
            .all(Distribution::valid)
    }

    fn name(&self) -> String {
        self.purpose
            .and_then(|purpose| serde_json::to_value(purpose).ok())
            .and_then(|name| name.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".to_owned())
    }

    fn project(&self) -> Value {
        json!({
            "context": self.context.project(),
            "data": self.data.project(),
            "history": self.history.project(),
            "tool_schemas": self.tool_schemas.project(),
            "requests_without_tool_schemas": self.requests_without_tool_schemas,
        })
    }
}

/// Everything measured on one day in UTC.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Day {
    date: Date,
    pub(super) messages: u64,
    pub(super) replies: u64,
    /// Stored replies whose first text was not seen, for example because the
    /// provider sends no live text.
    pub(super) replies_without_first_text: u64,
    pub(super) first_text_ms: Distribution,
    pub(super) reply_stored_ms: Distribution,
    purposes: Vec<PurposeRow>,
    pub(super) recalls: u64,
    pub(super) work_started: u64,
    /// Work that may have started.
    pub(super) work_unclear: u64,
    pub(super) queue_size: Distribution,
    pub(super) queue_oldest_secs: Distribution,
    pub(super) missed_reminders: u64,
}

impl Day {
    pub(super) fn new(date: Date) -> Self {
        Self {
            date,
            ..Self::default()
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        *self == Self::new(self.date)
    }

    pub(super) fn purpose(&mut self, purpose: Option<AssistantTurnPurpose>) -> &mut PurposeRow {
        let known = self.purposes.iter().position(|row| row.purpose == purpose);
        let index = known.unwrap_or_else(|| {
            self.purposes.push(PurposeRow {
                purpose,
                ..PurposeRow::default()
            });
            self.purposes.len() - 1
        });
        &mut self.purposes[index]
    }

    /// Add the values of `other`. The date stays.
    fn merge(&mut self, other: &Self) {
        for (count, more) in [
            (&mut self.messages, other.messages),
            (&mut self.replies, other.replies),
            (
                &mut self.replies_without_first_text,
                other.replies_without_first_text,
            ),
            (&mut self.recalls, other.recalls),
            (&mut self.work_started, other.work_started),
            (&mut self.work_unclear, other.work_unclear),
            (&mut self.missed_reminders, other.missed_reminders),
        ] {
            *count = count.saturating_add(more);
        }
        self.first_text_ms.merge(&other.first_text_ms);
        self.reply_stored_ms.merge(&other.reply_stored_ms);
        self.queue_size.merge(&other.queue_size);
        self.queue_oldest_secs.merge(&other.queue_oldest_secs);
        for row in &other.purposes {
            self.purpose(row.purpose).merge(row);
        }
    }

    fn valid(&self) -> bool {
        self.purposes.len() <= MAX_PURPOSES
            && self.purposes.iter().enumerate().all(|(index, row)| {
                row.valid()
                    && !self.purposes[..index]
                        .iter()
                        .any(|other| other.purpose == row.purpose)
            })
            && [
                &self.first_text_ms,
                &self.reply_stored_ms,
                &self.queue_size,
                &self.queue_oldest_secs,
            ]
            .into_iter()
            .all(Distribution::valid)
    }
}

/// Merge by date, oldest first, and keep only the newest days.
pub(super) fn merge_days(days: &mut Vec<Day>, more: &[Day]) {
    for day in more {
        match days.binary_search_by_key(&day.date, |day| day.date) {
            Ok(index) => days[index].merge(day),
            Err(index) => days.insert(index, day.clone()),
        }
    }
    let surplus = days.len().saturating_sub(MAX_DAYS);
    days.drain(..surplus);
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stored {
    version: u8,
    /// Oldest first.
    pub(super) days: Vec<Day>,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            version: VERSION,
            days: Vec::new(),
        }
    }
}

impl Stored {
    pub(super) fn valid(&self) -> bool {
        self.version == VERSION
            && self.days.len() <= MAX_DAYS
            && self.days.is_sorted_by(|one, next| one.date < next.date)
            && self.days.iter().all(Day::valid)
    }

    /// None while no day has a value.
    pub(super) fn project(&self) -> Option<Value> {
        let (first, last) = (self.days.first()?, self.days.last()?);
        let mut total = Day::new(last.date);
        for day in &self.days {
            total.merge(day);
        }
        let tokens: Map<String, Value> = total
            .purposes
            .iter()
            .map(|row| (row.name(), row.project()))
            .collect();
        Some(json!({
            "state": "recorded",
            "period_days": MAX_DAYS,
            "days_recorded": self.days.len(),
            "from": first.date,
            "to": last.date,
            "messages": total.messages,
            "replies": total.replies,
            "replies_without_first_text": total.replies_without_first_text,
            "first_text_ms": total.first_text_ms.project(),
            "reply_stored_ms": total.reply_stored_ms.project(),
            "tokens_by_purpose": tokens,
            "recalls": total.recalls,
            "work_started": total.work_started,
            "work_unclear": total.work_unclear,
            "event_queue": {
                "size": total.queue_size.project(),
                "oldest_age_secs": total.queue_oldest_secs.project(),
            },
            "missed_reminders": total.missed_reminders,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(values: &[u64]) -> Distribution {
        let mut distribution = Distribution::default();
        for value in values {
            distribution.add(*value);
        }
        distribution
    }

    #[test]
    fn a_distribution_keeps_buckets_and_never_names_more_than_its_maximum() {
        for (value, expected) in [(0, 0), (1, 1), (2, 2), (3, 2), (4, 3), (1 << 39, 40)] {
            assert_eq!(bucket(value), expected);
        }
        assert_eq!(bucket(u64::MAX), LAST_BUCKET);
        assert_eq!(Distribution::default().project(), Value::Null);
        assert_eq!(
            of(&[0]).project(),
            json!({"samples": 1, "median_at_most": 0, "p90_at_most": 0, "max": 0})
        );
        // 5 lies in the bucket up to 7, which is above every sample.
        assert_eq!(
            of(&[5]).project(),
            json!({"samples": 1, "median_at_most": 5, "p90_at_most": 5, "max": 5})
        );
        let mut values = vec![1; 8];
        values.extend([100, u64::MAX]);
        assert_eq!(
            of(&values).project(),
            json!({"samples": 10, "median_at_most": 1, "p90_at_most": 127, "max": u64::MAX})
        );
    }

    #[test]
    fn merging_equals_adding_and_a_changed_file_is_refused() {
        let mut one = of(&[0, 3, 900]);
        one.merge(&of(&[u64::MAX, 3]));
        assert_eq!(one, of(&[0, 3, 900, u64::MAX, 3]));
        assert!(one.valid() && Distribution::default().valid());
        one.samples += 1;
        assert!(!one.valid());
    }

    #[test]
    fn days_merge_by_date_and_only_the_newest_stay() {
        let date = |day| jiff::civil::date(2026, 3, day);
        let day = |number| {
            let mut day = Day::new(date(number));
            day.messages = 1;
            day.purpose(None).context.add(7);
            day
        };
        let mut days = Vec::new();
        merge_days(&mut days, &[day(3), day(1), day(3)]);
        let seen: Vec<_> = days.iter().map(|day| (day.date, day.messages)).collect();
        assert_eq!(seen, [(date(1), 1), (date(3), 2)]);
        assert_eq!(days[1].purposes.len(), 1);

        let more: Vec<Day> = (1..=20).map(day).collect();
        merge_days(&mut days, &more);
        assert_eq!(days.len(), MAX_DAYS);
        assert_eq!(days.first().map(|day| day.date), Some(date(7)));
        let mut stored = Stored {
            days,
            ..Stored::default()
        };
        assert!(stored.valid());
        stored.days.reverse();
        assert!(!stored.valid());
    }

    #[test]
    fn the_projection_has_no_number_for_what_was_not_measured() {
        assert_eq!(Stored::default().project(), None);
        let mut day = Day::new(jiff::civil::date(2026, 3, 1));
        assert!(day.is_empty());
        day.messages = 2;
        let row = day.purpose(Some(AssistantTurnPurpose::ExploreIdea));
        row.context.add(10);
        row.requests_without_tool_schemas = 1;
        assert!(!day.is_empty());
        let stored = Stored {
            days: vec![day],
            ..Stored::default()
        };
        let shown = stored.project().unwrap_or_default();
        assert_eq!(shown["messages"], 2);
        assert_eq!(shown["from"], "2026-03-01");
        for unknown in [
            &shown["first_text_ms"],
            &shown["event_queue"]["size"],
            &shown["tokens_by_purpose"]["explore_idea"]["tool_schemas"],
        ] {
            assert_eq!(unknown, &Value::Null);
        }
        let tokens = &shown["tokens_by_purpose"]["explore_idea"];
        assert_eq!(tokens["context"]["samples"], 1);
        assert_eq!(tokens["requests_without_tool_schemas"], 1);
    }
}
