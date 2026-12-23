use super::*;
use clap::Parser;
use harw_knowledge::workbench::assistant::NoteRef;

#[derive(Parser)]
struct Parse {
    #[command(flatten)]
    args: NotebookArgs,
}

#[test]
fn commands_do_not_accept_ambient_identity_or_free_form_timers() {
    assert!(Parse::try_parse_from(["notebook", "--device", "owner", "list"]).is_err());
    let prefix = ["notebook", "--device", "owner", "--instance", "named"];
    let command = |tail: &[&str]| Parse::try_parse_from([prefix.as_slice(), tail].concat());
    assert!(command(&["remind", "--id", "reminder", "--note", "note"]).is_err());
    assert!(command(&["run-due", "--force"]).is_err());
    assert!(command(&["create", "--id", "note", "--text", "private"]).is_err());
    assert!(command(&["run-due", "--id", "reminder"]).is_ok());
    let series = [
        "remind-series",
        "--id",
        "water",
        "--note",
        "note",
        "--revision",
        "1",
        "--due-at",
        "2026-10-23T09:00:00+02:00",
        "--expires-at",
        "2026-10-28T09:00:00+01:00",
    ];
    let with = |tail: &[&str]| command(&[series.as_slice(), tail].concat());
    assert!(with(&["--every-days", "1"]).is_err());
    assert!(with(&["--count", "5"]).is_err());
    assert!(with(&["--every-days", "1", "--count", "5"]).is_ok());
    assert!(command(&["cancel-series"]).is_err());
    assert!(command(&["cancel-series", "--id", "x"]).is_ok());
    assert!(instant("tomorrow").is_err());
    assert!(instant("2026-10-25T02:30:00").is_err());
    assert!(instant("2026-10-25T02:30:00+02:00").is_ok());
}

#[test]
fn stdin_is_bounded_and_structured_data_cannot_inject_an_action() -> Result<(), HostError> {
    let source = read_content(b"check again tomorrow\r\n".as_slice(), false)?;
    assert_eq!(source.text, "check again tomorrow\n");
    assert!(read_content(vec![b'x'; MAX_NOTE_BYTES + 1].as_slice(), false).is_err());
    assert!(read_content(b"secret = sk-abcdefghijklmnopqrstuvwxyz".as_slice(), false).is_err());
    assert!(
        read_content(
            br#"{"text":"check","tags":[],"checklist":[],"schedule":"daily"}"#.as_slice(),
            true,
        )
        .is_err()
    );
    let list = read_content(
        br#"{"text":"check","tags":["travel"],"checklist":[{"text":"ticket","done":false}]}"#
            .as_slice(),
        true,
    )?;
    assert_eq!(list.checklist.len(), 1);
    Ok(())
}

fn first(due_at: &str, expires_at: &str) -> Result<Plan, HostError> {
    Ok(Plan {
        id: id("water")?,
        source: NoteRef {
            id: id("note")?,
            revision: 1,
            receipt: ContentDigest::of(b"note"),
        },
        action: Action::Reminder,
        due_at: instant(due_at)?,
        timezone: "Europe/Berlin".into(),
        expires_at: instant(expires_at)?,
        recurrence: None,
        quiet_hours: None,
    })
}

fn local(plans: &[Plan]) -> Result<Vec<String>, HostError> {
    plans
        .iter()
        .map(|plan| {
            plan.due_at
                .in_tz(&plan.timezone)
                .map(|at| at.datetime().to_string())
                .map_err(|_| denied("time zone"))
        })
        .collect()
}

#[test]
fn a_series_keeps_the_local_time_and_each_occurrence_ends_at_the_next() -> Result<(), HostError> {
    for (due, end, days) in [
        (
            "2026-10-23T09:00:00+02:00",
            "2026-10-28T09:00:00+01:00",
            [
                "2026-10-23",
                "2026-10-24",
                "2026-10-25",
                "2026-10-26",
                "2026-10-27",
            ],
        ),
        (
            "2026-03-27T09:00:00+01:00",
            "2026-04-01T09:00:00+02:00",
            [
                "2026-03-27",
                "2026-03-28",
                "2026-03-29",
                "2026-03-30",
                "2026-03-31",
            ],
        ),
    ] {
        let reviewed = first(due, end)?;
        let plans = occurrences(reviewed.clone(), 1, 5)?;
        assert_eq!(local(&plans)?, days.map(|day| format!("{day}T09:00:00")));
        for (index, plan) in plans.iter().enumerate() {
            assert_eq!(plan.id.as_str(), format!("water-{:02}", index + 1));
            assert!(in_series(&reviewed.id, &plan.id));
            let next = plans.get(index + 1).map(|next| next.due_at);
            assert_eq!(plan.expires_at, next.unwrap_or(reviewed.expires_at));
            assert_eq!(plan.source, reviewed.source);
            assert_eq!(plan.action, Action::Reminder);
        }
    }
    assert!(!in_series(&id("water")?, &id("water-1")?));
    assert!(!in_series(&id("water")?, &id("water-011")?));
    assert!(!in_series(&id("water")?, &id("water-bottle-01")?));
    Ok(())
}

#[test]
fn a_skipped_local_time_shifts_only_that_day_and_an_ambiguous_one_runs_once()
-> Result<(), HostError> {
    let spring = first("2026-03-28T02:30:00+01:00", "2026-03-31T02:30:00+02:00")?;
    assert_eq!(
        local(&occurrences(spring, 1, 3)?)?,
        [
            "2026-03-28T02:30:00",
            "2026-03-29T03:30:00",
            "2026-03-30T02:30:00",
        ]
    );
    let autumn = first("2026-10-24T02:30:00+02:00", "2026-10-27T02:30:00+01:00")?;
    assert_eq!(
        occurrences(autumn, 1, 3)?[1].due_at,
        instant("2026-10-25T02:30:00+02:00")?
    );
    Ok(())
}

#[test]
fn a_series_is_bounded_and_ends_after_its_last_occurrence() -> Result<(), HostError> {
    let plan = first("2026-10-23T09:00:00+02:00", "2026-10-28T09:00:00+01:00")?;
    for (every_days, count) in [(0, 2), (91, 2), (1, 0), (1, 1), (1, 31)] {
        assert!(occurrences(plan.clone(), every_days, count).is_err());
    }
    assert!(occurrences(plan.clone(), 1, 5).is_ok());
    // The sixth occurrence would start exactly at the exclusive end.
    assert!(occurrences(plan.clone(), 1, 6).is_err());
    assert!(occurrences(plan, 7, 2).is_err());
    let long = Plan {
        id: id(&"a".repeat(78))?,
        ..first("2026-10-23T09:00:00+02:00", "2026-10-28T09:00:00+01:00")?
    };
    assert!(occurrences(long, 1, 2).is_err());
    Ok(())
}

#[test]
fn a_calendar_rule_is_complete_and_never_mixed_with_another_repetition() {
    let prefix = ["notebook", "--device", "owner", "--instance", "named"];
    let schedule = [
        "--id",
        "check",
        "--note",
        "note",
        "--revision",
        "1",
        "--due-at",
        "2026-10-23T00:00:00+02:00",
        "--expires-at",
        "2026-12-01T12:00:00+01:00",
    ];
    let source = ["--url", "https://docs.rs/example/", "--term", "version"];
    let parses = |command: &[&str], tail: &[&str]| {
        Parse::try_parse_from([&prefix[..], command, &schedule, tail].concat()).is_ok()
    };
    let remind = |tail: &[&str]| parses(&["remind"], tail);
    let weekly = ["--every", "fri", "--at", "09:00", "--count", "4"];
    assert!(remind(&[]));
    assert!(remind(&weekly));
    assert!(remind(
        &[&weekly[..], &["--timezone", "Europe/Berlin"]].concat()
    ));
    assert!(remind(&["--time-zone", "Europe/Berlin"]));
    assert!(remind(&[
        "--every",
        "daily",
        "--at",
        "09:00",
        "--until",
        "2026-11-30"
    ]));
    for refused in [
        &["--at", "09:00"][..],
        &["--every", "fri", "--count", "4"],
        &["--count", "4"],
        &["--until", "2026-11-30"],
        &["--jitter-seconds", "60"],
        &["--quiet-from", "22:00", "--quiet-until", "08:00"],
    ] {
        assert!(!remind(refused), "{refused:?}");
    }
    assert!(!remind(&[&weekly[..], &["--until", "2026-11-30"]].concat()));

    let research = |tail: &[&str]| parses(&["research"], &[&source[..], tail].concat());
    let notify = [&weekly[..], &["--notify-changes"]].concat();
    let quiet = ["--quiet-from", "21:00", "--quiet-until", "07:00"];
    let interval = ["--every-seconds", "300", "--max-runs", "2"];
    assert!(research(&["--source", "turn.json"]));
    assert!(research(&interval));
    assert!(research(
        &[&interval[..], &["--notify-changes"], &quiet].concat()
    ));
    assert!(research(&weekly));
    assert!(research(
        &[&weekly[..], &["--jitter-seconds", "0"]].concat()
    ));
    assert!(research(&[&notify[..], &quiet].concat()));
    assert!(research(&[&notify[..], &["--no-quiet-hours"]].concat()));
    assert!(!research(&[]));
    assert!(!research(&["--every-seconds", "300"]));
    // An option of the calendar form is refused, never dropped silently.
    for calendar in [
        &["--jitter-seconds", "60"][..],
        &["--at", "09:00"],
        &["--count", "4"],
        &["--until", "2026-11-30"],
        &["--notify-changes", "--no-quiet-hours"],
    ] {
        assert!(
            !research(&[&interval[..], calendar].concat()),
            "{calendar:?}"
        );
    }
    assert!(!research(&["--max-runs", "2", "--at", "09:00"]));
    for other in [
        &["--at", "09:00"][..],
        &["--count", "4"],
        &["--until", "2026-11-30"],
        &["--jitter-seconds", "60"],
        &["--no-quiet-hours"],
        &quiet,
    ] {
        assert!(
            !research(&[&["--source", "turn.json"][..], other].concat()),
            "{other:?}"
        );
    }
    for mixed in [
        &["--every-seconds", "300"][..],
        &["--max-runs", "4"],
        &["--source", "turn.json"],
        // Without notices there is nothing to hold.
        &quiet,
        &["--no-quiet-hours"],
    ] {
        assert!(!research(&[&weekly[..], mixed].concat()), "{mixed:?}");
    }
    assert!(!research(&[&notify[..], &quiet[..2]].concat()));
    assert!(!research(
        &[&notify[..], &quiet, &["--no-quiet-hours"]].concat()
    ));

    let health = |tail: &[&str]| {
        let base = ["--source-receipt", "receipt"];
        parses(&["setup-health"], &[&base[..], &interval, tail].concat())
    };
    assert!(health(&[]));
    assert!(health(&[&quiet[..], &["--notify-changes"]].concat()));
    assert!(!health(&quiet));
    assert!(!health(&weekly));
    assert!(health(&["--extended"]));
    assert!(health(&["--extended", "--online-update-check"]));
    assert!(!health(&["--online-update-check"]));
}

#[test]
fn only_the_extended_setup_preview_names_the_further_checks() {
    let older = setup_budget(None);
    assert_eq!(
        older,
        json!({
            "role": "local_setup_status", "network": false, "resolves_credentials": false,
            "remote_setup_read": "five_status_flags_and_observation_time_for_this_enrollment_only",
            "changes_configuration": false, "starts_services": false, "automatic_repair": false,
            "checks": ["local_configuration", "private_auth_metadata", "local_storage",
                "provider_and_uia_configuration"],
            "missed": "coalesce_one",
            "change_rule": "local_status_or_configuration_revision_changed",
        })
    );
    for online_update_check in [false, true] {
        let preview = setup_budget(Some(&SetupScope {
            baseline: ContentDigest::of(b"approved"),
            online_update_check,
        }));
        assert_eq!(preview["network"], online_update_check);
        assert_eq!(preview["update_request"].is_object(), online_update_check);
        for effect in [
            "resolves_credentials",
            "changes_configuration",
            "starts_services",
            "automatic_repair",
        ] {
            assert_eq!(preview[effect], false);
        }
        let checks = preview["checks"].as_array().map_or(&[][..], Vec::as_slice);
        assert_eq!(checks.len(), 11);
        // One next step for each further check.
        for check in &checks[4..] {
            assert!(
                check
                    .as_str()
                    .is_some_and(|check| preview["next_steps"][check].is_string())
            );
        }
    }
}
