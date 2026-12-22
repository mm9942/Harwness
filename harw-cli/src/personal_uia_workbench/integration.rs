//! Shared local Owner installation fixture. No model or external endpoint.
use clap::Parser as _;

use super::*;
use crate::personal_uia_workbench::{fixture, setup_handoff, tick};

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
    owner
        .authhub
        .block_on(tick(&owner.home, &owner.remote, &[stale]))?;
    let history = ["history", "--id", "one"];
    assert_eq!(call(&history)?["runs"], json!([]));
    let current = instance(&owner.record, second);
    for _ in 0..2 {
        owner.authhub.block_on(tick(
            &owner.home,
            &owner.remote,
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
