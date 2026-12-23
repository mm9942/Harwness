use super::*;
use crate::test_support::{TestError, TestResult, ctx};

fn rule(
    rule: RecurrenceRule,
    wall_time: &str,
    timezone: &str,
    end: RecurrenceEnd,
) -> TestResult<Recurrence> {
    Ok(Recurrence {
        rule,
        wall_time: wall_time.parse().map_err(ctx("wall time"))?,
        timezone: timezone.into(),
        end,
        jitter_seconds: 0,
    })
}

fn daily(wall_time: &str, timezone: &str, runs: u16) -> TestResult<Recurrence> {
    rule(
        RecurrenceRule::Daily {},
        wall_time,
        timezone,
        RecurrenceEnd::Count { runs },
    )
}

fn instant(text: &str) -> TestResult<Timestamp> {
    text.parse().map_err(ctx("instant"))
}

/// The planned instants from the first occurrence at or after `from`.
fn planned(recurrence: &Recurrence, from: &str) -> TestResult<Vec<String>> {
    let first = recurrence
        .first(instant(from)?)
        .map_err(ctx("first occurrence"))?;
    Ok(recurrence
        .occurrences(first)
        .map_err(ctx("occurrences"))?
        .iter()
        .map(ToString::to_string)
        .collect())
}

#[test]
fn friday_nine_stays_nine_across_the_end_of_summer_time() -> TestResult {
    let friday = rule(
        RecurrenceRule::Weekly { weekdays: vec![5] },
        "09:00",
        "Europe/Berlin",
        RecurrenceEnd::Count { runs: 2 },
    )?;
    assert_eq!(
        planned(&friday, "2026-10-20T00:00:00Z")?,
        ["2026-10-23T07:00:00Z", "2026-10-30T08:00:00Z"]
    );
    Ok(())
}

#[test]
fn a_missing_local_time_moves_and_a_repeated_one_runs_once() -> TestResult {
    let night = daily("02:30", "Europe/Berlin", 3)?;
    assert_eq!(
        planned(&night, "2026-03-28T00:00:00Z")?,
        [
            "2026-03-28T01:30:00Z",
            // 03:00 local, the first valid time after the gap.
            "2026-03-29T01:00:00Z",
            "2026-03-30T00:30:00Z"
        ]
    );
    assert_eq!(
        planned(&night, "2026-10-24T00:00:00Z")?,
        [
            "2026-10-24T00:30:00Z",
            "2026-10-25T00:30:00Z",
            "2026-10-26T01:30:00Z"
        ]
    );
    Ok(())
}

#[test]
fn a_gap_at_midnight_neither_loses_nor_repeats_an_occurrence() -> TestResult {
    // Saturday 23:30 does not exist and becomes Sunday 00:00.
    let late = daily("23:30", "America/Nuuk", 3)?;
    assert_eq!(
        planned(&late, "2026-03-28T01:00:00Z")?,
        [
            "2026-03-28T01:30:00Z",
            "2026-03-29T01:00:00Z",
            "2026-03-30T00:30:00Z"
        ]
    );
    let shifted = instant("2026-03-29T01:00:00Z")?;
    assert_eq!(late.first(shifted), Ok(shifted));
    let following = late
        .following(shifted, shifted, 2)
        .map_err(ctx("following"))?;
    assert_eq!(following.next, Some(instant("2026-03-30T00:30:00Z")?));
    assert_eq!(following.skipped, 0);
    Ok(())
}

#[test]
fn short_months_use_their_last_day_and_the_end_date_is_inclusive() -> TestResult {
    let monthly = |end| rule(RecurrenceRule::Monthly { day: 31 }, "10:00", "UTC", end);
    let from = "2026-01-31T00:00:00Z";
    let all = [
        "2026-01-31T10:00:00Z",
        "2026-02-28T10:00:00Z",
        "2026-03-31T10:00:00Z",
    ];
    assert_eq!(
        planned(&monthly(RecurrenceEnd::Count { runs: 3 })?, from)?,
        all
    );
    for (date, expected) in [("2026-03-31", &all[..]), ("2026-03-30", &all[..2])] {
        let date = date.parse().map_err(ctx("end date"))?;
        assert_eq!(
            planned(&monthly(RecurrenceEnd::Until { date })?, from)?,
            expected
        );
    }
    let date = "2026-02-27".parse().map_err(ctx("end date"))?;
    let single = monthly(RecurrenceEnd::Until { date })?;
    assert!(single.occurrences(instant(all[0])?).is_err());
    Ok(())
}

#[test]
fn misses_are_counted_from_the_anchor_until_the_rule_ends() -> TestResult {
    let anchor = instant("2026-05-01T09:00:00Z")?;
    let mut recurrence = daily("09:00", "UTC", 3)?;
    let late = instant("2026-05-04T10:00:00Z")?;
    let merged = recurrence
        .following(anchor, late, 1)
        .map_err(ctx("late run"))?;
    assert_eq!(merged.skipped, 3);
    assert_eq!(merged.next, Some(instant("2026-05-05T09:00:00Z")?));
    let done = recurrence
        .following(anchor, late, 3)
        .map_err(ctx("last run"))?;
    assert_eq!((done.next, done.skipped), (None, 0));
    recurrence.end = RecurrenceEnd::Until {
        date: "2026-05-03".parse().map_err(ctx("end date"))?,
    };
    let ended = recurrence
        .following(anchor, late, 1)
        .map_err(ctx("ended"))?;
    assert_eq!((ended.next, ended.skipped), (None, 2));
    Ok(())
}

#[test]
fn invalid_rules_are_refused_before_any_iteration() -> TestResult {
    let valid = daily("09:00", "UTC", 2)?;
    let from = Timestamp::UNIX_EPOCH;
    assert!(valid.first(from).is_ok());
    let mut refused = Vec::new();
    for weekdays in [vec![], vec![5, 1], vec![1, 1], vec![0], vec![8]] {
        refused.push(Recurrence {
            rule: RecurrenceRule::Weekly { weekdays },
            ..valid.clone()
        });
    }
    for day in [0, 32] {
        refused.push(Recurrence {
            rule: RecurrenceRule::Monthly { day },
            ..valid.clone()
        });
    }
    for runs in [0, 1, 367] {
        refused.push(Recurrence {
            end: RecurrenceEnd::Count { runs },
            ..valid.clone()
        });
    }
    refused.push(daily("09:00:01", "UTC", 2)?);
    refused.push(daily("09:00", "Europe/Nowhere", 2)?);
    refused.push(Recurrence {
        jitter_seconds: MAX_JITTER_SECS + 1,
        ..valid.clone()
    });
    for recurrence in refused {
        assert!(recurrence.first(from).is_err(), "{recurrence:?}");
        assert!(recurrence.occurrences(from).is_err());
        assert!(recurrence.following(from, from, 1).is_err());
    }
    let endless = Recurrence {
        end: RecurrenceEnd::Until {
            date: "2030-01-01".parse().map_err(ctx("end date"))?,
        },
        ..valid
    };
    assert!(endless.occurrences(from).is_err());
    Ok(())
}

#[test]
fn the_stored_form_is_strict_and_defaults_only_the_delay() -> TestResult {
    let parse = |rule: &str, end: &str| {
        serde_json::from_str::<Recurrence>(&format!(
            r#"{{"rule":{rule},"wall_time":"09:00","timezone":"UTC","end":{end}}}"#
        ))
    };
    let count = r#"{"kind":"count","runs":2}"#;
    let parsed = parse(r#"{"kind":"daily"}"#, count).map_err(ctx("daily"))?;
    assert_eq!(parsed, daily("09:00", "UTC", 2)?);
    let encoded = serde_json::to_string(&parsed).map_err(ctx("encode"))?;
    let decoded: Recurrence = serde_json::from_str(&encoded).map_err(ctx("decode"))?;
    assert_eq!(decoded, parsed);
    assert!(parse(r#"{"kind":"daily","every":2}"#, count).is_err());
    assert!(parse(r#"{"kind":"yearly"}"#, count).is_err());
    assert!(parse(r#"{"kind":"daily"}"#, r#"{"kind":"never"}"#).is_err());
    let until = r#"{"kind":"until","date":"2026-12-31"}"#;
    assert!(parse(r#"{"kind":"weekly","weekdays":[1,5]}"#, until).is_ok());
    Ok(())
}

#[test]
fn the_delay_is_bounded_stable_and_spread() -> TestResult {
    let mut recurrence = daily("09:00", "UTC", 20)?;
    let anchors = recurrence
        .occurrences(instant("2026-05-01T09:00:00Z")?)
        .map_err(ctx("occurrences"))?;
    let id = WorkId::from_str("check");
    assert!(
        anchors
            .iter()
            .all(|anchor| recurrence.delay(&id, *anchor).is_zero())
    );
    recurrence.jitter_seconds = MAX_JITTER_SECS;
    let delays = anchors
        .iter()
        .map(|anchor| recurrence.delay(&id, *anchor).as_secs())
        .collect::<Vec<_>>();
    assert!(
        delays
            .iter()
            .all(|delay| (0..=i64::from(MAX_JITTER_SECS)).contains(delay))
    );
    let first = delays.first().ok_or(TestError::Missing("delay"))?;
    assert!(delays.iter().any(|delay| delay != first));
    assert!(
        anchors
            .iter()
            .zip(&delays)
            .all(|(anchor, delay)| recurrence.delay(&id, *anchor).as_secs() == *delay)
    );
    Ok(())
}

#[test]
fn quiet_hours_end_at_the_next_valid_local_time() -> TestResult {
    let zone = TimeZone::get("Europe/Berlin").map_err(ctx("zone"))?;
    let window = |from: &str, until: &str| -> TestResult<QuietHours> {
        Ok(QuietHours {
            from: from.parse().map_err(ctx("from"))?,
            until: until.parse().map_err(ctx("until"))?,
        })
    };
    for (from, until, at, end) in [
        // Overnight across the end of summer time, before and after midnight.
        (
            "22:00",
            "08:00",
            "2026-10-24T21:00:00Z",
            "2026-10-25T07:00:00Z",
        ),
        (
            "22:00",
            "08:00",
            "2026-10-25T05:00:00Z",
            "2026-10-25T07:00:00Z",
        ),
        (
            "12:00",
            "14:00",
            "2026-05-01T10:30:00Z",
            "2026-05-01T12:00:00Z",
        ),
        // The end lies in the gap, then in the second pass of the hour.
        (
            "22:00",
            "02:30",
            "2026-03-29T00:30:00Z",
            "2026-03-29T01:00:00Z",
        ),
        (
            "22:00",
            "02:30",
            "2026-10-25T01:10:00Z",
            "2026-10-25T01:30:00Z",
        ),
    ] {
        let quiet = window(from, until)?;
        let at = instant(at)?;
        assert!(quiet.valid());
        assert!(quiet.contains(zone.to_datetime(at).time()));
        assert_eq!(quiet.end_after(&zone, at), Some(instant(end)?));
    }
    let night = window("22:00", "08:00")?;
    assert!(!night.contains(night.until));
    assert!(night.contains(night.from));
    assert!(!window("08:00", "08:00")?.valid());
    assert!(!window("22:00:30", "08:00")?.valid());
    Ok(())
}
