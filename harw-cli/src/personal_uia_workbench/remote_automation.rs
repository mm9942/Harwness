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

/// A daily series whose first regular date is half an hour away.
#[test]
fn a_requested_run_adds_one_reminder_and_moves_no_regular_date() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, target, _, _, epoch) = enroll(root.path())?;
    let days = |count: i64| Timestamp::now().checked_add(SignedDuration::from_secs(count * 86_400));
    // The device grant has to last until the last regular date.
    target.apply_fixture_grant(
        days(6)?,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ],
    )?;
    confirm(&owner, &target, &["enable"])?;
    confirm(&owner, &target, &["share", "--access", "read"])?;
    confirm(&owner, &target, &["scheduling", "--access", "on"])?;
    let right = [
        "scheduling",
        "--enrollment",
        "automation-reminders",
        "--access",
        "on",
    ];
    confirm(&owner, &target, &right)?;
    let local = |tail: &[&str]| invoke(&owner, &target, tail, b"");
    invoke(&owner, &target, &["create", "--id", "trip"], b"owner text")?;
    let Daily {
        second: regular,
        wall_time,
        ..
    } = daily()?;
    let (start, end) = (regular.to_string(), days(5)?.to_string());
    let remind = [
        "remind",
        "--id",
        "water",
        "--note",
        "trip",
        "--revision",
        "1",
        "--due-at",
        &start,
        "--expires-at",
        &end,
        "--every",
        "daily",
        "--at",
        &wall_time,
        "--count",
        "3",
    ];
    confirm(&owner, &target, &remind)?;
    let current = instance(&owner.record, epoch);
    let pass = || -> TestResult<Value> {
        for _ in 0..2 {
            owner.authhub.block_on(tick(
                &owner.home,
                &owner.remote,
                &idle_host(&owner)?,
                std::slice::from_ref(&current),
            ))?;
        }
        let entry = local(&["history", "--id", "water"])?;
        assert_eq!(entry["status"], "scheduled");
        assert_eq!(entry["next_due"], start);
        assert_eq!(entry["anchor"], start);
        Ok(entry)
    };
    let runs = |entry: &Value| entry["runs"].as_array().map(Vec::len);
    assert_eq!(runs(&pass()?), Some(0));

    let page = Action::Page { offset: 0 };
    let revision = visit(&owner.home, &target, None, page, &|| true)?
        .0
        .sharing_revision;
    let call = |action| visit(&owner.home, &target, Some(revision), action, &|| true);
    let change = Change::RunNow {
        id: "water".into(),
        expected: 1,
        request: "from-device".into(),
    };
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
    assert_eq!(runs(&pass()?), Some(0));
    let apply = Action::Apply {
        change,
        review,
        review_until,
    };
    for repeated in [false, true] {
        assert!(matches!(
            call(apply.clone())?.0.result,
            Reply::Applied { row, replay } if replay == repeated && row.next_due == Some(regular)
        ));
    }
    assert_eq!(runs(&pass()?), Some(1));
    assert!(matches!(
        call(apply)?.0.result,
        Reply::Applied { replay: true, .. }
    ));
    let entry = pass()?;
    assert_eq!(runs(&entry), Some(1));
    assert_eq!(entry["runs"][0]["inbox"], "published");

    // The owner starts the second one. The last run stays for its date.
    let at = entry["revision"].to_string();
    let run = ["run-now", "--id", "water", "--revision", &at];
    assert_eq!(local(&run)?["state"], "requested");
    assert_eq!(local(&run)?["replay"], true);
    let entry = pass()?;
    assert_eq!(runs(&entry), Some(2));
    assert_eq!(local(&run)?["state"], "finished");
    assert_eq!(runs(&pass()?), Some(2));
    let at = entry["revision"].to_string();
    assert!(local(&["run-now", "--id", "water", "--revision", &at]).is_err());
    Ok(())
}
