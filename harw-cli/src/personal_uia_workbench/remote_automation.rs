//! Device reviews of the automation call against the persisted calendar.
use super::*;
use crate::personal_uia_workbench::setup::automation_fixture as visit;
use harw_protocol::uia::{
    AssistantAutomationAction as Action, AssistantAutomationChange as Change,
    AssistantAutomationResult as Reply, AssistantAutomationSource as Source,
    AssistantAutomationTiming as Timing,
};

#[test]
fn each_right_is_separate_and_only_apply_writes() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, target, _, expiry, _) = enroll(root.path())?;
    let right = |name| ["scheduling", "--enrollment", name, "--access", "on"];
    let page = || {
        visit(
            &owner.home,
            &target,
            None,
            Action::Page { offset: 0 },
            &|| true,
        )
    };
    confirm(&owner, &target, &["share", "--access", "read"])?;
    invoke(&owner, &target, &["create", "--id", "trip"], b"owner text")?;
    assert!(invoke(&owner, &target, &right("automation-reminders"), b"").is_err());
    confirm(&owner, &target, &["scheduling", "--access", "on"])?;
    assert!(page().is_err());
    confirm(&owner, &target, &right("automation-reminders"))?;
    let shown = page()?.0;
    assert!(shown.access.reminders && !shown.access.research && !shown.access.save_results);
    let revision = Some(shown.sharing_revision);
    let call = |action| visit(&owner.home, &target, revision, action, &|| true);
    let source = || Source {
        note: "trip".into(),
        revision: 1,
    };
    let due_at = Timestamp::now().checked_add(SignedDuration::from_secs(120))?;
    let research = Change::CreateResearch {
        id: "watch".into(),
        source: source(),
        url: "https://example.org/".into(),
        term: "text".into(),
        timing: Timing::Interval {
            first_due: due_at,
            time_zone: "UTC".into(),
            seconds: 300,
            max_runs: 2,
            expires_at: expiry,
        },
        notify_changes: true,
    };
    assert!(call(Action::Preview { change: research }).is_err());
    let change = Change::CreateReminder {
        id: "one".into(),
        source: source(),
        timing: Timing::Once {
            due_at,
            time_zone: "UTC".into(),
            expires_at: expiry,
        },
    };
    let Reply::Review {
        review,
        review_until,
        message,
        ..
    } = call(Action::Preview {
        change: change.clone(),
    })?
    .0
    .result
    else {
        return Err("missing review".into());
    };
    assert_eq!(message.as_deref(), Some("owner text"));
    let stored = || invoke(&owner, &target, &["scheduled"], b"");
    assert_eq!(stored()?["schedules"], json!([]));
    let apply = Action::Apply {
        change,
        review,
        review_until,
    };
    assert!(matches!(
        call(apply.clone())?.0.result,
        Reply::Applied { row, replay: false } if row.revision == 1
    ));
    assert!(matches!(
        call(apply)?.0.result,
        Reply::Conflict {
            current_revision: Some(1),
            ..
        }
    ));
    confirm(&owner, &target, &right("automation-research"))?;
    assert!(call(Action::Page { offset: 0 }).is_err());
    let both = page()?.0;
    assert!(both.access.reminders && both.access.research);
    Ok(())
}

/// The page checks stay in the future, so this test sends no request.
#[test]
fn switching_research_off_ends_only_the_page_checks() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, target, _, expiry, _) = enroll(root.path())?;
    let right = |name: &'static str, access: &'static str| {
        ["scheduling", "--enrollment", name, "--access", access]
    };
    confirm(&owner, &target, &["share", "--access", "read"])?;
    // An active schedule protects its note, so each change uses its own.
    for note in ["trip", "news"] {
        invoke(&owner, &target, &["create", "--id", note], b"owner text")?;
    }
    confirm(&owner, &target, &["scheduling", "--access", "on"])?;
    for name in ["automation-reminders", "automation-research"] {
        confirm(&owner, &target, &right(name, "on"))?;
    }
    let page = || {
        visit(
            &owner.home,
            &target,
            None,
            Action::Page { offset: 0 },
            &|| true,
        )
    };
    let revision = Some(page()?.0.sharing_revision);
    let call = |action| visit(&owner.home, &target, revision, action, &|| true);
    let due_at = Timestamp::now().checked_add(SignedDuration::from_secs(120))?;
    for change in [
        Change::CreateReminder {
            id: "one".into(),
            source: Source {
                note: "trip".into(),
                revision: 1,
            },
            timing: Timing::Once {
                due_at,
                time_zone: "UTC".into(),
                expires_at: expiry,
            },
        },
        Change::CreateResearch {
            id: "check".into(),
            source: Source {
                note: "news".into(),
                revision: 1,
            },
            url: "https://docs.rs/example/".into(),
            term: "version".into(),
            timing: Timing::Interval {
                first_due: due_at,
                time_zone: "UTC".into(),
                seconds: 300,
                max_runs: 2,
                expires_at: expiry,
            },
            notify_changes: true,
        },
    ] {
        let Reply::Review {
            review,
            review_until,
            ..
        } = call(Action::Preview {
            change: change.clone(),
        })?
        .0
        .result
        else {
            return Err("missing review".into());
        };
        let apply = Action::Apply {
            change,
            review,
            review_until,
        };
        assert!(matches!(call(apply)?.0.result, Reply::Applied { .. }));
    }
    let off = right("automation-research", "off");
    assert_eq!(
        invoke(&owner, &target, &off, b"")?["revokes_now"],
        json!(["check"])
    );
    let applied = confirm(&owner, &target, &off)?;
    assert_eq!(applied["automation_research"], false);
    assert_eq!(applied["automation_reminders"], true);
    // Reads the stored notebook again.
    let stored = invoke(&owner, &target, &["scheduled"], b"")?;
    let rows = stored["schedules"].as_array().ok_or("schedules")?;
    let status = |id: &str| {
        rows.iter()
            .find(|row| row["id"] == id)
            .map(|row| row["status"].clone())
    };
    assert_eq!(status("check"), Some(json!("revoked")));
    assert_eq!(status("one"), Some(json!("scheduled")));
    assert!(call(Action::Page { offset: 0 }).is_err());
    let shown = page()?.0;
    assert!(shown.access.reminders && !shown.access.research);
    Ok(())
}
