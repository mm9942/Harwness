//! Civil calendar from only the explicit fictional persona anchor. The
//! coordinator's publication clock is an independent, optional observation.

use harw_agent_dsl::persona::{PersonaAge, PersonaDate};
use jiff::{Timestamp, tz::TimeZone};
use serde_json::{Value, json};

pub(crate) fn zone(age: &PersonaAge) -> Option<&str> {
    match age {
        PersonaAge::Fixed { .. } | PersonaAge::Unspecified {} => None,
        PersonaAge::BirthDate { timezone, .. } | PersonaAge::Anchored { timezone, .. } => {
            Some(timezone)
        }
    }
}

pub(crate) fn civil(age: &PersonaAge, instant: Timestamp) -> Option<PersonaDate> {
    let date = instant.to_zoned(TimeZone::get(zone(age)?).ok()?).date();
    PersonaDate::from_calendar_date(
        i32::from(date.year()),
        date.month().unsigned_abs(),
        date.day().unsigned_abs(),
    )
    .ok()
}

pub(super) fn available(age: Option<&PersonaAge>, now: Timestamp) -> bool {
    age.is_none_or(|age| {
        zone(age).is_none() || civil(age, now).and_then(|d| age.age_on(d)).is_some()
    })
}

/// The next anniversary on or after the local date. An age without a date, or
/// outside its calendar, has none.
pub(super) fn next_anniversary(age: &PersonaAge, now: Timestamp) -> Option<PersonaDate> {
    let today = civil(age, now).filter(|today| age.age_on(*today).is_some())?;
    let year = today.date().year();
    [year, year + 1]
        .into_iter()
        .filter_map(|year| age.anniversary_in(year))
        .find(|&day| day >= today)
}

pub(super) fn status(age: Option<&PersonaAge>, now: Timestamp) -> Value {
    let (kind, age) = match age {
        None | Some(PersonaAge::Unspecified {}) => return json!({"state": "unspecified"}),
        Some(PersonaAge::Fixed { .. }) => return json!({"state": "fixed"}),
        Some(age @ PersonaAge::BirthDate { .. }) => ("fictional_birth_date", age),
        Some(age @ PersonaAge::Anchored { .. }) => ("fictional_age_anchor", age),
    };
    let Some(today) = civil(age, now).filter(|today| age.age_on(*today).is_some()) else {
        return json!({"kind": kind, "state": "outside_supported_calendar"});
    };
    let next = next_anniversary(age, now);
    json!({
        "kind": kind, "state": "available", "local_date": today,
        "next_anniversary": next, "anniversary_today": next == Some(today),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_agent_dsl::persona::LeapDay;

    #[test]
    fn host_clock_uses_iana_date_and_preserves_unknowns() -> Result<(), Box<dyn std::error::Error>>
    {
        let age = PersonaAge::BirthDate {
            birth_date: PersonaDate::parse("2000-02-29")?,
            timezone: "Europe/Berlin".into(),
            leap_day: LeapDay::March1,
        };
        let instant: Timestamp = "2025-02-28T23:00:00Z".parse()?;
        let today = status(Some(&age), instant);
        assert_eq!(today["anniversary_today"], true);
        assert_eq!(today["next_anniversary"], "2025-03-01");
        assert_eq!(
            status(Some(&age), "2025-03-01T23:00:00Z".parse()?)["next_anniversary"],
            "2026-03-01"
        );
        assert!(!available(Some(&age), Timestamp::UNIX_EPOCH));
        assert!(
            status(Some(&age), Timestamp::UNIX_EPOCH)
                .get("next_anniversary")
                .is_none()
        );
        assert!(
            status(Some(&PersonaAge::Fixed { years: 7 }), instant)
                .get("next_anniversary")
                .is_none()
        );
        assert_eq!(
            status(None, instant),
            status(Some(&PersonaAge::Unspecified {}), instant)
        );
        Ok(())
    }
}
