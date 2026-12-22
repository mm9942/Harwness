//! Exercise the durable worker and optionally the real detached CLI process.

use std::{
    cell::{Cell, RefCell},
    fs::{self, DirBuilder},
    io,
    net::SocketAddr,
    num::NonZeroU64,
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

use clap::Parser as _;
use harw_job_runtime::{
    JobOutcome, JobState,
    detached::{LOCAL_CYCLE_TICKET, detach_command},
};
use harw_ops::work_driver::latest_owned_activity_matching;
use harw_plan::{FileGoalStore, GoalStore};
use harw_protocol::uia::{AssistantCapability, AssistantWorkDriverStatusRequest};
use harw_runtime::EntryKind;
use harw_session_host::{
    AssistantGrantAuthority as _, HostError, record::RecordStore as HostRecords,
    uia_grants::PersonalUiaGrantStore,
};
use harw_session_remote::AssistantSubmitReceiptHandle;
use harw_session_store::{JobListQuery, JobStore};
use harw_types::{ContentDigest, DeviceId, IngressSurface, TenantId, WorkId};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::{
    LaunchOutcome, Phase, launch_store, read_state, run_detached_in_scope, start_with_spawner,
    ticket_digest,
};
use crate::{
    chat_work_driver::real_worker_tests as goal_worker,
    cli::{Cli, Command as CliCommand, UiaAction},
    personal_uia_capabilities::goal_fixture,
    personal_uia_cycle::{
        instance,
        integration_tests::{
            COORDINATOR, OBJECTIVE, ORIGIN, OTHER_DEVICE, PERSONAL_MODEL, PERSONAL_PROVIDER,
            enroll_fixture_with_peer, publish_catalog, serve_public_key, synthetic_key,
            write_completed_turn, write_provider,
        },
        run_json_with_launcher,
    },
    personal_uia_grant::Target,
    personal_uia_provision::{STORE, open_private},
    session_serve::STATE_DIR_NAME,
};

#[path = "approval_process.rs"]
mod approval_process;
#[path = "onion_overlap.rs"]
mod onion_overlap;
#[path = "signed_cutover.rs"]
mod signed_cutover;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const UNGRANTED: (&str, u8) = ("cycle-fixture-ungranted", 33);
const PROCESS_PROFILE: &str = "detached-fixture-profile";
const PROCESS_TIMEOUT: Duration = Duration::from_secs(20);
const TRIGGER: &str = "detached-fixture";
const README: &str = "# Fixture\n\n## Usage\n\nfixture-file-excerpt-4711\n";

#[test]
fn detached_personal_cycle_consumes_one_ticket_and_persists_verified_completion() -> TestResult {
    run_fixture(None, false)
}

#[test]
#[ignore = "requires an explicit path to the separately built Linux harw CLI with onion"]
fn real_detached_cli_survives_submit_process_exit() -> TestResult {
    let binary = std::env::var_os("HARW_DETACHED_TEST_BIN")
        .ok_or("set HARW_DETACHED_TEST_BIN to the exact built harw CLI")?;
    run_fixture(Some(&PathBuf::from(binary).canonicalize()?), false)
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Linux pidfd support and the separately built Linux harw CLI with onion"]
fn real_killed_cycle_worker_is_not_replayed_after_coordinator_recovery() -> TestResult {
    let binary = std::env::var_os("HARW_DETACHED_TEST_BIN")
        .ok_or("set HARW_DETACHED_TEST_BIN to the exact built harw CLI")?;
    run_overlap_fixture(
        Some(&PathBuf::from(binary).canonicalize()?),
        None,
        WorkerEnding::Kill,
    )
}

#[test]
#[ignore = "requires live Tor and HARW_DETACHED_TEST_BIN pointing to the Linux harw CLI with onion"]
fn real_detached_cycle_continues_through_parallel_personal_onion_chat_and_host_restart()
-> TestResult {
    let binary = std::env::var_os("HARW_DETACHED_TEST_BIN")
        .ok_or("set HARW_DETACHED_TEST_BIN to the exact built harw CLI")?;
    run_fixture(Some(&PathBuf::from(binary).canonicalize()?), true)
}

#[test]
#[ignore = "requires live Tor and HARW_DETACHED_TEST_BIN pointing to the Linux harw CLI with onion"]
fn real_detached_cycle_recovers_its_origin_after_losing_the_personal_submit_ack() -> TestResult {
    let binary = std::env::var_os("HARW_DETACHED_TEST_BIN")
        .ok_or("set HARW_DETACHED_TEST_BIN to the exact built harw CLI")?;
    run_overlap_fixture_with_origin(
        Some(&PathBuf::from(binary).canonicalize()?),
        Some(LiveWork::Cycle),
        WorkerEnding::Complete,
        Some(onion_overlap::OriginBarrier::default()),
    )
}

#[test]
fn personal_goal_admission_pins_the_reviewed_launch_before_any_worker() -> TestResult {
    run_overlap_fixture(None, Some(LiveWork::Goal), WorkerEnding::Complete)
}

#[test]
#[ignore = "requires HARW_DETACHED_TEST_BIN pointing to the Linux harw CLI with onion"]
fn real_personal_goal_waits_for_owner_approval_across_gateway_restart() -> TestResult {
    let binary = std::env::var_os("HARW_DETACHED_TEST_BIN")
        .ok_or("set HARW_DETACHED_TEST_BIN to the exact built harw CLI")?;
    run_overlap_fixture(
        Some(&PathBuf::from(binary).canonicalize()?),
        Some(LiveWork::GoalApproval),
        WorkerEnding::Complete,
    )
}

#[test]
fn personal_goal_recovery_fences_stale_writes_and_emits_one_completion() -> TestResult {
    run_overlap_fixture(None, Some(LiveWork::GoalApproval), WorkerEnding::Complete)
}

#[test]
#[ignore = "requires HARW_DETACHED_TEST_BIN pointing to the Linux harw CLI with onion"]
fn real_personal_goal_resumes_once_after_waiter_death_and_gateway_restart() -> TestResult {
    let binary = std::env::var_os("HARW_DETACHED_TEST_BIN")
        .ok_or("set HARW_DETACHED_TEST_BIN to the exact built harw CLI")?;
    run_overlap_fixture(
        Some(&PathBuf::from(binary).canonicalize()?),
        Some(LiveWork::GoalApproval),
        WorkerEnding::Kill,
    )
}

#[test]
#[ignore = "requires live Tor and HARW_DETACHED_TEST_BIN pointing to the Linux harw CLI with onion"]
fn real_personal_chat_leaves_the_parked_goal_for_explicit_owner_approval() -> TestResult {
    let binary = std::env::var_os("HARW_DETACHED_TEST_BIN")
        .ok_or("set HARW_DETACHED_TEST_BIN to the exact built harw CLI")?;
    run_overlap_fixture(
        Some(&PathBuf::from(binary).canonicalize()?),
        Some(LiveWork::GoalApproval),
        WorkerEnding::KillAfterChat,
    )
}

#[test]
#[ignore = "requires live Tor and HARW_DETACHED_TEST_BIN pointing to the Linux harw CLI with onion"]
fn real_goal_worker_continues_through_parallel_personal_onion_chat() -> TestResult {
    let binary = std::env::var_os("HARW_DETACHED_TEST_BIN")
        .ok_or("set HARW_DETACHED_TEST_BIN to the exact built harw CLI")?;
    run_overlap_fixture(
        Some(&PathBuf::from(binary).canonicalize()?),
        Some(LiveWork::Goal),
        WorkerEnding::Complete,
    )
}

#[test]
#[ignore = "requires live Tor, two Client publishers and HARW_DETACHED_TEST_BIN with onion"]
fn real_detached_cycle_retains_its_lease_through_signed_client_cutover() -> TestResult {
    let binary = std::env::var_os("HARW_DETACHED_TEST_BIN")
        .ok_or("set HARW_DETACHED_TEST_BIN to the exact built harw CLI")?;
    run_overlap_fixture(
        Some(&PathBuf::from(binary).canonicalize()?),
        Some(LiveWork::CycleCutover),
        WorkerEnding::Complete,
    )
}

#[derive(Clone, Copy)]
enum LiveWork {
    Cycle,
    CycleCutover,
    Goal,
    GoalApproval,
}

#[derive(Clone, Copy)]
enum WorkerEnding {
    Complete,
    #[cfg(target_os = "linux")]
    Kill,
    KillAfterChat,
}

fn run_fixture(binary: Option<&Path>, live_overlap: bool) -> TestResult {
    run_overlap_fixture(
        binary,
        live_overlap.then_some(LiveWork::Cycle),
        WorkerEnding::Complete,
    )
}

fn run_overlap_fixture(
    binary: Option<&Path>,
    live: Option<LiveWork>,
    worker_ending: WorkerEnding,
) -> TestResult {
    run_overlap_fixture_with_origin(binary, live, worker_ending, None)
}

fn run_overlap_fixture_with_origin(
    binary: Option<&Path>,
    live: Option<LiveWork>,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] worker_ending: WorkerEnding,
    origin_barrier: Option<onion_overlap::OriginBarrier>,
) -> TestResult {
    let cycle_cutover = matches!(live, Some(LiveWork::CycleCutover));
    let goal_overlap = matches!(live, Some(LiveWork::Goal | LiveWork::GoalApproval));
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let profile_name = if binary.is_some() {
        PROCESS_PROFILE.to_owned()
    } else {
        harw_home::active_profile_name(&home)
    };
    let profile = harw_home::profile_dir(&home, &profile_name)?;
    let remote = profile.join(STATE_DIR_NAME).join("remote");
    let state = remote.join(STORE);
    for path in [
        state.join("catalog"),
        state.join("transcripts"),
        state.join("grants"),
        remote.join("host"),
        profile.join("providers"),
        profile.join("models"),
    ] {
        DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    }
    let socket = root.path().join("public-key.sock");
    let public_key = synthetic_key(30)?;
    let authhub = serve_public_key(&socket, public_key.clone())?;
    let running_work = Arc::new(OnceLock::new());
    let host_root = remote.join("host");
    let (release_first_reply, first_reply_gate) =
        binary.map(|_| tokio::sync::oneshot::channel()).unzip();
    let foreground = Arc::new(onion_overlap::ForegroundBarrier {
        origin: origin_barrier,
        ..Default::default()
    });
    let goal_model = if goal_overlap {
        Some(
            goal_worker::serve_model(
                &authhub,
                PERSONAL_MODEL,
                onion_overlap::MESSAGE,
                onion_overlap::REPLY,
                onion_overlap::BARRIER,
            )
            .map_err(|error| error.to_string())?,
        )
    } else {
        None
    };
    let (address, requests) = if let Some(model) = &goal_model {
        (model.endpoint, None)
    } else {
        let (address, requests) = serve_script(
            &authhub,
            Arc::clone(&running_work),
            host_root.clone(),
            profile.clone(),
            first_reply_gate,
            live,
            Arc::clone(&foreground),
        )?;
        (address, Some(requests))
    };

    // Only the reviewed catalog route is configured to answer the cycle.
    fs::write(
        home.join("config.toml"),
        format!(
            "[session_listener]\nenabled = true\nonion = true\nonion_only = true\nnode_id = {COORDINATOR:?}\n\n[infrastructure]\nauth_socket = {:?}\n",
            socket.to_str().ok_or("test socket must use UTF-8")?,
        ),
    )?;
    write_provider(
        &profile
            .join("providers")
            .join(format!("{PERSONAL_PROVIDER}.toml")),
        PERSONAL_PROVIDER,
        &format!("http://{address}/v1"),
    )?;
    fs::write(
        profile
            .join("models")
            .join(format!("{PERSONAL_MODEL}.toml")),
        format!(
            "id = {PERSONAL_MODEL:?}\nprovider = {PERSONAL_PROVIDER:?}\ncontext_window = 32768\n"
        ),
    )?;

    if goal_overlap {
        fs::write(
            profile.join("config.toml"),
            format!(
                "default_provider = {PERSONAL_PROVIDER:?}\ndefault_model = {PERSONAL_MODEL:?}\n\n[tools.plan]\nenabled = true\npersist = true\n",
            ),
        )?;
    }

    let tenant = TenantId::try_from_str("detached-fixture-tenant")?;
    let personal_overlap =
        binary.is_some() && matches!(live, Some(LiveWork::Cycle | LiveWork::Goal));
    let include_peer = personal_overlap || matches!(worker_ending, WorkerEnding::KillAfterChat);
    let registry = enroll_fixture_with_peer(&remote, &tenant, include_peer.then_some(UNGRANTED))?;
    let origin = registry.owner_provisioning_membership(&DeviceId::try_from_str(ORIGIN)?)?;
    let mut record = publish_catalog(&remote, &tenant, &public_key)?;
    let records = HostRecords::new(&host_root);
    if live.is_some() {
        onion_overlap::install_definition(&home, &profile, &profile_name, &state, &mut record)?;
    }
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace)?;
    let workspace = workspace.canonicalize()?;
    let readme = workspace.join("README.md");
    fs::write(&readme, README)?;
    let mut permissions = fs::metadata(&readme)?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&readme, permissions)?;
    if goal_overlap {
        fs::write(workspace.join("Cargo.toml"), "[workspace]\n")?;
        fs::write(workspace.join("proof.txt"), "verified fixture artifact\n")?;
    }
    harw_home::trust::trust_project(&home, &workspace)?;
    let goal = if goal_overlap {
        let admitted = goal_fixture::admit(&authhub, &home, &workspace, &origin.device, &record)?;
        // Only the explicit chat case publishes a Client Onion during approval.
        // None of the approval fixtures grants observation.
        if matches!(live, Some(LiveWork::GoalApproval)) {
            let Some(binary) = binary else {
                return approval_process::check_release(&profile, &workspace, &admitted);
            };
            return approval_process::run(
                &authhub,
                binary,
                worker_ending,
                &home,
                &workspace,
                admitted,
                goal_model.ok_or("missing loopback model")?,
            );
        }
        // The offline test stops before starting Tor, granting observation or spawning a CLI.
        if binary.is_none() {
            return Ok(());
        }
        Some(admitted)
    } else {
        None
    };
    let cutover_host = if cycle_cutover {
        Some(authhub.block_on(onion_overlap::FixtureHost::open(
            &home, &profile, &remote, None,
        ))?)
    } else {
        None
    };
    let mut overlap = if personal_overlap {
        Some(authhub.block_on(onion_overlap::LiveHost::start(
            root.path(),
            &home,
            &profile,
            &remote,
        ))?)
    } else {
        None
    };
    let epoch = if live.is_some() {
        records.durable_epoch()?
    } else {
        NonZeroU64::new(records.next_epoch()?).ok_or("fixture epoch must be nonzero")?
    };
    let instance = instance(&record, epoch);
    let grants = PersonalUiaGrantStore::from_directory(
        open_private(&state.join("grants"))?,
        instance.clone(),
        registry.clone(),
    )?;
    let now = Timestamp::now();
    let expiry = now.checked_add(SignedDuration::from_secs(3600))?;
    grants.grant(
        &origin,
        None,
        expiry,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
            AssistantCapability::ObserveActivity,
        ],
    )?;

    if personal_overlap {
        // C authenticates as an enrolled device of this owner, but has no UIA grant.
        let ungranted =
            registry.owner_provisioning_membership(&DeviceId::try_from_str(UNGRANTED.0)?)?;
        assert!(grants.current_grant(&instance, &ungranted)?.is_none());
        let reader =
            registry.owner_provisioning_membership(&DeviceId::try_from_str(OTHER_DEVICE)?)?;
        grants.grant(
            &reader,
            None,
            expiry,
            &[
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::ObserveActivity,
            ],
        )?;
    }

    if let Some(model) = goal_model {
        let mut live = overlap.take().ok_or("missing Goal fixture host")?;
        let result = (|| {
            let binary = binary.ok_or("missing detached Goal binary")?;
            let admission = goal.ok_or("missing personal Goal admission")?;
            let export = |device: &str| {
                isolated_process(binary, &home)
                    .current_dir(&workspace)
                    .args([
                        "--json",
                        "uia",
                        "work",
                        "--device",
                        device,
                        "--instance",
                        record.instance.instance_id.as_str(),
                        "--export-activity",
                        admission.work.as_str(),
                    ])
                    .output()
            };
            assert!(!export(OTHER_DEVICE)?.status.success());
            let owner = export(ORIGIN)?;
            assert!(owner.status.success());
            let selector = AssistantWorkDriverStatusRequest::decode_document(&owner.stdout)?;
            assert!(selector.instance == instance);
            assert_eq!(selector.config_revision, record.config_revision);
            assert_eq!(selector.work_id, admission.work);
            let visits = authhub.block_on(live.prepare_goal())?;
            let probe = Arc::clone(&model.probe);
            let goal_dir = admission.goals.clone();
            let (revision, mut chat) = run_goal_overlap(
                binary,
                &home,
                &workspace,
                &profile,
                admission,
                model,
                || authhub.block_on(visits.complete_foreground(&instance, record.config_revision)),
            )?;
            let jobs = JobStore::new(&profile);
            let finished = jobs.get(&selector.work_id)?;
            assert_eq!(finished.revision, revision);
            let goal = FileGoalStore::new(&goal_dir)?.current()?;
            assert_eq!(goal.status, harw_plan::GoalStatus::Active);
            let before = probe.requests.load(Ordering::SeqCst);
            let discussion = Arc::clone(&foreground);
            probe
                .after_work
                .set(Box::new(move |request| {
                    discussion.receive_result(request)?;
                    Ok(onion_overlap::GOAL_REPLY)
                }))
                .map_err(|_| "duplicate Goal discussion handler")?;
            let completed =
                authhub.block_on(live.check_goal_completion(selector.clone(), revision))?;
            let (report, ungranted) = disclose_completed_goal(
                binary,
                &home,
                &workspace,
                &selector,
                expiry,
                revision,
                || {
                    let receipt = authhub.block_on(chat.probe_preview(&selector))?;
                    assert_eq!(probe.requests.load(Ordering::SeqCst), before);
                    assert!(foreground.result_request.get().is_none());
                    assert_eq!(jobs.get(&selector.work_id)?, finished);
                    Ok(receipt)
                },
            )?;
            // Neither successful work, status, preview nor publication sends
            // the receipt. Only a fresh, explicit question can use it.
            assert_eq!(probe.requests.load(Ordering::SeqCst), before);
            foreground
                .approved_report
                .set((onion_overlap::GOAL_QUESTION, report))
                .map_err(|_| "duplicate owner confirmation")?;
            let result = authhub.block_on(chat.discuss(&mut live, &completed, &ungranted));
            let request = foreground.verified_request(
                result,
                before,
                probe.requests.load(Ordering::SeqCst),
            )?;
            let messages = request["messages"].to_string();
            for private in [
                selector.work_id.as_str(),
                workspace.to_str().ok_or("fixture workspace")?,
                "fixture-goal",
                "proof.txt",
                "verified fixture artifact",
                "The artifact can be checked directly.",
            ] {
                assert!(!messages.contains(private));
            }
            assert_eq!(jobs.get(&selector.work_id)?, finished);
            assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
            let current = FileGoalStore::new(&goal_dir)?.current()?;
            assert!(serde_json::to_value(&current)? == serde_json::to_value(&goal)?);
            Ok(())
        })();
        authhub.block_on(live.shutdown());
        return result;
    }
    let requests = requests.ok_or("missing Intent Cycle model receiver")?;
    let document = root.path().join("completed-turn.json");
    let source = if let Some(barrier) = &foreground.origin {
        let host = overlap.as_ref().ok_or("missing live origin host")?;
        let source = host.recover_origin(&authhub, &instance, record.config_revision, barrier)?;
        assert_eq!(foreground.provider_requests.load(Ordering::Acquire), 1);
        assert!(
            JobStore::new(&profile)
                .list(&JobListQuery::default())?
                .jobs
                .is_empty()
        );
        source
    } else if let Some(host) = overlap.as_ref() {
        authhub.block_on(host.export_origin(&instance, record.config_revision))?
    } else {
        write_completed_turn(&state, &record, instance.clone(), &origin)?.encode_document()?
    };
    fs::write(&document, source)?;
    // Warm both enrolled devices before starting the detached HTTP barrier.
    let visits = overlap
        .as_ref()
        .map(|live| authhub.block_on(live.prepare_cycle(&instance, record.config_revision)))
        .transpose()?;
    let mut cutover = cutover_host
        .map(|host| signed_cutover::Cutover::start(&authhub, root.path(), &remote, &origin, host))
        .transpose()?;
    let spec = root.path().join("read-only-cycle.json");
    fs::write(
        &spec,
        serde_json::to_vec(&json!({
            "trigger_id": TRIGGER,
            "workspace": workspace,
            "due_at": now.checked_sub(SignedDuration::from_secs(60))?,
            "expires_at": expiry,
            "token_budget": 2048,
            "cycle": {
                "schema_version": 1,
                "objective": OBJECTIVE,
                "read_targets": {"readme": "README.md"},
                "acceptance": {"heading": {"target": "readme", "must_contain": ["## Usage"]}},
                "limits": {
                    "max_transitions": 8, "max_chain_depth": 0, "max_spawn_depth": 0,
                    "max_parallel_segments": 1, "max_stall_transitions": 2,
                },
            },
        }))?,
    )?;
    let document = document.to_str().ok_or("test document must use UTF-8")?;
    let spec = spec.to_str().ok_or("test spec must use UTF-8")?;
    let submit = ["submit", "--source", document, "--spec", spec];
    let ticket = RefCell::new(None);
    let launch = |home: &Path,
                  target: &Target,
                  jobs: &JobStore,
                  trigger: &WorkId,
                  work: &WorkId,
                  explicit: bool| {
        start_with_spawner(
            home,
            target,
            jobs,
            trigger,
            work,
            explicit,
            |_home, actual_profile, cwd, actual_work, nonce| {
                assert_eq!(actual_profile, profile_name);
                assert_eq!(cwd, workspace);
                assert_eq!(actual_work, work);
                assert!(ticket.replace(Some(nonce)).is_none());
                Ok(())
            },
        )
    };
    let cli = |action: &[&str]| {
        if let Some(binary) = binary {
            invoke_process(binary, &home, action)
        } else {
            invoke(&home, action, launch).map_err(Into::into)
        }
    };
    let preview = cli(&submit)?;
    assert_eq!(preview["state"], "preview");
    assert!(ticket.borrow().is_none());
    let work = WorkId::try_from_str(
        preview["work_id"]
            .as_str()
            .ok_or("missing preview work ID")?,
    )?;
    running_work
        .set(work.clone())
        .map_err(|_| "fixture work ID already set")?;
    let confirmation = preview["confirmation"]
        .as_str()
        .ok_or("missing preview confirmation")?;
    let confirmed = [
        "submit",
        "--source",
        document,
        "--spec",
        spec,
        "--confirm",
        confirmation,
    ];
    let jobs = JobStore::new(&profile);
    let mut worker_proc = None;
    let mut seen = Vec::new();
    if let Some(release) = release_first_reply {
        let binary = binary.ok_or("missing process fixture binary")?;
        assert!(!attempt_worker_without_ticket(binary, &home, &workspace, &work)?.success());
        assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
        let mut reply = ParkedReply {
            sender: Some(release),
            worker: None,
            cleanup: live.map(|_| foreground.as_ref()),
        };
        // output() has reaped the submit CLI before returning its receipt.
        let admitted = cli(&confirmed)?;
        assert_eq!(admitted["launch"], "requested");
        let first = requests.recv_timeout(PROCESS_TIMEOUT)?;
        seen.push(first.body);
        if matches!(worker_ending, WorkerEnding::Complete) {
            reply.worker = Some(detached_worker(&home, &work)?);
        }
        let running = jobs.get(&work)?;
        assert_eq!(running.job.state, JobState::Running);
        assert!(running.lease.is_some());
        #[cfg(target_os = "linux")]
        if matches!(worker_ending, WorkerEnding::Kill) {
            assert_eq!(seen[0]["model"], PERSONAL_MODEL);
            verify_abrupt_worker_loss(binary, &home, &jobs, &records, &work, &running)?;
            // Keep the synthetic response blocked until both recovery commands
            // have finished. The first model request is the only one received.
            drop(reply);
            assert!(requests.try_recv().is_err());
            assert_eq!(fs::read_to_string(readme)?, README);
            return Ok(());
        }
        if let Some(live) = cutover.as_mut() {
            let selector = serde_json::from_value(admitted["activity"].clone())?;
            assert!(
                selector == onion_overlap::job_request(&instance, record.config_revision, &work)
            );
            live.commit(selector, &jobs, &records, &running, first.release_by)?;
            assert_eq!(records.durable_epoch()?, epoch);
            assert_eq!(Some(detached_worker(&home, &work)?), reply.worker);
            assert!(requests.try_recv().is_err());
        }
        if let (Some(visits), Some(live)) = (visits, overlap.as_mut()) {
            let selector = serde_json::from_value(admitted["activity"].clone())?;
            assert!(
                selector == onion_overlap::job_request(&instance, record.config_revision, &work)
            );
            let pending = authhub.block_on(visits.exercise(selector, &foreground))?;
            let held = jobs.get(&work)?;
            assert_eq!(held.job.state, JobState::Running);
            assert_eq!(held.lease_epoch, running.lease_epoch);
            assert!(
                held.lease
                    .as_ref()
                    .zip(running.lease.as_ref())
                    .is_some_and(|(current, original)| current.nonce == original.nonce)
            );
            // The same Onion publication stays reachable. Only its actual
            // SessionHost is replaced while the original worker waits.
            authhub.block_on(live.restart(pending))?;
            assert_eq!(records.durable_epoch()?.get(), epoch.get() + 1);
            let held = jobs.get(&work)?;
            assert_eq!(held.job.state, JobState::Running);
            assert_eq!(held.lease_epoch, running.lease_epoch);
            assert!(
                held.lease
                    .as_ref()
                    .zip(running.lease.as_ref())
                    .is_some_and(|(current, original)| current.nonce == original.nonce)
            );
        }
        reply.release(first.release_by)?;
        wait_for_completion(&jobs, &work)?;
        worker_proc = reply.worker.take();
    } else {
        assert_eq!(cli(&confirmed)?["launch"], "requested");
        let original_ticket = ticket.take().ok_or("no worker launch was requested")?;

        let home = home.canonicalize()?;
        let launch_records = launch_store(&jobs)?;
        let ready = jobs.get(&work)?;
        assert_eq!(ready.job.state, JobState::Ready);
        assert_eq!(ready.lease_epoch, 0);
        let armed = read_state(&launch_records, &work)?.ok_or("missing launch record")?;
        assert_eq!(
            armed.phase,
            Phase::Armed {
                ticket: ticket_digest(&original_ticket)
            }
        );
        assert!(
            run_detached_in_scope(
                home.clone(),
                workspace.clone(),
                work.clone(),
                ContentDigest::of(b"wrong ticket"),
            )
            .is_err()
        );
        assert!(
            run_detached_in_scope(home.clone(), home.clone(), work.clone(), original_ticket)
                .is_err()
        );
        assert_eq!(jobs.get(&work)?, ready);
        assert_eq!(read_state(&launch_records, &work)?.as_ref(), Some(&armed));
        assert!(requests.try_recv().is_err());

        // Observe the lost launch acknowledgement without modifying the original
        // ticket. A separate explicit launch can fence the delayed child.
        let lookup = invoke(
            &home,
            &["recover", "--trigger", TRIGGER, "--work", work.as_str()],
            launch,
        )?;
        assert_eq!(lookup["activity"]["work_id"], work.as_str());
        assert!(ticket.borrow().is_none());
        assert_eq!(read_state(&launch_records, &work)?.as_ref(), Some(&armed));
        assert_eq!(
            invoke(
                &home,
                &["launch", "--trigger", TRIGGER, "--work", work.as_str()],
                launch,
            )?["launch"],
            "requested"
        );
        let replacement = ticket.take().ok_or("no replacement was launched")?;
        assert_ne!(replacement, original_ticket);
        assert!(
            run_detached_in_scope(
                home.clone(),
                workspace.clone(),
                work.clone(),
                original_ticket
            )
            .is_err()
        );
        assert_eq!(jobs.get(&work)?, ready);
        assert!(requests.try_recv().is_err());

        run_detached_in_scope(home.clone(), workspace.clone(), work.clone(), replacement)?;
        assert!(run_detached_in_scope(home, workspace.clone(), work.clone(), replacement).is_err());
    }
    // The local script advances the epoch on its first response. The live
    // conversation restarts its SessionHost. Client rotation alone preserves it.
    let expected_epoch = epoch.get() + u64::from(live.is_none() || overlap.is_some());
    assert_eq!(records.durable_epoch()?.get(), expected_epoch);
    let completed = jobs.get(&work)?;
    // JobStore counts requeues in attempts and successful claims in the lease epoch.
    assert_eq!(completed.job.attempts, 0);
    assert!(completed.lease.is_none());
    assert_eq!(completed.lease_epoch, 1);
    let completion = completed
        .completion
        .as_ref()
        .ok_or("missing durable cycle completion")?;
    let JobOutcome::Succeeded { result } = &completion.outcome else {
        return Err(format!(
            "durable completion: {:?}; model requests: {:?}",
            completion.outcome,
            requests
                .try_iter()
                .map(|request| request.body)
                .collect::<Vec<_>>()
        )
        .into());
    };
    assert_eq!(completed.job.state, JobState::Completed);
    assert_eq!(result["terminal"], "completion_proposed");
    assert_eq!(result["requires_owner_acceptance"], true);
    assert_eq!(
        read_state(&launch_store(&jobs)?, &work)?
            .ok_or("launch record disappeared")?
            .phase,
        Phase::Consumed
    );

    let recover = ["recover", "--trigger", TRIGGER, "--work", work.as_str()];
    let observed = if let Some(binary) = binary {
        let worker_proc = worker_proc.ok_or("detached worker was not observed")?;
        wait_for_worker_exit(&worker_proc)?;
        assert!(!attempt_worker_without_ticket(binary, &home, &workspace, &work)?.success());
        invoke_process(binary, &home, &recover)?
    } else {
        let recover_called_launcher = Cell::new(false);
        let observed = invoke(&home, &recover, |_, _, _, _, _, _| {
            recover_called_launcher.set(true);
            Ok(LaunchOutcome::NotRequested)
        })?;
        assert!(!recover_called_launcher.get());
        observed
    };
    assert_eq!(observed["result"]["attempt_epoch"], completed.lease_epoch);
    assert_eq!(observed["result"]["verified_criteria"], 1);
    assert_eq!(observed["result"]["requires_owner_acceptance"], true);
    assert_eq!(jobs.get(&work)?, completed);
    assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
    assert_eq!(fs::read_to_string(readme)?, README);

    if let Some(live) = cutover {
        live.complete(&completed, &observed)?;
        assert_eq!(jobs.get(&work)?, completed);
        assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
        assert_eq!(records.durable_epoch()?, epoch);
        assert_eq!(foreground.calls.load(Ordering::Acquire), 0);
    }
    if let Some(live) = overlap {
        let fresh = crate::personal_uia_cycle::instance(&record, records.durable_epoch()?);
        let refreshed = onion_overlap::job_request(&fresh, record.config_revision, &work);
        assert_eq!(observed["activity"], serde_json::to_value(&refreshed)?);
        // One source turn, three worker proposals and the foreground turn
        // whose acknowledgment was lost. Recovery must not submit it again.
        let before_review = foreground.provider_requests.load(Ordering::Acquire);
        assert_eq!(before_review, 5);
        let (report, ungranted) = disclose_completed_cycle(
            binary.ok_or("missing detached CLI")?,
            &home,
            fresh.key.instance_id.as_str(),
            &work,
            expiry,
            || {
                let receipt =
                    authhub.block_on(live.probe_preview(&fresh, record.config_revision))?;
                assert_eq!(
                    foreground.provider_requests.load(Ordering::Acquire),
                    before_review
                );
                assert!(foreground.result_request.get().is_none());
                assert_eq!(jobs.get(&work)?, completed);
                Ok(receipt)
            },
        )?;
        foreground
            .approved_report
            .set((onion_overlap::RESULT_QUESTION, report))
            .map_err(|_| "duplicate owner confirmation")?;
        let discussion = authhub.block_on(live.complete(
            &fresh,
            record.config_revision,
            &work,
            completed.revision,
            completed.lease_epoch,
            &ungranted,
        ));
        let reply_request = foreground.verified_request(
            discussion,
            before_review,
            foreground.provider_requests.load(Ordering::Acquire),
        )?;
        assert_eq!(foreground.calls.load(Ordering::Acquire), 1);
        let messages = reply_request["messages"].to_string();
        assert!(!messages.contains("fixture-file-excerpt-4711"));
        assert!(!messages.contains(workspace.to_str().ok_or("fixture workspace")?));
        assert_eq!(jobs.get(&work)?, completed);
        assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
    }

    if binary.is_none() && live.is_none() {
        crate::personal_uia_cycle::integration_tests::check_followed_cycle_result(
            &home, &profile, &workspace, TRIGGER, &work, expiry,
        )?;
        assert_eq!(jobs.get(&work)?, completed);
    }
    seen.extend(requests.try_iter().map(|request| request.body));
    assert_eq!(seen.len(), 3);
    assert!(
        seen.iter()
            .all(|request| request["model"] == PERSONAL_MODEL)
    );
    assert!(!seen[0].to_string().contains("fixture-file-excerpt-4711"));
    assert!(seen[1].to_string().contains("fixture-file-excerpt-4711"));
    Ok(())
}

fn disclose_completed_goal(
    binary: &Path,
    home: &Path,
    workspace: &Path,
    selector: &AssistantWorkDriverStatusRequest,
    expiry: Timestamp,
    revision: u64,
    before_confirmation: impl FnOnce() -> TestResult<AssistantSubmitReceiptHandle>,
) -> TestResult<(String, AssistantSubmitReceiptHandle)> {
    const FACT: &str = "goal-result";
    let deadline = expiry.to_string();
    let instance = selector.instance.key.instance_id.as_str();
    let epoch = selector.instance.coordinator.epoch;
    let review = |device: &str, fact: &str, confirmation: Option<&str>| {
        let mut command = isolated_process(binary, home);
        command.current_dir(workspace).args([
            "--json",
            "uia",
            "memory",
            "--device",
            device,
            "--instance",
            instance,
            "grant-work-result",
            "--work",
            selector.work_id.as_str(),
            "--fact",
            fact,
            "--expires-at",
            &deadline,
            "--allow-canonical-readership",
        ]);
        if let Some(token) = confirmation {
            command.args(["--confirm", token]);
        }
        command.output()
    };
    assert!(!review(OTHER_DEVICE, FACT, None)?.status.success());
    let preview = review(ORIGIN, FACT, None)?;
    assert!(preview.status.success(), "Goal receipt review failed");
    let preview: Value = serde_json::from_slice(&preview.stdout)?;
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["action"], "grant-work-result");
    assert_eq!(preview["instance"], instance);
    assert_eq!(preview["device"], ORIGIN);
    assert_eq!(preview["fact"], FACT);
    assert_eq!(
        preview["result_source"],
        json!({"work": selector.work_id, "coordinator_epoch": epoch})
    );
    assert_eq!(preview["expires_at"], json!(expiry));
    assert_eq!(preview["allow_canonical_readership"], true);
    assert_eq!(preview["model_route"]["provider"], PERSONAL_PROVIDER);
    assert_eq!(preview["model_route"]["model"], PERSONAL_MODEL);
    let report = preview["result_preview"]
        .as_str()
        .ok_or("missing Goal receipt")?;
    // Review the entire bounded projection before allowing the fixture to
    // confirm anything. No proof file, model summary or Goal name belongs here.
    let reference = report
        .strip_prefix("WorkDriver receipt ")
        .and_then(|text| text.split_once(".\n"))
        .ok_or("malformed Goal receipt")?
        .0
        .parse::<ContentDigest>()?;
    let expected = format!(
        "WorkDriver receipt {reference}.\nCoordinator epoch at review {epoch}, attempt 1, \
         job revision {revision}. The job completed successfully. This receipt does not establish \
         verification, owner acceptance or publication.\n"
    );
    if report != expected {
        return Err("unreviewed content or stale Goal receipt".into());
    }
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing Goal confirmation")?;
    assert!(
        !review(ORIGIN, "another-fact", Some(token))?
            .status
            .success()
    );
    let ungranted = before_confirmation()?;
    let applied = review(ORIGIN, FACT, Some(token))?;
    assert!(applied.status.success(), "Goal receipt confirmation failed");
    let applied: Value = serde_json::from_slice(&applied.stdout)?;
    assert_eq!(applied["state"], "applied");
    assert_eq!(applied["revision"], 1);
    assert_eq!(applied["fact_digest"], preview["fact_digest"]);
    assert_eq!(applied["result_source"], preview["result_source"]);
    assert!(applied.get("confirmation").is_none());
    assert!(applied.get("result_preview").is_none());
    Ok((report.to_owned(), ungranted))
}

fn disclose_completed_cycle(
    binary: &Path,
    home: &Path,
    instance: &str,
    work: &WorkId,
    expiry: Timestamp,
    before_confirmation: impl FnOnce() -> TestResult<AssistantSubmitReceiptHandle>,
) -> TestResult<(String, AssistantSubmitReceiptHandle)> {
    let deadline = expiry.to_string();
    let review = |device: &str, trigger: &str, confirmation: Option<&str>| {
        let mut command = isolated_process(binary, home);
        command.args([
            "--json",
            "uia",
            "memory",
            "--device",
            device,
            "--instance",
            instance,
            "grant-result",
            "--trigger",
            trigger,
            "--work",
            work.as_str(),
            "--fact",
            "cycle-result",
            "--expires-at",
            &deadline,
            "--allow-canonical-readership",
        ]);
        if let Some(token) = confirmation {
            command.args(["--confirm", token]);
        }
        command.output()
    };
    let preview = review(ORIGIN, TRIGGER, None)?;
    assert!(preview.status.success());
    let preview: Value = serde_json::from_slice(&preview.stdout)?;
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["result_source"]["work"], work.as_str());
    assert_eq!(preview["result_source"]["trigger"], TRIGGER);
    let report = preview["result_preview"]
        .as_str()
        .ok_or("missing reviewed result")?;
    assert!(report.contains("Owner acceptance remains outstanding."));
    assert!(!report.contains("fixture-file-excerpt-4711"));
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing disclosure review")?;
    assert!(
        !review(ORIGIN, "another-trigger", Some(token))?
            .status
            .success()
    );
    assert!(!review(OTHER_DEVICE, TRIGGER, None)?.status.success());
    let ungranted = before_confirmation()?;
    let applied = review(ORIGIN, TRIGGER, Some(token))?;
    assert!(applied.status.success());
    let applied: Value = serde_json::from_slice(&applied.stdout)?;
    assert_eq!(applied["state"], "applied");
    assert_eq!(applied["fact_digest"], preview["fact_digest"]);
    Ok((report.to_owned(), ungranted))
}

fn invoke(
    home: &Path,
    action: &[&str],
    launch: impl Fn(
        &Path,
        &Target,
        &JobStore,
        &WorkId,
        &WorkId,
        bool,
    ) -> Result<LaunchOutcome, HostError>,
) -> Result<Value, String> {
    let mut arguments = vec![
        "harw",
        "--home",
        home.to_str().ok_or("fixture home must use UTF-8")?,
        "uia",
        "cycle-personal",
        "--device",
        ORIGIN,
    ];
    arguments.extend_from_slice(action);
    let cli = Cli::try_parse_from(arguments).map_err(|error| error.to_string())?;
    let Some(CliCommand::Uia {
        action: UiaAction::CyclePersonal(args),
    }) = cli.command
    else {
        return Err("fixture command did not resolve to the Personal UIA cycle".into());
    };
    run_json_with_launcher(&cli.global, args, launch)
}

#[derive(Debug)]
struct CycleRequest {
    body: Value,
    release_by: tokio::time::Instant,
}

enum ReplyRelease {
    Checked,
    Cleanup,
}

// On a failed live check, let the real worker finish while the temporary
// profile and model server still exist. Closing its HTTP request instead
// would start the worker's provider retries. The kill fixture must never
// release the first response.
struct ParkedReply<'a> {
    sender: Option<tokio::sync::oneshot::Sender<ReplyRelease>>,
    worker: Option<PathBuf>,
    cleanup: Option<&'a onion_overlap::ForegroundBarrier>,
}

impl ParkedReply<'_> {
    fn release(&mut self, release_by: tokio::time::Instant) -> TestResult {
        if tokio::time::Instant::now() >= release_by {
            return Err("worker's loopback release deadline expired".into());
        }
        self.sender
            .take()
            .ok_or("worker's loopback request was already released")?
            .send(ReplyRelease::Checked)
            .map_err(|_| "worker's loopback request was dropped".into())
    }
}

impl Drop for ParkedReply<'_> {
    fn drop(&mut self) {
        if let Some(foreground) = self.cleanup {
            if let Some(sender) = self.sender.take() {
                foreground.release.notify_one();
                let _ = sender.send(ReplyRelease::Cleanup);
            }
            if let Some(worker) = &self.worker {
                let _ = wait_for_worker_exit(worker);
            }
        }
    }
}

fn serve_script(
    runtime: &tokio::runtime::Runtime,
    running_work: Arc<OnceLock<WorkId>>,
    host_root: PathBuf,
    profile: PathBuf,
    first_reply_gate: Option<tokio::sync::oneshot::Receiver<ReplyRelease>>,
    live: Option<LiveWork>,
    foreground: Arc<onion_overlap::ForegroundBarrier>,
) -> TestResult<(SocketAddr, Receiver<CycleRequest>)> {
    let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let address = listener.local_addr()?;
    let (sender, receiver) = mpsc::sync_channel(8);
    runtime.spawn(async move {
        let script = Arc::new(ModelScript {
            seen_cycle_requests: sender,
            request_count: AtomicUsize::new(0),
            first_reply_gate: tokio::sync::Mutex::new(first_reply_gate),
            running_work,
            host_root,
            profile,
            live,
            foreground,
        });
        while let Ok((stream, _)) = listener.accept().await {
            let script = Arc::clone(&script);
            let connection = async move {
                let service = service_fn(|request| script_reply(request, &script));
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            };
            if live.is_some() {
                tokio::spawn(connection);
            } else {
                connection.await;
            }
        }
    });
    Ok((address, receiver))
}

struct ModelScript {
    seen_cycle_requests: SyncSender<CycleRequest>,
    request_count: AtomicUsize,
    first_reply_gate: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<ReplyRelease>>>,
    running_work: Arc<OnceLock<WorkId>>,
    host_root: PathBuf,
    profile: PathBuf,
    live: Option<LiveWork>,
    foreground: Arc<onion_overlap::ForegroundBarrier>,
}

async fn script_reply(
    request: Request<Incoming>,
    script: &ModelScript,
) -> Result<Response<Full<Bytes>>, Box<dyn std::error::Error + Send + Sync>> {
    script
        .foreground
        .provider_requests
        .fetch_add(1, Ordering::AcqRel);
    if request.method() != Method::POST
        || request.uri().path() != "/v1/chat/completions"
        || request.headers().contains_key(http::header::AUTHORIZATION)
    {
        return Ok(Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Full::new(Bytes::new()))?);
    }
    let body = Limited::new(request.into_body(), 512 * 1024)
        .collect()
        .await?
        .to_bytes();
    let value: Value = serde_json::from_slice(&body)?;
    if value["model"] != PERSONAL_MODEL {
        return Ok(Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Full::new(Bytes::new()))?);
    }
    if matches!(script.live, Some(LiveWork::Cycle)) {
        // The owner must first export a confirmed turn before a worker can
        // exist. Never park that turn behind the worker's release gate.
        if script.running_work.get().is_none() {
            if !onion_overlap::latest_user_contains(&value, OBJECTIVE) {
                return Err("unexpected model request before cycle submission".into());
            }
            if let Some(barrier) = &script.foreground.origin {
                barrier.arrived.notify_one();
                tokio::time::timeout(onion_overlap::BARRIER, barrier.release.notified()).await?;
            }
            return model_reply(onion_overlap::ORIGIN_REPLY.into());
        }
        if script.request_count.load(Ordering::Acquire) == 3 {
            // After completion there is no fourth worker proposal. A malformed
            // disclosure must fail here without advancing the worker counter.
            if script.foreground.receive_result(value).is_err() {
                return Ok(Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(Full::new(Bytes::new()))?);
            }
            return model_reply(onion_overlap::RESULT_REPLY.into());
        }
    }
    if matches!(script.live, Some(LiveWork::Cycle))
        && onion_overlap::latest_user_contains(&value, onion_overlap::MESSAGE)
    {
        if script.request_count.load(Ordering::Acquire) != 1
            || script.foreground.calls.fetch_add(1, Ordering::Relaxed) != 0
        {
            return Err("foreground request did not overlap exactly one cycle proposal".into());
        }
        script.foreground.arrived.notify_one();
        tokio::time::timeout(onion_overlap::BARRIER, script.foreground.release.notified()).await?;
        return model_reply(onion_overlap::REPLY.to_owned());
    }
    // Worker proposals never stream.
    if value["stream"] == true {
        return Ok(Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Full::new(Bytes::new()))?);
    }
    let request_index = script.request_count.fetch_add(1, Ordering::AcqRel);
    let budget = if script.live.is_some() {
        onion_overlap::BARRIER
    } else {
        PROCESS_TIMEOUT
    };
    let release_by = tokio::time::Instant::now() + budget;
    script.seen_cycle_requests.try_send(CycleRequest {
        body: value,
        release_by,
    })?;
    let proposal = match request_index {
        0 => {
            if let Some(gate) = script.first_reply_gate.lock().await.take() {
                match tokio::time::timeout_at(release_by, gate).await {
                    Ok(Ok(ReplyRelease::Checked)) => {
                        if matches!(script.live, Some(LiveWork::Cycle))
                            && script.foreground.calls.load(Ordering::Acquire) != 1
                        {
                            return Err("cycle released without one foreground response".into());
                        }
                    }
                    // The owner cannot pass without sending Checked in time.
                    // On failure, answer the worker before profile teardown.
                    _ if script.live.is_some() => {}
                    _ => return Err("worker's loopback gate closed or expired".into()),
                }
            }
            let work = script
                .running_work
                .get()
                .ok_or("fixture Work ID missing")?
                .clone();
            let profile = script.profile.clone();
            let host_root = script.host_root.clone();
            let advance_synthetic_epoch = script.live.is_none();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::task::spawn_blocking(move || -> Result<(), String> {
                    let job = JobStore::new(&profile)
                        .get(&work)
                        .map_err(|error| error.to_string())?;
                    if job.job.state != JobState::Running
                        || job.lease.is_none()
                        || job.lease_epoch != 1
                        || job.job.attempts != 0
                    {
                        return Err("fixture request had no original live claim".into());
                    }
                    if advance_synthetic_epoch {
                        HostRecords::new(&host_root)
                            .next_epoch()
                            .map_err(|error| error.to_string())?;
                    }
                    Ok(())
                }),
            )
            .await???;
            json!({"kind": "advance", "segments": [{"kind": "read", "target": "readme"}]})
        }
        1 => {
            let work = script.running_work.get().ok_or("fixture Work ID missing")?;
            json!({"kind": "verify", "evidence_id": format!("{work}-0:readme")})
        }
        2 => json!({"kind": "complete"}),
        _ => {
            return Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Full::new(Bytes::new()))?);
        }
    };
    model_reply(proposal.to_string())
}

fn model_reply(
    text: String,
) -> Result<Response<Full<Bytes>>, Box<dyn std::error::Error + Send + Sync>> {
    let body = json!({
        "id": "cycle-script", "object": "chat.completion", "created": 1, "model": PERSONAL_MODEL,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 12, "completion_tokens": 12, "total_tokens": 24},
    });
    Ok(Response::builder()
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::CONNECTION, "close")
        .body(Full::new(Bytes::from(body.to_string())))?)
}

fn run_goal_overlap(
    binary: &Path,
    home: &Path,
    workspace: &Path,
    profile: &Path,
    admission: goal_fixture::Admission,
    model: goal_worker::ModelBarrier,
    foreground_turn: impl FnOnce() -> TestResult<onion_overlap::GoalChat>,
) -> TestResult<(u64, onion_overlap::GoalChat)> {
    let goal_fixture::Admission {
        work,
        goals,
        filter,
    } = admission;
    let jobs = JobStore::new(profile);
    let initial = jobs.get(&work)?;
    assert_eq!(initial.job.state, JobState::Ready);
    let sandbox = harw_runtime::root_sandbox(EntryKind::Tui, workspace)?;
    let owner = crate::runtime_entry::local_principal(IngressSurface::Tui);
    let observe = |jobs: &JobStore| {
        latest_owned_activity_matching(jobs, &owner, sandbox.workspace(), |id| filter(jobs, id))
    };
    let mut command = isolated_process(binary, home);
    command
        .current_dir(workspace)
        .args(["__local-work-driver", work.as_str()])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach_command(&mut command);
    let child = command.spawn()?;

    let foreground = (|| -> TestResult<onion_overlap::GoalChat> {
        model.entered.recv_timeout(PROCESS_TIMEOUT)?;
        let before = jobs.get(&work)?;
        let running = observe(&jobs)?.ok_or("Goal activity is missing")?;
        assert_eq!(running.work_id, work);
        assert_eq!(running.state, JobState::Running);
        assert_eq!(before.lease_epoch, 1);
        let nonce = before.lease.ok_or("missing Goal attempt")?.nonce;

        let chat = foreground_turn()?;

        let after = jobs.get(&work)?;
        let running = observe(&jobs)?.ok_or("Goal activity disappeared during the conversation")?;
        assert_eq!(running.work_id, work);
        assert_eq!(running.state, JobState::Running);
        assert_eq!(after.lease_epoch, before.lease_epoch);
        assert_eq!(after.lease.ok_or("Goal attempt disappeared")?.nonce, nonce);
        Ok(chat)
    })();
    let released = model.release.send(());
    let exited = goal_worker::wait_child(child).map_err(|error| error.to_string());
    let chat = foreground?;
    released.map_err(|()| "Goal model gate closed before release")?;
    assert!(exited?.success());

    let reopened = JobStore::new(profile);
    let finished = reopened.get(&work)?;
    assert_eq!(finished.input, initial.input);
    assert_eq!(finished.scope, initial.scope);
    assert_eq!(reopened.list(&JobListQuery::default())?.jobs.len(), 1);
    assert_eq!(finished.lease_epoch, 1);
    assert!(matches!(
        finished.completion.ok_or("missing Goal outcome")?.outcome,
        JobOutcome::Succeeded { .. },
    ));
    let activity = observe(&reopened)?.ok_or("missing completed Goal activity")?;
    assert_eq!(activity.work_id, work);
    assert_eq!(activity.state, JobState::Completed);
    assert_eq!(activity.verification, Some("verification passed"));
    // Reopen the Goal store to read evidence written by the detached worker.
    assert!(
        FileGoalStore::new(&goals)?
            .current()?
            .evidence
            .iter()
            .any(|evidence| evidence.locator == "proof.txt")
    );
    assert_eq!(model.probe.first_requests.load(Ordering::SeqCst), 1);
    Ok((finished.revision, chat))
}

fn isolated_process(binary: &Path, home: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("HOME", home)
        .env("HARW_HOME", home.join("unselected"))
        .env("HARW_PROFILE", "unselected")
        .current_dir(home)
        .arg("--home")
        .arg(home)
        .args(["--profile", PROCESS_PROFILE])
        .stdin(Stdio::null());
    command
}

fn invoke_process(binary: &Path, home: &Path, action: &[&str]) -> TestResult<Value> {
    let output = isolated_process(binary, home)
        .env(LOCAL_CYCLE_TICKET, "inherited-invalid-placeholder")
        .args(["--json", "uia", "cycle-personal", "--device", ORIGIN])
        .args(action)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "CLI {:?} failed: {}",
            action.first(),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn attempt_worker_without_ticket(
    binary: &Path,
    home: &Path,
    cwd: &Path,
    work: &WorkId,
) -> TestResult<std::process::ExitStatus> {
    Ok(isolated_process(binary, home)
        .current_dir(cwd)
        .args(["__local-intent-cycle", work.as_str()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?)
}

fn detached_worker(home: &Path, work: &WorkId) -> TestResult<PathBuf> {
    let home = home.canonicalize()?;
    let expected = [
        b"--home".as_slice(),
        home.as_os_str().as_encoded_bytes(),
        b"--profile",
        PROCESS_PROFILE.as_bytes(),
        b"__local-intent-cycle",
        work.as_str().as_bytes(),
        b"",
    ];
    let mut found = None;
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let dir = entry.path();
        let Ok(cmdline) = fs::read(dir.join("cmdline")) else {
            continue;
        };
        if !cmdline.split(|byte| *byte == 0).skip(1).eq(expected) {
            continue;
        }
        let status = fs::read_to_string(dir.join("status"))?;
        let group = proc_field(&status, "NSpgid:")
            .and_then(|value| value.split_ascii_whitespace().last())
            .ok_or("kernel did not report process group")?
            .parse::<u32>()?;
        assert_eq!(
            group, pid,
            "detached worker must lead its own process group"
        );
        assert!(
            found.replace(dir).is_none(),
            "multiple exact workers are running"
        );
    }
    found.ok_or_else(|| "no exact detached worker was found in /proc".into())
}

#[cfg(target_os = "linux")]
fn verify_abrupt_worker_loss(
    binary: &Path,
    home: &Path,
    jobs: &JobStore,
    records: &HostRecords,
    work: &WorkId,
    running: &harw_job_runtime::StoredJob,
) -> TestResult {
    use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

    let original_lease = running.lease.as_ref().ok_or("missing original lease")?;
    assert_eq!(running.lease_epoch, 1);
    assert_eq!(running.job.attempts, 0);
    let worker = detached_worker(home, work)?;
    let pid = worker
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.parse::<i32>().ok())
        .and_then(Pid::from_raw)
        .ok_or("missing exact fixture worker PID")?;
    let handle = pidfd_open(pid, PidfdFlags::empty())?;
    // Check the uniquely scoped fixture command again after opening its pidfd.
    // Send through the handle so a reused PID cannot receive the signal.
    assert_eq!(detached_worker(home, work)?, worker);
    pidfd_send_signal(&handle, Signal::KILL)?;
    wait_for_worker_exit(&worker)?;

    let previous_epoch = records.durable_epoch()?.get();
    let recovered_epoch = records.next_epoch()?;
    assert_eq!(recovered_epoch, previous_epoch + 1);
    let found = jobs.get(work)?;
    let lease = found.lease.as_ref().ok_or("missing unreconciled lease")?;
    assert_eq!(lease.nonce, original_lease.nonce);
    assert_eq!(found.lease_epoch, running.lease_epoch);
    assert!(found.completion.is_none());
    let recover = ["recover", "--trigger", TRIGGER, "--work", work.as_str()];
    let launch = ["launch", "--trigger", TRIGGER, "--work", work.as_str()];
    let observed = invoke_process(binary, home, &recover)?;
    assert_eq!(observed["activity"]["work_id"], work.as_str());
    assert_eq!(
        observed["activity"]["instance"]["coordinator"]["epoch"],
        recovered_epoch
    );
    assert!(matches!(
        observed["status"]["state"].as_str(),
        Some("running" | "outcome_unknown")
    ));
    assert_eq!(observed["status"]["revision"], found.revision);
    assert_eq!(observed.get("result"), Some(&Value::Null));
    assert!(invoke_process(binary, home, &launch).is_err());
    assert_eq!(jobs.get(work)?, found);

    // Advance the reconciliation clock to the persisted lease deadline. The
    // worker has already exited, so no renewal can race this operation.
    let sweep = jobs.reconcile_expired(lease.expires_at, 1, None)?;
    assert_eq!(sweep.expired.len(), 1);
    assert_eq!(&sweep.expired[0].work_id, work);
    assert_eq!(sweep.expired[0].expired_lease.nonce, original_lease.nonce);
    assert!(sweep.expired[0].retry_scheduled_for.is_none());
    let terminal = jobs.get(work)?;
    assert_eq!(terminal.job.state, JobState::Failed);
    assert!(terminal.lease.is_none());
    assert_eq!(terminal.lease_epoch, running.lease_epoch + 1);
    let observed = invoke_process(binary, home, &recover)?;
    assert_eq!(observed["activity"]["work_id"], work.as_str());
    assert_eq!(observed["status"]["state"], "failed");
    assert_eq!(observed["status"]["revision"], terminal.revision);
    assert_eq!(observed.get("result"), Some(&Value::Null));
    assert!(invoke_process(binary, home, &launch).is_err());
    assert_eq!(jobs.get(work)?, terminal);
    assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
    Ok(())
}

fn proc_field<'a>(status: &'a str, label: &str) -> Option<&'a str> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(label))
        .map(str::trim)
}

fn wait_for_completion(jobs: &JobStore, work: &WorkId) -> TestResult {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        let record = jobs.get(work)?;
        if record.completion.is_some() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(
                format!("detached job did not finish, state: {:?}", record.job.state).into(),
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_worker_exit(worker: &Path) -> TestResult {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        match fs::read_to_string(worker.join("status")) {
            Ok(status)
                if proc_field(&status, "State:").is_some_and(|state| state.starts_with('Z')) =>
            {
                return Ok(());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        if Instant::now() >= deadline {
            return Err("detached worker did not exit after durable completion".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
