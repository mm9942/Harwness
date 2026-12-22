//! Shared local Owner installation fixture. No model or external endpoint.
use clap::Parser as _;

use super::*;
use crate::personal_uia_workbench::{fixture, setup_handoff, tick};

/// A host without any session. Its epoch file is not the one of the owner.
fn idle_host(owner: &OwnerFixture) -> TestResult<Arc<harw_session_host::SessionHost>> {
    Ok(Arc::new(harw_session_host::SessionHost::open(
        harw_session_host::HostConfig::new(owner.home.join("idle-host")),
        Arc::new(crate::session_serve_remote::personal_uia::NoOrdinaryTurns),
        Arc::new(harw_session_host::replay::MemoryTranscripts::new()),
        Arc::new(harw_session_host::approvals::MemoryApprovals::new()),
    )?))
}

fn invoke(owner: &OwnerFixture, target: &Target, tail: &[&str], body: &[u8]) -> TestResult<Value> {
    let name = target.member().device.as_str();
    let base = [
        "harw",
        "uia",
        "notebook",
        "--instance",
        INSTANCE,
        "--device",
        name,
    ];
    let cli = Cli::try_parse_from([base.as_slice(), tail].concat())?;
    let Some(Command::Uia {
        action: UiaAction::Notebook(args),
    }) = cli.command
    else {
        return Err("wrong command".into());
    };
    Ok(fixture(&owner.home, target, args, body)?)
}

#[path = "interaction.rs"]
mod interaction;
#[path = "remote_automation.rs"]
mod remote_automation;
#[path = "remote_notebook.rs"]
mod remote_notebook;
#[path = "remote_planning.rs"]
mod remote_planning;
#[path = "remote_scheduling.rs"]
mod remote_scheduling;
#[path = "research_turn_tests.rs"]
mod research_turn_tests;
#[path = "setup_route.rs"]
mod setup_route;

fn confirm(owner: &OwnerFixture, target: &Target, arguments: &[&str]) -> TestResult<Value> {
    let preview = invoke(owner, target, arguments, b"")?;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing local review")?;
    invoke(
        owner,
        target,
        &[arguments, &["--confirm", token]].concat(),
        b"",
    )
}

fn enroll(root: &Path) -> TestResult<(OwnerFixture, Target, Target, Timestamp, NonZeroU64)> {
    let owner = owner_fixture(root)?;
    let registry = DeviceRegistry::new(&owner.remote);
    let mut devices = registry.records()?;
    for row in &mut devices {
        row.approve_optin = true;
    }
    let text = devices
        .iter()
        .map(DeviceRecord::render)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(
        owner
            .remote
            .join(harw_node_listener::identity::REGISTRY_FILE),
        format!("{text}\n"),
    )?;
    let records = RecordStore::new(&owner.remote.join("host"));
    let first = NonZeroU64::new(records.next_epoch()?).ok_or("missing first epoch")?;
    let expiry = Timestamp::now().checked_add(SignedDuration::from_secs(3600))?;
    let open = |name| -> TestResult<Target> {
        let target = owner.authhub.block_on(Target::open(
            &owner.home,
            &DeviceId::try_from_str(name)?,
            Some(INSTANCE),
        ))?;
        target.apply_fixture_grant(
            expiry,
            &[
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ],
        )?;
        Ok(target)
    };
    let origin = open(ORIGIN)?;
    let other = open(OTHER_DEVICE)?;
    let call = |tail: &[&str]| invoke(&owner, &origin, tail, b"");
    assert!(!crate::personal_uia_workbench::enabled_for(
        &owner.home,
        &origin
    )?);
    assert!(
        !origin
            .instance_dir()
            .join(".personal-notebook.lock")
            .exists()
    );
    assert!(call(&["list"]).is_err());
    let preview = call(&["enable"])?;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("no enrollment token")?;
    assert!(invoke(&owner, &other, &["enable", "--confirm", token], b"").is_err());
    call(&["enable", "--confirm", token])?;
    assert!(crate::personal_uia_workbench::enabled_for(
        &owner.home,
        &origin
    )?);
    assert!(!crate::personal_uia_workbench::enabled_for(
        &owner.home,
        &other
    )?);
    assert!(invoke(&owner, &other, &["list"], b"").is_err());
    Ok((owner, origin, other, expiry, first))
}

#[test]
fn explicit_notebook_membership_one_reminder_and_one_inbox_event_after_restart() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, other, expiry, first) = enroll(root.path())?;
    let records = RecordStore::new(&owner.remote.join("host"));
    let call = |tail: &[&str]| invoke(&owner, &origin, tail, b"");
    let source = ContentDigest::of(b"local bootstrap receipt");
    let approved = setup_handoff(&owner.home, &origin, source, None, || true)?;
    assert!(
        setup_handoff(
            &owner.home,
            &other,
            source,
            Some((approved, expiry)),
            || true
        )
        .is_err()
    );
    assert!(
        setup_handoff(
            &owner.home,
            &origin,
            source,
            Some((approved, expiry)),
            || false
        )
        .is_err()
    );
    assert_eq!(call(&["list"])?["notes"], json!([]));
    for _ in 0..2 {
        setup_handoff(
            &owner.home,
            &origin,
            source,
            Some((approved, expiry)),
            || true,
        )?;
    }
    let handoff = call(&["list"])?;
    assert_eq!(handoff["notes"].as_array().ok_or("missing notes")?.len(), 1);
    assert_eq!(handoff["notes"][0]["id"], format!("setup-{source}"));
    let pending = ContentDigest::of(b"uncommitted second receipt");
    let epoch_token = setup_handoff(&owner.home, &origin, pending, None, || true)?;
    let write = ["create", "--id", "trip"];
    let body = b"remember to buy a ticket";
    let created = invoke(&owner, &origin, &write, body)?;
    assert_eq!(created["receipt"]["current_revision"], 1);
    assert_eq!(
        invoke(&owner, &origin, &write, body)?["receipt"]["replay"],
        true
    );
    assert!(invoke(&owner, &origin, &write, b"another note").is_err());
    let due = Timestamp::now().to_string();
    let deadline = expiry.to_string();
    let command = [
        "remind",
        "--id",
        "one",
        "--note",
        "trip",
        "--revision",
        "1",
        "--due-at",
        &due,
        "--expires-at",
        &deadline,
    ];
    let preview = call(&command)?;
    let review = preview["confirmation"]
        .as_str()
        .ok_or("no schedule token")?;
    assert_eq!(call(&["scheduled"])?["schedules"], json!([]));
    let commit = [command.as_slice(), &["--confirm", review]].concat();
    assert_eq!(call(&commit)?["state"], "scheduled");
    assert_eq!(call(&commit)?["replay"], true);
    let second = NonZeroU64::new(records.next_epoch()?).ok_or("missing next epoch")?;
    assert!(
        setup_handoff(
            &owner.home,
            &origin,
            pending,
            Some((epoch_token, expiry)),
            || true
        )
        .is_err()
    );
    let stale = instance(&owner.record, first);
    owner.authhub.block_on(tick(
        &owner.home,
        &owner.remote,
        &idle_host(&owner)?,
        &[stale],
    ))?;
    let history = ["history", "--id", "one"];
    assert_eq!(call(&history)?["runs"], json!([]));
    let current = instance(&owner.record, second);
    for _ in 0..2 {
        owner.authhub.block_on(tick(
            &owner.home,
            &owner.remote,
            &idle_host(&owner)?,
            std::slice::from_ref(&current),
        ))?;
    }
    let entry = call(&history)?;
    assert_eq!(entry["status"], "finished");
    assert_eq!(entry["runs"].as_array().ok_or("missing receipt")?.len(), 1);
    assert_eq!(entry["runs"][0]["inbox"], "published");
    let work = entry["runs"][0]["work_id"].as_str().ok_or("missing work")?;
    assert_eq!(
        call(&["withdraw", "--id", "one", "--work", work])?["withdrawn"],
        work
    );
    assert_eq!(call(&history)?["runs"][0]["inbox"], "withdrawn");
    let jobs = JobStore::new(&origin.instance_dir().join("notebook-runtime"));
    assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
    Ok(())
}

/// The network check stays held back, so this test sends no request.
#[test]
fn paused_new_work_holds_back_a_research_check_but_not_a_reminder() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, expiry, epoch) = enroll(root.path())?;
    let call = |tail: &[&str]| invoke(&owner, &origin, tail, b"");
    invoke(&owner, &origin, &["create", "--id", "trip"], b"owner text")?;
    let due = Timestamp::now().to_string();
    let deadline = expiry.to_string();
    let schedule = [
        "--note",
        "trip",
        "--revision",
        "1",
        "--due-at",
        &due,
        "--expires-at",
        &deadline,
    ];
    let remind = [&["remind", "--id", "one"][..], &schedule].concat();
    assert_eq!(confirm(&owner, &origin, &remind)?["state"], "scheduled");
    let source = [
        "--url",
        "https://docs.rs/example/",
        "--term",
        "version",
        "--every-seconds",
        "300",
        "--max-runs",
        "2",
    ];
    let research = [&["research", "--id", "check"][..], &schedule, &source].concat();
    assert_eq!(confirm(&owner, &origin, &research)?["state"], "scheduled");

    pause_work(&origin, true)?;
    let current = instance(&owner.record, epoch);
    for _ in 0..2 {
        owner.authhub.block_on(tick(
            &owner.home,
            &owner.remote,
            &idle_host(&owner)?,
            std::slice::from_ref(&current),
        ))?;
    }
    let reminder = call(&["history", "--id", "one"])?;
    assert_eq!(reminder["status"], "finished");
    let runs = reminder["runs"].as_array().ok_or("missing receipt")?;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["inbox"], "published");
    let rows = call(&["scheduled"])?;
    let check = rows["schedules"]
        .as_array()
        .ok_or("missing schedules")?
        .iter()
        .find(|row| row["id"] == "check")
        .ok_or("missing check")?;
    assert_eq!(check["status"], "scheduled");
    assert_eq!(check["reserved"], Value::Null);
    assert_eq!(check["runs"], 0);
    let jobs = JobStore::new(&origin.instance_dir().join("notebook-runtime"));
    assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
    Ok(())
}

#[test]
fn a_reminder_series_needs_one_review_ends_with_the_grant_and_cannot_be_revived() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, _, _) = enroll(root.path())?;
    let call = |tail: &[&str]| invoke(&owner, &origin, tail, b"");
    invoke(&owner, &origin, &["create", "--id", "trip"], b"owner text")?;
    let now = Timestamp::now();
    let at = |seconds: i64| -> TestResult<String> {
        Ok(now
            .checked_add(SignedDuration::from_secs(seconds))?
            .to_string())
    };
    let (upcoming, too_late) = (at(60)?, at(2 * 86400)?);
    let outliving = [
        "remind-series",
        "--id",
        "water",
        "--note",
        "trip",
        "--revision",
        "1",
        "--due-at",
        &upcoming,
        "--every-days",
        "1",
        "--count",
        "2",
        "--expires-at",
        &too_late,
    ];
    assert!(call(&outliving).is_err());
    assert_eq!(call(&["scheduled"])?["schedules"], json!([]));

    // The first occurrence is already due, so both fit the one hour grant.
    let (due, end) = (at(1800 - 86400)?, at(2700)?);
    let command = [
        "remind-series",
        "--id",
        "water",
        "--note",
        "trip",
        "--revision",
        "1",
        "--due-at",
        &due,
        "--every-days",
        "1",
        "--count",
        "2",
        "--expires-at",
        &end,
    ];
    let preview = call(&command)?;
    assert_eq!(
        preview["occurrences"]
            .as_array()
            .ok_or("missing occurrences")?
            .len(),
        2
    );
    assert_eq!(preview["approved_message"], "owner text");
    assert_eq!(call(&["scheduled"])?["schedules"], json!([]));
    let token = preview["confirmation"].as_str().ok_or("missing review")?;
    let commit = [command.as_slice(), &["--confirm", token]].concat();
    let ids = json!(["water-01", "water-02"]);
    let scheduled = call(&commit)?;
    assert_eq!(scheduled["ids"], ids);
    assert_eq!(scheduled["replay"], false);
    let replay = call(&command)?;
    assert_eq!(replay["replay"], true);
    assert_eq!(replay["open"], 2);

    // A separately confirmed reminder may carry an ID of the same form.
    let single = [
        "remind",
        "--id",
        "water-07",
        "--note",
        "trip",
        "--revision",
        "1",
        "--due-at",
        &upcoming,
        "--expires-at",
        &end,
    ];
    assert_eq!(confirm(&owner, &origin, &single)?["state"], "scheduled");

    assert!(call(&["cancel-series", "--id", "wat"]).is_err());
    let cancelled = confirm(&owner, &origin, &["cancel-series", "--id", "water"])?;
    assert_eq!(
        cancelled["ids"],
        json!(["water-01", "water-02", "water-07"])
    );
    assert_eq!(call(&commit)?["open"], 0);
    let rows = call(&["scheduled"])?;
    let rows = rows["schedules"].as_array().ok_or("missing schedules")?;
    assert_eq!(rows.len(), 3);
    assert!(rows[..2].iter().all(|row| row["status"] == "revoked"));
    // Its own command stays valid, so the row must not be dropped early.
    assert_eq!(rows[2]["status"], "cancelled");
    assert_eq!(call(&single)?["state"], "cancelled");
    assert!(call(&["cancel-series", "--id", "water"]).is_err());
    Ok(())
}

/// Two daily occurrences of which only the first is due. The second one is
/// still covered by the one hour grant of the fixture.
struct Daily {
    first: Timestamp,
    second: Timestamp,
    start: String,
    wall_time: String,
    end: String,
}

fn utc_time(at: Timestamp) -> TestResult<String> {
    Ok(at.in_tz("UTC")?.strftime("%H:%M").to_string())
}

fn daily() -> TestResult<Daily> {
    let now = Timestamp::now();
    let minutes = now.as_second().saturating_add(1800).div_euclid(60);
    let second = Timestamp::from_second(minutes * 60)?;
    let first = second.checked_sub(SignedDuration::from_secs(86400))?;
    Ok(Daily {
        first,
        second,
        start: first.to_string(),
        wall_time: utc_time(second)?,
        end: now
            .checked_add(SignedDuration::from_secs(2700))?
            .to_string(),
    })
}

#[test]
fn one_recurring_reminder_runs_once_and_waits_for_its_next_occurrence() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, _, epoch) = enroll(root.path())?;
    let call = |tail: &[&str]| invoke(&owner, &origin, tail, b"");
    invoke(&owner, &origin, &["create", "--id", "trip"], b"owner text")?;
    let plan = daily()?;
    let command = |count| {
        [
            "remind",
            "--id",
            "water",
            "--note",
            "trip",
            "--revision",
            "1",
            "--due-at",
            &plan.start,
            "--expires-at",
            &plan.end,
            "--every",
            "daily",
            "--at",
            &plan.wall_time,
            "--count",
            count,
        ]
    };
    let reviewed = command("2");
    let preview = call(&reviewed)?;
    assert_eq!(preview["recurrence"]["planned_runs"], 2);
    assert_eq!(preview["recurrence"]["first_due"], plan.start);
    assert_eq!(preview["approved_message"], "owner text");
    assert_eq!(call(&["scheduled"])?["schedules"], json!([]));
    let token = preview["confirmation"].as_str().ok_or("missing review")?;
    let commit = [reviewed.as_slice(), &["--confirm", token]].concat();
    let scheduled = call(&commit)?;
    assert_eq!(scheduled["state"], "scheduled");
    assert_eq!(scheduled["next_due"], plan.start);
    assert_eq!(call(&commit)?["replay"], true);
    assert!(call(&command("3")).is_err());

    let current = instance(&owner.record, epoch);
    for _ in 0..2 {
        owner.authhub.block_on(tick(
            &owner.home,
            &owner.remote,
            &idle_host(&owner)?,
            std::slice::from_ref(&current),
        ))?;
    }
    let entry = call(&["history", "--id", "water"])?;
    assert_eq!(entry["status"], "scheduled");
    assert_eq!(entry["next_due"], plan.second.to_string());
    assert_eq!(entry["anchor"], plan.second.to_string());
    let runs = entry["runs"].as_array().ok_or("missing receipt")?;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["inbox"], "published");
    assert_eq!(runs[0]["occurrence"]["anchor"], plan.first.to_string());
    assert_eq!(runs[0]["occurrence"]["skipped"], 0);
    let jobs = JobStore::new(&origin.instance_dir().join("notebook-runtime"));
    assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
    // A repeated command neither resets the series nor its used run.
    assert_eq!(
        call(&commit)?["next_due"].as_str(),
        Some(plan.second.to_string().as_str())
    );
    Ok(())
}

/// Preview only, so this test sends no request.
#[test]
fn a_calendar_check_shows_its_spread_and_quiet_hours_before_the_review() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, _, _) = enroll(root.path())?;
    let call = |tail: &[&str]| invoke(&owner, &origin, tail, b"");
    invoke(&owner, &origin, &["create", "--id", "trip"], b"owner text")?;
    let plan = daily()?;
    // Far from the expiry, independent of the time of day.
    let from = utc_time(plan.second.checked_add(SignedDuration::from_hours(6))?)?;
    let until = utc_time(plan.second.checked_add(SignedDuration::from_hours(7))?)?;
    let preview = call(&[
        "research",
        "--id",
        "check",
        "--note",
        "trip",
        "--revision",
        "1",
        "--due-at",
        &plan.start,
        "--expires-at",
        &plan.end,
        "--url",
        "https://docs.rs/example/",
        "--term",
        "version",
        "--every",
        "daily",
        "--at",
        &plan.wall_time,
        "--count",
        "2",
        "--notify-changes",
        "--quiet-from",
        &from,
        "--quiet-until",
        &until,
    ])?;
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["plan"]["action"]["interval_seconds"], 0);
    assert_eq!(preview["plan"]["action"]["max_runs"], 2);
    assert_eq!(preview["plan"]["recurrence"]["jitter_seconds"], 300);
    assert_eq!(
        preview["plan"]["quiet_hours"],
        json!({"from": format!("{from}:00"), "until": format!("{until}:00")})
    );
    assert_eq!(preview["notices_in_quiet_hours"], "held_until_the_end");
    assert_eq!(preview["recurrence"]["planned_runs"], 2);
    assert_eq!(call(&["scheduled"])?["schedules"], json!([]));
    Ok(())
}
