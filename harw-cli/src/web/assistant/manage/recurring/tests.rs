use super::*;

fn at(second: i64) -> Result<Timestamp> {
    Timestamp::new(second, 0).map_err(|_| Failure::Invalid)
}

fn visit() -> Visit {
    Visit::new(NonZeroU64::MIN, Instant::now() + BUDGET)
}

#[test]
fn scheduled_targets_require_current_status_and_the_observed_revision() -> Result<()> {
    let mut visit = visit();
    visit.schedule_expiry = Some(at(400)?);
    let row = Row {
        id: "one-shot".into(),
        revision: u64::MAX - 4,
        kind: Kind::Reminder,
        status: Status::Scheduled,
        next_due: Some(at(220)?),
        expires_at: at(300)?,
        time_zone: "UTC".into(),
        runs: 0,
        last_run_at: None,
        last_change: None,
    };
    let free = visit.index(Target::Schedule {
        row: row.clone(),
        busy: false,
    })?;
    let busy = visit.index(Target::Schedule {
        row: row.clone(),
        busy: true,
    })?;
    let paused = visit.index(Target::Schedule {
        row: Row {
            status: Status::Paused,
            ..row.clone()
        },
        busy: false,
    })?;
    let research = visit.index(Target::Schedule {
        row: Row {
            kind: Kind::Research,
            ..row
        },
        busy: false,
    })?;
    let now = at(90)?;
    let pause = |handle: String| visit.control(&Change::PauseSchedule { handle }, now);
    assert!(
        matches!(pause(free.clone()),Ok(Control::Pause {id,expected}) if id=="one-shot" && expected==u64::MAX-4)
    );
    assert!(pause(busy.clone()).is_err());
    assert!(pause(paused.clone()).is_err());
    assert!(
        visit
            .control(&Change::CancelSchedule { handle: paused }, now)
            .is_ok()
    );
    let snooze = |handle: String, second: i64| {
        visit.control(
            &Change::Snooze {
                handle,
                due_at: at(second)?.to_string(),
            },
            now,
        )
    };
    assert!(snooze(free.clone(), 220).is_err());
    assert!(snooze(free.clone(), 300).is_err());
    assert!(snooze(free.clone(), 280).is_ok());
    assert!(snooze(research, 280).is_err());
    assert!(snooze(busy, 280).is_err());
    assert!(
        visit
            .control(&Change::CancelSchedule { handle: free }, at(300)?)
            .is_err()
    );
    Ok(())
}

#[test]
fn reminder_uses_the_opened_note_and_is_bounded_by_its_live_lease_and_the_grant() -> Result<()> {
    let mut visit = visit();
    visit.schedule_expiry = Some(at(400)?);
    let remind = Change::Remind {
        id: "wake".into(),
        due_at: at(120)?.to_string(),
        expires_at: at(320)?.to_string(),
        time_zone: "UTC".into(),
    };
    assert!(visit.control(&remind, at(60)?).is_err());
    visit.reminder = Some(notebook::ReminderNote {
        id: "opened".into(),
        revision: 83,
        digest: blake3::hash(b"message"),
        until: Instant::now() + BUDGET,
    });
    assert!(
        matches!(visit.control(&remind,at(60)?),Ok(Control::Remind {note,note_revision:83,..}) if note=="opened")
    );
    assert!(visit.control(&remind, at(120)?).is_err());
    visit.schedule_expiry = Some(at(300)?);
    assert!(visit.control(&remind, at(60)?).is_err());
    visit.schedule_expiry = Some(at(400)?);
    visit.reminder.as_mut().ok_or(Failure::Review)?.until = Instant::now();
    assert!(visit.control(&remind, at(60)?).is_err());
    Ok(())
}

#[test]
fn quiet_hours_preserve_midnight_and_watch_is_independently_granted() -> Result<()> {
    let mut visit = visit();
    visit.outreach = Some(Outreach {
        revision: 90,
        enabled: true,
        watching: false,
        can_watch: false,
        paused_until: Some(at(360)?),
    });
    let handle = visit.index(Target::Contact(Contact {
        id: "a".repeat(64),
        time_zone: "Europe/Berlin".into(),
        from_minute: 22 * 60,
        until_minute: 7 * 60,
        expires_at: at(900)?,
    }))?;
    let now = at(60)?;
    let quiet = |from: u16, to: u16| {
        visit.restrict(
            &Change::QuietHours {
                handle: handle.clone(),
                from_minute: from * 60,
                until_minute: to * 60,
            },
            now,
        )
    };
    assert!(quiet(22, 7).is_err());
    assert!(quiet(23, 8).is_err());
    assert!(quiet(7, 22).is_err());
    assert!(matches!(
        quiet(21, 8),
        Ok((
            90,
            Restrict::QuietHours {
                from_minute: 1260,
                until_minute: 480,
                ..
            }
        ))
    ));
    assert!(
        visit
            .restrict(
                &Change::WithdrawContact {
                    handle: handle.clone()
                },
                at(900)?
            )
            .is_err()
    );
    assert!(
        visit
            .restrict(
                &Change::WithdrawContact {
                    handle: "other".into()
                },
                now
            )
            .is_err()
    );
    for seconds in [100, 360, 87_000] {
        assert!(
            visit
                .restrict(
                    &Change::PauseOutreach {
                        until: at(seconds)?.to_string()
                    },
                    now
                )
                .is_err()
        );
    }
    assert!(
        visit
            .restrict(
                &Change::PauseOutreach {
                    until: at(600)?.to_string()
                },
                now
            )
            .is_ok()
    );
    let watch = Change::WatchInbox { enabled: true };
    assert!(visit.restrict(&watch, now).is_err());
    let policy = visit.outreach.as_mut().ok_or(Failure::Review)?;
    policy.enabled = false;
    policy.can_watch = true;
    assert!(visit.restrict(&watch, now).is_ok());
    assert!(visit.restrict(&Change::StopOutreach {}, now).is_err());
    Ok(())
}
