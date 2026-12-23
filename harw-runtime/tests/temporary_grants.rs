//! Temporary rights in an assembled run (PR 180, plan 27).
//!
//! These tests build the real [`RuntimeAssembly`], let the real turn loop run
//! the root session and answer the question the way a surface does. A script
//! stands in for the model of every session. The rules of one right are tested
//! in `harw-core` (`child_controller/tests/temporary_grants.rs`); here it only
//! counts whether the parts are connected.

mod common;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use common::{TestError, TestResult, ctx};
use harw_authority::{Permission, PermissionRequest, SandboxSpec};
use harw_core::child_controller::ChildStatus;
use harw_core::dod_taint::pending_ask_reason;
use harw_core::turn_loop::find_executor;
use harw_core::{
    APPROVAL_TIMEOUT_REASON, AgentSession, ApprovalResolution, ChildRunResult, InMemoryStateStore,
    ManagedAgentSpawner, ModelFuture, ModelProvider, ModelRequest, ModelResponse, StateStore,
    TurnInput, TurnOutcome, resume_after_approval, run_turn,
};
use harw_extension_api::{
    AgentSpawnError, AgentSpawner, ApprovalMode, GrantSummary, GrantView, RightRequest,
    RightRequestState, SpawnInput, ToolCall, ToolExecutionContext, ToolName, ToolOutput,
};
use harw_protocol::ToolCallResult;
use harw_protocol::events::{SessionEvent, TurnEvent};
use harw_protocol::items::TurnItem;
use harw_registry_defaults::profile::{AGENT_GRANT_TOOLS, role_names};
use harw_runtime::assembly::{RuntimeAssembly, RuntimeStores};
use harw_runtime::model::ModelSource;
use harw_runtime::spec::{EntryKind, RuntimeSpec};
use harw_types::{
    IngressSurface, PermissionTier, Principal, PrincipalKind, SessionId, ToolCallId, TurnId,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// The one refusal of a target that is not granted. It names nothing.
const NOT_GRANTED: &str = "no delegation capability is available for this request";

/// The longest any single wait may take.
const LIMIT: Duration = Duration::from_secs(60);

/// The order that makes the scripted orchestrator start waves and ask.
const WAVE_ORDER: &str = "Get a plan from the planner.";

/// What the scripted orchestrator says at the end of its run.
const ENDED_WITH: &str = "ended with the right";
const ENDED_WITHOUT: &str = "ended without the right";

const REASON: &str = "the plan needs a second opinion";

// ── The scripted model ─────────────────────────────────────────────────────

/// The model of every session of a run.
///
/// The root makes the calls the test queued. An orchestrator with
/// [`WAVE_ORDER`] starts the planner, asks for the right it lacks, waits, and
/// uses it twice. Everyone else answers with text.
#[derive(Default)]
struct Script {
    root_calls: Mutex<VecDeque<ToolCall>>,
    /// The tools each session was offered, by its id.
    offered: Mutex<BTreeMap<String, BTreeSet<String>>>,
    /// The last history each session sent, by its id.
    histories: Mutex<BTreeMap<String, Vec<TurnItem>>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn tool_call(tool: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: ToolCallId::new(),
        name: ToolName::new(tool),
        arguments,
    }
}

fn calls(call: ToolCall) -> ModelResponse {
    ModelResponse {
        tool_calls: vec![call],
        ..ModelResponse::default()
    }
}

impl Script {
    fn offered_to(&self, session: &SessionId) -> TestResult<BTreeSet<String>> {
        locked(&self.offered)
            .get(session.as_str())
            .cloned()
            .ok_or(TestError::Missing("the session asked its model"))
    }

    /// The results of the waves `session` started, in order.
    fn waves_of(&self, session: &SessionId) -> Vec<Value> {
        locked(&self.histories)
            .get(session.as_str())
            .map(|items| waves(items))
            .unwrap_or_default()
    }

    fn answer(&self, request: &ModelRequest) -> ModelResponse {
        let Some(identity) = &request.identity else {
            return ModelResponse::text("done");
        };
        let items = request.history.items();
        locked(&self.offered)
            .entry(identity.agent.clone())
            .or_default()
            .extend(request.tools.iter().map(|tool| tool.name().to_owned()));
        locked(&self.histories).insert(identity.agent.clone(), items.to_vec());

        // Only the root groups under its own id.
        if identity.session == identity.agent {
            return locked(&self.root_calls)
                .pop_front()
                .map_or_else(|| ModelResponse::text("done"), calls);
        }
        let ordered = request
            .history
            .last_user_text()
            .is_some_and(|text| text.contains(WAVE_ORDER));
        if ordered && identity.role == "child-orchestrator" {
            orchestrate(items)
        } else {
            ModelResponse::text("done")
        }
    }
}

impl ModelProvider for Script {
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        let answer = self.answer(&request);
        Box::pin(async move { Ok(answer) })
    }
}

/// A tool result as JSON, whether it came as such or as text.
fn structured(result: &ToolCallResult) -> Option<Value> {
    match result {
        ToolCallResult::Success {
            value: Value::String(text),
        } => serde_json::from_str(text).ok(),
        ToolCallResult::Success { value } => Some(value.clone()),
        ToolCallResult::Error { .. } => None,
    }
}

/// The results of the waves in `items`; a failed one is `null`.
fn waves(items: &[TurnItem]) -> Vec<Value> {
    let started: Vec<&ToolCallId> = items
        .iter()
        .filter_map(|item| match item {
            TurnItem::ToolCall(call) if call.tool_name == "delegate_wave" => Some(&call.call_id),
            _ => None,
        })
        .collect();
    items
        .iter()
        .filter_map(|item| match item {
            TurnItem::ToolResult(result) if started.contains(&&result.call_id) => {
                Some(structured(&result.result).unwrap_or(Value::Null))
            }
            _ => None,
        })
        .collect()
}

fn planner_wave(part: usize) -> ModelResponse {
    calls(tool_call(
        "delegate_wave",
        json!({
            "targets": [{
                "role": role_names::PLANNER,
                "task": format!("Propose part {part} of the plan"),
            }],
            "join": "collect",
        }),
    ))
}

/// The next step of the orchestrator, from what its history already holds.
fn orchestrate(items: &[TurnItem]) -> ModelResponse {
    let results = items
        .iter()
        .filter(|item| matches!(item, TurnItem::ToolResult(_)))
        .count();
    let told = items.iter().find_map(|item| match item {
        TurnItem::BackgroundResult(told) => Some(told.result.body()),
        _ => None,
    });
    match (results, told) {
        (0, _) => planner_wave(1),
        (1, _) => {
            let id = waves(items)
                .first()
                .and_then(|wave| wave["results"][0]["missing_rights"]["request_id"].as_str())
                .map(str::to_owned);
            match id {
                Some(id) => calls(tool_call(
                    "parent.message",
                    json!({
                        "kind": "right_request",
                        "request_id": id,
                        "text": "I need the planner for this.",
                    }),
                )),
                None => ModelResponse::text("no request id"),
            }
        }
        // Nothing left to do: the turn loop waits for the answer.
        (2, None) => ModelResponse::text("waiting"),
        (2 | 3, Some(told)) if told.contains("was granted") => planner_wave(results),
        (2, Some(_)) => ModelResponse::text(ENDED_WITHOUT),
        _ => ModelResponse::text(ENDED_WITH),
    }
}

// ── The run ────────────────────────────────────────────────────────────────

/// An empty project with its own home and an active UIA.
struct Fixture {
    _dir: TempDir,
    home: PathBuf,
    project: PathBuf,
}

fn fixture() -> TestResult<Fixture> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().join("home");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project)?;
    // Project marker: the discovery stops here.
    std::fs::write(project.join("Cargo.toml"), "[workspace]\n")?;
    let profile = home.join("profiles").join("default");
    write_definition(
        &profile,
        "fixture-uia",
        &definition(
            "harwness.agent.fixture-uia@1",
            "user-interface",
            "terminal-ui",
            "",
        ),
    )?;
    std::fs::write(
        profile.join("config.toml"),
        "active_uia_definition = \"harwness.agent.fixture-uia@1\"\n",
    )?;
    Ok(Fixture {
        _dir: dir,
        home,
        project,
    })
}

fn definition(id: &str, role: &str, specialization: &str, tables: &str) -> String {
    format!(
        "schema = \"harwness.agent/v1\"\nid = \"{id}\"\nversion = \"1.0.0\"\nrole = \"{role}\"\nspecialization = \"{specialization}\"\n{tables}"
    )
}

/// Writes `<layer>/agents/<directory>/definition.toml`.
fn write_definition(layer: &Path, directory: &str, contents: &str) -> TestResult<PathBuf> {
    let dir = layer.join("agents").join(directory);
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("definition.toml");
    std::fs::write(&file, contents)?;
    Ok(file)
}

/// An orchestrator of the owner that may start the executor, but holds none
/// of what the executor needs.
const OWN_LEAD: &str = "own-lead";

fn write_own_lead(fixture: &Fixture) -> TestResult<PathBuf> {
    write_definition(
        &fixture.home,
        OWN_LEAD,
        &definition(
            "user.agent.own-lead@1",
            "child-orchestrator",
            OWN_LEAD,
            "[tools]\nadmitted = [\"fs.read\", \"delegate_wave\"]\n[delegation]\ntargets = [\"executor\"]\n",
        ),
    )
}

/// An assembled run with its script and the channels that keep it alive.
struct Run {
    assembly: RuntimeAssembly,
    script: Arc<Script>,
    store: Arc<dyn StateStore>,
    events: UnboundedSender<SessionEvent>,
    _event_rx: UnboundedReceiver<SessionEvent>,
}

fn assemble(
    entry: EntryKind,
    fixture: &Fixture,
    approval_override: Option<ApprovalMode>,
) -> TestResult<Run> {
    let (events, event_rx) = unbounded_channel::<SessionEvent>();
    let store: Arc<dyn StateStore> = Arc::new(InMemoryStateStore::new());
    let script = Arc::new(Script::default());
    let model: Arc<dyn ModelProvider> = script.clone();
    let assembly = RuntimeAssembly::builder(RuntimeSpec {
        entry,
        home: fixture.home.clone(),
        cwd: fixture.project.clone(),
        principal: Principal::trusted_ingress(
            PrincipalKind::Human,
            "temporary-grants",
            IngressSurface::Tui,
            PermissionTier::Owner,
        ),
        mode_override: None,
        active_agent: None,
        reasoning_effort: None,
        approval_override,
        model_override: None,
        embedded: None,
        child_backend: None,
    })
    .model(ModelSource::Override(model))
    .stores(RuntimeStores {
        state_store: Arc::clone(&store),
        job_store: None,
        approval_store: None,
    })
    .session_events(events.clone())
    .build()?;
    Ok(Run {
        assembly,
        script,
        store,
        events,
        _event_rx: event_rx,
    })
}

impl Run {
    fn root(&self) -> SessionId {
        self.assembly.root_session_id().clone()
    }

    /// The root session as a surface opens it.
    fn root_session(&self) -> TestResult<AgentSession> {
        let (turn_events, _turn_rx) = unbounded_channel::<TurnEvent>();
        let root =
            self.assembly
                .new_root_session(self.root(), self.events.clone(), turn_events, None)?;
        Ok(root.session)
    }

    fn spawner(&self) -> TestResult<&Arc<ManagedAgentSpawner>> {
        self.assembly
            .spawner()
            .ok_or(TestError::Missing("the entry registers a spawner"))
    }

    fn view(&self, session: &SessionId) -> TestResult<GrantView> {
        Ok(self.spawner()?.grant_view(session))
    }

    /// The rights and requests the root sees.
    fn root_view(&self) -> TestResult<GrantView> {
        self.view(&self.root())
    }

    fn only_right(&self) -> TestResult<GrantSummary> {
        let mut rights = self.root_view()?.rights;
        match (rights.pop(), rights.is_empty()) {
            (Some(right), true) => Ok(right),
            other => Err(TestError::Unexpected(format!("not one right: {other:?}"))),
        }
    }

    /// The open request about `target`. A worker that started without one of
    /// its tools leaves a request of its own.
    fn request_for(&self, target: &str) -> TestResult<RightRequest> {
        self.root_view()?
            .requests
            .into_iter()
            .find(|request| {
                request.missing.target == target && request.state == RightRequestState::Open
            })
            .ok_or(TestError::Missing("an open request about the target"))
    }

    async fn try_start(
        &self,
        parent: &SessionId,
        agent: &str,
        sandbox: &SandboxSpec,
    ) -> TestResult<Result<SessionId, AgentSpawnError>> {
        let input = SpawnInput {
            parent_session_id: parent.clone(),
            handoff_call_id: ToolCallId::new(),
            instructions: None,
            context: json!({"task": "temporary rights probe"}),
            ceiling: None,
        };
        Ok(self
            .spawner()?
            .spawn_child(agent, input, sandbox.clone(), None)
            .await)
    }

    /// Starts `agent` below `parent` with the sandbox of the run.
    async fn start(&self, parent: &SessionId, agent: &str) -> TestResult<SessionId> {
        self.start_in(parent, agent, self.assembly.sandbox()).await
    }

    async fn start_in(
        &self,
        parent: &SessionId,
        agent: &str,
        sandbox: &SandboxSpec,
    ) -> TestResult<SessionId> {
        self.try_start(parent, agent, sandbox)
            .await?
            .map_err(|error| TestError::Unexpected(format!("{agent}: {}", error.message)))
    }

    /// The message with which starting `agent` is refused.
    async fn refusal(
        &self,
        parent: &SessionId,
        agent: &str,
        sandbox: &SandboxSpec,
    ) -> TestResult<String> {
        match self.try_start(parent, agent, sandbox).await? {
            Ok(_) => Err(TestError::Unexpected(format!("{agent} was started"))),
            Err(error) => Ok(error.message),
        }
    }

    async fn run_child(&self, child: &SessionId, order: &str) -> TestResult<ChildRunResult> {
        let run = self
            .spawner()?
            .run_child(child, self.store.as_ref(), TurnInput::user(order));
        within("the run of a child", Box::pin(run))
            .await?
            .map_err(|error| TestError::Unexpected(error.message))
    }

    fn status(&self, child: &SessionId) -> TestResult<ChildStatus> {
        self.spawner()?
            .child_status(child)
            .ok_or(TestError::Missing("the status of a started child"))
    }

    /// Lets the root make one call, in a turn of its own.
    async fn root_call(
        &self,
        session: &mut AgentSession,
        tool: &str,
        arguments: Value,
    ) -> TestResult<TurnOutcome> {
        locked(&self.script.root_calls).push_back(tool_call(tool, arguments));
        let turn = run_turn(
            session,
            self.script.as_ref(),
            self.store.as_ref(),
            TurnInput::user("Go on."),
        );
        within("the turn of the root", Box::pin(turn))
            .await?
            .map_err(ctx("the turn of the root"))
    }

    /// Answers the open question as the user of the root session.
    async fn answer(
        &self,
        session: &mut AgentSession,
        resolution: ApprovalResolution,
    ) -> TestResult<TurnOutcome> {
        let actor = session
            .spawn_context()
            .and_then(|context| context.approval_actor.clone())
            .ok_or(TestError::Missing("the root has an approval actor"))?;
        let turn = resume_after_approval(
            session,
            self.script.as_ref(),
            self.store.as_ref(),
            actor,
            resolution,
        );
        within("the rest of the root turn", Box::pin(turn))
            .await?
            .map_err(ctx("the rest of the root turn"))
    }

    /// Calls `agent.grant` and agrees.
    ///
    /// # Returns
    /// The question that was shown.
    async fn grant(&self, session: &mut AgentSession, arguments: Value) -> TestResult<String> {
        let outcome = self.root_call(session, "agent.grant", arguments).await?;
        let question = question(session, &outcome)?;
        let outcome = self.answer(session, ApprovalResolution::Approve).await?;
        completed(&outcome)?;
        if let ToolCallResult::Error { message } = last_result(session)? {
            return Err(TestError::Unexpected(message));
        }
        Ok(question)
    }

    /// Waits until a running orchestrator asked for a right.
    async fn asked_request(&self) -> TestResult<RightRequest> {
        within("the request of the orchestrator", async {
            loop {
                let asked = self
                    .root_view()?
                    .requests
                    .into_iter()
                    .find(|request| request.asked && request.state == RightRequestState::Open);
                if let Some(request) = asked {
                    return TestResult::Ok(request);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?
    }
}

async fn within<T>(what: &'static str, future: impl Future<Output = T>) -> TestResult<T> {
    tokio::time::timeout(LIMIT, future).await.map_err(ctx(what))
}

fn completed(outcome: &TurnOutcome) -> TestResult {
    if matches!(outcome, TurnOutcome::Completed) {
        Ok(())
    } else {
        Err(TestError::Unexpected(format!("{outcome:?}")))
    }
}

/// The question of a paused root turn, as every surface reads it.
fn question(session: &AgentSession, outcome: &TurnOutcome) -> TestResult<String> {
    if !matches!(outcome, TurnOutcome::AwaitingApproval { .. }) {
        return Err(TestError::Unexpected(format!(
            "no question: {outcome:?}, {:?}",
            last_result(session)
        )));
    }
    pending_ask_reason(session).ok_or(TestError::Missing("the text of the question"))
}

fn last_result(session: &AgentSession) -> TestResult<ToolCallResult> {
    session
        .history()
        .items()
        .iter()
        .rev()
        .find_map(|item| match item {
            TurnItem::ToolResult(result) => Some(result.result.clone()),
            _ => None,
        })
        .ok_or(TestError::Missing("a tool result of the root"))
}

fn last_error(session: &AgentSession) -> TestResult<String> {
    match last_result(session)? {
        ToolCallResult::Error { message } => Ok(message),
        other => Err(TestError::Unexpected(format!("{other:?}"))),
    }
}

/// The arguments that grant what a request asks for.
fn for_request(id: &str) -> Value {
    json!({"request_id": id, "reason": REASON})
}

// ── The whole way ──────────────────────────────────────────────────────────

/// An orchestrator lacks a worker, asks, waits, gets it after the user agreed
/// and uses it in the same run, once.
async fn a_running_orchestrator_gets_its_worker(
    entry: EntryKind,
    approval_override: Option<ApprovalMode>,
) -> TestResult {
    let fixture = fixture()?;
    let run = assemble(entry, &fixture, approval_override)?;
    let mut session = run.root_session()?;
    let lead = run
        .start(&run.root(), role_names::RESEARCH_ORCHESTRATOR)
        .await?;

    let user = async {
        let request = run.asked_request().await?;
        assert_eq!(request.session, lead);
        assert_eq!(request.missing.target, role_names::PLANNER);
        assert!(request.missing.target_not_granted);

        let outcome = run
            .root_call(&mut session, "agent.grant", for_request(&request.id))
            .await?;
        let question = question(&session, &outcome)?;
        for part in [
            role_names::RESEARCH_ORCHESTRATOR,
            role_names::PLANNER,
            "one start, 15 minutes at most",
            REASON,
        ] {
            assert!(question.contains(part), "{part}: {question}");
        }
        assert!(run.root_view()?.rights.is_empty(), "nothing before the yes");
        completed(&run.answer(&mut session, ApprovalResolution::Approve).await?)
    };
    let (user, work) = tokio::join!(user, run.run_child(&lead, WAVE_ORDER));
    user?;
    let work = work?;
    completed(&work.outcome)?;
    assert_eq!(work.full_text.as_deref(), Some(ENDED_WITH));

    let waves = run.script.waves_of(&lead);
    let results: Vec<&Value> = waves.iter().map(|wave| &wave["results"][0]).collect();
    let statuses: Vec<Option<&str>> = results
        .iter()
        .map(|result| result["status"].as_str())
        .collect();
    assert_eq!(
        statuses,
        [Some("unavailable"), Some("completed"), Some("unavailable")],
        "{waves:?}"
    );
    // The spent right leaves a new need, not the old answer.
    assert_ne!(
        results[0]["missing_rights"]["request_id"], results[2]["missing_rights"]["request_id"],
        "{waves:?}"
    );

    // No child is offered the tools that give rights.
    let planners: Vec<SessionId> = locked(&run.script.offered)
        .keys()
        .filter(|id| id.as_str() != lead.as_str() && id.as_str() != run.root().as_str())
        .map(|id| SessionId::try_from(id.as_str()).map_err(ctx("a session id")))
        .collect::<TestResult<_>>()?;
    assert_eq!(planners.len(), 1, "one planner ran");
    for child in planners.iter().chain([&lead]) {
        let offered = run.script.offered_to(child)?;
        for tool in AGENT_GRANT_TOOLS {
            assert!(!offered.contains(*tool), "{tool}: {offered:?}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_right_reaches_the_run_that_asked_for_it() -> TestResult {
    a_running_orchestrator_gets_its_worker(EntryKind::Tui, None).await
}

/// A hosted session never runs in full mode, so it asks whatever the caller
/// demands.
///
/// Its root is a root orchestrator without a definition. The spawner has to
/// accept that root as the giver (`checked_grant` in
/// `harw-core/src/child_controller/delegation_rights.rs`); as long as it only
/// accepts a user interface, no question appears here.
#[tokio::test]
async fn a_hosted_session_always_asks() -> TestResult {
    a_running_orchestrator_gets_its_worker(EntryKind::SessionHost, Some(ApprovalMode::FullAccess))
        .await
}

/// Without a yes there is no right, and the orchestrator ends normally.
async fn a_run_without_the_right(reason: &str) -> TestResult {
    let fixture = fixture()?;
    let run = assemble(EntryKind::Tui, &fixture, None)?;
    let mut session = run.root_session()?;
    let lead = run
        .start(&run.root(), role_names::RESEARCH_ORCHESTRATOR)
        .await?;

    let user = async {
        let request = run.asked_request().await?;
        let outcome = run
            .root_call(&mut session, "agent.grant", for_request(&request.id))
            .await?;
        question(&session, &outcome)?;
        // The open question alone gives nothing.
        let sandbox = run.assembly.sandbox();
        assert!(run.root_view()?.rights.is_empty());
        assert_eq!(
            run.refusal(&lead, role_names::PLANNER, sandbox).await?,
            NOT_GRANTED
        );

        let rejected = ApprovalResolution::Reject {
            reason: reason.to_owned(),
        };
        completed(&run.answer(&mut session, rejected).await?)?;
        last_error(&session)?;
        assert!(run.root_view()?.rights.is_empty());
        assert_eq!(
            run.refusal(&lead, role_names::PLANNER, sandbox).await?,
            NOT_GRANTED
        );
        TestResult::Ok(())
    };
    let (user, work) = tokio::join!(user, run.run_child(&lead, WAVE_ORDER));
    user?;
    let work = work?;
    completed(&work.outcome)?;
    assert_eq!(work.full_text.as_deref(), Some(ENDED_WITHOUT));
    assert_eq!(run.script.waves_of(&lead).len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_no_gives_no_right_and_ends_the_wait() -> TestResult {
    a_run_without_the_right("not for this task").await
}

#[tokio::test]
async fn no_answer_gives_no_right_and_ends_the_wait() -> TestResult {
    a_run_without_the_right(APPROVAL_TIMEOUT_REASON).await
}

// ── What a right carries ───────────────────────────────────────────────────

/// The worker is declared, but its orchestrator lacks the tool and the
/// permission. Both are named, both are granted, and the orchestrator still
/// cannot use them.
#[tokio::test]
async fn a_missing_tool_is_passed_on_but_never_used_by_the_orchestrator() -> TestResult {
    let fixture = fixture()?;
    write_own_lead(&fixture)?;
    let run = assemble(EntryKind::Tui, &fixture, None)?;
    let mut session = run.root_session()?;
    let reading = run
        .assembly
        .sandbox()
        .restrict(&PermissionRequest::from_permissions([
            Permission::ReadWorkspace,
        ]));
    let lead = run.start_in(&run.root(), OWN_LEAD, &reading).await?;

    let refused = run.refusal(&lead, role_names::EXECUTOR, &reading).await?;
    assert!(refused.contains("shell.exec"), "{refused}");
    let request = run.request_for(role_names::EXECUTOR)?;
    assert!(!request.missing.target_not_granted);
    assert_eq!(
        request.missing.tools,
        BTreeSet::from(["shell.exec".to_owned()])
    );
    assert_eq!(
        request.missing.permissions,
        BTreeSet::from([Permission::ExecuteProcess])
    );

    let question = run.grant(&mut session, for_request(&request.id)).await?;
    for part in ["shell.exec", "ExecuteProcess"] {
        assert!(question.contains(part), "{part}: {question}");
    }
    let executor = run.start_in(&lead, role_names::EXECUTOR, &reading).await?;
    completed(&run.run_child(&executor, "Answer.").await?.outcome)?;
    assert!(run.script.offered_to(&executor)?.contains("shell.exec"));

    completed(&run.run_child(&lead, "Answer.").await?.outcome)?;
    assert!(!run.script.offered_to(&lead)?.contains("shell.exec"));
    Ok(())
}

/// The executor is not declared here at all. A grant by the request has to
/// bring the tool it cannot start without, and the question has to say so.
///
/// The record names only the target, so that a hidden name looks like an
/// unknown one. The spawner has to add the required tool of the worker when it
/// checks the grant (`checked_grant` in
/// `harw-core/src/child_controller/delegation_rights.rs`).
#[tokio::test]
async fn an_undeclared_worker_comes_with_the_tool_it_needs() -> TestResult {
    let fixture = fixture()?;
    let run = assemble(EntryKind::Tui, &fixture, None)?;
    let mut session = run.root_session()?;
    let sandbox = run.assembly.sandbox();
    let lead = run
        .start(&run.root(), role_names::RESEARCH_ORCHESTRATOR)
        .await?;
    assert_eq!(
        run.refusal(&lead, role_names::EXECUTOR, sandbox).await?,
        NOT_GRANTED
    );
    let request = run.request_for(role_names::EXECUTOR)?;
    assert!(request.missing.target_not_granted);

    let question = run.grant(&mut session, for_request(&request.id)).await?;
    assert!(question.contains("shell.exec"), "{question}");
    let executor = run.start(&lead, role_names::EXECUTOR).await?;
    completed(&run.run_child(&executor, "Answer.").await?.outcome)?;
    assert!(run.script.offered_to(&executor)?.contains("shell.exec"));
    Ok(())
}

// ── Who agrees ─────────────────────────────────────────────────────────────

/// Full mode drops the question, not the review.
#[tokio::test]
async fn full_mode_skips_the_question_but_not_the_review() -> TestResult {
    let fixture = fixture()?;
    let run = assemble(EntryKind::Tui, &fixture, Some(ApprovalMode::FullAccess))?;
    let mut session = run.root_session()?;
    let lead = run
        .start(&run.root(), role_names::RESEARCH_ORCHESTRATOR)
        .await?;
    run.refusal(&lead, role_names::PLANNER, run.assembly.sandbox())
        .await?;
    let request = run.request_for(role_names::PLANNER)?;

    for invalid in [
        for_request("no-such-request"),
        json!({"request_id": request.id.as_str(), "reason": " "}),
        json!({"request_id": request.id.as_str(), "tools": ["shell.exec"], "reason": REASON}),
    ] {
        let shown = invalid.to_string();
        completed(&run.root_call(&mut session, "agent.grant", invalid).await?)?;
        last_error(&session)?;
        assert!(run.root_view()?.rights.is_empty(), "{shown}");
    }

    let outcome = run
        .root_call(&mut session, "agent.grant", for_request(&request.id))
        .await?;
    completed(&outcome)?;
    let right = run.only_right()?;
    assert_eq!(right.receiver, lead);
    assert_eq!(
        right.targets,
        BTreeSet::from([role_names::PLANNER.to_owned()])
    );
    run.start(&lead, role_names::PLANNER).await?;
    Ok(())
}

/// The tool itself cannot claim that anyone reviewed the call or agreed.
#[tokio::test]
async fn the_tool_alone_activates_nothing() -> TestResult {
    for approval_override in [None, Some(ApprovalMode::FullAccess)] {
        let fixture = fixture()?;
        let run = assemble(EntryKind::Tui, &fixture, approval_override)?;
        let session = run.root_session()?;
        let lead = run
            .start(&run.root(), role_names::RESEARCH_ORCHESTRATOR)
            .await?;
        run.refusal(&lead, role_names::PLANNER, run.assembly.sandbox())
            .await?;
        let request = run.request_for(role_names::PLANNER)?;

        let call = tool_call("agent.grant", for_request(&request.id));
        let executor = find_executor(&session, &call.name)
            .ok_or(TestError::Missing("the root has the grant tool"))?;
        let context = ToolExecutionContext::new(
            run.root(),
            TurnId::new(),
            run.assembly.sandbox().clone(),
        );
        let output = executor
            .execute(&context, &call)
            .await
            .map_err(ctx("the tool answers"))?;
        assert!(matches!(output, ToolOutput::Error { .. }), "{output:?}");
        assert!(run.root_view()?.rights.is_empty(), "{approval_override:?}");
        assert_eq!(
            run.refusal(&lead, role_names::PLANNER, run.assembly.sandbox())
                .await?,
            NOT_GRANTED
        );
    }
    Ok(())
}

// ── The end of a right ─────────────────────────────────────────────────────

/// The root takes a right back: its worker stops, others go on, and the next
/// start is refused. The same tool refuses an open request.
#[tokio::test]
async fn a_revocation_stops_the_worker_of_the_right_only() -> TestResult {
    let fixture = fixture()?;
    let run = assemble(EntryKind::Tui, &fixture, None)?;
    let mut session = run.root_session()?;
    let sandbox = run.assembly.sandbox();
    let lead = run
        .start(&run.root(), role_names::RESEARCH_ORCHESTRATOR)
        .await?;
    run.refusal(&lead, role_names::PLANNER, sandbox).await?;
    let first = run.request_for(role_names::PLANNER)?;
    let twice = json!({"request_id": first.id.as_str(), "uses": 2, "reason": REASON});
    run.grant(&mut session, twice).await?;
    let right = run.only_right()?;
    assert_eq!(right.uses_left, Some(2));

    let planner = run.start(&lead, role_names::PLANNER).await?;
    let explorer = run.start(&lead, role_names::EXPLORER).await?;
    let outcome = run
        .root_call(
            &mut session,
            "agent.revoke_grant",
            json!({"id": right.id.as_str(), "explanation": "enough"}),
        )
        .await?;
    completed(&outcome)?;
    assert!(run.root_view()?.rights.is_empty());
    assert_eq!(run.status(&planner)?, ChildStatus::Cancelled);
    assert_eq!(run.status(&explorer)?, ChildStatus::Admitted);
    assert_eq!(
        run.refusal(&lead, role_names::PLANNER, sandbox).await?,
        NOT_GRANTED
    );

    let second = run.request_for(role_names::PLANNER)?;
    assert_ne!(second.id, first.id);
    let outcome = run
        .root_call(
            &mut session,
            "agent.revoke_grant",
            json!({"id": second.id.as_str()}),
        )
        .await?;
    completed(&outcome)?;
    let state = run
        .view(&lead)?
        .requests
        .into_iter()
        .find(|request| request.id == second.id)
        .map(|request| request.state);
    assert_eq!(state, Some(RightRequestState::Refused));
    Ok(())
}

/// A right lives in memory only: a new assembly over the same home knows none,
/// and no definition was touched.
#[tokio::test]
async fn a_restart_forgets_every_right_and_keeps_the_definitions() -> TestResult {
    let fixture = fixture()?;
    let files = [
        write_own_lead(&fixture)?,
        fixture
            .home
            .join("profiles/default/agents/fixture-uia/definition.toml"),
    ];
    let contents = || -> TestResult<Vec<Vec<u8>>> {
        files
            .iter()
            .map(|file| std::fs::read(file).map_err(TestError::from))
            .collect()
    };
    let before = contents()?;
    {
        let run = assemble(EntryKind::Tui, &fixture, None)?;
        let mut session = run.root_session()?;
        let lead = run.start(&run.root(), OWN_LEAD).await?;
        run.refusal(&lead, role_names::EXECUTOR, run.assembly.sandbox())
            .await?;
        let request = run.request_for(role_names::EXECUTOR)?;
        run.grant(&mut session, for_request(&request.id)).await?;
        run.only_right()?;
    }
    assert_eq!(contents()?, before);

    let run = assemble(EntryKind::Tui, &fixture, None)?;
    assert_eq!(run.root_view()?, GrantView::default());
    let lead = run.start(&run.root(), OWN_LEAD).await?;
    let refused = run
        .refusal(&lead, role_names::EXECUTOR, run.assembly.sandbox())
        .await?;
    assert!(refused.contains("shell.exec"), "{refused}");
    Ok(())
}
