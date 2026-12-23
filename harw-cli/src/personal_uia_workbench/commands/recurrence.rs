//! Calendar arguments of one ongoing schedule. The engine owns the calendar
//! arithmetic and all limits. This file only turns the reviewed local text
//! into its types and never consults the clock.

use clap::Args;
use harw_ops::workbench::agenda::{Plan, QuietHours, Recurrence, RecurrenceEnd, RecurrenceRule};
use harw_session_host::HostError;
use jiff::Timestamp;
use serde_json::{Value, json};

use crate::personal_uia_workbench::{calendar::quiet_hours, denied, unavailable};

/// Spread of recurring background checks unless the Owner chooses another.
pub(super) const DEFAULT_JITTER_SECS: u32 = 300;

// No doc comments on flattened argument groups, clap could show them as help
// of the command itself.
#[derive(Args, Debug)]
pub(super) struct Repeat {
    /// Kalenderregel eines fortlaufenden Termins: daily, Wochentage wie mon,fri oder monthly:15.
    #[arg(long, requires = "at")]
    every: Option<String>,
    /// Ortszeit der Kalenderregel als HH:MM in --time-zone.
    #[arg(long, requires = "every")]
    at: Option<String>,
    /// Letzter Kalendertag der Regel (JJJJ-MM-TT, einschließlich). Alternativ --count.
    #[arg(long, requires = "every", conflicts_with = "count")]
    until: Option<String>,
    /// Anzahl der ausgeführten Läufe. Zusammengefasste verpasste Termine zählen nicht mit.
    #[arg(long, requires = "every")]
    count: Option<u16>,
}

#[derive(Args, Debug)]
pub(super) struct Quiet {
    /// Beginn der täglichen Ruhezeit (HH:MM in --time-zone). Änderungsmeldungen warten bis zum Ende.
    #[arg(long, requires_all = ["quiet_until", "notify_changes"])]
    quiet_from: Option<String>,
    /// Ende der täglichen Ruhezeit (HH:MM in --time-zone).
    #[arg(long, requires = "quiet_from")]
    quiet_until: Option<String>,
}

/// The optional calendar part of a plan. The default is a plan without it.
#[derive(Default)]
pub(super) struct Calendar {
    pub(super) recurrence: Option<Recurrence>,
    pub(super) quiet_hours: Option<QuietHours>,
}

impl Repeat {
    pub(super) fn recurrence(
        &self,
        time_zone: &str,
        jitter_seconds: u32,
    ) -> Result<Option<Recurrence>, HostError> {
        let Some(every) = self.every.as_deref() else {
            return Ok(None);
        };
        let wall_time = self
            .at
            .as_deref()
            .and_then(|at| at.parse().ok())
            .ok_or_else(|| denied("Ortszeit mit --at als HH:MM angeben."))?;
        let end = match (self.until.as_deref(), self.count) {
            (Some(date), None) => RecurrenceEnd::Until {
                date: date
                    .parse()
                    .map_err(|_| denied("Letzten Tag mit --until als JJJJ-MM-TT angeben."))?,
            },
            (None, Some(runs)) => RecurrenceEnd::Count { runs },
            _ => {
                return Err(denied(
                    "Eine Kalenderregel benötigt genau ein Ende: --until oder --count.",
                ));
            }
        };
        Ok(Some(Recurrence {
            rule: rule(every)?,
            wall_time,
            timezone: time_zone.to_owned(),
            end,
            jitter_seconds,
        }))
    }
}

/// Weekdays are sorted but not deduplicated, so the engine refuses a list
/// that names a day twice instead of silently approving something else.
fn rule(value: &str) -> Result<RecurrenceRule, HostError> {
    let invalid =
        || denied("Kalenderregel als daily, Wochentage wie mon,fri oder monthly:15 angeben.");
    if value == "daily" {
        return Ok(RecurrenceRule::Daily {});
    }
    if let Some(day) = value.strip_prefix("monthly:") {
        return day
            .parse()
            .map(|day| RecurrenceRule::Monthly { day })
            .map_err(|_| invalid());
    }
    let mut weekdays = value
        .split(',')
        .map(|name| match name {
            "mon" => Some(1_u8),
            "tue" => Some(2),
            "wed" => Some(3),
            "thu" => Some(4),
            "fri" => Some(5),
            "sat" => Some(6),
            "sun" => Some(7),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    weekdays.sort_unstable();
    Ok(RecurrenceRule::Weekly { weekdays })
}

impl Quiet {
    /// `default` applies the usual night only where the command documents it.
    pub(super) fn hours(&self, default: bool) -> Result<Option<QuietHours>, HostError> {
        match (self.quiet_from.as_deref(), self.quiet_until.as_deref()) {
            (Some(from), Some(until)) => quiet_hours(from, until).map(Some),
            (None, None) if default => quiet_hours("22:00", "08:00").map(Some),
            (None, None) => Ok(None),
            _ => Err(denied(
                "Eine Ruhezeit benötigt --quiet-from und --quiet-until.",
            )),
        }
    }
}

/// Budget of a recurring check: every planned occurrence once.
pub(super) fn planned_runs(rule: &Recurrence, from: Timestamp) -> Result<u16, HostError> {
    let planned = rule
        .first(from)
        .and_then(|first| rule.occurrences(first))
        .map_err(denied)?;
    u16::try_from(planned.len()).map_err(|_| unavailable())
}

/// What the rule means in local time. The rule itself is part of the plan.
pub(super) fn preview(plan: &Plan, rule: &Recurrence) -> Result<Value, HostError> {
    let planned = rule.occurrences(plan.due_at).map_err(denied)?;
    let local = |at: &Timestamp| {
        at.in_tz(&plan.timezone)
            .map(|local| local.to_string())
            .map_err(|_| denied("Ungültige Zeitzone."))
    };
    let next = planned
        .iter()
        .take(3)
        .map(local)
        .collect::<Result<Vec<_>, _>>()?;
    let last = planned.last().map(local).transpose()?;
    Ok(json!({
        "planned_runs": planned.len(), "next_local": next, "last_local": last,
        "first_due": plan.first_due(), "missed": "coalesce_one_and_record_skipped",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet(from: Option<&str>, until: Option<&str>) -> Quiet {
        Quiet {
            quiet_from: from.map(str::to_owned),
            quiet_until: until.map(str::to_owned),
        }
    }

    fn repeat(every: &str, until: Option<&str>, count: Option<u16>) -> Repeat {
        Repeat {
            every: Some(every.to_owned()),
            at: Some("09:00".to_owned()),
            until: until.map(str::to_owned),
            count,
        }
    }

    #[test]
    fn a_rule_is_read_exactly_and_a_repeated_weekday_is_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(rule("daily")?, RecurrenceRule::Daily {});
        assert_eq!(
            rule("fri,mon")?,
            RecurrenceRule::Weekly {
                weekdays: vec![1, 5]
            }
        );
        assert_eq!(rule("monthly:15")?, RecurrenceRule::Monthly { day: 15 });
        for invalid in ["", "friday", "Mon", "mon,", "monthly:", "monthly:x"] {
            assert!(rule(invalid).is_err(), "{invalid}");
        }
        let from: Timestamp = "2026-10-23T00:00:00Z".parse()?;
        for refused in ["mon,mon", "monthly:0", "monthly:32"] {
            let recurrence = repeat(refused, None, Some(2))
                .recurrence("UTC", 0)?
                .ok_or("missing recurrence")?;
            assert!(recurrence.first(from).is_err(), "{refused}");
        }
        Ok(())
    }

    #[test]
    fn a_calendar_rule_needs_one_end_and_plans_every_occurrence()
    -> Result<(), Box<dyn std::error::Error>> {
        assert!(repeat("daily", None, None).recurrence("UTC", 0).is_err());
        assert!(
            repeat("daily", Some("2026-10-27"), Some(2))
                .recurrence("UTC", 0)
                .is_err()
        );
        assert!(
            repeat("daily", Some("tomorrow"), None)
                .recurrence("UTC", 0)
                .is_err()
        );
        let missing = Repeat {
            at: None,
            ..repeat("daily", None, Some(2))
        };
        assert!(missing.recurrence("UTC", 0).is_err());
        let absent = Repeat {
            every: None,
            at: None,
            until: None,
            count: None,
        };
        assert!(absent.recurrence("UTC", 0)?.is_none());

        // Friday to Tuesday across the end of summer time.
        let daily = repeat("daily", Some("2026-10-27"), None)
            .recurrence("Europe/Berlin", DEFAULT_JITTER_SECS)?
            .ok_or("missing recurrence")?;
        assert_eq!(daily.jitter_seconds, DEFAULT_JITTER_SECS);
        let from = "2026-10-23T00:00:00+02:00".parse()?;
        assert_eq!(planned_runs(&daily, from)?, 5);
        let first: Timestamp = "2026-10-23T09:00:00+02:00".parse()?;
        assert_eq!(daily.first(from)?, first);
        Ok(())
    }

    #[test]
    fn quiet_hours_are_complete_and_default_only_on_request()
    -> Result<(), Box<dyn std::error::Error>> {
        let night = QuietHours {
            from: "22:00".parse()?,
            until: "08:00".parse()?,
        };
        assert_eq!(quiet(None, None).hours(true)?, Some(night));
        assert_eq!(quiet(None, None).hours(false)?, None);
        let chosen = quiet(Some("12:30"), Some("13:00"));
        for default in [false, true] {
            assert_eq!(
                chosen.hours(default)?,
                Some(QuietHours {
                    from: "12:30".parse()?,
                    until: "13:00".parse()?,
                })
            );
        }
        assert!(quiet(Some("22:00"), None).hours(true).is_err());
        assert!(quiet(None, Some("08:00")).hours(true).is_err());
        assert!(quiet(Some("late"), Some("08:00")).hours(true).is_err());
        Ok(())
    }
}
