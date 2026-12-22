//! Which targets a caller may start, what a child gets from its parent, and
//! how its place in the tree and its selection are recorded.
//!
//! All tests run the real admission. One factory serves every role, so a test
//! only states the definitions and tools it needs.

use harw_agent_dsl::roles::AgentRoleId;
use harw_extension_api::{
    DelegationTargetInfo, DelegationTargets, SelectionReason, SelectionRecord, TargetOrigin,
    ToolExecutor, ToolProvider, ToolSpec,
};
use harw_tools::{FunctionToolSpec, JsonSchema};

use super::*;
use crate::mode::InteractionMode;

/// The one refusal of a target that is not granted.
const NOT_GRANTED: &str = "no delegation capability is available for this request";

/// Every registered role with its organizational role.
const ROLES: &[(&str, AgentRoleId)] = &[
    ("root-orchestrator", AgentRoleId::RootOrchestrator),
    ("coding", AgentRoleId::ChildOrchestrator),
    ("research", AgentRoleId::ChildOrchestrator),
    ("reader", AgentRoleId::Worker),
    ("writer", AgentRoleId::Worker),
];

/// An orchestrator that only passes `fs.write` and `shell.exec` on.
const PASSING_ON: &str = r#"
[tools]
admitted = ["fs.read"]
forbidden = ["fs.write"]

[delegation]
targets = ["reader", "writer"]
pass_on_tools = ["fs.write", "shell.exec"]
"#;

/// A worker that wants everything [`WRITER_TOOLS`] serves.
const WRITER: &str = r#"
[tools]
admitted = ["fs.read", "fs.write", "shell.exec"]
"#;

const WRITER_TOOLS: &[&str] = &["fs.read", "fs.write", "shell.exec"];

/// Tools without an executor: only the surface counts.
struct Named(Vec<&'static str>);

impl ToolProvider for Named {
    fn tools(&self) -> Vec<ToolSpec> {
        self.0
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

/// One factory for all roles. It records the parent grant of every child and
/// every model request with the place it was asked for.
#[derive(Default)]
struct Definitions {
    irs: BTreeMap<&'static str, ExecutableAgentIr>,
    tools: BTreeMap<&'static str, &'static [&'static str]>,
    grants: Mutex<Vec<(String, ParentGrant)>>,
    requests: Mutex<Vec<(&'static str, String, Option<AgentRoleId>)>>,
}

impl Definitions {
    fn with(mut self, role: &'static str, sections: &str) -> TestResult<Self> {
        self.irs.insert(role, test_agent_ir(sections)?);
        Ok(self)
    }

    fn serving(mut self, role: &'static str, tools: &'static [&'static str]) -> Self {
        self.tools.insert(role, tools);
        self
    }

    fn grant_of(&self, role: &str) -> TestResult<ParentGrant> {
        self.grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .rev()
            .find(|(name, _)| name == role)
            .map(|(_, grant)| grant.clone())
            .ok_or(TestError::Missing("parent grant"))
    }

    fn requests(&self) -> Vec<(&'static str, String, Option<AgentRoleId>)> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn record(&self, step: &'static str, request: ChildModelRequest<'_>) {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((step, request.role.to_owned(), request.parent_role));
    }
}

impl ChildRegistryFactory for Definitions {
    fn build_registry(
        &self,
        role: &str,
        _input: &SpawnInput,
        _suggestions: Option<&AgentSuggestions>,
    ) -> Result<ExtensionRegistry, AgentSpawnError> {
        let tools = self.tools.get(role).copied().unwrap_or_default();
        Ok(ExtensionRegistryBuilder::default()
            .tool_provider(Arc::new(Named(tools.to_vec())))
            .build())
    }

    fn build_registry_from_capability_snapshot_for_parent(
        &self,
        role: &str,
        input: &SpawnInput,
        _snapshot: Option<&SpawnCapabilitySnapshot>,
        parent: &ParentGrant,
    ) -> Result<ExtensionRegistry, AgentSpawnError> {
        self.grants
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((role.to_owned(), parent.clone()));
        self.build_registry(role, input, None)
    }

    fn model_for(&self, _role: &str) -> Result<Arc<dyn ModelProvider>, AgentSpawnError> {
        Ok(Arc::new(EchoModelProvider::new("done")))
    }

    fn model_for_request(
        &self,
        request: ChildModelRequest<'_>,
    ) -> Result<Arc<dyn ModelProvider>, AgentSpawnError> {
        self.record("run", request);
        self.model_for(request.role)
    }

    fn pinned_model_for_request(&self, request: ChildModelRequest<'_>) -> Option<String> {
        self.record("admit", request);
        Some(
            if request.directly_below_user_interface() {
                "root-model"
            } else {
                "deep-model"
            }
            .to_owned(),
        )
    }

    fn executable_agent_ir(&self, role: &str) -> Option<&ExecutableAgentIr> {
        self.irs.get(role)
    }
}

/// The external root of a test tree.
struct Root {
    role: AgentRoleId,
    grants: Vec<&'static str>,
    permissions: Vec<Permission>,
    denied: Vec<&'static str>,
    effort: Option<ReasoningEffort>,
}

impl Default for Root {
    fn default() -> Self {
        Self {
            role: AgentRoleId::RootOrchestrator,
            grants: vec!["coding", "research"],
            permissions: vec![
                Permission::ReadWorkspace,
                Permission::WriteWorkspace,
                Permission::ExecuteProcess,
            ],
            denied: Vec::new(),
            effort: Some(ReasoningEffort::High),
        }
    }
}

fn tree(
    definitions: &Arc<Definitions>,
    root: Root,
) -> TestResult<(ManagedAgentSpawner, SessionId, SandboxSpec)> {
    let (events, _receiver) = mpsc::unbounded_channel();
    let manager = Arc::new(Mutex::new(SessionManager::new(events)));
    let sandbox = test_sandbox(PermissionSet::from_policy(root.permissions))?;
    let id = SessionId::new();
    let mut activation = SessionActivation::default();
    for name in root.denied {
        activation.disable_tool(ToolName::new(name));
    }
    let mut context = external_root_context(sandbox.clone(), root.role);
    context.allowed_child_orchestrators =
        root.grants.iter().map(|name| (*name).to_owned()).collect();
    let mut spawner = ManagedAgentSpawner::new(manager, ChildLimits::conservative());
    for (name, role) in ROLES {
        spawner = spawner.with_role(
            *name,
            AgentRole::Agent {
                name: (*name).to_owned(),
            },
            *role,
            Arc::clone(definitions) as Arc<dyn ChildRegistryFactory>,
        );
    }
    let spawner = spawner
        .with_external_root_parent(id.clone(), context, root.effort, activation)
        .map_err(ctx("the external root registers"))?;
    Ok((spawner, id, sandbox))
}

/// A lowered definition of the organizational role `role`.
fn definition(role: &str, sections: &str) -> TestResult<ExecutableAgentIr> {
    let raw = parse_toml(&format!(
        r#"
schema = "harwness.agent/v1"
id = "harwness.agent.delegation-rights-test@1"
version = "1.0.0"
role = "{role}"
specialization = "delegation-rights-test"
{sections}
"#
    ))
    .map_err(ctx("test definition must parse"))?;
    let resolved = ResolvedAgentDefinition {
        id: raw.id,
        version: raw.version,
        role: raw.role,
        specialization: raw.specialization,
        name: raw.name,
        description: raw.description,
        persona: None,
        reasoning_effort: raw.reasoning_effort,
        authority: AuthorityCeiling::default(),
        trace: ResolutionTrace { steps: Vec::new() },
        config: raw.tables,
    };
    lower(&resolved).map_err(ctx("test definition must lower"))
}

/// A catalog entry of a registered role.
fn entry(name: &str) -> DelegationTargetInfo {
    let role = ROLES
        .iter()
        .find(|(role, _)| *role == name)
        .map_or(AgentRoleId::Worker, |(_, role)| *role);
    DelegationTargetInfo {
        name: name.to_owned(),
        role: crate::delegation_visibility::role_label(role).to_owned(),
        origin: TargetOrigin::Bundled,
        ..DelegationTargetInfo::default()
    }
}

/// Admits `role` below `parent` with the parent's current sandbox, like a
/// hand-off; `sandbox` is that of the external root.
fn admit(
    spawner: &ManagedAgentSpawner,
    role: &str,
    parent: &SessionId,
    sandbox: &SandboxSpec,
) -> Result<SessionId, String> {
    let current = spawner
        .manager
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(parent)
        .ok()
        .and_then(AgentSession::spawn_context)
        .map(|context| context.sandbox.clone());
    let sandbox = current.unwrap_or_else(|| sandbox.clone());
    spawner
        .admit(role, spawn_input(parent.clone()), sandbox, None)
        .map_err(|error| error.message)
}

fn targets(spawner: &ManagedAgentSpawner, caller: &SessionId) -> TestResult<DelegationTargets> {
    spawner
        .delegation_targets_for(caller, false)
        .map_err(|error| TestError::Unexpected(error.to_string()))
}

/// Names of `caller`'s startable targets.
fn offered(spawner: &ManagedAgentSpawner, caller: &SessionId) -> TestResult<Vec<String>> {
    targets(spawner, caller).map(|targets| targets.names())
}

/// Which of [`WRITER_TOOLS`] the session itself may call.
fn enabled(spawner: &ManagedAgentSpawner, session: &SessionId) -> TestResult<Vec<&'static str>> {
    let manager = spawner
        .manager
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let session = manager
        .get(session)
        .map_err(ctx("the session is manager-owned"))?;
    Ok(WRITER_TOOLS
        .iter()
        .copied()
        .filter(|name| session.activation().is_tool_enabled(&ToolName::new(*name)))
        .collect())
}

fn grants_of(spawner: &ManagedAgentSpawner, session: &SessionId) -> TestResult<Vec<String>> {
    let manager = spawner
        .manager
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Ok(manager
        .get(session)
        .map_err(ctx("the session is manager-owned"))?
        .spawn_context()
        .ok_or(TestError::Missing("spawn context"))?
        .allowed_child_orchestrators
        .clone())
}

fn warning_of(spawner: &ManagedAgentSpawner, child: &SessionId) -> Option<String> {
    spawner
        .child_task_state(child)
        .and_then(|state| state.admission_warning)
}

fn session_count(spawner: &ManagedAgentSpawner) -> usize {
    spawner
        .manager
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .session_count()
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

// ── Rights ─────────────────────────────────────────────────────────────────

fn passing_on() -> TestResult<Arc<Definitions>> {
    Ok(Arc::new(
        Definitions::default()
            .with("coding", PASSING_ON)?
            .with("writer", WRITER)?
            .serving("coding", &["fs.read"])
            .serving("writer", WRITER_TOOLS),
    ))
}

/// The worker gets the passed-on tool, the orchestrator does not, and a tool
/// the root lacks is lost and named.
#[test]
fn an_orchestrator_passes_on_a_tool_it_cannot_call() -> TestResult {
    for live_mode in [None, Some(InteractionMode::Work)] {
        let definitions = passing_on()?;
        let (spawner, root, sandbox) = tree(
            &definitions,
            Root {
                denied: vec!["shell.exec"],
                ..Root::default()
            },
        )?;
        if let Some(mode) = live_mode {
            spawner.live_mode().publish(mode);
        }
        let coding = admit(&spawner, "coding", &root, &sandbox).map_err(TestError::Unexpected)?;
        let writer = admit(&spawner, "writer", &coding, &sandbox).map_err(TestError::Unexpected)?;

        assert_eq!(enabled(&spawner, &coding)?, ["fs.read"], "{live_mode:?}");
        assert_eq!(
            enabled(&spawner, &writer)?,
            ["fs.read", "fs.write"],
            "{live_mode:?}"
        );
        assert_eq!(
            warning_of(&spawner, &writer).as_deref(),
            Some("tools_not_passed_on=shell.exec")
        );
        assert_eq!(warning_of(&spawner, &coding), None);

        let grant = definitions.grant_of("writer")?;
        assert!(grant.tools.contains("fs.write"));
        assert!(!grant.tools.contains("shell.exec"));
        assert!(
            definitions.grant_of("coding")?.tools.is_empty(),
            "an external root has no reachable registry"
        );

        let manager = spawner
            .manager
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (ceiling, _) = spawner
            .parent_rights_ceiling(&manager, &coding)
            .ok_or(TestError::Missing("rights of the parent"))?;
        assert!(ceiling.is_tool_enabled(&ToolName::new("fs.write")));
        assert!(!ceiling.is_tool_enabled(&ToolName::new("shell.exec")));
    }
    Ok(())
}

/// The same rights while the parent's own turn runs: its session is then
/// checked out of the manager.
#[test]
fn a_running_parent_passes_on_the_same_tools() -> TestResult {
    let definitions = passing_on()?;
    let (spawner, root, sandbox) = tree(
        &definitions,
        Root {
            denied: vec!["shell.exec"],
            ..Root::default()
        },
    )?;
    let coding = admit(&spawner, "coding", &root, &sandbox).map_err(TestError::Unexpected)?;
    let _running = {
        let mut manager = spawner
            .manager
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let session = manager
            .remove(&coding)
            .ok_or(TestError::Missing("the coding session"))?;
        spawner.check_out(&coding, &session);
        session
    };

    assert_eq!(offered(&spawner, &coding)?, names(&["reader", "writer"]));
    let writer = admit(&spawner, "writer", &coding, &sandbox).map_err(TestError::Unexpected)?;
    assert_eq!(enabled(&spawner, &writer)?, ["fs.read", "fs.write"]);
    assert!(definitions.grant_of("writer")?.tools.contains("fs.write"));
    Ok(())
}

/// A plan-mode tree cannot use the passed-on tool, but gets it back with the
/// approved plan: the cut goes against the base.
#[test]
fn a_live_mode_cuts_and_returns_a_passed_on_tool() -> TestResult {
    let definitions = passing_on()?;
    let (spawner, root, sandbox) = tree(&definitions, Root::default())?;
    spawner.live_mode().publish(InteractionMode::Plan);
    let coding = admit(&spawner, "coding", &root, &sandbox).map_err(TestError::Unexpected)?;
    let writer = admit(&spawner, "writer", &coding, &sandbox).map_err(TestError::Unexpected)?;
    assert_eq!(enabled(&spawner, &writer)?, ["fs.read"]);

    let mut manager = spawner
        .manager
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let session = manager
        .get_mut(&writer)
        .map_err(ctx("the writer is manager-owned"))?;
    session.set_mode(InteractionMode::Work);
    assert!(
        session
            .activation()
            .is_tool_enabled(&ToolName::new("fs.write"))
    );
    Ok(())
}

/// The root's own definition passes a tool on, also to a recovered child.
#[tokio::test]
async fn a_recovered_child_keeps_its_place_and_passed_on_tools() -> TestResult {
    let definitions = Arc::new(
        Definitions::default()
            .with("writer", WRITER)?
            .serving("writer", WRITER_TOOLS),
    );
    let (spawner, root, sandbox) = tree(
        &definitions,
        Root {
            denied: vec!["fs.write", "shell.exec"],
            ..Root::default()
        },
    )?;
    let spawner = spawner
        .with_external_root_definition(&definition(
            "root-orchestrator",
            r#"
[delegation]
targets = ["writer"]
pass_on_tools = ["fs.write"]
"#,
        )?)
        .map_err(ctx("the definition matches the root"))?;
    let child = admit(&spawner, "writer", &root, &sandbox).map_err(TestError::Unexpected)?;
    assert_eq!(enabled(&spawner, &child)?, ["fs.read", "fs.write"]);

    let view = spawner
        .child_recovery_view(&child)
        .ok_or(TestError::Missing("recovery view"))?;
    spawner
        .release_child(&child)
        .map_err(ctx("the child is released"))?;
    let store = InMemoryStateStore::new();
    let recovered = spawner
        .recover_root_child(&view, &store)
        .await
        .map_err(ctx("the child is recovered"))?;

    assert_eq!(recovered.child, child);
    assert_eq!(enabled(&spawner, &child)?, ["fs.read", "fs.write"]);
    let record = spawner
        .child_record(&child)
        .ok_or(TestError::Missing("child record"))?;
    assert_eq!(record.parent_role, Some(AgentRoleId::RootOrchestrator));
    Ok(())
}

// ── Child orchestrators ────────────────────────────────────────────────────

#[test]
fn a_childs_grants_never_exceed_its_parents() -> TestResult {
    let any = "[spawn]\nchild_orchestrators = [\"*\"]";
    for (root_grants, expected) in [
        (vec!["*"], names(&["coding", "research"])),
        (vec!["coding"], names(&["coding"])),
        (Vec::new(), Vec::new()),
    ] {
        let definitions = Arc::new(
            Definitions::default()
                .with("root-orchestrator", any)?
                .with("coding", any)?,
        );
        let holds_any = root_grants.contains(&"*");
        let (spawner, uia, sandbox) = tree(
            &definitions,
            Root {
                role: AgentRoleId::UserInterface,
                grants: root_grants,
                ..Root::default()
            },
        )?;
        let root =
            admit(&spawner, "root-orchestrator", &uia, &sandbox).map_err(TestError::Unexpected)?;
        assert_eq!(grants_of(&spawner, &root)?, expected);
        let grant = definitions.grant_of("root-orchestrator")?;
        assert_eq!(grant.child_orchestrators.contains("*"), holds_any);
        for name in &expected {
            assert!(grant.child_orchestrators.contains(name), "{name}");
        }

        let coding = admit(&spawner, "coding", &root, &sandbox);
        if expected.is_empty() {
            assert_eq!(coding, Err(NOT_GRANTED.to_owned()));
            continue;
        }
        let coding = coding.map_err(TestError::Unexpected)?;
        assert!(
            grants_of(&spawner, &coding)?.is_empty(),
            "`*` means nothing for a child orchestrator"
        );
        assert_eq!(
            admit(&spawner, "research", &coding, &sandbox),
            Err(NOT_GRANTED.to_owned())
        );
    }
    Ok(())
}

#[test]
fn any_is_never_a_name() -> TestResult {
    let (spawner, _, _) = tree(&Arc::new(Definitions::default()), Root::default())?;
    let any = names(&["*"]);
    for role in [AgentRoleId::UserInterface, AgentRoleId::RootOrchestrator] {
        assert_eq!(
            spawner.expanded_child_orchestrators(role, &any),
            names(&["coding", "research"])
        );
    }
    for role in [AgentRoleId::ChildOrchestrator, AgentRoleId::Worker] {
        assert!(spawner.expanded_child_orchestrators(role, &any).is_empty());
    }
    Ok(())
}

// ── Granted targets ────────────────────────────────────────────────────────

/// What a child orchestrator may start depends on its own declaration.
#[test]
fn an_orchestrator_starts_only_declared_workers() -> TestResult {
    for (sections, custom, expected) in [
        ("[delegation]\ntargets = [\"reader\"]", None, vec!["reader"]),
        ("[delegation]\ntargets = []", None, Vec::new()),
        ("", None, Vec::new()),
        // A declaration that names no custom agent does not exclude them,
        (
            "[delegation]\ntargets = [\"reader\"]",
            Some("writer"),
            vec!["reader", "writer"],
        ),
        // one that names a custom agent does,
        (
            "[delegation]\ntargets = [\"writer\"]",
            Some("writer"),
            vec!["writer"],
        ),
        // and an empty one admits none.
        ("[delegation]\ntargets = []", Some("writer"), Vec::new()),
    ] {
        let definitions = Arc::new(Definitions::default().with("coding", sections)?);
        let (spawner, root, sandbox) = tree(&definitions, Root::default())?;
        let spawner =
            spawner.with_delegation_catalog(ROLES.iter().map(|(name, _)| DelegationTargetInfo {
                custom: custom == Some(*name),
                ..entry(name)
            }));
        let coding = admit(&spawner, "coding", &root, &sandbox).map_err(TestError::Unexpected)?;
        let seen = targets(&spawner, &coding)?;
        assert_eq!(seen.names(), names(&expected), "{sections} {custom:?}");
        assert!(seen.unsuitable.is_empty(), "{sections} {custom:?}");
        for worker in ["reader", "writer"] {
            let admitted = admit(&spawner, worker, &coding, &sandbox);
            if expected.contains(&worker) {
                assert!(admitted.is_ok(), "{sections} {worker}: {admitted:?}");
            } else {
                assert_eq!(admitted, Err(NOT_GRANTED.to_owned()), "{sections} {worker}");
            }
        }
    }
    Ok(())
}

#[test]
fn a_known_root_definition_limits_its_workers() -> TestResult {
    let declared = "[delegation]\ntargets = [\"reader\"]";
    for (role, sections, expected) in [
        (None, "", vec!["coding", "reader", "research", "writer"]),
        (
            Some("root-orchestrator"),
            declared,
            vec!["coding", "reader", "research"],
        ),
        (Some("root-orchestrator"), "", vec!["coding", "research"]),
    ] {
        let (spawner, root, _) = tree(&Arc::new(Definitions::default()), Root::default())?;
        let spawner = match role {
            Some(role) => spawner
                .with_external_root_definition(&definition(role, sections)?)
                .map_err(ctx("the definition matches the root"))?,
            None => spawner,
        };
        assert_eq!(
            offered(&spawner, &root)?,
            names(&expected),
            "{role:?} {sections}"
        );
    }
    Ok(())
}

#[test]
fn a_root_definition_needs_its_root() -> TestResult {
    let root_definition = definition("root-orchestrator", "")?;
    let (events, _receiver) = mpsc::unbounded_channel();
    let without_root = ManagedAgentSpawner::new(
        Arc::new(Mutex::new(SessionManager::new(events))),
        ChildLimits::conservative(),
    );
    assert!(
        without_root
            .with_external_root_definition(&root_definition)
            .is_err()
    );
    let (spawner, _, _) = tree(
        &Arc::new(Definitions::default()),
        Root {
            role: AgentRoleId::UserInterface,
            ..Root::default()
        },
    )?;
    assert!(
        spawner
            .with_external_root_definition(&root_definition)
            .is_err()
    );
    Ok(())
}

/// A denial of the root reaches every descendant. The root itself may still
/// start the worker its own definition declares.
#[test]
fn a_denial_of_the_root_reaches_its_grandchildren() -> TestResult {
    for declared in [false, true] {
        let definitions = Arc::new(
            Definitions::default()
                .with("coding", "[delegation]\ntargets = [\"reader\", \"writer\"]")?,
        );
        let (spawner, root, sandbox) = tree(
            &definitions,
            Root {
                denied: vec!["transfer_to_writer", "transfer_to_research"],
                ..Root::default()
            },
        )?;
        let spawner = if declared {
            spawner
                .with_external_root_definition(&definition(
                    "root-orchestrator",
                    "[delegation]\ntargets = [\"writer\"]",
                )?)
                .map_err(ctx("the definition matches the root"))?
        } else {
            spawner
        };
        let coding = admit(&spawner, "coding", &root, &sandbox).map_err(TestError::Unexpected)?;
        let seen = targets(&spawner, &coding)?;
        assert_eq!(seen.names(), names(&["reader"]));
        assert!(seen.unsuitable.is_empty());
        assert_eq!(
            admit(&spawner, "writer", &coding, &sandbox),
            Err(NOT_GRANTED.to_owned())
        );
        assert_eq!(
            admit(&spawner, "research", &root, &sandbox),
            Err(NOT_GRANTED.to_owned())
        );
        assert_eq!(admit(&spawner, "writer", &root, &sandbox).is_ok(), declared);
    }
    Ok(())
}

/// An orchestrator in between may hide a declared worker from its own model;
/// its runner still starts it.
#[test]
fn a_seat_hidden_by_an_orchestrator_can_still_be_started() -> TestResult {
    let definitions = Arc::new(Definitions::default().with(
        "coding",
        r#"
[tools]
forbidden = ["transfer_to_reader"]

[delegation]
targets = ["reader"]
"#,
    )?);
    let (spawner, root, sandbox) = tree(&definitions, Root::default())?;
    let coding = admit(&spawner, "coding", &root, &sandbox).map_err(TestError::Unexpected)?;
    admit(&spawner, "reader", &coding, &sandbox).map_err(TestError::Unexpected)?;
    Ok(())
}

/// The seats of the user interface keep working with a declaration that does
/// not name them, and stay out of the target list.
#[test]
fn uia_seats_are_exempt_from_the_declaration() -> TestResult {
    let (spawner, uia, sandbox) = tree(
        &Arc::new(Definitions::default()),
        Root {
            role: AgentRoleId::UserInterface,
            ..Root::default()
        },
    )?;
    let spawner = spawner
        .with_uia_spawnable_roles(["reader".to_owned()])
        .with_external_root_definition(&definition(
            "user-interface",
            "[delegation]\ntargets = [\"uia-worker\"]",
        )?)
        .map_err(ctx("the definition matches the root"))?;
    let seen = targets(&spawner, &uia)?;
    assert!(seen.get("reader").is_none());
    assert!(seen.get("root-orchestrator").is_some());
    admit(&spawner, "reader", &uia, &sandbox).map_err(TestError::Unexpected)?;
    assert_eq!(
        admit(&spawner, "writer", &uia, &sandbox),
        Err(NOT_GRANTED.to_owned())
    );
    Ok(())
}

// ── Suitable targets ───────────────────────────────────────────────────────

/// Every offered target is admissible, every unsuitable one is refused with
/// the reason the list names.
#[test]
fn the_list_and_the_admission_agree() -> TestResult {
    let read_only = vec![Permission::ReadWorkspace];
    for (permissions, denied, reason) in [
        (
            read_only,
            Vec::new(),
            Some("permission WriteWorkspace is not held"),
        ),
        (
            Root::default().permissions,
            vec!["fs.write"],
            Some("fs.write cannot be passed on"),
        ),
        (Root::default().permissions, Vec::new(), None),
    ] {
        let definitions = Arc::new(Definitions::default().serving("writer", WRITER_TOOLS));
        let (spawner, root, sandbox) = tree(
            &definitions,
            Root {
                permissions,
                denied,
                ..Root::default()
            },
        )?;
        let spawner = spawner.with_delegation_catalog([
            entry("coding"),
            entry("research"),
            entry("reader"),
            DelegationTargetInfo {
                required_tools: names(&["fs.write"]),
                required_permissions: BTreeSet::from([Permission::WriteWorkspace]),
                ..entry("writer")
            },
        ]);
        let seen = targets(&spawner, &root)?;
        let unsuitable: Vec<(&str, &str)> = seen
            .unsuitable
            .iter()
            .map(|target| (target.name.as_str(), target.reason.as_str()))
            .collect();
        assert_eq!(
            unsuitable,
            reason
                .map(|reason| ("writer", reason))
                .into_iter()
                .collect::<Vec<_>>()
        );
        assert_eq!(seen.get("writer").is_some(), reason.is_none());
        for name in seen.names() {
            let child = admit(&spawner, &name, &root, &sandbox).map_err(TestError::Unexpected)?;
            spawner
                .release_child(&child)
                .map_err(ctx("the child is released"))?;
        }
        if let Some(reason) = reason {
            let refused = admit(&spawner, "writer", &root, &sandbox);
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|message| message.contains(reason)),
                "{refused:?}"
            );
        }
    }
    Ok(())
}

/// A second orchestrator of the user interface is shown as unsuitable, not
/// offered and refused later.
#[test]
fn a_reached_orchestration_limit_makes_targets_unsuitable() -> TestResult {
    let (spawner, uia, sandbox) = tree(
        &Arc::new(Definitions::default()),
        Root {
            role: AgentRoleId::UserInterface,
            grants: vec!["coding"],
            ..Root::default()
        },
    )?;
    assert_eq!(
        offered(&spawner, &uia)?,
        names(&["coding", "root-orchestrator"])
    );
    admit(&spawner, "coding", &uia, &sandbox).map_err(TestError::Unexpected)?;

    let seen = targets(&spawner, &uia)?;
    assert!(seen.targets.is_empty());
    let unsuitable: Vec<&str> = seen
        .unsuitable
        .iter()
        .map(|target| target.name.as_str())
        .collect();
    assert_eq!(unsuitable, ["coding", "root-orchestrator"]);
    let refused = spawner
        .admit("root-orchestrator", spawn_input(uia), sandbox, None)
        .err()
        .ok_or(TestError::Missing("the limit must refuse"))?;
    assert!(matches!(
        refused.kind,
        SpawnRejectionKind::OrchestrationLimit { .. }
    ));
    Ok(())
}

/// Without a catalog the definition's own `requires` counts. A tool that may
/// be passed on but is not served stops the child, and nothing is left behind.
#[test]
fn a_required_tool_must_reach_the_child() -> TestResult {
    for (served, reaches) in [(WRITER_TOOLS, true), (&["fs.read"] as &[&str], false)] {
        let definitions = Arc::new(
            Definitions::default()
                .with(
                    "writer",
                    r#"
[tools]
admitted = ["fs.read", "fs.write"]

[selection]
requires = ["fs.write"]
"#,
                )?
                .serving("writer", served),
        );
        let (spawner, root, sandbox) = tree(&definitions, Root::default())?;
        let admitted = admit(&spawner, "writer", &root, &sandbox);
        assert_eq!(admitted.is_ok(), reaches, "{admitted:?}");
        assert_eq!(session_count(&spawner), usize::from(reaches));
        if let Err(message) = admitted {
            assert!(message.contains("fs.write"), "{message}");
        }
    }
    Ok(())
}

// ── Place in the tree ──────────────────────────────────────────────────────

#[test]
fn only_a_child_orchestrator_below_the_user_interface_moves_up() {
    let weights = RoleEffortWeights::default();
    let below = |role, parent, subs| weights.for_child_below(role, parent, subs, None);
    let uia = Some(AgentRoleId::UserInterface);
    assert_eq!(
        below(AgentRoleId::ChildOrchestrator, uia, false),
        weights.root_orchestrator
    );
    assert_eq!(
        below(AgentRoleId::ChildOrchestrator, uia, true),
        weights.root_orchestrator_with_subs
    );
    for parent in [None, Some(AgentRoleId::RootOrchestrator)] {
        assert_eq!(
            below(AgentRoleId::ChildOrchestrator, parent, false),
            weights.sub_orchestrator
        );
    }
    for role in [AgentRoleId::Worker, AgentRoleId::RootOrchestrator] {
        assert_eq!(
            below(role, uia, false),
            weights.for_child(role, false, None)
        );
    }
}

/// The same definition gets another model and effort directly below the user
/// interface, and admission and run ask with the same place.
#[tokio::test]
async fn the_place_decides_model_and_effort() -> TestResult {
    for (role, inherited, model, effort) in [
        (
            AgentRoleId::UserInterface,
            ReasoningEffort::High,
            "root-model",
            ReasoningEffort::High,
        ),
        (
            AgentRoleId::RootOrchestrator,
            ReasoningEffort::High,
            "deep-model",
            ReasoningEffort::Medium,
        ),
        // The inherited level still caps.
        (
            AgentRoleId::UserInterface,
            ReasoningEffort::Low,
            "root-model",
            ReasoningEffort::Low,
        ),
    ] {
        let definitions = Arc::new(Definitions::default());
        let (spawner, root, sandbox) = tree(
            &definitions,
            Root {
                role,
                effort: Some(inherited),
                ..Root::default()
            },
        )?;
        let child = admit(&spawner, "coding", &root, &sandbox).map_err(TestError::Unexpected)?;
        let record = spawner
            .child_record(&child)
            .ok_or(TestError::Missing("child record"))?;
        assert_eq!(record.parent_role, Some(role));
        assert_eq!(record.model.as_deref(), Some(model));
        {
            let manager = spawner
                .manager
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(
                manager
                    .get(&child)
                    .map_err(ctx("the child is manager-owned"))?
                    .reasoning_effort(),
                Some(effort)
            );
        }

        let store = InMemoryStateStore::new();
        spawner
            .run_child(&child, &store, TurnInput::user("work"))
            .await
            .map_err(ctx("the child runs"))?;
        let requests = definitions.requests();
        for step in ["admit", "run"] {
            assert!(
                requests.contains(&(step, "coding".to_owned(), Some(role))),
                "{step}: {requests:?}"
            );
        }
        assert!(
            requests
                .iter()
                .all(|(_, _, parent_role)| *parent_role == Some(role)),
            "{requests:?}"
        );
    }
    Ok(())
}

// ── Selection note ─────────────────────────────────────────────────────────

fn selected(agent: &str) -> SelectionRecord {
    SelectionRecord {
        agent: agent.to_owned(),
        // Never trusted: the catalog knows the origin.
        origin: TargetOrigin::Owner,
        reason: SelectionReason::Ranked,
        task_kind: None,
        matched_words: names(&["write"]),
        next: Some("reader".to_owned()),
        unsuitable: Vec::new(),
    }
}

#[test]
fn the_selection_reaches_the_admission_it_belongs_to() -> TestResult {
    let (spawner, root, sandbox) = tree(&Arc::new(Definitions::default()), Root::default())?;
    let spawner = spawner.with_delegation_catalog([entry("writer"), entry("reader")]);
    let input = spawn_input(root.clone());
    spawner.note_selection(&root, &input.handoff_call_id, selected("writer"));
    let child = spawner
        .admit("writer", input.clone(), sandbox.clone(), None)
        .map_err(ctx("the writer is admitted"))?;
    assert_eq!(
        warning_of(&spawner, &child).as_deref(),
        Some("agent=writer origin=bundled reason=ranked matched=write next=reader")
    );

    // Taken once: the same call ID finds nothing any more.
    let again = spawner
        .admit("writer", input, sandbox.clone(), None)
        .map_err(ctx("the writer is admitted again"))?;
    assert_eq!(warning_of(&spawner, &again), None);

    // A note about another agent is dropped.
    let other = spawn_input(root.clone());
    spawner.note_selection(&root, &other.handoff_call_id, selected("reader"));
    let child = spawner
        .admit("writer", other, sandbox, None)
        .map_err(ctx("the writer is admitted without the note"))?;
    assert_eq!(warning_of(&spawner, &child), None);
    Ok(())
}

#[test]
fn a_refused_admission_uses_up_its_selection() -> TestResult {
    let definitions = Arc::new(Definitions::default());
    let (spawner, root, sandbox) = tree(
        &definitions,
        Root {
            grants: vec!["coding"],
            ..Root::default()
        },
    )?;
    let input = spawn_input(root.clone());
    spawner.note_selection(&root, &input.handoff_call_id, selected("research"));
    assert!(
        spawner
            .admit("research", input.clone(), sandbox, None)
            .is_err()
    );
    assert!(
        spawner
            .take_selection_note(&root, &input.handoff_call_id, "research")
            .is_none()
    );
    Ok(())
}

#[test]
fn selection_notes_are_bounded() -> TestResult {
    let (spawner, root, _) = tree(&Arc::new(Definitions::default()), Root::default())?;
    let first = ToolCallId::new();
    spawner.note_selection(&root, &first, selected("writer"));
    for _ in 0..200 {
        spawner.note_selection(&root, &ToolCallId::new(), selected("writer"));
    }
    let kept = spawner
        .selection_notes
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len();
    assert!(kept < 200, "{kept}");
    assert!(
        spawner
            .take_selection_note(&root, &first, "writer")
            .is_none()
    );
    Ok(())
}
