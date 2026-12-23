//! The same persisted calendar serves local controls, remote device
//! reviews and the actual gateway sweep. No network or provider required.
use super::*;
use crate::personal_uia_workbench::setup::scheduling_fixture as visit;
use harw_protocol::uia::{
    AssistantScheduleChange as Change, AssistantScheduleStatus as Status,
    AssistantSchedulingAction as Action, AssistantSchedulingResult as Reply,
};
use std::cell::Cell;

fn inspect() -> Action {
    Action::Inspect { offset: 0 }
}

fn review(change: Change, result: Reply) -> TestResult<Action> {
    let Reply::Review {
        review,
        review_until,
        message,
    } = result
    else {
        return Err("missing schedule review".into());
    };
    if matches!(change, Change::Remind { .. }) {
        assert_eq!(message.as_deref(), Some("owner text"));
    } else {
        assert!(message.is_none());
    }
    Ok(Action::Apply {
        change,
        review,
        review_until,
    })
}

#[test]
fn existing_notebook_share_cannot_schedule_and_review_never_writes_or_survives_revocation()
-> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, target, other, expiry, _) = enroll(root.path())?;
    let enable = ["scheduling", "--access", "on"];
    assert!(invoke(&owner, &target, &enable, b"").is_err());
    confirm(&owner, &target, &["share", "--access", "read"])?;
    invoke(&owner, &target, &["create", "--id", "trip"], b"owner text")?;
    let inspect_current = || visit(&owner.home, &target, None, inspect(), &|| true);
    assert!(inspect_current().is_err());
    confirm(&owner, &target, &enable)?;
    let (answer, witness) = inspect_current()?;
    assert!(
        matches!(answer.result,Reply::View{rows,busy,..} if rows.is_empty() && busy.is_empty())
    );
    let revision = Some(answer.sharing_revision);
    let call = |action| visit(&owner.home, &target, revision, action, &|| true);
    let due = Timestamp::now().checked_add(SignedDuration::from_secs(120))?;
    let remind = Change::Remind {
        id: "one".into(),
        note: "trip".into(),
        note_revision: 1,
        due_at: due,
        time_zone: "UTC".into(),
        expires_at: expiry,
    };
    let (preview, preview_witness) = call(Action::Preview {
        change: remind.clone(),
    })?;
    let apply = review(remind, preview.result)?;
    let local = || invoke(&owner, &target, &["scheduled"], b"");
    assert_eq!(local()?["schedules"], json!([]));
    let mut altered = apply.clone();
    if let Action::Apply {
        change: Change::Remind { time_zone, .. },
        ..
    } = &mut altered
    {
        *time_zone = "Europe/Berlin".into();
    }
    assert!(call(altered).is_err());
    let attached = Cell::new(true);
    assert!(
        visit(&owner.home, &target, revision, apply.clone(), &|| attached
            .replace(false))
        .is_err()
    );
    assert_eq!(local()?["schedules"], json!([]));
    witness.while_current(&mut || Ok(()))?;
    preview_witness.while_current(&mut || Ok(()))?;
    assert!(
        matches!(call(apply.clone())?.0.result,Reply::Applied{row} if row.status==Status::Scheduled && row.revision==1 && row.next_due==Some(due))
    );
    assert!(witness.while_current(&mut || Ok(())).is_err());
    assert!(matches!(call(apply)?.0.result, Reply::Conflict));
    assert_eq!(
        local()?["schedules"].as_array().ok_or("schedules")?.len(),
        1
    );
    confirm(&owner, &other, &["enable"])?;
    confirm(&owner, &other, &["share", "--access", "edit"])?;
    confirm(&owner, &other, &enable)?;
    assert!(
        matches!(visit(&owner.home,&other,None,inspect(),&||true)?.0.result,Reply::View{rows,..} if rows.is_empty())
    );
    let (old, stale) = inspect_current()?;
    confirm(&owner, &target, &["share", "--access", "edit"])?;
    assert!(stale.while_current(&mut || Ok(())).is_err());
    assert!(inspect_current().is_err());
    confirm(&owner, &target, &enable)?;
    let (new, _) = inspect_current()?;
    assert_ne!(old.sharing_revision, new.sharing_revision);
    assert!(call(inspect()).is_err());
    assert!(
        matches!(new.result,Reply::View{rows,..} if rows.first().is_some_and(|row|row.status==Status::Revoked))
    );
    Ok(())
}

#[test]
fn snooze_only_delays_a_reminder_pause_and_cancel_cannot_restart_a_schedule() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, target, _, expiry, _) = enroll(root.path())?;
    confirm(&owner, &target, &["share", "--access", "edit"])?;
    confirm(&owner, &target, &["scheduling", "--access", "on"])?;
    invoke(&owner, &target, &["create", "--id", "trip"], b"owner text")?;
    let revision = Some(
        visit(&owner.home, &target, None, inspect(), &|| true)?
            .0
            .sharing_revision,
    );
    let call = |action| visit(&owner.home, &target, revision, action, &|| true);
    let reviewed = |change: Change| -> TestResult<Action> {
        review(change.clone(), call(Action::Preview { change })?.0.result)
    };
    let due = Timestamp::now().checked_add(SignedDuration::from_secs(120))?;
    let remind = Change::Remind {
        id: "one".into(),
        note: "trip".into(),
        note_revision: 1,
        due_at: due,
        time_zone: "UTC".into(),
        expires_at: expiry,
    };
    let initial = reviewed(remind.clone())?;
    invoke(
        &owner,
        &target,
        &["edit", "--id", "trip", "--revision", "1"],
        b"newer text",
    )?;
    assert!(matches!(call(initial)?.0.result, Reply::Conflict));
    invoke(
        &owner,
        &target,
        &["edit", "--id", "trip", "--revision", "2"],
        b"owner text",
    )?;
    let mut remind = remind;
    if let Change::Remind { note_revision, .. } = &mut remind {
        *note_revision = 3;
    }
    assert!(matches!(
        call(reviewed(remind)?)?.0.result,
        Reply::Applied { .. }
    ));
    let later = due.checked_add(SignedDuration::from_secs(120))?;
    let snooze = |due_at| Change::Snooze {
        id: "one".into(),
        expected: 1,
        due_at,
    };
    for stamp in [due, expiry] {
        assert!(matches!(
            call(Action::Preview {
                change: snooze(stamp)
            })?
            .0
            .result,
            Reply::Protected
        ));
    }
    let old = reviewed(Change::Pause {
        id: "one".into(),
        expected: 1,
    })?;
    assert!(
        matches!(call(reviewed(snooze(later))?)?.0.result,Reply::Applied{row} if row.revision==2 && row.next_due==Some(later))
    );
    assert!(matches!(call(old)?.0.result, Reply::Conflict));
    assert!(
        matches!(call(reviewed(Change::Pause{id:"one".into(),expected:2})?)?.0.result,
        Reply::Applied{row} if row.revision==3 && row.status==Status::Paused)
    );
    assert!(matches!(
        call(Action::Preview {
            change: Change::Snooze {
                id: "one".into(),
                expected: 3,
                due_at: later
            }
        })?
        .0
        .result,
        Reply::Protected
    ));
    let stop = reviewed(Change::Cancel {
        id: "one".into(),
        expected: 3,
    })?;
    assert!(
        matches!(call(stop.clone())?.0.result,Reply::Applied{row} if row.revision==4 && row.status==Status::Cancelled && row.next_due.is_none())
    );
    assert!(matches!(call(stop)?.0.result, Reply::Conflict));
    assert!(matches!(
        call(Action::Preview {
            change: Change::Pause {
                id: "one".into(),
                expected: 4
            }
        })?
        .0
        .result,
        Reply::Protected
    ));
    Ok(())
}
