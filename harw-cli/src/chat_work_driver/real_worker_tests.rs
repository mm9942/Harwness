//! Offline process fixture for the configured Goal WorkDriver lane.

mod profile_permits;

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use harw_agent_dsl::ir_v2::WorkDriverSpec;
use harw_job_runtime::{
    Budget, Job, JobKind, JobOutcome, JobScope, JobState, RetryPolicy, detached::detach_command,
};
use harw_ops::work_driver::{
    WORK_DRIVER_INPUT_SCHEMA_VERSION, WORK_DRIVER_JOB_KIND, WorkDriverJobInput,
    latest_owned_activity_matching,
};
use harw_plan::{
    Criterion, FileGoalStore, Goal, GoalAction, GoalId, GoalStatus, GoalStore, VerificationStep,
};
use harw_plan_bridge::offset_from_timestamp;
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
    ApprovalActor, ContentDigest, EntryKind, IngressSurface, JobStore, StoredJob, WorkId,
    ordinary_activity_matches, prepare,
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const TEST: &str = "chat_work_driver::real_worker_tests::detached_goal_worker_keeps_one_attempt_after_launcher_exit";
const BIN: &str = "HARW_DETACHED_TEST_BIN";
const CHILD_HOME: &str = "HARW_TEST_WORKDRIVER_LAUNCHER_HOME";
const CHILD_WORK: &str = "HARW_TEST_WORKDRIVER_LAUNCHER_WORK";
const HOME_PREFIX: &str = "harw-test-goal-workdriver-";
const PROFILE: &str = "workdriver-process-fixture";
const MODEL: &str = "workdriver-loopback";
const GOAL: &str = "fixture-goal";
const ARTIFACT: &str = "proof.txt";
const FOREGROUND: &str = "Answer the separate fixture conversation.";
const FOREGROUND_REPLY: &str = "The separate conversation is responsive.";
const TIMEOUT: Duration = Duration::from_secs(30);

#[test]
#[ignore = "requires HARW_DETACHED_TEST_BIN pointing to a separately built Linux harw CLI"]
fn detached_goal_worker_keeps_one_attempt_after_launcher_exit() -> TestResult {
    let binary =
        PathBuf::from(std::env::var_os(BIN).ok_or("set HARW_DETACHED_TEST_BIN")?).canonicalize()?;
    if let Some(home) = std::env::var_os(CHILD_HOME) {
        let home = PathBuf::from(home);
        if home != std::env::current_dir()?
            || home != home.canonicalize()?
            || !home
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name.starts_with(HOME_PREFIX))
        {
            return Err("WorkDriver launcher requires the isolated test home".into());
        }
        let root = fs::File::from(harw_fsutil::open_dir_nofollow(&home)?);
        harw_fsutil::ensure_owned_directory(&root)?;
        let work = std::env::var(CHILD_WORK)?;
        let mut command = worker(&binary, &home, &work);
        detach_command(&mut command);
        let detached = command
            .stderr(fs::File::create_new(home.join("worker.stderr"))?)
            .spawn()?;
        // Closing the handle must leave the production worker running.
        drop(detached);
        return Ok(());
    }

    let temp = tempfile::Builder::new().prefix(HOME_PREFIX).tempdir()?;
    fs::set_permissions(
        temp.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )?;
    let home = temp.path().canonicalize()?;
    let workspace = home.join("workspace");
    fs::create_dir(&workspace)?;
    fs::write(workspace.join("Cargo.toml"), "[workspace]\n")?;
    fs::write(workspace.join(ARTIFACT), "verified fixture artifact\n")?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let model = serve_model(&runtime, MODEL, FOREGROUND, FOREGROUND_REPLY, TIMEOUT)?;
    let profile = harw_home::profile_dir(&home, PROFILE)?;
    configure_profile(&profile, model.endpoint)?;

    let project = harw_home::project::discover_project(&workspace, &[])?;
    let goals = harw_home::project::ProjectHome::at(&project)
        .goals_dir()
        .join(crate::DEFAULT_GOAL_SPACE);
    let goal_store = FileGoalStore::new(&goals)?;
    let jobs = JobStore::new(&profile);
    let sandbox = harw_runtime::root_sandbox(EntryKind::Tui, &workspace)?;
    let owner = crate::runtime_entry::local_principal(IngressSurface::Tui);
    let work = admit(&jobs, &goal_store, sandbox.workspace(), &owner)?;
    let immutable_input = jobs.get(&work)?.input;

    let mut launcher = Command::new(std::env::current_exe()?);
    let launcher = launcher
        .env_clear()
        .current_dir(&home)
        .env(BIN, &binary)
        .env(CHILD_HOME, &home)
        .env(CHILD_WORK, work.as_str())
        .args(["--ignored", "--exact", TEST])
        .spawn()?;
    assert!(wait_child(launcher)?.success(), "test launcher must exit");

    model.entered.recv_timeout(TIMEOUT).map_err(|error| {
        let diagnostic = fs::read_to_string(home.join("worker.stderr")).unwrap_or_default();
        format!("WorkDriver did not reach the model barrier ({error}): {diagnostic}")
    })?;
    let reopened = JobStore::new(&profile);
    let active = reopened.get(&work)?;
    assert_eq!(active.job.state, JobState::Running);
    assert_eq!(active.lease_epoch, 1);
    let observe = |jobs: &JobStore| {
        latest_owned_activity_matching(jobs, &owner, sandbox.workspace(), |id| {
            ordinary_activity_matches(jobs, &workspace, id)
        })
    };
    let live = observe(&reopened)?.ok_or("missing WorkDriver activity")?;
    assert_eq!(live.work_id, work);
    assert_eq!(live.state, JobState::Running);

    let foreground_path = home.join("foreground.txt");
    let foreground = fixture_command(&binary, &home)
        .args(["exec", FOREGROUND])
        .stdout(fs::File::create(&foreground_path)?)
        .spawn()?;
    assert!(
        wait_child(foreground)?.success(),
        "foreground exec must finish before release"
    );
    assert!(fs::read_to_string(foreground_path)?.contains(FOREGROUND_REPLY));

    let duplicate = worker(&binary, &home, work.as_str()).spawn()?;
    assert!(
        wait_child(duplicate)?.success(),
        "duplicate entry must yield promptly"
    );
    let still_active = reopened.get(&work)?;
    assert_eq!(still_active.lease_epoch, active.lease_epoch);
    assert_eq!(still_active.job.state, JobState::Running);
    assert_eq!(
        still_active.lease.as_ref().map(|lease| &lease.nonce),
        active.lease.as_ref().map(|lease| &lease.nonce),
    );
    assert_eq!(still_active.input, immutable_input);

    model
        .release
        .send(())
        .map_err(|_| "worker model barrier was dropped")?;
    let deadline = Instant::now() + TIMEOUT;
    let completed = loop {
        let record = reopened.get(&work)?;
        if matches!(
            record.job.state,
            JobState::Completed | JobState::Failed | JobState::Cancelled | JobState::Blocked
        ) {
            break record;
        }
        if Instant::now() >= deadline {
            return Err(format!("WorkDriver did not finish: {:?}", record.job.state).into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let result = completed.completion.ok_or("missing terminal receipt")?;
    assert!(
        matches!(&result.outcome, JobOutcome::Succeeded { .. }),
        "{result:?}"
    );
    assert_eq!(completed.lease_epoch, 1);
    assert_eq!(completed.input, immutable_input);
    assert!(completed.lease.is_none());
    let latest = observe(&JobStore::new(&profile))?.ok_or("missing final WorkDriver activity")?;
    assert_eq!(latest.work_id, work);
    assert_eq!(latest.state, JobState::Completed);
    assert_eq!(latest.verification, Some("verification passed"));
    assert_eq!(model.probe.first_requests.load(Ordering::SeqCst), 1);
    // Reopen after the detached worker's write. The original handle caches the admission snapshot.
    assert!(
        FileGoalStore::new(&goals)?
            .current()?
            .evidence
            .iter()
            .any(|evidence| evidence.locator == ARTIFACT)
    );
    Ok(())
}

fn worker(binary: &Path, home: &Path, work: &str) -> Command {
    let mut command = fixture_command(binary, home);
    command.args(["__local-work-driver", work]);
    command
}

fn fixture_command(binary: &Path, home: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("HOME", home)
        .env("HARW_HOME", home.join("unused"))
        .current_dir(home.join("workspace"))
        .arg("--home")
        .arg(home)
        .args(["--profile", PROFILE])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

pub(crate) fn wait_child(mut child: Child) -> TestResult<ExitStatus> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(result) = child.try_wait()? {
            return Ok(result);
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Err("fixture child timed out".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn configure_profile(profile: &Path, endpoint: std::net::SocketAddr) -> TestResult {
    fs::create_dir_all(profile.join("providers"))?;
    fs::create_dir_all(profile.join("models"))?;
    let definition = profile.join("agents").join("fixture-uia");
    fs::create_dir_all(&definition)?;
    fs::write(
        definition.join("definition.toml"),
        "schema = \"harwness.agent/v1\"\nid = \"harwness.agent.fixture-uia@1\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\n",
    )?;
    fs::write(
        profile.join("config.toml"),
        format!(
            "default_provider = {MODEL:?}\ndefault_model = {MODEL:?}\nactive_uia_definition = \"harwness.agent.fixture-uia@1\"\n\n[tools.plan]\nenabled = true\npersist = true\n",
        ),
    )?;
    fs::write(
        profile.join(format!("providers/{MODEL}.toml")),
        format!(
            "name = {MODEL:?}\napi = \"openai-chat\"\nbase_url = \"http://{endpoint}/v1\"\nauth_header = \"none\"\nenabled = true\n",
        ),
    )?;
    fs::write(
        profile.join(format!("models/{MODEL}.toml")),
        format!("id = {MODEL:?}\nprovider = {MODEL:?}\ncontext_window = 32768\n"),
    )?;
    Ok(())
}

pub(crate) fn set_goal(goal_store: &FileGoalStore) -> TestResult {
    set_named_goal(goal_store, GOAL)
}

fn set_named_goal(goal_store: &FileGoalStore, name: &str) -> TestResult {
    let now = Timestamp::now();
    goal_store.apply(
        GoalAction::Set {
            goal: Goal {
                id: GoalId::new(name),
                revision: 1,
                statement: "Verify a harmless fixture artifact after a worker report.".into(),
                non_goals: Vec::new(),
                invariants: Vec::new(),
                acceptance_criteria: vec![Criterion {
                    description: "The fixture proof file exists.".into(),
                    verification: vec![VerificationStep::Artifact {
                        path: ARTIFACT.into(),
                    }],
                }],
                constraints: Vec::new(),
                open_questions: Vec::new(),
                status: GoalStatus::Active,
                plan_id: None,
                plan_revision: None,
                evidence: Vec::new(),
                created_at: offset_from_timestamp(now),
                updated_at: offset_from_timestamp(now),
                tenant: None,
            },
        },
        "human:workdriver-fixture",
    )?;
    Ok(())
}

fn admit(
    jobs: &JobStore,
    goal_store: &FileGoalStore,
    workspace: &harw_authority::WorkspaceBinding,
    owner: &harw_types::Principal,
) -> TestResult<WorkId> {
    admit_with_name(jobs, goal_store, workspace, owner, GOAL)
}

fn admit_with_name(
    jobs: &JobStore,
    goal_store: &FileGoalStore,
    workspace: &harw_authority::WorkspaceBinding,
    owner: &harw_types::Principal,
    name: &str,
) -> TestResult<WorkId> {
    set_named_goal(goal_store, name)?;
    let now = Timestamp::now();
    let mut proposal = b"harw/work-driver/approved-proposal/v1\0".to_vec();
    serde_json::to_writer(
        &mut proposal,
        &(
            workspace.tenant(),
            workspace.workspace(),
            name,
            goal_store.current()?.revision,
            None::<(&str, u64)>,
        ),
    )?;
    let id = WorkId::from_str(format!("work-driver-{}", ContentDigest::of(&proposal)));
    prepare(jobs, workspace.canonical_root(), &id, false)?;
    let mut job = Job::new(
        id.clone(),
        JobKind::Custom(WORK_DRIVER_JOB_KIND.into()),
        Budget {
            max_wall: Some(SignedDuration::from_secs(90)),
            ..Budget::unbounded()
        },
        RetryPolicy {
            max_attempts: 1,
            base_delay: SignedDuration::from_secs(1),
            max_delay: SignedDuration::from_secs(1),
            factor: 1.0,
            jitter: 0.0,
        },
        now,
    );
    job.mark_ready(now)?;
    let mut admitted = StoredJob {
        job,
        scope: JobScope::new(
            workspace.tenant().clone(),
            workspace.workspace().clone(),
            ApprovalActor::Operator {
                id: owner.id().to_owned(),
            },
        ),
        input: serde_json::to_value(WorkDriverJobInput {
            schema_version: WORK_DRIVER_INPUT_SCHEMA_VERSION,
            goal_id: name.into(),
            plan_id: None,
            plan_revision: None,
            admitted_plan: None,
            prerequisites: None,
            orchestrator_role: "fixture".into(),
            requested_by: owner.id().into(),
            spec: WorkDriverSpec {
                max_iterations: 6,
                max_parallel_workers: 1,
                max_attempts_per_worker: 1,
                stall_iterations: 6,
                worker_role: "rust-implementer".into(),
                judge_role: None,
                verify: Vec::new(),
                token_budget: None,
                wall_budget_secs: Some(90),
            },
            frozen_scope: None,
            tenant: None,
        })?,
        submitted_at: now,
        not_before: now,
        lease: None,
        lease_epoch: 0,
        completion: None,
        cancellation: None,
        revision: 0,
        trace: None,
    };
    admitted.input["admitted_launch_digest"] = json!(
        jobs.work_driver_launch_digest(&id)?
            .ok_or("missing launch binding")?
    );
    jobs.admit(&admitted)?;
    Ok(id)
}

pub(crate) const APPROVAL_QUESTION: &str = "May I verify the fixture artifact?";

pub(crate) struct ModelBarrier {
    pub(crate) endpoint: std::net::SocketAddr,
    pub(crate) entered: mpsc::Receiver<()>,
    pub(crate) release: tokio::sync::oneshot::Sender<()>,
    pub(crate) probe: Arc<ModelProbe>,
}

pub(crate) type ReviewedReply =
    Box<dyn Fn(Value) -> Result<&'static str, &'static str> + Send + Sync>;

/// Count every request, including rejected ones. The personal fixture can
/// switch to an exact result check once the detached worker has exited.
#[derive(Default)]
pub(crate) struct ModelProbe {
    pub(crate) first_requests: AtomicUsize,
    pub(crate) requests: AtomicUsize,
    pub(crate) after_work: OnceLock<ReviewedReply>,
    pub(crate) approval_note: OnceLock<Box<dyn Fn() -> Option<&'static str> + Send + Sync>>,
    /// Hold a verified continuation while the fixture starts a competing child.
    pub(crate) resume_gate: OnceLock<(mpsc::SyncSender<()>, tokio::sync::Notify)>,
    /// One independent release per process in the profile admission test.
    process_gates: OnceLock<mpsc::SyncSender<tokio::sync::oneshot::Sender<()>>>,
}

#[derive(Clone, Copy)]
struct Script {
    model: &'static str,
    foreground: &'static str,
    reply: &'static str,
    barrier_timeout: Duration,
}

pub(crate) fn serve_model(
    runtime: &tokio::runtime::Runtime,
    model: &'static str,
    foreground: &'static str,
    reply: &'static str,
    barrier_timeout: Duration,
) -> TestResult<ModelBarrier> {
    let script = Script {
        model,
        foreground,
        reply,
        barrier_timeout,
    };
    let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let endpoint = listener.local_addr()?;
    let (signal, entered) = mpsc::sync_channel(1);
    let (release, gate) = tokio::sync::oneshot::channel();
    let gate = Arc::new(tokio::sync::Mutex::new(Some(gate)));
    let probe = Arc::new(ModelProbe::default());
    let observed = Arc::clone(&probe);
    runtime.spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (gate, signal) = (Arc::clone(&gate), signal.clone());
            let observed = Arc::clone(&observed);
            tokio::spawn(async move {
                let service = service_fn(|request| {
                    model_response(request, &gate, &signal, script, &observed)
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Ok(ModelBarrier {
        endpoint,
        entered,
        release,
        probe,
    })
}

const PAUSE_CALL: &str = "fixture-pause";
const REPORT_CALL: &str = "fixture-report";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerRound<'a> {
    Initial,
    ReportRecorded,
    Continuation(&'a str),
}

// Chat Completions appends a separate context block as a user message.
// Match this fixture's own tool IDs and the driver's actual continuation.
// A resumed turn can still contain the previous turn's pause report.
fn worker_round(messages: &[Value], approval: bool) -> WorkerRound<'_> {
    for message in messages.iter().rev() {
        if message["role"] == "tool"
            && (!approval
                || matches!(
                    message["tool_call_id"].as_str(),
                    Some(PAUSE_CALL | REPORT_CALL)
                ))
        {
            return WorkerRound::ReportRecorded;
        }
        if approval
            && message["role"] == "user"
            && let Some(prompt) = message["content"].as_str()
            && prompt.starts_with("## Driver feedback\n")
        {
            return WorkerRound::Continuation(prompt);
        }
    }
    WorkerRound::Initial
}

fn has_approved_answer(round: WorkerRound<'_>, approved: Option<&str>) -> bool {
    let (WorkerRound::Continuation(prompt), Some(note)) = (round, approved) else {
        return false;
    };
    prompt.contains(&format!("\n\n## Operator answer\n{note}\n\n"))
}

async fn model_response(
    request: Request<Incoming>,
    gate: &tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    entered: &mpsc::SyncSender<()>,
    script: Script,
    probe: &ModelProbe,
) -> TestResult<Response<Full<Bytes>>> {
    probe.requests.fetch_add(1, Ordering::SeqCst);
    if request.method() != Method::POST
        || request.uri().path() != "/v1/chat/completions"
        || request.headers().contains_key(http::header::AUTHORIZATION)
    {
        return Ok(Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Full::default())?);
    }
    let bytes = Limited::new(request.into_body(), 512 * 1024)
        .collect()
        .await?
        .to_bytes();
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["model"], script.model);
    let stream = body["stream"] == true;

    let approval = probe.approval_note.get();
    let messages = body["messages"].as_array().ok_or("missing messages")?;
    let round = worker_round(messages, approval.is_some());
    let foreground = body["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|message| {
            message["role"] == "user" && message["content"].to_string().contains(script.foreground)
        })
    });
    // The earlier foreground question is still in the chat history. It must
    // never select the old reply on a later result discussion.
    let (delta, finish) = if let Some(review) = probe.after_work.get() {
        let Ok(reply) = review(body) else {
            return Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Full::default())?);
        };
        (json!({"role": "assistant", "content": reply}), "stop")
    } else if foreground {
        (
            json!({"role": "assistant", "content": script.reply}),
            "stop",
        )
    } else if round == WorkerRound::ReportRecorded {
        (
            json!({"role": "assistant", "content": "Fixture report recorded."}),
            "stop",
        )
    } else {
        let name = body["tools"]
            .as_array()
            .and_then(|tools| {
                tools.iter().find_map(|tool| {
                    tool["function"]["name"]
                        .as_str()
                        .filter(|name| name.ends_with("report") && name.contains("driver"))
                })
            })
            .ok_or("missing worker report tool")?;
        let index = probe.first_requests.fetch_add(1, Ordering::SeqCst);
        if let Some(arrivals) = probe.process_gates.get() {
            let (release, gate) = tokio::sync::oneshot::channel();
            arrivals.try_send(release)?;
            tokio::time::timeout(script.barrier_timeout, gate).await??;
        } else if index == 0 {
            let release = gate.lock().await.take().ok_or("missing worker gate")?;
            entered.try_send(())?;
            tokio::time::timeout(script.barrier_timeout, release).await??;
        } else if index != 1 || !has_approved_answer(round, approval.and_then(|read| read())) {
            return Err("expected the exact approved continuation".into());
        } else if let Some((entered, release)) = probe.resume_gate.get() {
            entered.try_send(())?;
            tokio::time::timeout(script.barrier_timeout, release.notified()).await?;
        }
        let (call, report) = if index == 0 && approval.is_some() {
            (
                PAUSE_CALL,
                json!({
                    "status": "blocked", "summary": "Waiting for a fixture decision.",
                    "blockers": [APPROVAL_QUESTION]
                }),
            )
        } else {
            (
                REPORT_CALL,
                json!({
                    "status": "done", "criteria_addressed": [0], "changed_paths": [],
                    "summary": "The artifact can be checked directly."
                }),
            )
        };
        (
            json!({
                "role": "assistant",
                "tool_calls": [{"index": 0, "id": call, "type": "function",
                    "function": {"name": name, "arguments": report.to_string()}}]
            }),
            "tool_calls",
        )
    };
    let (content_type, payload) = if stream {
        let chunk = json!({
            "id": "workdriver-fixture", "object": "chat.completion.chunk", "created": 1,
            "model": script.model, "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
        });
        let finish = json!({
            "id": "workdriver-fixture", "object": "chat.completion.chunk", "created": 1,
            "model": script.model, "choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 12, "total_tokens": 24}
        });
        (
            "text/event-stream",
            format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n"),
        )
    } else {
        let mut message = delta;
        if let Some(calls) = message["tool_calls"].as_array_mut() {
            for call in calls {
                if let Some(fields) = call.as_object_mut() {
                    fields.remove("index");
                }
            }
        }
        ("application/json", json!({
            "id": "workdriver-fixture", "object": "chat.completion", "created": 1, "model": script.model,
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 12, "total_tokens": 24}
        }).to_string())
    };
    Ok(Response::builder()
        .header(http::header::CONTENT_TYPE, content_type)
        .body(Full::new(Bytes::from(payload)))?)
}

#[test]
fn approval_worker_correlates_reports_across_trailing_data_and_resume() {
    let mut messages = vec![json!({"role": "user", "content": "Initial fixture task."})];
    assert_eq!(worker_round(&messages, true), WorkerRound::Initial);
    let context = json!({"role": "user", "content": "DATA — project tree\nproof.txt"});
    messages.push(json!({"role": "tool", "tool_call_id": PAUSE_CALL}));
    messages.push(context.clone());
    assert_eq!(worker_round(&messages, true), WorkerRound::ReportRecorded);

    let continuation = "## Driver feedback\nCheck it.\n\n## Operator answer\nYes\n\nContinue.";
    messages.push(json!({"role": "user", "content": continuation}));
    messages.push(context.clone());
    let round = worker_round(&messages, true);
    assert_eq!(round, WorkerRound::Continuation(continuation));
    assert!(has_approved_answer(round, Some("Yes")));
    messages.push(json!({"role": "tool", "tool_call_id": REPORT_CALL}));
    messages.push(context);
    assert_eq!(worker_round(&messages, true), WorkerRound::ReportRecorded);
}

#[test]
fn approval_worker_rejects_missing_release_or_an_inexact_answer() {
    let messages = [
        json!({"role": "tool", "tool_call_id": "unrelated"}),
        json!({"role": "user", "content": "DATA\n## Driver feedback\n\n## Operator answer\nYes\n\n"}),
    ];
    assert_eq!(worker_round(&messages, true), WorkerRound::Initial);
    let actual = WorkerRound::Continuation(
        "## Driver feedback\nGo.\n\n## Operator answer\nYes!\n\nContinue.",
    );
    assert!(!has_approved_answer(actual, None));
    assert!(!has_approved_answer(actual, Some("Yes")));
    assert!(!has_approved_answer(WorkerRound::Initial, Some("Yes")));
}

/// Use the personal TUI's Ready scan and the admitted Goal's current
/// membership and route filter. Let the fixture control the child handles.
#[cfg(feature = "onion")]
pub(crate) fn recoverable_goals(
    jobs: &JobStore,
    workspace: &Path,
    filter: &harw_ops::work_driver::WorkDriverLaunchFilter,
) -> Result<Vec<WorkId>, String> {
    let mut found = Vec::new();
    super::recover_ready_matching(
        jobs,
        workspace,
        |id, route| route.is_some() && filter(jobs, id),
        |id| {
            found.push(id.clone());
            Ok(())
        },
    )?;
    Ok(found)
}
