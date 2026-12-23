//! Exercise the two independent ledgers across real on-disk interruptions.
//! Each local inbox read reopens the enrolled target by device and instance.

use clap::Parser as _;
use harw_job_runtime::JobState;
use std::os::unix::fs::OpenOptionsExt as _;

use super::*;
use crate::personal_uia_workbench::setup::Source;

const TEXT: &str = "Remember to buy the evening train ticket";
const HISTORY: &[&str] = &["history", "--id", "one"];
const INBOX: &[&str] = &["inbox", "--kind", "reminders"];

fn contact(owner: &OwnerFixture, device: &str, action: &[&str]) -> TestResult<Value> {
    let base = [
        "harw",
        "--home",
        owner.home.to_str().ok_or("invalid fixture home")?,
        "uia",
        "outreach",
        "--instance",
        INSTANCE,
        "--device",
        device,
    ];
    let cli = Cli::try_parse_from([base.as_slice(), action].concat())?;
    let Some(Command::Uia {
        action: UiaAction::Outreach(args),
    }) = cli.command
    else {
        return Err("wrong outreach command".into());
    };
    Ok(crate::personal_uia_outreach::execute(&cli.global, args)?)
}

fn schedule(owner: &OwnerFixture, origin: &Target, expires: Timestamp) -> TestResult {
    invoke(owner, origin, &["create", "--id", "trip"], TEXT.as_bytes())?;
    let due = Timestamp::now().to_string();
    let deadline = expires.to_string();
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
    let review = invoke(owner, origin, &command, b"")?;
    let token = review["confirmation"].as_str().ok_or("missing approval")?;
    invoke(
        owner,
        origin,
        &[command.as_slice(), &["--confirm", token]].concat(),
        b"",
    )?;
    Ok(())
}

fn restart(owner: &OwnerFixture) -> TestResult<NonZeroU64> {
    let records = RecordStore::new(&owner.remote.join("host"));
    let epoch = NonZeroU64::new(records.next_epoch()?).ok_or("missing epoch")?;
    owner.authhub.block_on(tick(
        &owner.home,
        &owner.remote,
        &idle_host(owner)?,
        &[instance(&owner.record, epoch)],
    ))?;
    Ok(epoch)
}

#[test]
fn corrupt_notebook_reports_failure_but_other_instance_delivers_once() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, expiry, epoch) = enroll(root.path())?;
    schedule(&owner, &origin, expiry)?;
    let id = add_instance_with_grant(&owner.remote, &owner.record, origin.member(), epoch, expiry)?;
    let other = owner.authhub.block_on(Target::open(
        &owner.home,
        &origin.member().device,
        Some(id.as_str()),
    ))?;
    let damaged = other.instance_dir().join("personal-notebook.v1");
    private_file(&damaged, b"broken")?;
    let mut mounted = [
        instance(other.record(), epoch),
        instance(&owner.record, epoch),
    ];
    for _ in 0..2 {
        assert!(
            owner
                .authhub
                .block_on(tick(
                    &owner.home,
                    &owner.remote,
                    &idle_host(&owner)?,
                    &mounted
                ))
                .is_err()
        );
        let inbox = contact(&owner, ORIGIN, INBOX)?;
        assert_eq!(inbox["events"].as_array().ok_or("missing events")?.len(), 1);
        assert_eq!(inbox["events"][0]["message"], TEXT);
        assert_eq!(fs::read(&damaged)?, b"broken");
        mounted.reverse();
    }
    Ok(())
}

#[test]
fn cancel_fences_an_unclaimed_intent_and_retires_an_admitted_job() -> TestResult {
    for admitted in [false, true] {
        let root = tempfile::tempdir()?;
        let (owner, origin, other, expiry, _) = enroll(root.path())?;
        schedule(&owner, &origin, expiry)?;
        let (scheduled, intent) = crate::personal_uia_workbench::reserve_for_restart(
            &owner.home,
            &origin,
            &WorkId::try_from_str("one")?,
            admitted,
        )?;
        let runtime = origin.instance_dir().join("notebook-runtime");
        let jobs = JobStore::new(&runtime);
        let triggers = TriggerAdmissionStore::new(&runtime);
        let cancel = ["cancel", "--id", "one", "--revision", "1"];
        assert!(invoke(&owner, &other, &cancel, b"").is_err());
        assert!(
            invoke(
                &owner,
                &origin,
                &["cancel", "--id", "one", "--revision", "2"],
                b""
            )
            .is_err()
        );
        assert_eq!(triggers.get(&scheduled.key)?.as_ref(), Some(&scheduled));
        // Change the epoch after committing an intent. Cancellation must
        // still fence the original revision without issuing a new WorkId.
        RecordStore::new(&owner.remote.join("host")).next_epoch()?;
        assert_eq!(
            invoke(&owner, &origin, &cancel, b"")?["status"],
            "cancelled"
        );
        for _ in 0..3 {
            restart(&owner)?;
            let tombstone = triggers
                .get(&scheduled.key)?
                .ok_or("missing disabled trigger")?;
            assert_eq!(tombstone.due_at, None);
            assert_eq!(
                tombstone.fence.trigger_revision,
                scheduled.fence.trigger_revision + 1
            );
            assert!(triggers.claim(&scheduled, &intent).is_err());
            assert!(triggers.reconcile(&scheduled.key, &jobs)?.is_none());
            assert_eq!(
                jobs.list(&JobListQuery::default())?.jobs.len(),
                usize::from(admitted)
            );
            if admitted {
                assert_eq!(jobs.get(intent.work_id())?.job.state, JobState::Cancelled);
            }
            assert_eq!(invoke(&owner, &origin, HISTORY, b"")?["runs"], json!([]));
            assert_eq!(contact(&owner, ORIGIN, INBOX)?["events"], json!([]));
        }
    }
    Ok(())
}

#[test]
fn restart_finishes_an_interrupted_trigger_stop_before_considering_any_work() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, expiry, _) = enroll(root.path())?;
    schedule(&owner, &origin, expiry)?;
    let (scheduled, intent) = crate::personal_uia_workbench::reserve_for_restart(
        &owner.home,
        &origin,
        &WorkId::try_from_str("one")?,
        true,
    )?;
    let runtime = origin.instance_dir().join("notebook-runtime");
    let jobs = JobStore::new(&runtime);
    let triggers = TriggerAdmissionStore::new(&runtime);
    let mut stopped = scheduled.clone();
    stopped.due_at = None;
    stopped.fence.trigger_revision += 1;
    triggers.replace(&scheduled.fence, &stopped)?;
    assert_eq!(jobs.get(intent.work_id())?.job.state, JobState::Ready);
    for _ in 0..3 {
        restart(&owner)?;
        let history = invoke(&owner, &origin, HISTORY, b"")?;
        assert_eq!(history["status"], "cancelled");
        assert!(history["reservation"].is_null());
        assert_eq!(history["runs"], json!([]));
        assert_eq!(triggers.get(&stopped.key)?.as_ref(), Some(&stopped));
        assert_eq!(jobs.get(intent.work_id())?.job.state, JobState::Cancelled);
        assert_eq!(contact(&owner, ORIGIN, INBOX)?["events"], json!([]));
    }
    Ok(())
}

#[test]
fn deleting_the_source_of_a_reserved_occurrence_cannot_publish_after_restart() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, expiry, _) = enroll(root.path())?;
    schedule(&owner, &origin, expiry)?;
    let (_, intent) = crate::personal_uia_workbench::reserve_for_restart(
        &owner.home,
        &origin,
        &WorkId::try_from_str("one")?,
        true,
    )?;
    invoke(
        &owner,
        &origin,
        &[
            "delete",
            "--id",
            "trip",
            "--revision",
            "1",
            "--linked",
            "cancel",
        ],
        b"",
    )?;
    for _ in 0..2 {
        restart(&owner)?;
        assert_eq!(
            invoke(&owner, &origin, HISTORY, b"")?["status"],
            "source_changed"
        );
        assert_eq!(contact(&owner, ORIGIN, INBOX)?["events"], json!([]));
    }
    let jobs = JobStore::new(&origin.instance_dir().join("notebook-runtime"));
    assert_eq!(jobs.get(intent.work_id())?.job.state, JobState::Cancelled);
    Ok(())
}

#[test]
fn explicit_reminder_uses_its_own_work_and_grant_even_with_conversation_disabled() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, expiry, _) = enroll(root.path())?;
    let local = |args: &[&str]| contact(&owner, ORIGIN, args);
    local(&["pause", "--until", &expiry.to_string()])?;
    local(&["mute", "--space", "ideas", "--fact", "sketch"])?;
    assert_eq!(local(&["off"])?["enabled"], false);
    schedule(&owner, &origin, expiry)?;
    let policy = origin.instance_dir().join("outreach-v1.sealed");
    let saved = fs::read(&policy)?;
    fs::write(&policy, b"unreadable policy")?;
    assert!(local(&["inbox"]).is_err());
    restart(&owner)?;
    let history = invoke(&owner, &origin, HISTORY, b"")?;
    let run = &history["runs"][0];
    assert_eq!(run["inbox"], "published");
    let work = run["work_id"].as_str().ok_or("no work ID")?;
    let inbox = local(INBOX)?;
    let row = &inbox["events"][0];
    assert_eq!(row["message"], TEXT);
    assert_eq!(row["event"], work);
    assert_eq!(row["due"], run["reservation"]["due_at"]);
    assert_eq!(row["created_at"], run["completed_at"]);
    assert_eq!(contact(&owner, OTHER_DEVICE, INBOX)?["events"], json!([]));
    let ack = ["ack", "--kind", "reminders", "--event", work, "--read"];
    assert!(contact(&owner, OTHER_DEVICE, &ack).is_err());
    fs::write(&policy, saved)?;
    assert_eq!(local(&["inbox"])?["events"], json!([]));
    assert!(local(&["ack", "--event", work, "--read"]).is_err());
    assert!(local(&["why", "--event", work]).is_err());
    let receipt = local(&ack)?;
    assert!(receipt["delivery"]["read_at"].is_string());
    let mut epoch = restart(&owner)?;
    for _ in 0..2 {
        assert_eq!(local(&ack)?, receipt);
        let inbox = local(INBOX)?;
        assert_eq!(inbox["events"].as_array().ok_or("missing events")?.len(), 1);
        assert_eq!(inbox["events"][0]["event"], work);
        assert_eq!(inbox["events"][0]["delivery"], receipt["delivery"]);
        epoch = restart(&owner)?;
    }
    let grants = PersonalUiaGrantStore::from_directory(
        open_private(&origin.instance_dir().join("grants"))?,
        instance(&owner.record, epoch),
        owner.registry.clone(),
    )?;
    grants.grant(
        origin.member(),
        Some(NonZeroU64::MIN),
        expiry,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ],
    )?;
    assert_eq!(local(INBOX)?["events"], json!([]));
    assert!(local(&ack).is_err());
    assert_eq!(local(&["status"])?["openings"], json!([]));
    Ok(())
}

#[test]
fn interrupted_reminder_delivery_can_be_withdrawn_before_retry() -> TestResult {
    for withdraw in [false, true] {
        let root = tempfile::tempdir()?;
        let (owner, origin, _, expiry, epoch) = enroll(root.path())?;
        schedule(&owner, &origin, expiry)?;
        let lock = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(origin.instance_dir().join(".requested-reminders.lock"))?;
        lock.try_lock()?;
        owner.authhub.block_on(tick(
            &owner.home,
            &owner.remote,
            &idle_host(&owner)?,
            &[instance(&owner.record, epoch)],
        ))?;
        let history = invoke(&owner, &origin, HISTORY, b"")?;
        let run = &history["runs"][0];
        let work = run["work_id"].as_str().ok_or("no work")?;
        assert_eq!(run["inbox"], "pending");
        assert_eq!(contact(&owner, ORIGIN, INBOX)?["events"], json!([]));
        drop(lock);
        if withdraw {
            let retract = ["withdraw", "--id", "one", "--work", work];
            assert!(
                invoke(
                    &owner,
                    &origin,
                    &["withdraw", "--id", "one", "--work", "other"],
                    b""
                )
                .is_err()
            );
            for _ in 0..2 {
                assert_eq!(invoke(&owner, &origin, &retract, b"")?["withdrawn"], work);
            }
        }
        let jobs = JobStore::new(&origin.instance_dir().join("notebook-runtime"));
        for _ in 0..3 {
            restart(&owner)?;
            let history = invoke(&owner, &origin, HISTORY, b"")?;
            assert_eq!(history["runs"].as_array().ok_or("no runs")?.len(), 1);
            assert_eq!(history["runs"][0]["work_id"], work);
            assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
            let page = contact(&owner, ORIGIN, INBOX)?;
            if withdraw {
                assert_eq!(history["runs"][0]["inbox"], "withdrawn");
                assert_eq!(page["events"], json!([]));
            } else {
                assert_eq!(history["runs"][0]["inbox"], "published");
                assert_eq!(page["events"][0]["event"], work);
                assert_eq!(page["events"][0]["message"], TEXT);
            }
        }
    }
    Ok(())
}

/// One pass of the single decisions with a gateway that still runs.
fn decide(owner: &OwnerFixture, origin: &Target, epoch: NonZeroU64) -> TestResult<Vec<Value>> {
    Ok(owner.authhub.block_on(Source::decision_pass(
        &owner.home,
        origin,
        &instance(&owner.record, epoch),
        Arc::new(|| true),
    ))?)
}

/// Names of the journal and its two locks, as far as they exist.
fn decision_files(origin: &Target) -> TestResult<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(origin.instance_dir())? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.contains("wake-decisions") {
            names.push(name);
        }
    }
    Ok(names)
}

#[test]
fn without_the_switch_a_decision_pass_leaves_no_trace() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, _, epoch) = enroll(root.path())?;
    assert!(decide(&owner, &origin, epoch)?.is_empty());
    let next = restart(&owner)?;
    assert!(decide(&owner, &origin, next)?.is_empty());
    assert!(decision_files(&origin)?.is_empty());
    assert_eq!(contact(&owner, ORIGIN, INBOX)?["events"], json!([]));
    Ok(())
}

#[test]
fn a_stored_answer_is_one_inbox_entry_after_every_restart() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, _, first) = enroll(root.path())?;
    Source::seed_decision(&owner.home, &origin, Some("The watched job is done."))?;
    // A gateway that no longer runs delivers nothing.
    let stopped = owner.authhub.block_on(Source::decision_pass(
        &owner.home,
        &origin,
        &instance(&owner.record, first),
        Arc::new(|| false),
    ))?;
    assert_eq!(stopped[0]["outcome"], "waiting");
    assert_eq!(contact(&owner, ORIGIN, INBOX)?["events"], json!([]));
    for _ in 0..2 {
        let epoch = restart(&owner)?;
        for _ in 0..2 {
            let rows = decide(&owner, &origin, epoch)?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["decision"], "answer");
            assert_eq!(rows[0]["outcome"], "entered");
        }
        let page = contact(&owner, ORIGIN, INBOX)?;
        let events = page["events"].as_array().ok_or("no events")?;
        assert_eq!(events.len(), 1);
        let message = events[0]["message"].as_str().ok_or("no message")?;
        assert!(message.starts_with("The watched job is done."));
    }
    Ok(())
}

#[test]
fn a_reserved_decision_is_never_asked_again_after_a_restart() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, _, _) = enroll(root.path())?;
    Source::seed_decision(&owner.home, &origin, None)?;
    for _ in 0..2 {
        let epoch = restart(&owner)?;
        let rows = decide(&owner, &origin, epoch)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["outcome"], "interrupted");
        assert!(rows[0]["decision"].is_null() && rows[0]["tokens"].is_null());
        assert_eq!(contact(&owner, ORIGIN, INBOX)?["events"], json!([]));
    }
    // The same occurrence cannot be entered a second time either.
    assert!(Source::seed_decision(&owner.home, &origin, None).is_err());
    Ok(())
}
