//! Stop at the two durable writes without completing the admission protocol.
//! Reopen the mounted gateway on the same profile. No worker runs in this fixture.

use harw_plan_bridge::cycle_job::IntentCycleJobInput;
use harw_protocol::uia::AssistantCapability::{
    Discover, ObserveActivity, ReadConversation, SendMessage,
};
use harw_session_store::{TriggerAdmissionStore, TriggerStoreError};

use super::*;
use crate::personal_uia_cycle::{
    integration_tests::{commit_outbox_before_job, cycle_spec, owner_fixture},
    selector,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    Handoff,
    JobWrite,
}

#[test]
fn restarted_gateway_reports_only_the_pending_personal_cycle_after_handoff() -> TestResult {
    interrupt(Boundary::Handoff, false)
}

#[test]
fn restarted_gateway_finds_the_original_personal_cycle_before_acknowledgment() -> TestResult {
    interrupt(Boundary::JobWrite, false)
}

#[test]
#[ignore = "requires live Tor for a second enrolled reader after both admission interruptions"]
fn live_onion_reader_distinguishes_pending_handoff_from_unacknowledged_job() -> TestResult {
    interrupt(Boundary::Handoff, true)?;
    interrupt(Boundary::JobWrite, true)
}

fn interrupt(boundary: Boundary, publish: bool) -> TestResult {
    let root = tempfile::tempdir()?;
    let mut fixture = owner_fixture(root.path())?;
    let home = &fixture.home;
    let profile = &fixture.profile;
    let remote = &fixture.remote;
    let runtime = &fixture.authhub;
    let state = remote.join(STORE);
    let record = &mut fixture.record;
    let profile_name = harw_home::active_profile_name(home);
    install_definition(home, profile, &profile_name, &state, record)?;
    let open = || runtime.block_on(FixtureHost::open(home, profile, remote, None));
    let first = open()?;
    assert!(first.ingress.host.persistent_uia_job_status_available());
    let epoch = HostRecords::new(&remote.join("host")).durable_epoch()?;
    let now = Timestamp::now();
    let expiry = now.checked_add(SignedDuration::from_secs(3600))?;
    let target = |name: &str| -> TestResult<Target> {
        Ok(runtime.block_on(Target::open(
            home,
            &DeviceId::try_from_str(name)?,
            Some(record.instance.instance_id.as_str()),
        ))?)
    };
    let origin = target(ORIGIN)?;
    origin.apply_fixture_grant(expiry, &[Discover, ReadConversation, SendMessage])?;
    if publish {
        target(OTHER_DEVICE)?.apply_fixture_grant(expiry, &[Discover, ObserveActivity])?;
    }

    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace)?;
    fs::write(workspace.join("README.md"), README)?;
    harw_home::trust::trust_project(home, &workspace)?;
    let source = write_completed_turn(&state, record, instance(record, epoch), origin.member())?;
    let document = root.path().join("source.json");
    let spec = root.path().join("cycle.json");
    fs::write(&document, source.encode_document()?)?;
    fs::write(
        &spec,
        serde_json::to_vec(&cycle_spec(&workspace, now, expiry)?)?,
    )?;
    let document = document.to_str().ok_or("source")?;
    let spec = spec.to_str().ok_or("spec")?;
    let cli = |args: &[&str]| {
        let launched = Cell::new(false);
        let response = invoke(home, args, |_, _, _, _, _, _| {
            launched.set(true);
            Ok(LaunchOutcome::NotRequested)
        });
        assert!(!launched.get());
        response
    };
    let submit = ["submit", "--source", document, "--spec", spec];
    let preview = cli(&submit)?;
    let (schedule, occurrence, job) = {
        let jobs = JobStore::new(profile);
        let (schedule, occurrence, job) =
            commit_outbox_before_job(home, &origin, &jobs, &source, preview["review"].clone())?;
        if boundary == Boundary::JobWrite {
            let triggers = TriggerAdmissionStore::new(&state);
            let claim = triggers
                .claim(&schedule, &occurrence)?
                .ok_or("missing claim")?;
            jobs.admit(&job)?;
            // Lose the claimant before writing the acknowledgment.
            drop(claim);
        }
        (schedule, occurrence, job)
    };
    drop(origin);
    runtime.block_on(first.ingress.shutdown());

    let work = occurrence.work_id();
    assert!(!occurrence.admitted());
    assert_eq!(preview["work_id"], work.as_str());
    assert_eq!(&job.job.id, work);
    assert_eq!(job.job.retry.max_attempts, 1);
    assert_eq!((job.lease_epoch, job.job.attempts), (0, 0));
    assert!(job.lease.is_none());
    let input = IntentCycleJobInput::from_job(&job)?;
    assert_eq!(input.intent_id, format!("intent-{work}"));
    assert_eq!(input.personal_execution, Some(schedule.source));
    let trigger = &schedule.key.trigger;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing confirmation")?;
    let approval = preview["review"]["request"]["approval"]["request"]
        .as_str()
        .ok_or("missing approval")?;
    let pending = [
        "recover-pending",
        "--trigger",
        trigger.as_str(),
        "--work",
        work.as_str(),
        "--approval-id",
        approval,
        "--source",
        document,
    ];
    let recover = [
        "recover",
        "--trigger",
        trigger.as_str(),
        "--work",
        work.as_str(),
    ];

    let verify = |live: Option<&LiveHost>| -> TestResult {
        let fresh = HostRecords::new(&remote.join("host")).durable_epoch()?;
        assert!(fresh > epoch);
        let request = selector(record, fresh, trigger.clone(), work.clone())?;
        let jobs = JobStore::new(profile);
        let triggers = TriggerAdmissionStore::new(&state);
        assert_eq!(triggers.get(&schedule.key)?.as_ref(), Some(&schedule));
        assert!(triggers.matches_existing_job_commitment(&schedule, &job)?);
        assert!(cli(&[&submit[..], &["--confirm", token]].concat()).is_err());
        if let Some(live) = live {
            runtime.block_on(read_from_second_device(
                live,
                &request,
                boundary,
                job.revision,
            ))?;
        }
        let status = || -> TestResult {
            if boundary == Boundary::Handoff {
                assert!(cli(&recover).is_err());
                let found = cli(&pending)?;
                assert_eq!(found["state"], "pending_admission");
                assert_eq!(
                    found["pending"],
                    json!({
                        "work_id": work,
                        "original_fence": schedule.fence,
                        "due_at": schedule.due_at,
                    })
                );
                assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
            } else {
                assert!(cli(&pending).is_err());
                let found = cli(&recover)?;
                assert_eq!(found["activity"], serde_json::to_value(&request)?);
                assert_eq!(found["status"]["state"], "ready");
                assert_eq!(found["status"]["revision"], job.revision);
                assert!(found["result"].is_null());
                assert_eq!(jobs.list(&JobListQuery::default())?.jobs, vec![job.clone()]);
            }
            Ok(())
        };
        status()?;
        // Neither the remote reader nor the local Owner may acknowledge by observing.
        let acknowledged =
            || triggers.read_admitted_job(&schedule, &job.scope, &job.job.kind, work, &jobs);
        assert!(acknowledged()?.is_none());
        let mut changed = job.clone();
        changed.input["spec"]["objective"] = json!("different work");
        assert!(matches!(
            triggers.commit_due(&schedule, &changed, Timestamp::now()),
            Err(TriggerStoreError::PayloadConflict)
        ));
        let reconciled = triggers
            .reconcile(&schedule.key, &jobs)?
            .ok_or("lost handoff")?;
        assert_eq!(reconciled.work_id(), work);
        assert_eq!(reconciled.admitted(), boundary == Boundary::JobWrite);
        assert_eq!(acknowledged()?.is_some(), reconciled.admitted());
        if reconciled.admitted() {
            assert!(triggers.claim(&schedule, &occurrence)?.is_none());
        } else {
            assert_eq!(reconciled, occurrence);
        }
        assert_eq!(triggers.reconcile(&schedule.key, &jobs)?, Some(reconciled));
        status()?;
        let store = harw_job_store::RecordStore::<()>::open_existing_ambient(jobs.root())?
            .ok_or("missing execution binding")?;
        assert!(
            store
                .read_sidecar("personal-cycle-launches", work.as_str())?
                .is_none()
        );
        Ok(())
    };
    if publish {
        let second = runtime.block_on(LiveHost::start(root.path(), home, profile, remote))?;
        let result = verify(Some(&second));
        runtime.block_on(second.shutdown());
        result
    } else {
        let second = open()?;
        assert!(second.ingress.host.persistent_uia_job_status_available());
        let result = verify(None);
        runtime.block_on(second.ingress.shutdown());
        result
    }
}

async fn read_from_second_device(
    host: &LiveHost,
    request: &AssistantJobStatusRequest,
    boundary: Boundary,
    revision: u64,
) -> TestResult {
    let reader = host.observer()?;
    let cancel = ConnectCancellation::new();
    let selection = reader
        .connect_assistant_presentation(&host.profile, &cancel)
        .await?;
    let selected = selection.presentation(&request.instance, &cancel).await?;
    assert!(selected.instance == request.instance);
    assert_eq!(selected.config_revision, request.config_revision);
    drop(selection);
    let activity = reader
        .connect_assistant_activity(&host.profile, &cancel)
        .await?;
    assert_eq!(
        activity.coordinator_epoch(),
        request.instance.coordinator.epoch.get()
    );
    let observed = activity.job_status(request.clone(), &cancel).await;
    if boundary == Boundary::Handoff {
        assert!(matches!(observed, Err(PortError::NotFound)));
    } else {
        let ready = observed?;
        assert_eq!(ready.work_id, request.work_id);
        assert_eq!(ready.state, AssistantJobState::Ready);
        assert_eq!(ready.job_revision, revision);
        assert!(ready.result.is_none());
    }
    Ok(())
}
