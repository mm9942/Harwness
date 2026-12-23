use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use harw_container_model::{ContainerInstance, EngineKind, ImageDigest};
use harw_job_core::spec::CpuBandwidth;
use harw_job_core::{
    AttemptId, EnforcementState, ExitOutcome, JobSpec, ResourceRequest, RunnerId,
    SandboxProfileName, SandboxRequirement,
};
use harw_job_runtime::RuntimeError;
use harw_job_runtime::coordinator::{
    AttemptContext, AttemptEvent, Executor, Probe, StdioHandoff,
};
use harw_types::WorkId;

use crate::test_support::{Behavior, FakeEngine, IMAGE_HEX, TestError, TestResult, ctx};
use crate::{OciConfig, OciExecutor, PeerPolicy};

fn image() -> TestResult<ImageDigest> {
    ImageDigest::parse(&format!("rust@sha256:{IMAGE_HEX}")).map_err(ctx("image"))
}

fn config(engine: &FakeEngine) -> TestResult<OciConfig> {
    Ok(
        OciConfig::new(&engine.socket, EngineKind::Podman, "runner-1", "tenant-a")
            .with_image(SandboxProfileName::NoNetwork, image()?)
            .with_image(SandboxProfileName::WorkspaceBuild, image()?),
    )
}

fn executor(engine: &FakeEngine) -> TestResult<OciExecutor> {
    OciExecutor::new(config(engine)?).map_err(ctx("executor"))
}

fn context(epoch: u64) -> TestResult<AttemptContext> {
    Ok(AttemptContext {
        job_id: WorkId::from_str("job-1"),
        attempt_id: AttemptId::new(format!("job-1-e{epoch}")).map_err(ctx("attempt"))?,
        runner_id: RunnerId::new("runner-1").map_err(ctx("runner"))?,
        lease_epoch: epoch,
        workspace_root: PathBuf::from("/"),
        output_files: None,
        stdio_handoff: None,
    })
}

fn spec(requirement: SandboxRequirement, memory: Option<u64>) -> TestResult<JobSpec> {
    JobSpec::command("echo")
        .arg("hi")
        .sandbox(SandboxProfileName::NoNetwork)
        .sandbox_requirement(requirement)
        .resources(ResourceRequest {
            memory_max: memory,
            ..ResourceRequest::default()
        })
        .build()
        .map_err(ctx("spec"))
}

#[tokio::test(flavor = "current_thread")]
async fn happy_path_streams_output_and_reports_all_enforced() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    let exec = executor(&engine)?;
    let started = exec
        .start(
            &spec(SandboxRequirement::Required, Some(1 << 28))?,
            &context(3)?,
        )
        .map_err(ctx("start"))?;
    let report = started.sandbox.ok_or(TestError::Missing("report"))?;
    assert!(report.satisfies(SandboxRequirement::Required), "{report:?}");
    let identity = started.identity.ok_or(TestError::Missing("identity"))?;
    assert_eq!(identity.engine, EngineKind::Podman);
    assert_eq!(identity.created_unix, 1_791_021_600);

    let mut run = started.run;
    let (mut out, mut err, mut exit) = (Vec::new(), Vec::new(), None);
    while let Some(event) = run.next_event().await {
        match event {
            AttemptEvent::Stdout(b) => out.extend(b),
            AttemptEvent::Stderr(b) => err.extend(b),
            AttemptEvent::Exited { outcome, .. } => {
                exit = Some(outcome);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(out, b"hello\n");
    assert_eq!(err, b"oops\n");
    assert_eq!(exit, Some(ExitOutcome::Exited(0)));

    // The create asked for a locked-down container.
    let host = engine.host_config()?;
    assert_eq!(host["Privileged"], false);
    assert_eq!(host["CapDrop"][0], "ALL");
    assert_eq!(host["ReadonlyRootfs"], true);
    assert_eq!(host["NetworkMode"], "none");
    assert!(host.get("Binds").is_none(), "no host mounts");
    // create precedes start
    let reqs = engine.requests();
    let create = reqs
        .iter()
        .position(|(_, p)| p.ends_with("/containers/create"));
    let start = reqs.iter().position(|(_, p)| p.contains("/start"));
    assert!(create < start && start.is_some());
    Ok(())
}

#[test]
fn unmet_required_fails_before_the_body_starts() -> TestResult {
    let engine = FakeEngine::start(Behavior {
        drop_memory: true,
        ..Behavior::default()
    })?;
    let exec = executor(&engine)?;
    let result = exec.start(
        &spec(SandboxRequirement::Required, Some(1 << 28))?,
        &context(1)?,
    );
    assert!(
        matches!(result, Err(RuntimeError::SandboxRequirementNotMet { ref shortfalls, .. })
            if shortfalls == &["resource_limits"]),
        "{result:?}"
    );
    assert!(!engine.saw("POST", "/start"), "no start call");
    assert_eq!(engine.container_count(), 0, "unused container removed");
    // BestEffort accepts the partial report and runs.
    let ok = exec.start(
        &spec(SandboxRequirement::BestEffort, Some(1 << 28))?,
        &context(1)?,
    );
    assert!(ok.is_ok());
    Ok(())
}

/// PL-97 E2a follow-up: `memory_high`, `cpu_max` and `io_weight` are not
/// passed to the engine; a request of only these is never `Enforced`, so a
/// `Required` job is refused before the container starts.
#[test]
fn unmapped_resource_fields_are_never_reported_enforced() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    let exec = executor(&engine)?;
    let cases = [
        (
            "memory_high",
            ResourceRequest {
                memory_high: Some(1 << 28),
                ..ResourceRequest::default()
            },
        ),
        (
            "cpu_max",
            ResourceRequest {
                cpu_max: Some(CpuBandwidth::cpus(1)),
                ..ResourceRequest::default()
            },
        ),
        (
            "io_weight",
            ResourceRequest {
                io_weight: Some(50),
                ..ResourceRequest::default()
            },
        ),
    ];
    let job = |requirement, resources: &ResourceRequest| {
        JobSpec::command("echo")
            .sandbox(SandboxProfileName::NoNetwork)
            .sandbox_requirement(requirement)
            .resources(resources.clone())
            .build()
            .map_err(ctx("spec"))
    };
    for (epoch, (field, resources)) in (1..).zip(&cases) {
        let result = exec.start(
            &job(SandboxRequirement::Required, resources)?,
            &context(epoch)?,
        );
        assert!(
            matches!(result, Err(RuntimeError::SandboxRequirementNotMet { ref shortfalls, .. })
                if shortfalls == &["resource_limits"]),
            "{field}: {result:?}"
        );
    }
    assert!(!engine.saw("POST", "/start"), "no start call");
    assert_eq!(engine.container_count(), 0, "unused containers removed");

    // BestEffort runs, and the report says what was not applied.
    for (epoch, (field, resources)) in (10..).zip(&cases) {
        let started = exec
            .start(
                &job(SandboxRequirement::BestEffort, resources)?,
                &context(epoch)?,
            )
            .map_err(ctx("best effort"))?;
        let report = started.sandbox.ok_or(TestError::Missing("report"))?;
        assert_eq!(
            report.resource_limits,
            EnforcementState::NotEnforced,
            "{field}"
        );
    }
    // Next to an applied and read-back memory ceiling: partial.
    let mixed = ResourceRequest {
        memory_max: Some(1 << 28),
        cpu_max: Some(CpuBandwidth::cpus(1)),
        ..ResourceRequest::default()
    };
    let started = exec
        .start(&job(SandboxRequirement::BestEffort, &mixed)?, &context(20)?)
        .map_err(ctx("mixed"))?;
    let report = started.sandbox.ok_or(TestError::Missing("report"))?;
    assert_eq!(report.resource_limits, EnforcementState::Partial);
    Ok(())
}

/// The four per-process rlimit requests, one per case.
fn rlimit_cases() -> [(&'static str, ResourceRequest); 4] {
    [
        (
            "address_space_max",
            ResourceRequest {
                address_space_max: Some(1 << 30),
                ..ResourceRequest::default()
            },
        ),
        (
            "cpu_time_max",
            ResourceRequest {
                cpu_time_max: Some(60),
                ..ResourceRequest::default()
            },
        ),
        (
            "file_size_max",
            ResourceRequest {
                file_size_max: Some(1 << 20),
                ..ResourceRequest::default()
            },
        ),
        (
            "open_files_max",
            ResourceRequest {
                open_files_max: Some(256),
                ..ResourceRequest::default()
            },
        ),
    ]
}

/// PL-97 E2c follow-up: the engine is never asked for per-process rlimits,
/// so a request of one is never `Enforced` (a `Required` job is refused
/// before the container starts), and a job with `require_rlimits` is
/// refused before the container is even created.
#[test]
fn rlimits_are_never_reported_enforced_and_required_rlimits_fail_closed() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    let exec = executor(&engine)?;
    let job = |requirement, resources: ResourceRequest| {
        JobSpec::command("echo")
            .sandbox(SandboxProfileName::NoNetwork)
            .sandbox_requirement(requirement)
            .resources(resources)
            .build()
            .map_err(ctx("spec"))
    };

    // `require_rlimits`: refused before the create, for every requirement.
    for (epoch, (field, resources)) in (1..).zip(rlimit_cases()) {
        for requirement in [SandboxRequirement::Required, SandboxRequirement::BestEffort] {
            let demanding = ResourceRequest {
                require_rlimits: true,
                ..resources.clone()
            };
            let result = exec.start(&job(requirement, demanding)?, &context(epoch)?);
            assert!(
                matches!(
                    result,
                    Err(RuntimeError::Unsupported {
                        operation: "rlimits",
                        ..
                    })
                ),
                "{field} {requirement:?}: {result:?}"
            );
        }
    }
    assert!(
        !engine.saw("POST", "/containers/create"),
        "nothing was created"
    );
    assert_eq!(engine.container_count(), 0);

    // Without `require_rlimits`, a `Required` job fails on the report.
    for (epoch, (field, resources)) in (10..).zip(rlimit_cases()) {
        let result = exec.start(
            &job(SandboxRequirement::Required, resources)?,
            &context(epoch)?,
        );
        assert!(
            matches!(result, Err(RuntimeError::SandboxRequirementNotMet { ref shortfalls, .. })
                if shortfalls == &["resource_limits"]),
            "{field}: {result:?}"
        );
    }
    assert!(!engine.saw("POST", "/start"), "no start call");
    assert_eq!(engine.container_count(), 0, "unused containers removed");

    // BestEffort runs, and the report says nothing was applied.
    for (epoch, (field, resources)) in (20..).zip(rlimit_cases()) {
        let started = exec
            .start(
                &job(SandboxRequirement::BestEffort, resources)?,
                &context(epoch)?,
            )
            .map_err(ctx("best effort"))?;
        let report = started.sandbox.ok_or(TestError::Missing("report"))?;
        assert_eq!(
            report.resource_limits,
            EnforcementState::NotEnforced,
            "{field}"
        );
    }

    // `require_rlimits` without any rlimit demands nothing.
    let nothing_demanded = ResourceRequest {
        require_rlimits: true,
        ..ResourceRequest::default()
    };
    let started = exec
        .start(
            &job(SandboxRequirement::Required, nothing_demanded)?,
            &context(30)?,
        )
        .map_err(ctx("require_rlimits alone"))?;
    let report = started.sandbox.ok_or(TestError::Missing("report"))?;
    assert_eq!(report.resource_limits, EnforcementState::Enforced);
    Ok(())
}

#[test]
fn dropped_labels_are_refused_before_start() -> TestResult {
    let engine = FakeEngine::start(Behavior {
        spoof_owner: true,
        ..Behavior::default()
    })?;
    let result = executor(&engine)?.start(&spec(SandboxRequirement::None, None)?, &context(1)?);
    assert!(result.is_err());
    assert!(!engine.saw("POST", "/start"));
    Ok(())
}

#[test]
fn missing_image_is_refused_without_creating() -> TestResult {
    let engine = FakeEngine::start(Behavior {
        image_missing: true,
        ..Behavior::default()
    })?;
    let result = executor(&engine)?.start(&spec(SandboxRequirement::None, None)?, &context(1)?);
    assert!(result.is_err());
    assert!(!engine.saw("POST", "/containers/create"));
    Ok(())
}

#[test]
fn unconfigured_profile_and_bad_config_are_refused() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    let spec = JobSpec::command("echo")
        .sandbox(SandboxProfileName::ReadOnlyAnalysis)
        .build()
        .map_err(ctx("spec"))?;
    assert!(matches!(
        executor(&engine)?.start(&spec, &context(1)?),
        Err(RuntimeError::Unsupported { .. })
    ));
    // A tag cannot even be expressed as an image.
    assert!(ImageDigest::parse("rust:latest").is_err());
    let mut bad = config(&engine)?;
    bad.engine = EngineKind::Kubernetes;
    assert!(OciExecutor::new(bad).is_err());
    let mut bad = config(&engine)?;
    bad.owner = "has space".into();
    assert!(OciExecutor::new(bad).is_err());
    Ok(())
}

#[test]
fn a_socket_of_another_user_is_refused() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    let mut cfg = config(&engine)?;
    cfg.peer = PeerPolicy::Uid(rustix::process::getuid().as_raw().wrapping_add(1));
    let exec = OciExecutor::new(cfg).map_err(ctx("executor"))?;
    let result = exec.start(&spec(SandboxRequirement::None, None)?, &context(1)?);
    assert!(
        matches!(result, Err(RuntimeError::PermissionDenied { .. })),
        "{result:?}"
    );
    assert!(engine.requests().is_empty(), "nothing was sent");
    Ok(())
}

#[test]
fn oversized_engine_bodies_are_rejected() -> TestResult {
    let engine = FakeEngine::start(Behavior {
        huge_inspect: Some(64 * 1024),
        ..Behavior::default()
    })?;
    let mut cfg = config(&engine)?;
    cfg.max_body_bytes = 4 * 1024;
    let exec = OciExecutor::new(cfg).map_err(ctx("executor"))?;
    assert!(
        exec.start(&spec(SandboxRequirement::None, None)?, &context(1)?)
            .is_err()
    );
    assert!(!engine.saw("POST", "/start"));
    Ok(())
}

fn started_identity(
    engine: &FakeEngine,
    behavior: Behavior,
) -> TestResult<(OciExecutor, ContainerInstance)> {
    engine.set_behavior(|b| *b = behavior);
    let exec = executor(engine)?;
    let started = exec
        .start(&spec(SandboxRequirement::None, None)?, &context(2)?)
        .map_err(ctx("start"))?;
    Ok((
        exec,
        started.identity.ok_or(TestError::Missing("identity"))?,
    ))
}

#[test]
fn probe_verifies_identity_before_it_says_alive() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    let (exec, identity) = started_identity(
        &engine,
        Behavior {
            run_forever: true,
            ..Behavior::default()
        },
    )?;
    assert_eq!(exec.probe(&identity).map_err(ctx("probe"))?, Probe::Alive);

    let mut wrong_time = identity.clone();
    wrong_time.created_unix += 1;
    assert!(matches!(exec.probe(&wrong_time), Ok(Probe::Mismatch(_))));

    engine.set_behavior(|b| b.spoof_owner = true);
    assert!(matches!(exec.probe(&identity), Ok(Probe::Mismatch(_))));
    engine.set_behavior(|b| b.spoof_owner = false);

    // Stale epoch: reattach under another lease epoch must not adopt it.
    let stale = exec.reattach(&identity, &context(9)?);
    assert!(
        matches!(stale, Err(RuntimeError::IdentityMismatch { .. })),
        "{stale:?}"
    );
    assert!(exec.reattach(&identity, &context(2)?).is_ok());

    // Unknown container id → exited.
    let mut gone = identity;
    gone.container_id =
        harw_container_model::ContainerId::new(&"b".repeat(64)).map_err(ctx("id"))?;
    assert_eq!(exec.probe(&gone).map_err(ctx("probe"))?, Probe::Exited);
    Ok(())
}

#[test]
fn recorded_exit_and_finished_use_the_labels() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    let (exec, _identity) = started_identity(
        &engine,
        Behavior {
            exit_code: 3,
            ..Behavior::default()
        },
    )?;
    assert_eq!(
        exec.recorded_exit(&context(2)?),
        Some(ExitOutcome::Exited(3))
    );
    exec.finished(&context(2)?);
    assert_eq!(engine.container_count(), 0);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_stops_the_container_and_ends_the_stream_once() -> TestResult {
    let engine = FakeEngine::start(Behavior {
        run_forever: true,
        ..Behavior::default()
    })?;
    let exec = executor(&engine)?;
    let mut run = exec
        .start(&spec(SandboxRequirement::None, None)?, &context(1)?)
        .map_err(ctx("start"))?
        .run;
    run.cancel();
    run.cancel();
    let mut exited = false;
    while let Some(event) = run.next_event().await {
        if let AttemptEvent::Exited { outcome, .. } = event {
            assert_eq!(outcome, ExitOutcome::Exited(137));
            exited = true;
            break;
        }
    }
    assert!(exited);
    let stops = engine
        .requests()
        .iter()
        .filter(|(_, p)| p.contains("/stop"))
        .count();
    assert_eq!(stops, 1, "cancel is idempotent");
    Ok(())
}

struct StoreView(u64);

impl crate::AttemptView for StoreView {
    fn current_epoch(&self, _: &str) -> Option<u64> {
        Some(self.0)
    }
    fn is_live(&self, _: &str, _: u64) -> bool {
        false
    }
}

#[test]
fn garbage_collection_removes_stale_epochs_only_after_grace() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    let exec = executor(&engine)?;
    for epoch in [1, 2, 3] {
        exec.start(&spec(SandboxRequirement::None, None)?, &context(epoch)?)
            .map_err(ctx("start"))?;
    }
    assert_eq!(engine.container_count(), 3);
    let created = 1_791_021_600;
    let policy = crate::GcPolicy::default();
    // Inside the grace window nothing goes.
    let early = exec
        .collect_garbage(&StoreView(2), created + 5, policy)
        .map_err(ctx("gc"))?;
    assert!(early.removed.is_empty() && early.seen == 3);
    // After it: epoch 1 (stale) and epoch 2 (finished) go, epoch 3 (ahead) stays.
    let late = exec
        .collect_garbage(&StoreView(2), created + 600, policy)
        .map_err(ctx("gc"))?;
    assert_eq!(late.removed.len(), 2, "{late:?}");
    assert_eq!(engine.container_count(), 1);
    Ok(())
}

#[test]
fn a_container_of_another_image_is_refused_and_probe_notices() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    let (exec, identity) = started_identity(
        &engine,
        Behavior {
            run_forever: true,
            ..Behavior::default()
        },
    )?;
    engine.set_behavior(|b| b.wrong_image = true);
    assert!(matches!(exec.probe(&identity), Ok(Probe::Mismatch(_))));
    let result = exec.start(&spec(SandboxRequirement::None, None)?, &context(7)?);
    assert!(result.is_err(), "created from another image than the pin");
    let starts = engine
        .requests()
        .iter()
        .filter(|(_, p)| p.contains("/start"))
        .count();
    assert_eq!(
        starts, 1,
        "only the first (valid) container was ever started"
    );
    Ok(())
}

fn build_spec() -> TestResult<JobSpec> {
    JobSpec::command("/opt/worker")
        .sandbox(SandboxProfileName::WorkspaceBuild)
        .sandbox_requirement(SandboxRequirement::Required)
        .build()
        .map_err(ctx("spec"))
}

#[test]
fn stdin_is_attached_before_the_start_and_never_part_of_the_create() -> TestResult {
    let engine = FakeEngine::start(Behavior {
        run_forever: true,
        ..Behavior::default()
    })?;
    let mut cfg = config(&engine)?;
    cfg.stop_signal = Some("SIGINT".into());
    let exec = OciExecutor::new(cfg).map_err(ctx("executor"))?;
    let (handoff, mut handed) = StdioHandoff::new(true, false);
    let mut attempt = context(1)?;
    attempt.stdio_handoff = Some(handoff);
    exec.start(&build_spec()?, &attempt).map_err(ctx("start"))?;
    let mut stdin = handed
        .try_recv()
        .map_err(ctx("handoff"))?
        .stdin
        .ok_or(TestError::Missing("stdin"))?;
    stdin.write_all(b"private bytes").map_err(ctx("write"))?;
    drop(stdin);
    let end = Instant::now() + Duration::from_secs(5);
    while engine.stdin().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(engine.stdin(), b"private bytes");
    let body = engine.created();
    assert!(!body.to_string().contains("private bytes"));
    for field in ["AttachStdin", "OpenStdin", "StdinOnce"] {
        assert_eq!(body[field], true, "{field}");
    }
    assert_eq!(body["StopSignal"], "SIGINT");
    let requests = engine.requests();
    let at = |needle: &str| requests.iter().position(|(_, path)| path.contains(needle));
    assert!(at("/attach").is_some() && at("/attach") < at("/start"));
    Ok(())
}

#[test]
fn a_failed_attach_discards_the_container_before_anything_ran() -> TestResult {
    let engine = FakeEngine::start(Behavior {
        attach_fails: true,
        ..Behavior::default()
    })?;
    let exec = executor(&engine)?;
    let (handoff, mut handed) = StdioHandoff::new(true, false);
    let mut attempt = context(1)?;
    attempt.stdio_handoff = Some(handoff);
    assert!(exec.start(&build_spec()?, &attempt).is_err());
    assert!(!engine.saw("POST", "/start"));
    assert_eq!(engine.container_count(), 0);
    assert!(handed.try_recv().is_err());
    Ok(())
}

#[test]
fn a_stdout_handoff_is_refused_before_the_create() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    let exec = executor(&engine)?;
    let mut attempt = context(1)?;
    attempt.stdio_handoff = Some(StdioHandoff::new(true, true).0);
    assert!(matches!(
        exec.start(&build_spec()?, &attempt),
        Err(RuntimeError::Unsupported { .. })
    ));
    assert!(engine.requests().is_empty());
    Ok(())
}

#[test]
fn the_defaults_leave_the_create_body_unchanged() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    executor(&engine)?
        .start(&build_spec()?, &context(1)?)
        .map_err(ctx("start"))?;
    let body = engine.created();
    assert_eq!(body["AttachStdin"], false);
    assert_eq!(body["OpenStdin"], false);
    assert!(body.get("StdinOnce").is_none() && body.get("StopSignal").is_none());
    assert_eq!(body["HostConfig"]["NetworkMode"], "bridge");
    assert!(!engine.saw("POST", "/attach"));
    Ok(())
}

#[test]
fn a_named_network_reaches_only_the_networked_profile() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    let mut cfg = config(&engine)?;
    cfg.network = Some("workers".into());
    let exec = OciExecutor::new(cfg).map_err(ctx("executor"))?;
    exec.start(&build_spec()?, &context(1)?)
        .map_err(ctx("named"))?;
    assert_eq!(engine.created()["HostConfig"]["NetworkMode"], "workers");
    exec.start(&spec(SandboxRequirement::Required, None)?, &context(2)?)
        .map_err(ctx("isolated"))?;
    assert_eq!(engine.created()["HostConfig"]["NetworkMode"], "none");

    let before = engine.container_count();
    engine.set_behavior(|b| b.other_network = Some("bridge".into()));
    assert!(exec.start(&build_spec()?, &context(3)?).is_err());
    assert_eq!(engine.container_count(), before, "mismatch is discarded");
    Ok(())
}

#[test]
fn shared_or_malformed_networks_and_signals_are_no_configuration() -> TestResult {
    let engine = FakeEngine::start(Behavior::default())?;
    for network in [
        "",
        "none",
        "host",
        "container:other",
        "ns:/proc/1/ns/net",
        "slirp4netns",
        "pasta",
        "a b",
    ] {
        let mut cfg = config(&engine)?;
        cfg.network = Some(network.into());
        assert!(cfg.validate().is_err(), "{network}");
    }
    for signal in ["", "sigint", "SIGINT;"] {
        let mut cfg = config(&engine)?;
        cfg.stop_signal = Some(signal.into());
        assert!(cfg.validate().is_err(), "{signal}");
    }
    Ok(())
}

#[test]
fn absence_is_proven_only_by_an_answered_listing() -> TestResult {
    let engine = FakeEngine::start(Behavior {
        run_forever: true,
        ..Behavior::default()
    })?;
    let exec = executor(&engine)?;
    assert!(exec.owned_absent().map_err(ctx("empty"))?);
    exec.verify_image(SandboxProfileName::WorkspaceBuild)
        .map_err(ctx("image"))?;
    assert!(
        exec.verify_image(SandboxProfileName::ReadOnlyAnalysis)
            .is_err()
    );
    exec.start(&build_spec()?, &context(1)?)
        .map_err(ctx("start"))?;
    assert!(!exec.owned_absent().map_err(ctx("owned"))?);
    engine.set_behavior(|b| b.list_fails = true);
    assert!(exec.owned_absent().is_err());
    engine.set_behavior(|b| b.image_missing = true);
    assert!(
        exec.verify_image(SandboxProfileName::WorkspaceBuild)
            .is_err()
    );
    Ok(())
}
