//! Temporary rights of a running orchestrator: what a grant adds to a start,
//! what it never adds, who may give it, and when it is over.
//!
//! The tree is always the same: a user interface as the external root, a root
//! orchestrator, the child orchestrator `coding` that may only read, and
//! workers of which `coding` may start only some. The pure rules of the book are tested in
//! `crate::delegation_grants`.

use std::sync::{OnceLock, Weak};

use harw_agent_dsl::roles::AgentRoleId;
use harw_authority::{EgressTarget, NetworkScope, PermissionRequest};
use harw_extension_api::approval_mode::{ApprovalMode, ApprovalModeCell};
use harw_extension_api::{
    DelegationTargetInfo, GrantAnswer, GrantSummary, GrantView, MissingRights, RightRequest,
    RightRequestState, ToolExecutor, ToolProvider, ToolSpec,
};
use harw_tools::{FunctionToolSpec, JsonSchema};
use serde_json::{Value, json};

use super::*;
use crate::child_comms::{MESSAGE_MAX_BYTES, PARENT_INBOX_MAX, ParentMessageKind};
use crate::child_handoff::{ContinuationSeed, PredecessorEnd};
use crate::mode::InteractionMode;

/// The one refusal of a target that is not granted.
const NOT_GRANTED: &str = "no delegation capability is available for this request";

const ROLES: &[(&str, AgentRoleId)] = &[
    ("root-orchestrator", AgentRoleId::RootOrchestrator),
    ("coding", AgentRoleId::ChildOrchestrator),
    ("reader", AgentRoleId::Worker),
    ("builder", AgentRoleId::Worker),
    ("runner", AgentRoleId::Worker),
    ("tester", AgentRoleId::Worker),
    ("executor", AgentRoleId::Worker),
    ("scout", AgentRoleId::Worker),
    ("jobber", AgentRoleId::Worker),
];

/// Everything the test tools need.
const TOOLS: &[&str] = &["fs.read", "fs.write", "shell.exec", "job.start"];

fn permission_of(tool: &str) -> Option<Permission> {
    match tool {
        "fs.read" => Some(Permission::ReadWorkspace),
        "fs.write" => Some(Permission::WriteWorkspace),
        "shell.exec" | "job.start" | "job.resume" | "process.kill" => {
            Some(Permission::ExecuteProcess)
        }
        _ => None,
    }
}

/// Tools without an executor: only the surface counts.
struct Served;

impl ToolProvider for Served {
    fn tools(&self) -> Vec<ToolSpec> {
        TOOLS
            .iter()
            .map(|name| {
                ToolSpec::Function(FunctionToolSpec {
                    name: ToolName::new(*name),
                    description: "test tool".to_owned(),
                    parameters: JsonSchema::default(),
                    strict: false,
                })
            })
            .collect()
    }

    fn executor(&self, _name: &ToolName) -> Option<Arc<dyn ToolExecutor>> {
        None
    }
}

/// The spawner as the sessions of its own tree see it: only the view of the
/// rights, so that a turn waits for one it asked for. Empty until the tree is
/// complete.
#[derive(Clone, Default)]
struct Linked(Arc<OnceLock<Weak<ManagedAgentSpawner>>>);

impl AgentSpawner for Linked {
    fn spawn_child<'a>(
        &'a self,
        _role: &'a str,
        _input: SpawnInput,
        _sandbox: SandboxSpec,
        _suggestions: Option<AgentSuggestions>,
    ) -> SpawnFuture<'a> {
        Box::pin(async { Err(AgentSpawnError::new("the test link starts nothing")) })
    }

    fn grant_view(&self, session: &SessionId) -> GrantView {
        self.0
            .get()
            .and_then(Weak::upgrade)
            .map(|spawner| spawner.grant_view(session))
            .unwrap_or_default()
    }
}

struct Definitions {
    irs: BTreeMap<&'static str, ExecutableAgentIr>,
    linked: Linked,
    /// The model of `coding` never answers.
    hanging: bool,
}

impl ChildRegistryFactory for Definitions {
    fn build_registry(
        &self,
        _role: &str,
        _input: &SpawnInput,
        _suggestions: Option<&AgentSuggestions>,
    ) -> Result<ExtensionRegistry, AgentSpawnError> {
        Ok(ExtensionRegistryBuilder::default()
            .tool_provider(Arc::new(Served))
            .spawner(Arc::new(self.linked.clone()))
            .build())
    }

    fn model_for(&self, role: &str) -> Result<Arc<dyn ModelProvider>, AgentSpawnError> {
        if self.hanging && role == "coding" {
            return Ok(Arc::new(HangingModel));
        }
        Ok(Arc::new(EchoModelProvider::new("done")))
    }

    fn pinned_model_for_request(&self, _request: ChildModelRequest<'_>) -> Option<String> {
        Some("test-model".to_owned())
    }

    fn executable_agent_ir(&self, role: &str) -> Option<&ExecutableAgentIr> {
        self.irs.get(role)
    }
}

fn definitions() -> TestResult<BTreeMap<&'static str, ExecutableAgentIr>> {
    let reading = "[tools]\nadmitted = [\"fs.read\"]";
    let working = "[tools]\nadmitted = [\"fs.read\", \"fs.write\", \"shell.exec\", \"job.start\"]";
    let mut irs = BTreeMap::new();
    irs.insert(
        "root-orchestrator",
        test_agent_ir(&format!(
            "{reading}\n[spawn]\nchild_orchestrators = [\"coding\"]"
        ))?,
    );
    irs.insert(
        "coding",
        test_agent_ir(&format!(
            "{reading}\n[delegation]\ntargets = [\"reader\", \"builder\", \"runner\", \"tester\"]"
        ))?,
    );
    irs.insert("reader", test_agent_ir(reading)?);
    irs.insert("scout", test_agent_ir(reading)?);
    for worker in ["builder", "runner", "tester", "executor", "jobber"] {
        irs.insert(worker, test_agent_ir(working)?);
    }
    Ok(irs)
}

fn catalog() -> Vec<DelegationTargetInfo> {
    ROLES
        .iter()
        .map(|(name, role)| DelegationTargetInfo {
            role: crate::delegation_visibility::role_label(*role).to_owned(),
            read_only: matches!(*name, "reader" | "scout"),
            required_tools: match *name {
                "runner" => vec!["shell.exec".to_owned(), "job.start".to_owned()],
                "tester" => vec!["shell.exec".to_owned()],
                "jobber" => vec!["job.start".to_owned()],
                _ => Vec::new(),
            },
            ..DelegationTargetInfo::named((*name).to_owned())
        })
        .collect()
}

/// How one tree differs from the usual one.
struct Setup {
    policy: bool,
    root_tools: Option<&'static [&'static str]>,
    /// Denied by name in the activation of the root.
    denied: &'static [&'static str],
    /// The model of `coding` never answers.
    hanging: bool,
    /// The external root is a root orchestrator, like in a hosted session, and
    /// `coding` runs directly below it.
    hosted: Option<HostedRoot>,
    /// `executor` cannot start without `shell.exec`.
    demanding: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostedRoot {
    Undefined,
    Defined,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            policy: true,
            root_tools: Some(&["fs.read", "shell.exec"]),
            denied: &[],
            hanging: false,
            hosted: None,
            demanding: false,
        }
    }
}

struct Tree {
    spawner: Arc<ManagedAgentSpawner>,
    mode: ApprovalModeCell,
    root: SessionId,
    top: SessionId,
    coding: SessionId,
}

fn grown(setup: &Setup) -> TestResult<Tree> {
    let (events, _receiver) = mpsc::unbounded_channel();
    let manager = Arc::new(Mutex::new(SessionManager::new(events)));
    let workspace = test_sandbox(PermissionSet::from_policy([]))?
        .workspace()
        .clone();
    let sandbox = SandboxSpec::from_resolved_with_network(
        workspace,
        PermissionSet::from_policy([
            Permission::ReadWorkspace,
            Permission::WriteWorkspace,
            Permission::ExecuteProcess,
            Permission::NetworkAccess,
        ]),
        NetworkScope::from_targets([EgressTarget::Host("docs.example.org".to_owned())]),
    );
    let mode = ApprovalModeCell::new(ApprovalMode::AlwaysAsk);
    let linked = Linked::default();
    let factory: Arc<dyn ChildRegistryFactory> = Arc::new(Definitions {
        irs: definitions()?,
        linked: linked.clone(),
        hanging: setup.hanging,
    });
    let mut targets = catalog();
    if setup.demanding {
        for target in &mut targets {
            if target.name == "executor" {
                target.required_tools = vec!["shell.exec".to_owned()];
            }
        }
    }
    let mut spawner = ManagedAgentSpawner::new(manager, ChildLimits::conservative())
        .with_approval_mode(mode.clone())
        .with_delegation_catalog(targets);
    if setup.policy {
        spawner = spawner.with_grant_policy(permission_of, ["process.kill".to_owned()]);
    }
    for (name, role) in ROLES {
        spawner = spawner.with_role(
            *name,
            AgentRole::Agent {
                name: (*name).to_owned(),
            },
            *role,
            Arc::clone(&factory),
        );
    }
    let mut activation = SessionActivation::default();
    for name in setup.denied {
        activation.disable_tool(ToolName::new(*name));
    }
    let role = if setup.hosted.is_some() {
        AgentRoleId::RootOrchestrator
    } else {
        AgentRoleId::UserInterface
    };
    let mut context = external_root_context(sandbox.clone(), role);
    context.allowed_child_orchestrators = vec!["coding".to_owned()];
    let root = SessionId::new();
    let mut spawner = spawner
        .with_external_root_parent(root.clone(), context, None, activation)
        .map_err(ctx("the external root registers"))?;
    if setup.hosted == Some(HostedRoot::Defined) {
        let definition = test_role_ir(
            "root-orchestrator",
            "[tools]\nadmitted = [\"fs.read\"]\n[spawn]\nchild_orchestrators = [\"coding\"]",
        )?;
        spawner = spawner
            .with_external_root_definition(&definition)
            .map_err(ctx("the root takes its definition"))?;
    }
    let spawner = Arc::new(spawner);
    linked
        .0
        .set(Arc::downgrade(&spawner))
        .map_err(|_| TestError::Unexpected("the test link was set twice".to_owned()))?;
    if let Some(names) = setup.root_tools {
        spawner
            .set_root_tools(names.iter().map(|name| (*name).to_owned()))
            .map_err(ctx("the root tools are stated once"))?;
    }
    let top = if setup.hosted.is_some() {
        root.clone()
    } else {
        spawner
            .admit(
                "root-orchestrator",
                spawn_input(root.clone()),
                sandbox.clone(),
                None,
            )
            .map_err(ctx("the root orchestrator starts"))?
    };
    let coding = spawner
        .admit(
            "coding",
            spawn_input(top.clone()),
            sandbox.restrict(&PermissionRequest::from_permissions([
                Permission::ReadWorkspace,
            ])),
            None,
        )
        .map_err(ctx("the child orchestrator starts"))?;
    Ok(Tree {
        spawner,
        mode,
        root,
        top,
        coding,
    })
}

fn tree() -> TestResult<Tree> {
    grown(&Setup::default())
}

impl Tree {
    fn sandbox_of(&self, session: &SessionId) -> TestResult<SandboxSpec> {
        self.spawner
            .child_sandbox(session)
            .ok_or(TestError::Missing("the sandbox of an admitted session"))
    }

    /// Starts `role` below `parent` with its whole sandbox, like a hand-off.
    fn start(&self, role: &str, parent: &SessionId) -> Result<SessionId, String> {
        let sandbox = self
            .spawner
            .child_sandbox(parent)
            .ok_or("no parent sandbox")?;
        self.spawner
            .admit(role, spawn_input(parent.clone()), sandbox, None)
            .map_err(|error| error.message)
    }

    /// Reviews a call of the root.
    fn review(&self, call: &ToolCallId, arguments: &Value) -> Result<String, String> {
        self.spawner.review_grant(&self.root, call, arguments)
    }

    /// Reviews a call, lets the user agree and activates it.
    fn give(&self, arguments: &Value) -> Result<GrantSummary, String> {
        let call = ToolCallId::new();
        self.review(&call, arguments)?;
        self.spawner
            .note_grant_answer(&self.root, &call, GrantAnswer::Approved);
        self.spawner
            .activate_grant(&self.root, &call)
            .map_err(|error| error.message)
    }

    /// `executor` with `shell.exec` for `coding`, `uses` times.
    fn give_executor(&self, uses: u32) -> TestResult<GrantSummary> {
        self.give(&json!({
            "run": self.coding.as_str(),
            "targets": ["executor"],
            "tools": ["shell.exec"],
            "uses": uses,
            "reason": "reproduce the build error",
        }))
        .map_err(TestError::Unexpected)
    }

    fn view(&self, session: &SessionId) -> GrantView {
        self.spawner.grant_view(session)
    }

    fn offered(&self, caller: &SessionId) -> TestResult<Vec<String>> {
        self.spawner
            .delegation_targets_for(caller, false)
            .map(|targets| targets.names())
            .map_err(|error| TestError::Unexpected(error.to_string()))
    }

    fn offers(&self, target: &str) -> TestResult<bool> {
        Ok(self
            .offered(&self.coding)?
            .iter()
            .any(|name| name == target))
    }

    /// Which of [`TOOLS`] the session itself may call.
    fn enabled(&self, session: &SessionId) -> TestResult<Vec<&'static str>> {
        let manager = self
            .spawner
            .manager
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let session = manager
            .get(session)
            .map_err(ctx("the session is manager-owned"))?;
        Ok(TOOLS
            .iter()
            .copied()
            .filter(|name| session.activation().is_tool_enabled(&ToolName::new(*name)))
            .collect())
    }

    /// Takes the session of `coding` out of the manager, like its own running
    /// turn does.
    fn check_out_coding(&self) -> TestResult<AgentSession> {
        let mut manager = self
            .spawner
            .manager
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let session = manager
            .remove(&self.coding)
            .ok_or(TestError::Missing("the coding session"))?;
        self.spawner.check_out(&self.coding, &session);
        Ok(session)
    }

    /// Reports `target` as refused by the target list, without saying why,
    /// like the turn loop of `coding`.
    fn record_refused(&self, call: Option<&ToolCallId>, target: &str) -> Option<String> {
        self.spawner.record_missing_rights(
            &self.coding,
            call,
            MissingRights {
                target: target.to_owned(),
                ..MissingRights::default()
            },
        )
    }

    /// Lets a start of `executor` be refused.
    ///
    /// # Returns
    /// The id of the open request that leaves.
    fn refused_executor(&self) -> TestResult<String> {
        refusal(self.start("executor", &self.coding))?;
        first(self.view(&self.root).requests).map(|request| request.id)
    }

    /// Whether the only open request is asked for.
    fn asked(&self) -> TestResult<bool> {
        first(self.view(&self.root).requests).map(|request| request.asked)
    }

    /// Runs `coding` with `limit_ms` of time.
    async fn run_coding(&self, limit_ms: u64) -> Result<ChildRunResult, ChildRunError> {
        self.spawner
            .run_child_with_budget(
                &self.coding,
                &InMemoryStateStore::new(),
                None,
                TurnInput::user("work"),
                AgentBudget {
                    max_wall_time_ms: Some(limit_ms),
                    ..AgentBudget::default()
                },
            )
            .await
    }

    fn status(&self, child: &SessionId) -> TestResult<ChildStatus> {
        self.spawner
            .child_record(child)
            .map(|record| record.status)
            .ok_or(TestError::Missing("child record"))
    }
}

fn refusal<T: std::fmt::Debug>(result: Result<T, String>) -> TestResult<String> {
    match result {
        Err(message) => Ok(message),
        Ok(value) => Err(TestError::Unexpected(format!("not refused: {value:?}"))),
    }
}

fn started(result: Result<SessionId, String>) -> TestResult<SessionId> {
    result.map_err(TestError::Unexpected)
}

fn first(requests: Vec<RightRequest>) -> TestResult<RightRequest> {
    requests
        .into_iter()
        .next()
        .ok_or(TestError::Missing("a recorded request"))
}

// ── What a grant adds ──────────────────────────────────────────────────────

/// Without the grant the worker is neither shown nor admitted, with it both,
/// and the orchestrator itself stays as it was.
#[test]
fn a_grant_shows_and_admits_the_worker_and_leaves_the_orchestrator_alone() -> TestResult {
    let tree = tree()?;
    let before = (
        tree.enabled(&tree.coding)?,
        tree.sandbox_of(&tree.coding)?,
        tree.offered(&tree.coding)?,
    );
    assert_eq!(refusal(tree.start("executor", &tree.coding))?, NOT_GRANTED);
    assert!(!tree.offers("executor")?);

    tree.give_executor(1)?;
    assert!(tree.offers("executor")?);
    let worker = started(tree.start("executor", &tree.coding))?;

    assert_eq!(tree.enabled(&worker)?, ["fs.read", "shell.exec"]);
    let after = (
        tree.enabled(&tree.coding)?,
        tree.sandbox_of(&tree.coding)?,
        tree.offered(&tree.coding)?,
    );
    assert_eq!(after, before, "the only use is spent");
    assert_eq!(refusal(tree.start("executor", &tree.coding))?, NOT_GRANTED);
    Ok(())
}

/// The same while the orchestrator's own turn runs and its session is checked
/// out of the manager.
#[test]
fn a_running_orchestrator_uses_its_grant() -> TestResult {
    let tree = tree()?;
    tree.give_executor(1)?;
    let sandbox = tree.sandbox_of(&tree.coding)?;
    let _running = tree.check_out_coding()?;

    assert!(tree.offers("executor")?);
    let worker = tree
        .spawner
        .admit("executor", spawn_input(tree.coding.clone()), sandbox, None)
        .map_err(ctx("the worker starts"))?;
    assert_eq!(tree.enabled(&worker)?, ["fs.read", "shell.exec"]);
    Ok(())
}

/// The worker gets the one missing permission and nothing else; the sandbox
/// of the orchestrator and a narrower request stay as they are.
#[test]
fn a_grant_widens_the_worker_sandbox_by_the_granted_permission_only() -> TestResult {
    let tree = tree()?;
    let grant = tree.give_executor(2)?;
    assert_eq!(
        grant.permissions,
        BTreeSet::from([Permission::ExecuteProcess])
    );
    let own = tree.sandbox_of(&tree.coding)?;
    let worker = started(tree.start("executor", &tree.coding))?;
    let sandbox = tree.sandbox_of(&worker)?;
    assert_eq!(
        sandbox.permissions(),
        &PermissionSet::from_policy([Permission::ReadWorkspace, Permission::ExecuteProcess])
    );
    assert_eq!(sandbox.network_scope(), own.network_scope());
    assert_eq!(tree.sandbox_of(&tree.coding)?, own);

    let narrow = own.restrict(&PermissionRequest::from_permissions([]));
    let narrowed = tree
        .spawner
        .admit(
            "executor",
            spawn_input(tree.coding.clone()),
            narrow.clone(),
            None,
        )
        .map_err(ctx("the narrow worker starts"))?;
    assert_eq!(tree.sandbox_of(&narrowed)?, narrow);
    assert!(!tree.enabled(&narrowed)?.contains(&"shell.exec"));
    Ok(())
}

/// A tool reaches only workers whose definition admits it, and a start it
/// does not help uses nothing.
#[test]
fn the_definition_of_the_worker_still_limits_a_grant() -> TestResult {
    let tree = tree()?;
    let message = refusal(tree.give(&json!({
        "run": tree.coding.as_str(),
        "tools": ["shell.exec"],
        "workers": ["reader"],
        "reason": "x",
    })))?;
    assert!(message.contains("no worker in scope"), "{message}");

    let grant = tree
        .give(&json!({
            "run": tree.coding.as_str(),
            "tools": ["shell.exec"],
            "workers": ["reader", "builder"],
            "reason": "x",
        }))
        .map_err(TestError::Unexpected)?;
    let reader = started(tree.start("reader", &tree.coding))?;
    assert_eq!(tree.enabled(&reader)?, ["fs.read"]);
    assert_eq!(tree.view(&tree.coding).rights, vec![grant]);
    let builder = started(tree.start("builder", &tree.coding))?;
    assert_eq!(tree.enabled(&builder)?, ["fs.read", "shell.exec"]);
    Ok(())
}

/// Work that outlives a grant is taken out, and a worker that cannot do
/// without it is refused with that reason.
#[test]
fn a_worker_with_a_grant_never_starts_detached_work() -> TestResult {
    let tree = tree()?;
    let message = refusal(tree.give(&json!({
        "run": tree.coding.as_str(),
        "targets": ["jobber"],
        "reason": "x",
    })))?;
    assert!(message.contains("it needs job.start"), "{message}");
    refusal(tree.give(&json!({
        "run": tree.coding.as_str(),
        "tools": ["job.start"],
        "reason": "x",
    })))?;

    // An omitted worker list is frozen before approval. Runner is ineligible.
    tree.give(&json!({
        "run": tree.coding.as_str(),
        "tools": ["shell.exec"],
        "reason": "x",
    }))
    .map_err(TestError::Unexpected)?;
    let snapshot = tree.view(&tree.root);
    let scope = &snapshot.rights.first().ok_or(TestError::Missing("worker grant"))?.workers;
    assert!(scope.contains("builder"));
    assert!(!scope.contains("runner"));
    let message = refusal(tree.start("runner", &tree.coding))?;
    assert!(message.contains("it needs job.start"), "{message}");
    let targets = tree
        .spawner
        .delegation_targets_for(&tree.coding, false)
        .map_err(|error| TestError::Unexpected(error.to_string()))?;
    assert!(
        targets
            .unsuitable
            .iter()
            .any(|target| target.name == "runner" && target.reason.contains("it needs job.start"))
    );
    let builder = started(tree.start("builder", &tree.coding))?;
    assert_eq!(tree.enabled(&builder)?, ["fs.read", "shell.exec"]);
    Ok(())
}

#[test]
fn cancelled_intermediate_orchestrator_breaks_approval_path() -> TestResult {
    let tree = tree()?;
    let call = ToolCallId::new();
    let args = json!({
        "run": tree.coding.as_str(), "targets": ["executor"],
        "tools": ["shell.exec"], "uses": 1, "reason": "verify change",
    });
    tree.review(&call, &args).map_err(TestError::Unexpected)?;
    tree.spawner.note_grant_answer(&tree.root, &call, GrantAnswer::Approved);
    tree.spawner.child_cancel_token(&tree.top)
        .ok_or(TestError::Missing("transit token"))?
        .cancel(harw_types::cancel::CancelReason::Budget);
    assert!(tree.spawner.activate_grant(&tree.root, &call).is_err());
    assert!(tree.view(&tree.coding).rights.is_empty());
    Ok(())
}

/// An orchestrator on the way sees the right but cannot use it.
#[test]
fn a_right_in_transit_is_visible_and_useless() -> TestResult {
    let tree = tree()?;
    let grant = tree.give_executor(1)?;
    let passing = tree.view(&tree.top).rights;
    assert_eq!(passing.len(), 1);
    assert!(
        passing
            .iter()
            .all(|right| right.in_transit && right.id == grant.id)
    );
    assert!(!tree.offered(&tree.top)?.contains(&"executor".to_owned()));
    assert_eq!(refusal(tree.start("executor", &tree.top))?, NOT_GRANTED);
    assert_eq!(tree.view(&tree.root).rights, vec![grant.clone()]);
    assert_eq!(tree.view(&tree.coding).rights, vec![grant]);
    assert_eq!(tree.view(&SessionId::new()), GrantView::default());
    Ok(())
}

/// In plan mode a grant offers a worker that only reads and holds back one
/// that does not.
#[test]
fn plan_mode_offers_only_reading_workers() -> TestResult {
    let tree = tree()?;
    tree.spawner.live_mode().publish(InteractionMode::Plan);
    tree.give(&json!({
        "run": tree.coding.as_str(),
        "targets": ["executor", "scout"],
        "reason": "x",
    }))
    .map_err(TestError::Unexpected)?;
    let targets = tree
        .spawner
        .delegation_targets_for(&tree.coding, false)
        .map_err(|error| TestError::Unexpected(error.to_string()))?;
    assert!(targets.names().contains(&"scout".to_owned()));
    assert!(!targets.names().contains(&"executor".to_owned()));
    assert!(
        targets
            .withheld_by_plan_mode
            .iter()
            .any(|target| target.name == "executor")
    );
    refusal(tree.start("executor", &tree.coding))?;
    started(tree.start("scout", &tree.coding))?;
    Ok(())
}

// ── What may be granted ────────────────────────────────────────────────────

/// Nothing the user interface can neither use nor have used is granted, and
/// full mode makes no exception.
#[test]
fn only_what_the_root_holds_can_be_granted_also_in_full_mode() -> TestResult {
    let usual = Setup::default();
    let denied = Setup {
        denied: &["shell.exec"],
        ..Setup::default()
    };
    let unstated = Setup {
        root_tools: None,
        ..Setup::default()
    };
    for (setup, tool) in [
        (&usual, "fs.write"),
        (&usual, "mystery.tool"),
        (&usual, "process.kill"),
        (&denied, "shell.exec"),
        (&unstated, "shell.exec"),
    ] {
        let tree = grown(setup)?;
        tree.mode.set(ApprovalMode::FullAccess);
        let message = refusal(tree.give(&json!({
            "run": tree.coding.as_str(),
            "targets": ["executor"],
            "tools": [tool],
            "reason": "x",
        })))?;
        assert!(message.contains("cannot be granted"), "{tool}: {message}");
        assert_eq!(tree.view(&tree.root), GrantView::default());
    }
    Ok(())
}

/// Hosts must be reachable for the root and of use to the worker.
#[test]
fn a_host_needs_the_root_and_the_network_permission() -> TestResult {
    let tree = tree()?;
    for host in ["evil.example.net", "docs.example.org"] {
        refusal(tree.give(&json!({
            "run": tree.coding.as_str(),
            "targets": ["executor"],
            "hosts": [host],
            "reason": "x",
        })))?;
    }
    Ok(())
}

/// Only the user interface gives, only its own orchestrators receive, and a
/// foreign run looks like an unknown one.
#[test]
fn a_grant_goes_from_the_root_to_its_own_orchestrator() -> TestResult {
    let tree = tree()?;
    let reader = started(tree.start("reader", &tree.coding))?;
    let arguments =
        |run: &SessionId| json!({"run": run.as_str(), "targets": ["executor"], "reason": "x"});
    let call = ToolCallId::new();
    let unknown = refusal(tree.review(&call, &arguments(&SessionId::new())))?;
    assert_eq!(
        refusal(
            tree.spawner
                .review_grant(&tree.top, &call, &arguments(&tree.root))
        )?,
        unknown
    );
    assert_eq!(
        refusal(
            tree.spawner
                .review_grant(&tree.top, &call, &arguments(&tree.coding))
        )?,
        unknown,
        "an orchestrator gives nothing"
    );
    refusal(tree.review(&call, &arguments(&reader)))?;

    // An unknown, a hidden and an unfit worker read the same.
    let mut texts = BTreeSet::new();
    for worker in ["ghost", "scout", "coding"] {
        texts.insert(
            refusal(tree.review(
                &call,
                &json!({
                    "run": tree.coding.as_str(),
                    "tools": ["shell.exec"],
                    "workers": [worker],
                    "reason": "x",
                }),
            ))?
            .replace(worker, "NAME"),
        );
    }
    assert_eq!(texts.len(), 1, "{texts:?}");

    // What the orchestrator already holds is not asked for again.
    refusal(tree.review(
        &call,
        &json!({"run": tree.coding.as_str(), "targets": ["reader"], "reason": "x"}),
    ))?;
    Ok(())
}

/// A hosted root without a definition is the assistant the user talks to. One
/// with a definition gets its workers from there and gives nothing.
#[test]
fn a_hosted_root_gives_only_without_a_definition() -> TestResult {
    let tree = grown(&Setup {
        hosted: Some(HostedRoot::Undefined),
        ..Setup::default()
    })?;
    refusal(tree.start("executor", &tree.coding))?;
    tree.give_executor(1)?;
    let executor = started(tree.start("executor", &tree.coding))?;
    assert_eq!(tree.enabled(&executor)?, ["fs.read", "shell.exec"]);

    let tree = grown(&Setup {
        hosted: Some(HostedRoot::Defined),
        ..Setup::default()
    })?;
    let message = refusal(tree.give(&json!({
        "run": tree.coding.as_str(),
        "targets": ["executor"],
        "reason": "x",
    })))?;
    assert_eq!(
        message,
        "only the root assistant can give a temporary right"
    );
    Ok(())
}

/// The request of a worker that is not granted names no tool. The question
/// still tells the user which tools it cannot start without.
#[test]
fn a_requested_worker_brings_the_tools_it_requires() -> TestResult {
    let tree = grown(&Setup {
        demanding: true,
        ..Setup::default()
    })?;
    let request = tree.refused_executor()?;
    let arguments = json!({"request_id": request, "reason": "x"});
    let call = ToolCallId::new();
    let question = tree
        .review(&call, &arguments)
        .map_err(TestError::Unexpected)?;
    assert!(question.contains("shell.exec"), "{question}");
    tree.give(&arguments).map_err(TestError::Unexpected)?;
    let executor = started(tree.start("executor", &tree.coding))?;
    assert!(tree.enabled(&executor)?.contains(&"shell.exec"));
    Ok(())
}

/// An approval counts once and for its own call in every mode.
#[test]
fn full_mode_never_substitutes_for_approval_of_this_grant() -> TestResult {
    let tree = tree()?;
    let arguments = json!({
        "run": tree.coding.as_str(),
        "targets": ["executor"],
        "reason": "x",
    });
    let review = |answer: Option<GrantAnswer>| -> TestResult<ToolCallId> {
        let call = ToolCallId::new();
        tree.review(&call, &arguments)
            .map_err(TestError::Unexpected)?;
        if let Some(answer) = answer {
            tree.spawner.note_grant_answer(&tree.root, &call, answer);
        }
        Ok(call)
    };
    let activate = |call: &ToolCallId| {
        tree.spawner
            .activate_grant(&tree.root, call)
            .map_err(|error| error.message)
    };

    refusal(activate(&ToolCallId::new()))?;
    for answer in [
        None,
        Some(GrantAnswer::Rejected),
        Some(GrantAnswer::TimedOut),
    ] {
        refusal(activate(&review(answer)?))?;
    }
    let approved = review(Some(GrantAnswer::Approved))?;
    activate(&approved).map_err(TestError::Unexpected)?;
    refusal(activate(&approved))?;

    // Full mode when it was reviewed, but not any more.
    tree.mode.set(ApprovalMode::FullAccess);
    let left = review(None)?;
    tree.mode.set(ApprovalMode::AlwaysAsk);
    refusal(activate(&left))?;
    tree.mode.set(ApprovalMode::FullAccess);
    refusal(activate(&left))?;
    refusal(activate(&review(None)?))?;
    assert_eq!(tree.view(&tree.root).rights.len(), 1);
    activate(&review(Some(GrantAnswer::Approved))?).map_err(TestError::Unexpected)?;
    assert_eq!(tree.view(&tree.root).rights.len(), 2);
    Ok(())
}

// ── When it is over ────────────────────────────────────────────────────────

#[test]
fn a_grant_ends_with_its_time_and_with_the_run_of_its_receiver() -> TestResult {
    let tree = tree()?;
    tree.give_executor(2)?;
    let late = Instant::now() + Duration::from_secs(16 * 60);
    assert!(
        tree.spawner
            .grants
            .opened_targets(&tree.root, &tree.coding, late)
            .is_empty()
    );
    assert_eq!(refusal(tree.start("executor", &tree.coding))?, NOT_GRANTED);

    tree.give(&json!({
        "run": tree.coding.as_str(),
        "targets": ["executor"],
        "until_run_ends": true,
        "reason": "x",
    }))
    .map_err(TestError::Unexpected)?;
    assert!(tree.offers("executor")?);
    tree.spawner
        .set_status(&tree.coding, ChildStatus::Completed);
    assert!(tree.view(&tree.root).rights.is_empty());
    refusal(tree.give(&json!({
        "run": tree.coding.as_str(),
        "targets": ["executor"],
        "reason": "x",
    })))?;
    Ok(())
}

/// However the run of the receiver ends, a worker that got its right from it
/// stops as well, also in the background with a cancel token of its own. A
/// worker started without a grant is left to the usual rules.
#[test]
fn a_worker_with_a_grant_does_not_outlive_the_run_of_the_receiver() -> TestResult {
    let ends: [(&str, fn(&Tree)); 4] = [
        ("completed", |tree| {
            tree.spawner
                .set_status(&tree.coding, ChildStatus::Completed);
        }),
        ("failed", |tree| {
            tree.spawner.set_status(&tree.coding, ChildStatus::Failed);
        }),
        ("cancelled", |tree| {
            tree.spawner.request_cancellation(&tree.coding);
        }),
        ("released", |tree| tree.spawner.close_child(&tree.coding)),
    ];
    for (name, end) in ends {
        let tree = tree()?;
        tree.give(&json!({
            "run": tree.coding.as_str(),
            "targets": ["executor"],
            "until_run_ends": true,
            "reason": "x",
        }))
        .map_err(TestError::Unexpected)?;
        let executor = started(tree.start("executor", &tree.coding))?;
        let reader = started(tree.start("reader", &tree.coding))?;
        for worker in [&executor, &reader] {
            assert!(tree.spawner.detach_cancel_token(worker), "{name}");
            tree.spawner
                .mark_running(worker)
                .map_err(ctx("the worker runs"))?;
        }
        let stopped = |worker: &SessionId| {
            tree.spawner
                .child_cancel_token(worker)
                .map(|token| token.is_cancelled())
        };

        end(&tree);
        assert_eq!(stopped(&executor), Some(true), "{name}");
        assert_eq!(stopped(&reader), Some(false), "{name}");
        assert!(tree.view(&tree.root).rights.is_empty(), "{name}");
    }
    Ok(())
}

/// The worker cannot get more time than its grant has left.
#[test]
fn a_worker_runs_no_longer_than_its_grant() -> TestResult {
    let tree = tree()?;
    tree.give_executor(1)?;
    let worker = started(tree.start("executor", &tree.coding))?;
    let record = tree
        .spawner
        .child_record(&worker)
        .ok_or(TestError::Missing("child record"))?;
    let limit = record
        .budget
        .max_wall_time_ms
        .ok_or(TestError::Missing("a time limit"))?;
    assert!(limit <= 15 * 60 * 1000, "{limit}");

    let generous = AgentBudget {
        max_wall_time_ms: Some(u64::MAX),
        ..AgentBudget::default()
    };
    let input = TurnInput::user("work");
    let (_guard, budget) = tree
        .spawner
        .begin_live_run(&worker, &input.control, generous, 0, 0)
        .map_err(ctx("the run begins"))?;
    assert!(
        budget
            .max_wall_time_ms
            .is_some_and(|limit| limit <= 15 * 60 * 1000)
    );
    Ok(())
}

/// A start that fails, before or right after the admission, costs nothing.
#[test]
fn a_failed_start_gives_its_use_back() -> TestResult {
    let tree = tree()?;
    tree.give_executor(1)?;
    let uses = || {
        tree.view(&tree.coding)
            .rights
            .first()
            .and_then(|right| right.uses_left)
    };

    // The sandbox check comes after the use was taken.
    let wide = test_sandbox(PermissionSet::from_policy([
        Permission::ReadWorkspace,
        Permission::ManagePlugins,
    ]))?;
    tree.spawner
        .admit("executor", spawn_input(tree.coding.clone()), wide, None)
        .err()
        .ok_or(TestError::Missing("a sandbox refusal"))?;
    assert_eq!(uses(), Some(1));

    let worker = started(tree.start("executor", &tree.coding))?;
    assert_eq!(uses(), Some(0));
    let seed = ContinuationSeed {
        of: SessionId::new(),
        origin: SessionId::new(),
        parent: tree.coding.clone(),
        role: "reader".to_owned(),
        sandbox: None,
        handoff: String::new(),
        end: PredecessorEnd::BudgetExhausted,
    };
    tree.spawner
        .bind_requested_continuation(worker.clone(), Some(&seed))
        .err()
        .ok_or(TestError::Missing("a refused continuation"))?;
    assert!(tree.spawner.child_record(&worker).is_none());
    assert_eq!(uses(), Some(1));
    Ok(())
}

/// After a run the use is spent, also for the next start of the same worker.
#[tokio::test]
async fn a_later_start_does_not_inherit_the_grant() -> TestResult {
    let tree = tree()?;
    tree.give_executor(1)?;
    let worker = started(tree.start("executor", &tree.coding))?;
    tree.spawner
        .run_child(&worker, &InMemoryStateStore::new(), TurnInput::user("work"))
        .await
        .map_err(ctx("the worker runs"))?;
    tree.spawner
        .release_child(&worker)
        .map_err(ctx("the worker is released"))?;
    assert!(tree.view(&tree.coding).rights.is_empty());
    assert_eq!(refusal(tree.start("executor", &tree.coding))?, NOT_GRANTED);
    Ok(())
}

/// A recovered orchestrator starts without the grants of its earlier run.
#[tokio::test]
async fn a_recovered_orchestrator_has_no_grant() -> TestResult {
    let tree = tree()?;
    tree.spawner
        .release_child(&tree.coding)
        .map_err(ctx("the child orchestrator is released"))?;
    tree.give(&json!({
        "run": tree.top.as_str(),
        "targets": ["executor"],
        "until_run_ends": true,
        "reason": "x",
    }))
    .map_err(TestError::Unexpected)?;
    assert!(tree.offered(&tree.top)?.contains(&"executor".to_owned()));

    let recovery = tree
        .spawner
        .child_recovery_view(&tree.top)
        .ok_or(TestError::Missing("recovery view"))?;
    tree.spawner
        .release_child(&tree.top)
        .map_err(ctx("the root orchestrator is released"))?;
    let recovered = tree
        .spawner
        .recover_root_child(&recovery, &InMemoryStateStore::new())
        .await
        .map_err(ctx("the root orchestrator is recovered"))?;
    assert_eq!(recovered.child, tree.top);
    assert_eq!(tree.view(&tree.top), GrantView::default());
    assert!(!tree.offered(&tree.top)?.contains(&"executor".to_owned()));
    Ok(())
}

#[test]
fn two_parallel_starts_share_one_use() -> TestResult {
    let tree = tree()?;
    tree.give_executor(1)?;
    let results: Vec<Result<SessionId, String>> = std::thread::scope(|scope| {
        let starts: Vec<_> = (0..2)
            .map(|_| scope.spawn(|| tree.start("executor", &tree.coding)))
            .collect();
        starts
            .into_iter()
            .map(|start| {
                start
                    .join()
                    .unwrap_or_else(|_| Err("the start panicked".to_owned()))
            })
            .collect()
    });
    let refused: Vec<&String> = results
        .iter()
        .filter_map(|result| result.as_ref().err())
        .collect();
    assert_eq!(refused, [NOT_GRANTED]);
    Ok(())
}

/// Taking a grant back stops its worker and what runs below it, and nothing
/// else.
#[test]
fn a_revocation_cancels_only_the_workers_of_that_grant() -> TestResult {
    let tree = tree()?;
    let grant = tree.give_executor(2)?;
    let other = tree
        .give(&json!({
            "run": tree.coding.as_str(),
            "targets": ["scout"],
            "reason": "x",
        }))
        .map_err(TestError::Unexpected)?;
    let executor = started(tree.start("executor", &tree.coding))?;
    let scout = started(tree.start("scout", &tree.coding))?;
    let reader = started(tree.start("reader", &tree.coding))?;
    // Workers start nothing themselves; the record stands for any later
    // descendant.
    let below = SessionId::new();
    {
        let mut active = tree
            .spawner
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut record = active
            .get(reader.as_str())
            .cloned()
            .ok_or(TestError::Missing("child record"))?;
        record.child = below.clone();
        record.parent = executor.clone();
        active.insert(below.as_str().to_owned(), record);
    }
    tree.spawner
        .cancellations
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(below.as_str().to_owned(), CancelToken::new());

    let revoke = |giver: &SessionId, id: &str| {
        tree.spawner
            .revoke_grant(giver, id, Some("not needed any more"))
            .map_err(|error| error.message)
    };
    let unknown = refusal(revoke(&tree.root, "no-such-id"))?;
    assert_eq!(refusal(revoke(&tree.coding, &grant.id))?, unknown);

    let ended = revoke(&tree.root, &grant.id).map_err(TestError::Unexpected)?;
    assert_eq!(ended.id, grant.id);
    assert_eq!(ended.cancelled, vec![executor.clone()]);
    assert_eq!(tree.status(&executor)?, ChildStatus::Cancelled);
    assert_eq!(tree.status(&below)?, ChildStatus::Cancelled);
    for alive in [&scout, &reader, &tree.coding] {
        assert_eq!(tree.status(alive)?, ChildStatus::Admitted);
    }
    assert_eq!(refusal(tree.start("executor", &tree.coding))?, NOT_GRANTED);
    assert_eq!(refusal(revoke(&tree.root, &grant.id))?, unknown);
    assert_eq!(
        tree.view(&tree.root)
            .rights
            .iter()
            .map(|right| right.id.as_str())
            .collect::<Vec<_>>(),
        [other.id.as_str()]
    );
    assert_eq!(
        tree.spawner.comms.pending_results(&tree.coding).len(),
        1,
        "one notice for the one stopped worker"
    );
    Ok(())
}

/// The rights for a backend contain the grants of this worker while they are
/// in force, and no others.
#[test]
fn backend_rights_follow_the_grants_of_the_worker() -> TestResult {
    let tree = tree()?;
    let grant = tree.give_executor(1)?;
    let builder = started(tree.start("builder", &tree.coding))?;
    let executor = started(tree.start("executor", &tree.coding))?;

    assert_eq!(
        tree.spawner.backend_rights(&executor, &tree.top),
        crate::child_backend::ChildBackendRights::default()
    );
    let rights = tree.spawner.backend_rights(&executor, &tree.coding);
    assert!(rights.tools.contains("shell.exec"));
    assert!(rights.shell);
    assert!(!rights.onward_write);
    assert!(!rights.onward_edit);
    assert!(!rights.onward_process);
    assert!(!rights.write);
    let sibling = tree.spawner.backend_rights(&builder, &tree.coding);
    assert!(!sibling.tools.contains("shell.exec"));
    assert!(!sibling.shell);

    tree.spawner
        .revoke_grant(&tree.root, &grant.id, None)
        .map_err(ctx("the grant is taken back"))?;
    let rights = tree.spawner.backend_rights(&executor, &tree.coding);
    assert!(!rights.tools.contains("shell.exec"));
    assert!(!rights.shell);
    Ok(())
}

// ── Missing rights ─────────────────────────────────────────────────────────

/// A hidden worker and a name nobody knows give the same answer and the same
/// kind of record.
#[test]
fn a_hidden_and_an_unknown_target_are_told_apart_nowhere() -> TestResult {
    let tree = tree()?;
    for target in ["executor", "ghost"] {
        assert_eq!(refusal(tree.start(target, &tree.coding))?, NOT_GRANTED);
        let request = tree
            .view(&tree.coding)
            .requests
            .pop()
            .ok_or(TestError::Missing("a recorded request"))?;
        assert_eq!(
            request.missing,
            MissingRights {
                target: target.to_owned(),
                target_not_granted: true,
                ..MissingRights::default()
            }
        );
        assert_eq!(request.session, tree.coding);
        assert_eq!(request.role, "coding");
        assert_eq!(request.child, None);
        assert_eq!(request.state, RightRequestState::Open);
        assert!(!request.asked);
    }
    // The root keeps the plain text and leaves no record.
    let message = refusal(
        tree.spawner
            .admit(
                "ghost",
                spawn_input(tree.root.clone()),
                tree.sandbox_of(&tree.top)?,
                None,
            )
            .map_err(|error| error.message),
    )?;
    assert!(message.contains("not registered"), "{message}");
    assert_eq!(tree.view(&tree.root).requests.len(), 2);
    Ok(())
}

/// A worker that started without a tool names it; the request can be asked
/// for, granted from its record and is closed then.
#[test]
fn a_lost_tool_becomes_a_request_that_can_be_granted() -> TestResult {
    let tree = tree()?;
    let builder = started(tree.start("builder", &tree.coding))?;
    let request = first(tree.view(&tree.coding).requests)?;
    assert_eq!(request.child, Some(builder));
    // `job.start` is lost as well, but can never be granted.
    assert_eq!(
        request.missing.tools,
        BTreeSet::from(["fs.write".to_owned(), "shell.exec".to_owned()])
    );
    assert!(!request.missing.target_not_granted);

    let ask = |session: &SessionId| tree.spawner.ask_right_request(session, &request.id);
    assert!(ask(&tree.top).is_err());
    ask(&tree.coding).map_err(ctx("the own request is asked for"))?;
    assert!(first(tree.view(&tree.root).requests)?.asked);

    let grant = tree
        .give(&json!({
            "request_id": request.id,
            "tools": ["shell.exec"],
            "reason": "x",
        }))
        .map_err(TestError::Unexpected)?;
    assert_eq!(grant.workers, BTreeSet::from(["builder".to_owned()]));
    assert!(tree.view(&tree.root).requests.is_empty());
    assert_eq!(
        first(tree.view(&tree.coding).requests)?.state,
        RightRequestState::Granted
    );
    let builder = started(tree.start("builder", &tree.coding))?;
    assert_eq!(tree.enabled(&builder)?, ["fs.read", "shell.exec"]);
    Ok(())
}

#[test]
fn requests_are_deduplicated_bounded_and_expire_unless_asked_about() -> TestResult {
    let tree = tree()?;
    let id = |target: &str| -> TestResult<String> {
        refusal(tree.start(target, &tree.coding))?;
        tree.view(&tree.coding)
            .requests
            .into_iter()
            .find(|request| request.missing.target == target)
            .map(|request| request.id)
            .ok_or(TestError::Missing("a recorded request"))
    };
    let executor = id("executor")?;
    assert_eq!(id("executor")?, executor);
    assert_eq!(tree.view(&tree.coding).requests.len(), 1);

    let call = ToolCallId::new();
    tree.review(&call, &json!({"request_id": executor, "reason": "x"}))
        .map_err(TestError::Unexpected)?;
    for index in 0..20 {
        id(&format!("ghost-{index}"))?;
    }
    let kept = tree.view(&tree.coding).requests;
    assert_eq!(kept.len(), 8);
    assert!(kept.iter().any(|request| request.id == executor));

    let late = Instant::now() + Duration::from_secs(11 * 60);
    let open = tree.spawner.grants.open_requests(late);
    assert_eq!(
        open.iter()
            .map(|request| request.id.as_str())
            .collect::<Vec<_>>(),
        [executor.as_str()],
        "the question about it is still open"
    );

    // A refusal closes it; a second one finds nothing.
    tree.spawner
        .note_grant_answer(&tree.root, &call, GrantAnswer::Rejected);
    assert!(
        tree.spawner
            .revoke_grant(&tree.root, &executor, None)
            .is_err()
    );
    Ok(())
}

#[test]
fn the_root_refuses_an_open_request_by_its_id() -> TestResult {
    let tree = tree()?;
    refusal(tree.start("executor", &tree.coding))?;
    let request = first(tree.view(&tree.root).requests)?;
    assert!(
        tree.spawner
            .revoke_grant(&tree.top, &request.id, None)
            .is_err()
    );
    let ended = tree
        .spawner
        .revoke_grant(&tree.root, &request.id, None)
        .map_err(ctx("the request is refused"))?;
    assert!(ended.cancelled.is_empty());
    assert_eq!(
        first(tree.view(&tree.coding).requests)?.state,
        RightRequestState::Refused
    );
    Ok(())
}

/// A target the list shows as unsuitable is refused before the admission. That
/// leaves the same record as a refused start, and granting it helps.
#[test]
fn an_offered_but_unsuitable_target_gets_a_request() -> TestResult {
    let tree = tree()?;
    let targets = tree
        .spawner
        .delegation_targets_for(&tree.coding, false)
        .map_err(|error| TestError::Unexpected(error.to_string()))?;
    assert!(
        targets
            .unsuitable
            .iter()
            .any(|target| target.name == "tester")
    );
    let call = ToolCallId::new();
    let id = tree
        .record_refused(Some(&call), "tester")
        .ok_or(TestError::Missing("a request id"))?;
    let requests = tree.view(&tree.coding).requests;
    assert_eq!(requests.len(), 1);
    let request = first(requests)?;
    assert_eq!(request.id, id);
    assert_eq!(request.call_id, Some(call));
    assert_eq!(
        request.missing,
        MissingRights {
            target: "tester".to_owned(),
            target_not_granted: false,
            tools: BTreeSet::from(["shell.exec".to_owned()]),
            permissions: BTreeSet::from([Permission::ExecuteProcess]),
        }
    );

    refusal(tree.start("tester", &tree.coding))?;
    let requests = tree.view(&tree.coding).requests;
    assert_eq!(requests.len(), 1);
    assert_eq!(first(requests)?.id, id);

    tree.give(&json!({"request_id": id, "reason": "x"}))
        .map_err(TestError::Unexpected)?;
    let tester = started(tree.start("tester", &tree.coding))?;
    assert_eq!(tree.enabled(&tester)?, ["fs.read", "shell.exec"]);
    Ok(())
}

/// The refusal happens during the orchestrator's own turn, while its session
/// is checked out of the manager.
#[test]
fn a_running_orchestrator_gets_the_request_of_an_unsuitable_target() -> TestResult {
    let tree = tree()?;
    let _running = tree.check_out_coding()?;
    let id = tree.record_refused(Some(&ToolCallId::new()), "tester");
    assert!(id.is_some());
    assert_eq!(Some(first(tree.view(&tree.coding).requests)?.id), id);
    Ok(())
}

/// A bare name is recorded only for a target the list names as unsuitable:
/// otherwise the record would tell what a hidden worker needs.
#[test]
fn a_bare_target_name_reveals_and_records_nothing_else() -> TestResult {
    let tree = tree()?;
    let call = ToolCallId::new();
    // Hidden, unknown, beyond every temporary right, and suitable.
    for target in ["executor", "ghost", "runner", "builder"] {
        assert_eq!(tree.record_refused(Some(&call), target), None, "{target}");
    }
    assert_eq!(tree.record_refused(None, "tester"), None);
    assert!(tree.view(&tree.coding).requests.is_empty());
    Ok(())
}

// ── Asking for a right ─────────────────────────────────────────────────────

/// Only the own open request can be sent, and every other id reads the same.
#[test]
fn a_foreign_an_unknown_and_a_closed_request_are_refused_alike() -> TestResult {
    let tree = tree()?;
    let post = |session: &SessionId, id: &str| {
        refusal(
            tree.spawner
                .post_right_request(session, id, "please")
                .map_err(|error| error.message),
        )
    };
    let id = tree.refused_executor()?;
    let foreign = post(&tree.top, &id)?;
    assert_eq!(post(&tree.coding, "no-such-id")?, foreign);
    assert!(!tree.asked()?);
    tree.spawner
        .revoke_grant(&tree.root, &id, None)
        .map_err(ctx("the request is refused"))?;
    assert_eq!(post(&tree.coding, &id)?, foreign);
    assert!(!tree.spawner.comms.has_parent_messages(&tree.root));
    Ok(())
}

/// A message that is not sent leaves the request unasked and displaces
/// nothing; a sent one is sent once.
#[test]
fn a_right_request_reaches_the_root_once_or_not_at_all() -> TestResult {
    let tree = tree()?;
    let id = tree.refused_executor()?;
    let post = |text: &str| {
        tree.spawner
            .post_right_request(&tree.coding, &id, text)
            .map_err(|error| error.message)
    };
    let comms = &tree.spawner.comms;

    refusal(post(&"x".repeat(MESSAGE_MAX_BYTES + 1)))?;
    assert!(!tree.asked()?);

    for _ in 0..PARENT_INBOX_MAX {
        comms
            .post_info(&SessionId::new(), &tree.root, "w", "alt", Instant::now())
            .map_err(TestError::Unexpected)?;
    }
    refusal(post("please"))?;
    assert!(!tree.asked()?);
    let old = comms.take_parent_messages(&tree.root);
    assert_eq!(old.len(), PARENT_INBOX_MAX);
    assert!(old.iter().all(|message| message.text == "alt"));

    for _ in 0..2 {
        assert_eq!(
            post("please").map_err(TestError::Unexpected)?,
            tree.root,
            "the second call is answered without a second message"
        );
        assert!(tree.asked()?);
    }
    let sent = comms.take_parent_messages(&tree.root);
    assert_eq!(sent.len(), 1);
    assert!(sent.iter().all(|message| {
        message.kind == ParentMessageKind::RightRequest
            && message.request_id.as_ref() == Some(&id)
            && message.child == tree.coding
    }));
    Ok(())
}

// ── Waiting for a right ────────────────────────────────────────────────────

/// Only a request the orchestrator asked for holds its run, and only while
/// none of its workers runs. One decided just now still counts, because the
/// turn has not seen the outcome yet.
#[test]
fn only_a_wait_for_an_asked_right_counts() -> TestResult {
    let tree = tree()?;
    let waits = |session: &SessionId| tree.spawner.only_waits_for_right(session);
    let id = tree.refused_executor()?;
    assert!(!waits(&tree.coding), "only recorded");
    tree.spawner
        .ask_right_request(&tree.coding, &id)
        .map_err(ctx("the own request is asked for"))?;
    assert!(waits(&tree.coding));
    assert!(!waits(&tree.top));

    let reader = started(tree.start("reader", &tree.coding))?;
    tree.spawner
        .mark_running(&reader)
        .map_err(ctx("the worker runs"))?;
    assert!(!waits(&tree.coding), "a worker still runs");
    tree.spawner.set_status(&reader, ChildStatus::Completed);
    assert!(waits(&tree.coding));

    tree.spawner
        .revoke_grant(&tree.root, &id, None)
        .map_err(ctx("the request is refused"))?;
    assert!(waits(&tree.coding), "decided, but not seen yet");
    tree.spawner.end_grants_of_run(&tree.coding);
    assert!(!waits(&tree.coding), "dropped");
    Ok(())
}

/// The work is done and only the answer is missing: the end of the time
/// budget ends the question, not the run as failed.
#[tokio::test]
async fn a_wait_for_a_right_ends_normally_with_the_time_budget() -> TestResult {
    let tree = tree()?;
    let id = tree.refused_executor()?;
    tree.spawner
        .ask_right_request(&tree.coding, &id)
        .map_err(ctx("the own request is asked for"))?;
    let run = tree
        .run_coding(200)
        .await
        .map_err(ctx("the run ends normally"))?;
    assert!(
        matches!(run.outcome, TurnOutcome::Completed),
        "{:?}",
        run.outcome
    );
    assert_eq!(tree.status(&tree.coding)?, ChildStatus::Completed);
    assert!(tree.view(&tree.root).requests.is_empty());
    Ok(())
}

/// The root refuses while the turn sleeps between two looks, and the time ends
/// before the next one: the run still ends normally.
#[tokio::test]
async fn a_refusal_just_before_the_end_of_the_time_budget_is_no_failure() -> TestResult {
    let tree = tree()?;
    let id = tree.refused_executor()?;
    tree.spawner
        .ask_right_request(&tree.coding, &id)
        .map_err(ctx("the own request is asked for"))?;
    let refuse = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        tree.spawner.revoke_grant(&tree.root, &id, None)
    };
    let (run, refused) = tokio::join!(tree.run_coding(600), refuse);
    refused.map_err(ctx("the request is refused"))?;
    let run = run.map_err(ctx("the run ends normally"))?;
    assert!(
        matches!(run.outcome, TurnOutcome::Completed),
        "{:?}",
        run.outcome
    );
    assert_eq!(tree.status(&tree.coding)?, ChildStatus::Completed);
    assert!(tree.view(&tree.root).requests.is_empty());
    Ok(())
}

/// A turn that still works is stopped: at once if it only noted a missing
/// right, after the grace time if it asked for one.
#[tokio::test]
async fn a_real_overrun_is_stopped_although_a_right_was_asked_for() -> TestResult {
    let overrun = |ask: bool| async move {
        let tree = grown(&Setup {
            hanging: true,
            ..Setup::default()
        })?;
        let id = tree.refused_executor()?;
        if ask {
            tree.spawner
                .ask_right_request(&tree.coding, &id)
                .map_err(ctx("the own request is asked for"))?;
        }
        let begun = Instant::now();
        let result = tree.run_coding(200).await;
        let taken = begun.elapsed();
        assert!(
            matches!(result, Err(ChildRunError::BudgetExhausted(_))),
            "asked: {ask}"
        );
        assert_eq!(tree.status(&tree.coding)?, ChildStatus::Failed);
        assert!(tree.view(&tree.root).requests.is_empty());
        Ok::<Duration, TestError>(taken)
    };
    let (asked, recorded) = tokio::join!(overrun(true), overrun(false));
    assert!(asked? >= RIGHT_WAIT_GRACE);
    assert!(recorded? < RIGHT_WAIT_GRACE);
    Ok(())
}

/// Without a policy there are no grants, no records and no changed texts.
#[test]
fn without_a_policy_everything_is_as_before() -> TestResult {
    let tree = grown(&Setup {
        policy: false,
        ..Setup::default()
    })?;
    tree.mode.set(ApprovalMode::FullAccess);
    assert_eq!(refusal(tree.start("executor", &tree.coding))?, NOT_GRANTED);
    let message = refusal(tree.start("ghost", &tree.coding))?;
    assert!(message.contains("not registered"), "{message}");
    started(tree.start("builder", &tree.coding))?;
    assert_eq!(tree.view(&tree.root), GrantView::default());
    assert_eq!(tree.view(&tree.coding), GrantView::default());

    let call = ToolCallId::new();
    refusal(tree.review(
        &call,
        &json!({"run": tree.coding.as_str(), "targets": ["executor"], "reason": "x"}),
    ))?;
    assert!(tree.spawner.activate_grant(&tree.root, &call).is_err());
    assert_eq!(
        tree.spawner.record_missing_rights(
            &tree.coding,
            None,
            MissingRights {
                target: "executor".to_owned(),
                target_not_granted: true,
                ..MissingRights::default()
            },
        ),
        None
    );
    Ok(())
}

/// Check grant-book consumption separately from authentication. These are
/// synthetic facts, never a production issuer or an actual file read.
#[test]
fn assigned_read_consumes_exactly_one_turn_and_propagates_revocation() -> TestResult {
    use crate::child_controller::assigned_read::{Assignment, Powers, Release, Revocation, Route, Seat};
    use crate::delegation_grants::{GrantBook, GrantPolicy, StartFacts};
    use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind};

    let book = GrantBook::default();
    let policy = GrantPolicy::new(permission_of, Vec::new());
    let sandbox = test_sandbox(PermissionSet::from_policy([Permission::ReadWorkspace]))?;
    let delegable = SessionActivation::new(ToolProfile::Minimal);
    let ir = test_agent_ir("[tools]\nadmitted = [\"fs.read\"]")?;
    let now = Instant::now();
    let seat = |name: &str| Seat {
        session: SessionId::new(), role: name.to_owned(), handoff: ToolCallId::new(),
        snapshot: ir.snapshot_id(),
    };
    let human = Principal::trusted_ingress(
        PrincipalKind::Human, "fixture", IngressSurface::Tui, PermissionTier::Operator,
    );
    let route = Route {
        actor: human.approval_actor().ok_or(TestError::Missing("operator"))?, human,
        workspace: sandbox.workspace().clone(), root: SessionId::new(), root_snapshot: ir.snapshot_id(),
        issuer: seat("top"), supervisor: seat("coding"), worker: "reader".to_owned(),
        worker_snapshot: ir.snapshot_id(), handoff: ToolCallId::new(),
    };
    let powers = Powers {
        appoint_supervisor: true, delegate_read_execution: true,
        issue_derived_read: true, distribute_to_reader: true,
    };
    let release = Release {
        id: Uuid::new_v4(), fence: Revocation::default(), route,
        assignment: Assignment {
            path: "src/lib.rs".into(), job: None, criterion: None,
            family: "coding".into(), clan: "reviews".into(), cell: "docs".into(),
            goal: "g".into(), plan: "p".into(), task: "inspect".into(), attempt: "1".into(),
            goal_revision: 1, revision: 1, authority_epoch: 2,
        },
        decisions: [harw_types::ContentDigest::of(b"appoint"), harw_types::ContentDigest::of(b"execute")],
        user_mandate: powers, inherited: powers, expires: now + Duration::from_secs(30),
    };
    let facts = StartFacts {
        policy: &policy, root: &release.route.root, receiver: &release.route.supervisor.session,
        worker: "reader", closed: false, tools: BTreeSet::from(["fs.read".to_owned()]),
        required_permissions: BTreeSet::from([Permission::ReadWorkspace]),
        delegable: &delegable, sandbox: &sandbox, root_sandbox: Some(&sandbox),
        mode: None, blocked: None,
    };
    let mut res = book.reserve_assigned(&facts, &release, "inspect".into(), now)
        .ok_or(TestError::Missing("assigned start"))?;
    assert!(book.preview(&facts, now).is_none());
    let child = SessionId::new();
    assert!(res.attach(&child, now));
    assert!(!book.assigned_worker_live(&child, &release, now));
    res.keep();
    assert!(book.assigned_worker_live(&child, &release, now));
    assert!(!book.assigned_worker_live(&SessionId::new(), &release, now));
    assert!(!book.assigned_worker_live(&child, &release, release.expires));
    assert!(book.assigned_worker_live(&child, &release, now));
    assert!(book.reserve_assigned(&facts, &release, "inspect".into(), now).is_none());
    assert!(book.claim_assigned_turn(&child, &mut TurnInput::user("replace"), now).is_err());
    let mut input = TurnInput::default();
    book.claim_assigned_turn(&child, &mut input, now).map_err(ctx("consume read"))?;
    assert_eq!(input.user_text.as_deref(), Some("inspect"));
    assert!(book.claim_assigned_turn(&child, &mut input, now).is_err());
    let cancel = CancelToken::new();
    release.fence.attach(&cancel);
    release.fence.invalidate();
    assert!(!book.assigned_worker_live(&child, &release, now));
    assert!(cancel.is_cancelled());
    assert!(!book.worker_may_run(&child, now));
    assert!(book.worker_rights(&child, now).is_none());
    Ok(())
}

#[test]
fn ending_an_intermediate_run_also_removes_transit_authority() -> TestResult {
    let tree = tree()?;
    tree.give_executor(1)?;
    tree.spawner.end_grants_of_run(&tree.top);
    assert!(tree.view(&tree.coding).rights.is_empty());
    assert_eq!(refusal(tree.start("executor", &tree.coding))?, NOT_GRANTED);
    Ok(())
}

/// Real ordinary admissions supply records for a synthetic registration
/// check. The ordinary child must never acquire a receipt by matching roles.
#[test]
fn child_receipt_requires_registration_attempt_handoffs_and_live_parent_leases() -> TestResult {
    use crate::child_controller::assigned_read::{Assignment, Powers, Release, Revocation, Route, Seat};
    use crate::child_controller::assigned_receipt::AssignedChildReceipt;
    use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind};

    let tree = tree()?;
    let reader = started(tree.start("reader", &tree.coding))?;
    assert!(tree.spawner.assigned_children(&tree.root).is_empty());
    let record = |id: &SessionId| tree.spawner.child_record(id).ok_or(TestError::Missing("registration"));
    let top = record(&tree.top)?;
    let sub = record(&tree.coding)?;
    let worker = record(&reader)?;
    let mut active = std::collections::BTreeMap::new();
    for row in [&top, &sub, &worker] {
        active.insert(row.child.as_str().to_owned(), (*row).clone());
    }
    let ir = test_agent_ir("[tools]\nadmitted = [\"fs.read\"]")?;
    let seat = |row: &ChildRecord| Seat {
        session: row.child.clone(), role: row.role.clone(), handoff: row.handoff_call_id.clone(),
        snapshot: ir.snapshot_id(),
    };
    let human = Principal::trusted_ingress(
        PrincipalKind::Human, "fixture", IngressSurface::Tui, PermissionTier::Operator,
    );
    let route = Route {
        actor: human.approval_actor().ok_or(TestError::Missing("operator"))?, human,
        workspace: tree.sandbox_of(&reader)?.workspace().clone(),
        root: tree.root.clone(), root_snapshot: ir.snapshot_id(),
        issuer: seat(&top), supervisor: seat(&sub), worker: worker.role.clone(),
        worker_snapshot: ir.snapshot_id(), handoff: worker.handoff_call_id.clone(),
    };
    let powers = Powers {
        appoint_supervisor: true, delegate_read_execution: true,
        issue_derived_read: true, distribute_to_reader: true,
    };
    let fence = Revocation::default();
    let release = |attempt: &str| Release {
        id: Uuid::new_v4(), fence: fence.clone(), route: route.clone(),
        assignment: Assignment {
            path: "src/lib.rs".into(), job: None, criterion: None,
            family: "coding".into(), clan: "reviews".into(), cell: "docs".into(),
            goal: "g".into(), plan: "p".into(), task: "inspect".into(), attempt: attempt.into(),
            goal_revision: 1, revision: 1, authority_epoch: 2,
        },
        decisions: [harw_types::ContentDigest::of(b"appoint"), harw_types::ContentDigest::of(b"execute")],
        user_mandate: powers, inherited: powers, expires: Instant::now() + Duration::from_secs(30),
    };
    let mut replayed = release("1");
    replayed.decisions[1] = replayed.decisions[0];
    assert!(AssignedChildReceipt::registered(replayed, &reader, &active).is_none());
    for bad in ["0", "01", "a1", "4294967296"] {
        assert!(AssignedChildReceipt::registered(release(bad), &reader, &active).is_none());
    }
    assert!(AssignedChildReceipt::registered(release("1"), &tree.root, &active).is_none());
    let receipt = AssignedChildReceipt::registered(release("1"), &reader, &active)
        .ok_or(TestError::Missing("synthetic assigned registration"))?;
    assert_eq!(receipt.child(), &reader);
    assert_eq!(receipt.lease_expires_at(), worker.lease_expires_at);
    assert!(receipt.current_chain(&active));
    assert!(!tree.spawner.assigned_child_current(&receipt));
    for row in [&top, &sub, &worker] {
        let key = row.child.as_str().to_owned();
        let mut bad = (*row).clone();
        bad.handoff_call_id = ToolCallId::new();
        active.insert(key.clone(), bad);
        assert!(!receipt.current_chain(&active));
        let mut bad = (*row).clone();
        bad.lease_expires_at = bad.admitted_at;
        active.insert(key.clone(), bad);
        assert!(!receipt.current_chain(&active));
        let mut bad = (*row).clone();
        bad.status = ChildStatus::Completed;
        active.insert(key.clone(), bad);
        assert!(!receipt.current_chain(&active));
        active.insert(key, (*row).clone());
    }
    assert!(receipt.current_chain(&active));
    fence.invalidate();
    assert!(!receipt.current_chain(&active));
    Ok(())
}
