//! Agent selection and delegation rights in an assembled run.
//!
//! These tests build the real [`RuntimeAssembly`] over definition files on
//! disk and ask the spawner it registers: which targets a session sees, which
//! one is chosen, and what a started child may do. The model is an echo and
//! never runs.
//!
//! The numbers are those of the acceptance list in
//! `docs/planning/pr180-persistent-uia/25-agent-selection.md` (AS8). Covered
//! elsewhere:
//!
//! - 8 (a matrix round with the real game master):
//!   `harw-ops/src/matrix/runner/tests/spawner_chain.rs`
//! - 11 (model and effort follow the place in the tree):
//!   `harw-runtime/src/children.rs` and
//!   `harw-core/src/child_controller/tests/delegation_rights.rs`
//! - 12 (`continue_from` keeps the role): `harw-core/src/turn_loop/tests/mod.rs`
//! - 13 (new delegation rights need the user):
//!   `harw-registry-defaults/src/agent_definition_tools.rs`
//! - the personal UIA, which delegates nothing: the unit tests of
//!   `harw-runtime/src/assembly.rs`

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::{TestError, TestResult, ctx};
use harw_agent_dsl::roles::AgentRoleId;
use harw_authority::{FileWriteScope, Permission, PermissionSet};
use harw_core::{
    AgentEventKind, AgentSession, InMemoryStateStore, ManagedAgentSpawner, StateStore,
};
use harw_extension_api::{
    AgentSpawnError, AgentSpawner, DelegationTargets, MIXED_TASK_KIND, SelectionReason,
    SelectionRecord, SelectionRefusal, SelectionRequest, SpawnInput, TargetGroup, TargetOrigin,
    select_target,
};
use harw_protocol::events::{SessionEvent, TurnEvent};
use harw_registry_defaults::profile::{IdentityOverrides, RegistryProfile, role_names};
use harw_runtime::assembly::{RuntimeAssembly, RuntimeNarrowing, RuntimeStores};
use harw_runtime::error::RuntimeError;
use harw_runtime::model::ModelSource;
use harw_runtime::spec::{EntryKind, RuntimeSpec};
use harw_tools::ToolName;
use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind, SessionId, ToolCallId};
use tempfile::TempDir;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// The one refusal of a target that is not granted. It names nothing.
const NOT_GRANTED: &str = "no delegation capability is available for this request";

/// The child orchestrators built into the binary.
const BUILTIN_CHILD_ORCHESTRATORS: [&str; 3] = [
    role_names::CODING_ORCHESTRATOR,
    role_names::RESEARCH_ORCHESTRATOR,
    role_names::ANALYSIS_ORCHESTRATOR,
];

/// The label of a child orchestrator in a target list.
const CHILD_ORCHESTRATOR_LABEL: &str = "child-orchestrator";

/// An empty project with its own home and an active UIA.
struct Fixture {
    _dir: TempDir,
    home: PathBuf,
    project: PathBuf,
}

/// `uia_tables` are the TOML tables of the UIA after its header.
fn fixture(uia_tables: &str) -> TestResult<Fixture> {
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
            uia_tables,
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
fn write_definition(layer: &Path, directory: &str, contents: &str) -> TestResult {
    let dir = layer.join("agents").join(directory);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("definition.toml"), contents)?;
    Ok(())
}

/// Installs the shipped agents and the skills they are bound to.
fn install_bundled_agents(home: &Path) -> TestResult {
    for file in harw_home::bundled_files().iter().filter(|file| {
        file.relative_path.starts_with("agents/") || file.relative_path.starts_with("skills/")
    }) {
        let target = file.target_in(home);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, file.contents)?;
    }
    Ok(())
}

/// An assembled run with the channels that keep it alive.
struct Run {
    assembly: RuntimeAssembly,
    events: UnboundedSender<SessionEvent>,
    _event_rx: UnboundedReceiver<SessionEvent>,
}

impl Run {
    fn root(&self) -> SessionId {
        self.assembly.root_session_id().clone()
    }

    fn spawner(&self) -> TestResult<&Arc<ManagedAgentSpawner>> {
        self.assembly
            .spawner()
            .ok_or(TestError::Missing("the entry registers a spawner"))
    }

    fn targets(&self, caller: &SessionId) -> TestResult<DelegationTargets> {
        self.spawner()?
            .delegation_targets(caller, false)
            .map_err(ctx("delegation targets"))
    }

    /// The outcome of starting `agent` below `parent` with the sandbox of the
    /// run, as a handoff does.
    async fn try_start(
        &self,
        parent: &SessionId,
        agent: &str,
        handoff_call_id: ToolCallId,
    ) -> TestResult<Result<SessionId, AgentSpawnError>> {
        let input = SpawnInput {
            parent_session_id: parent.clone(),
            handoff_call_id,
            instructions: None,
            context: serde_json::json!({"task": "agent selection probe"}),
            ceiling: None,
        };
        Ok(self
            .spawner()?
            .spawn_child(agent, input, self.assembly.sandbox().clone(), None)
            .await)
    }

    async fn start(&self, parent: &SessionId, agent: &str) -> TestResult<SessionId> {
        self.try_start(parent, agent, ToolCallId::new())
            .await?
            .map_err(|error| TestError::Unexpected(format!("{agent}: {}", error.message)))
    }

    /// The message with which starting `agent` is refused.
    async fn refusal(&self, parent: &SessionId, agent: &str) -> TestResult<String> {
        match self.try_start(parent, agent, ToolCallId::new()).await? {
            Ok(_) => Err(TestError::Unexpected(format!("{agent} was started"))),
            Err(error) => Ok(error.message),
        }
    }

    /// The root session as a surface opens it.
    fn root_session(&self) -> TestResult<AgentSession> {
        let (turn_events, _turn_rx) = unbounded_channel::<TurnEvent>();
        let root =
            self.assembly
                .new_root_session(self.root(), self.events.clone(), turn_events, None)?;
        Ok(root.session)
    }
}

/// What differs between the runs of this file.
#[derive(Default)]
struct Options<'a> {
    active_agent: Option<&'a str>,
    /// Permission ceiling of the run.
    permissions: Option<PermissionSet>,
}

fn assemble_with(
    entry: EntryKind,
    fixture: &Fixture,
    options: Options<'_>,
) -> Result<Run, RuntimeError> {
    let (events, event_rx) = unbounded_channel::<SessionEvent>();
    let state_store: Arc<dyn StateStore> = Arc::new(InMemoryStateStore::new());
    let mut builder = RuntimeAssembly::builder(RuntimeSpec {
        entry,
        home: fixture.home.clone(),
        cwd: fixture.project.clone(),
        principal: Principal::trusted_ingress(
            PrincipalKind::Human,
            "agent-selection",
            IngressSurface::Tui,
            PermissionTier::Owner,
        ),
        mode_override: None,
        active_agent: options.active_agent.map(str::to_owned),
        reasoning_effort: None,
        approval_override: None,
        model_override: None,
        embedded: None,
        child_backend: None,
    })
    .model(ModelSource::Echo("echo: agent-selection".to_owned()))
    .stores(RuntimeStores {
        state_store,
        job_store: None,
        approval_store: None,
    })
    .session_events(events.clone());
    if let Some(permissions) = options.permissions {
        builder = builder.narrowing(RuntimeNarrowing {
            registry_profile: RegistryProfile::Full,
            identity: IdentityOverrides::default(),
            permissions,
            write_scope: FileWriteScope::workspace(),
            workspace_root: None,
        });
    }
    let assembly = builder.build()?;
    Ok(Run {
        assembly,
        events,
        _event_rx: event_rx,
    })
}

/// The interactive run of the fixture UIA.
fn assemble(fixture: &Fixture) -> TestResult<Run> {
    Ok(assemble_with(EntryKind::Tui, fixture, Options::default())?)
}

/// A request that names no agent.
fn unnamed<'a>(
    group: TargetGroup,
    task_kind: Option<&'a str>,
    task: &'a str,
) -> SelectionRequest<'a> {
    SelectionRequest {
        role: Some(group),
        task_kind,
        task,
        ..SelectionRequest::default()
    }
}

/// The choice for `request`, checked against the reversed target list (AS8,
/// case 6).
// The refusal carries the complete record of the specialist by contract.
#[allow(clippy::result_large_err)]
fn choose(
    targets: &DelegationTargets,
    request: &SelectionRequest<'_>,
) -> Result<SelectionRecord, SelectionRefusal> {
    let mut reversed = targets.clone();
    reversed.targets.reverse();
    let chosen = select_target(targets, request);
    assert_eq!(chosen, select_target(&reversed, request));
    chosen
}

fn chosen(
    targets: &DelegationTargets,
    request: &SelectionRequest<'_>,
) -> TestResult<SelectionRecord> {
    choose(targets, request)
        .map_err(|refusal| TestError::Unexpected(format!("nothing chosen: {refusal:?}")))
}

/// The child orchestrators in `targets`, startable or not.
fn child_orchestrators(targets: &DelegationTargets) -> Vec<&str> {
    targets
        .targets
        .iter()
        .filter(|target| target.role == CHILD_ORCHESTRATOR_LABEL)
        .map(|target| target.name.as_str())
        .chain(
            targets
                .unsuitable
                .iter()
                .map(|target| target.name.as_str())
                .filter(|name| BUILTIN_CHILD_ORCHESTRATORS.contains(name)),
        )
        .collect()
}

/// AS8, cases 1 and 6.
#[test]
fn a_uia_reaches_the_specialist_the_generic_and_the_quick_helper() -> TestResult {
    let fixture = fixture("")?;
    install_bundled_agents(&fixture.home)?;
    let run = assemble(&fixture)?;
    let targets = run.targets(&run.root())?;
    // The bundled set is really installed.
    assert_eq!(
        targets
            .get("debug-orchestrator")
            .map(|target| target.origin),
        Some(TargetOrigin::Bundled)
    );

    let coding = chosen(
        &targets,
        &unnamed(
            TargetGroup::Orchestrator,
            Some("coding"),
            "Add a flag to the parser",
        ),
    )?;
    assert_eq!(coding.agent, role_names::CODING_ORCHESTRATOR);
    assert_eq!(coding.origin, TargetOrigin::BuiltIn);
    assert_eq!(coding.reason, SelectionReason::Ranked);

    let mixed = chosen(
        &targets,
        &unnamed(
            TargetGroup::Orchestrator,
            Some(MIXED_TASK_KIND),
            "Research the market, then implement the function",
        ),
    )?;
    assert_eq!(mixed.agent, role_names::ROOT_ORCHESTRATOR);
    assert_eq!(mixed.reason, SelectionReason::Generic);

    let small = chosen(
        &targets,
        &unnamed(
            TargetGroup::Worker,
            None,
            "Kurz eine kleine Frage beantworten",
        ),
    )?;
    assert_eq!(small.agent, role_names::UIA_WORKER);
    assert_eq!(small.reason, SelectionReason::Generic);

    let named = SelectionRequest {
        agent: Some(role_names::ROOT_ORCHESTRATOR),
        task_kind: Some("coding"),
        task: "Add a flag to the parser",
        ..SelectionRequest::default()
    };
    let Err(SelectionRefusal::PreferSpecialist { named, specialist }) = choose(&targets, &named)
    else {
        return Err(TestError::Unexpected(
            "the generic orchestrator took a coding task".into(),
        ));
    };
    assert_eq!(named, role_names::ROOT_ORCHESTRATOR);
    assert_eq!(specialist.agent, role_names::CODING_ORCHESTRATOR);
    Ok(())
}

/// An orchestrator for coding tasks that finds more words in the task of
/// [`the_origin_decides_between_orchestrators_of_one_kind`] than the built-in
/// one.
fn coding_lead(name: &str, role: &str) -> String {
    definition(
        &format!("user.agent.{name}@1"),
        role,
        name,
        "[tools]\nadmitted = [\"fs.read\", \"delegate_wave\"]\n[selection]\ntask_kinds = [\"coding\"]\nkeywords = [\"parser\", \"flag\", \"syntax\"]\n",
    )
}

/// AS8, cases 2 and 6.
#[test]
fn the_origin_decides_between_orchestrators_of_one_kind() -> TestResult {
    let request = unnamed(
        TargetGroup::Orchestrator,
        Some("coding"),
        "Add a syntax flag to the parser",
    );
    for role in ["child-orchestrator", "root-orchestrator"] {
        let fixture = fixture("")?;
        install_bundled_agents(&fixture.home)?;
        write_definition(
            &fixture.project.join(".harw"),
            "repo-lead",
            &coding_lead("repo-lead", role),
        )?;
        harw_home::trust_project(&fixture.home, &fixture.project)
            .map_err(ctx("trust the project"))?;

        let run = assemble(&fixture)?;
        let targets = run.targets(&run.root())?;
        // Visible and startable by name, but never chosen by itself.
        assert_eq!(
            targets.get("repo-lead").map(|target| target.origin),
            Some(TargetOrigin::Project),
            "{role}"
        );
        assert_eq!(
            chosen(&targets, &request)?.agent,
            role_names::CODING_ORCHESTRATOR,
            "{role}"
        );

        write_definition(&fixture.home, "own-lead", &coding_lead("own-lead", role))?;
        let run = assemble(&fixture)?;
        let own = chosen(&run.targets(&run.root())?, &request)?;
        assert_eq!(own.agent, "own-lead", "{role}");
        assert_eq!(own.origin, TargetOrigin::Owner, "{role}");
        assert_eq!(own.reason, SelectionReason::Ranked, "{role}");
        assert_eq!(
            own.next.as_deref(),
            Some(role_names::CODING_ORCHESTRATOR),
            "{role}"
        );
    }
    Ok(())
}

/// AS8, case 3. The admission refuses an executor whose `shell.exec` does not
/// arrive, so a started one has it.
#[tokio::test]
async fn a_coding_orchestrator_passes_on_the_shell_it_cannot_call() -> TestResult {
    let fixture = fixture("")?;
    let run = assemble(&fixture)?;
    let coding = run
        .start(&run.root(), role_names::CODING_ORCHESTRATOR)
        .await?;
    let roster = run.assembly.agent_roster();
    let holds_shell = |name: &str| -> TestResult<bool> {
        let entry = roster
            .entry(name)
            .ok_or_else(|| TestError::Unexpected(format!("{name} is not in the roster")))?;
        Ok(entry.tools.iter().any(|tool| tool == "shell.exec"))
    };
    assert!(!holds_shell(role_names::CODING_ORCHESTRATOR)?);
    assert!(holds_shell(role_names::EXECUTOR)?);

    assert!(run.targets(&coding)?.get(role_names::EXECUTOR).is_some());
    run.start(&coding, role_names::EXECUTOR).await?;
    Ok(())
}

/// AS8, case 4.
#[tokio::test]
async fn a_read_only_run_shows_the_executor_as_unsuitable() -> TestResult {
    let fixture = fixture("")?;
    let run = assemble_with(
        EntryKind::Tui,
        &fixture,
        Options {
            permissions: Some(PermissionSet::from_policy([Permission::ReadWorkspace])),
            ..Options::default()
        },
    )?;
    let coding = run
        .start(&run.root(), role_names::CODING_ORCHESTRATOR)
        .await?;

    let targets = run.targets(&coding)?;
    assert!(targets.get(role_names::EXECUTOR).is_none());
    // A target that needs nothing special stays.
    assert!(targets.get(role_names::EXPLORER).is_some());
    let executor = targets
        .unsuitable
        .iter()
        .find(|target| target.name == role_names::EXECUTOR)
        .ok_or(TestError::Missing("the executor is shown as unsuitable"))?;
    assert_eq!(
        run.refusal(&coding, role_names::EXECUTOR).await?,
        format!("child role 'executor' cannot start: {}", executor.reason)
    );
    Ok(())
}

/// AS8, case 5: grants and permissions. The tools of a running child are not
/// readable here; `delegation_rights.rs` in `harw-core` checks them.
#[tokio::test]
async fn a_child_holds_no_grant_its_parent_lacks() -> TestResult {
    let fixture = fixture("[spawn]\nchild_orchestrators = [\"coding-orchestrator\"]\n")?;
    let run = assemble(&fixture)?;
    let root = run.root();
    assert_eq!(
        child_orchestrators(&run.targets(&root)?),
        [role_names::CODING_ORCHESTRATOR]
    );

    let lead = run.start(&root, role_names::ROOT_ORCHESTRATOR).await?;
    let coding = run.start(&lead, role_names::CODING_ORCHESTRATOR).await?;
    let view = |child: &SessionId| -> TestResult<_> {
        run.spawner()?
            .child_recovery_view(child)
            .ok_or(TestError::Missing("the view of a started child"))
    };
    let (lead_view, coding_view) = (view(&lead)?, view(&coding)?);
    // The definition of the root orchestrator says `*`; its parent does not.
    assert_eq!(
        lead_view.allowed_child_orchestrators,
        [role_names::CODING_ORCHESTRATOR]
    );
    assert!(coding_view.allowed_child_orchestrators.is_empty());
    assert_eq!(
        child_orchestrators(&run.targets(&lead)?),
        [role_names::CODING_ORCHESTRATOR]
    );
    assert_eq!(
        run.refusal(&lead, role_names::RESEARCH_ORCHESTRATOR)
            .await?,
        NOT_GRANTED
    );

    let held = run.assembly.sandbox().permissions();
    let lead_request = lead_view.authority.request();
    assert!(
        lead_request
            .iter()
            .all(|permission| held.contains(permission))
    );
    assert!(
        coding_view
            .authority
            .request()
            .iter()
            .all(|permission| lead_request.contains(permission))
    );
    Ok(())
}

/// AS8, case 7: the agent view gets the choice, its origin and its reason.
#[tokio::test]
async fn the_admission_event_carries_the_selection() -> TestResult {
    let fixture = fixture("")?;
    let run = assemble(&fixture)?;
    let root = run.root();
    let record = chosen(
        &run.targets(&root)?,
        &unnamed(
            TargetGroup::Orchestrator,
            Some("coding"),
            "Add a flag to the parser",
        ),
    )?;
    let agent = record.agent.clone();
    let expected = format!(
        "agent={agent} origin={} reason={}",
        record.origin.as_str(),
        record.reason.as_str()
    );

    let mut observed = run.assembly.agent_events().subscribe();
    let call_id = ToolCallId::new();
    run.spawner()?.note_selection(&root, &call_id, record);
    let child = run
        .try_start(&root, &agent, call_id)
        .await?
        .map_err(|error| TestError::Unexpected(error.message))?;

    let mut details = Vec::new();
    while let Ok(event) = observed.try_recv() {
        if let AgentEventKind::Orchestration(event) = event.kind
            && event.child_session_id == child
        {
            details.extend(event.detail);
        }
    }
    assert!(
        details.iter().any(|detail| detail.contains(&expected)),
        "{details:?}"
    );
    Ok(())
}

/// AS8, case 9, without the WorkDriver, which needs its own fixture.
#[tokio::test]
async fn a_root_orchestrator_as_root_starts_both_stewards() -> TestResult {
    let fixture = fixture("")?;
    let run = assemble_with(
        EntryKind::Tui,
        &fixture,
        Options {
            active_agent: Some(role_names::ROOT_ORCHESTRATOR),
            ..Options::default()
        },
    )?;
    let root = run.root();
    let targets = run.targets(&root)?;
    for steward in [role_names::MEMORY_STEWARD, role_names::AGENT_STEWARD] {
        assert!(targets.get(steward).is_some(), "{steward}");
        run.start(&root, steward).await?;
    }
    Ok(())
}

/// Without the key a UIA may start every child orchestrator, itself and
/// through a root orchestrator.
#[tokio::test]
async fn a_uia_without_the_key_reaches_every_child_orchestrator() -> TestResult {
    let fixture = fixture("")?;
    let run = assemble(&fixture)?;
    let root = run.root();
    let direct = run.targets(&root)?;
    let lead = run.start(&root, role_names::ROOT_ORCHESTRATOR).await?;
    let below = run.targets(&lead)?;
    for name in BUILTIN_CHILD_ORCHESTRATORS {
        assert!(direct.get(name).is_some(), "{name} from the UIA");
        assert!(below.get(name).is_some(), "{name} from its orchestrator");
    }
    Ok(())
}

/// The spawner cuts every child with the activation it holds for the root, so
/// it has to be the one the root session starts from.
fn assert_root_activation_is_shared(run: &Run) -> TestResult {
    let session = run.root_session()?;
    assert_eq!(
        session.base_activation(),
        run.assembly.root_activation(),
        "the root session and the spawner disagree"
    );
    Ok(())
}

/// AS8, case 10, one orchestrator.
#[tokio::test]
async fn a_target_the_uia_forbids_stays_unreachable_through_its_orchestrator() -> TestResult {
    let blocked = role_names::RESEARCH_ORCHESTRATOR;
    let fixture = fixture(&format!(
        "[tools]\nforbidden = [\"transfer_to_{blocked}\"]\n"
    ))?;
    let run = assemble(&fixture)?;
    assert_root_activation_is_shared(&run)?;

    let root = run.root();
    let direct = run.targets(&root)?;
    let lead = run.start(&root, role_names::ROOT_ORCHESTRATOR).await?;
    for targets in [direct, run.targets(&lead)?] {
        let offered = child_orchestrators(&targets);
        assert!(!offered.contains(&blocked), "{offered:?}");
        // Only this one is blocked.
        assert!(
            offered.contains(&role_names::CODING_ORCHESTRATOR),
            "{offered:?}"
        );
    }
    for caller in [&root, &lead] {
        assert_eq!(run.refusal(caller, blocked).await?, NOT_GRANTED);
    }
    Ok(())
}

/// AS8, case 10, all of them.
#[tokio::test]
async fn a_uia_with_an_empty_list_opens_no_child_orchestrator_at_all() -> TestResult {
    let fixture = fixture("[spawn]\nchild_orchestrators = []\n")?;
    let run = assemble(&fixture)?;
    assert_root_activation_is_shared(&run)?;

    let root = run.root();
    let direct = run.targets(&root)?;
    // The generic orchestrator needs no grant.
    assert!(direct.get(role_names::ROOT_ORCHESTRATOR).is_some());
    let lead = run.start(&root, role_names::ROOT_ORCHESTRATOR).await?;
    let below = run.targets(&lead)?;
    assert!(below.get(role_names::EXPLORER).is_some());
    for (caller, targets) in [(&root, &direct), (&lead, &below)] {
        assert!(child_orchestrators(targets).is_empty());
        assert_eq!(
            run.refusal(caller, role_names::CODING_ORCHESTRATOR).await?,
            NOT_GRANTED
        );
    }
    Ok(())
}

/// `--agent` takes the unique short name of an own definition and starts it
/// below the ceiling of its base, like a child.
#[test]
fn a_unique_short_name_starts_the_clamped_definition() -> TestResult {
    let fixture = fixture("")?;
    write_definition(
        &fixture.home,
        "own-lead",
        &definition(
            "user.agent.own-lead@1",
            "child-orchestrator",
            "own-lead",
            "[tools]\nadmitted = [\"fs.read\", \"shell.exec\"]\n",
        ),
    )?;
    let run = assemble_with(
        EntryKind::Tui,
        &fixture,
        Options {
            active_agent: Some("own-lead"),
            ..Options::default()
        },
    )?;
    let session = run.root_session()?;
    let context = session
        .spawn_context()
        .ok_or(TestError::Missing("the root has a spawn context"))?;
    assert_eq!(context.organizational_role, AgentRoleId::ChildOrchestrator);
    let activation = session.base_activation();
    assert!(activation.is_tool_enabled(&ToolName::new("fs.read")));
    assert!(!activation.is_tool_enabled(&ToolName::new("shell.exec")));
    Ok(())
}

#[test]
fn an_ambiguous_short_name_is_refused_with_both_ids() -> TestResult {
    let fixture = fixture("")?;
    let ids = ["user.agent.twin-a@1", "user.agent.twin-b@1"];
    for (directory, id) in ["twin-a", "twin-b"].into_iter().zip(ids) {
        write_definition(
            &fixture.home,
            directory,
            &definition(id, "worker", "twin", "[tools]\nadmitted = [\"fs.read\"]\n"),
        )?;
    }
    let result = assemble_with(
        EntryKind::Tui,
        &fixture,
        Options {
            active_agent: Some("twin"),
            ..Options::default()
        },
    );
    match result {
        Err(RuntimeError::Registry { detail }) => {
            for id in ids {
                assert!(detail.contains(id), "{detail}");
            }
            Ok(())
        }
        Err(other) => Err(TestError::Runtime(other)),
        Ok(_) => Err(TestError::Unexpected("an ambiguous name started".into())),
    }
}

/// A hosted session without a definition acts as the root orchestrator.
#[test]
fn a_hosted_session_may_start_every_child_orchestrator() -> TestResult {
    let fixture = fixture("")?;
    let run = assemble_with(EntryKind::SessionHost, &fixture, Options::default())?;
    let session = run.root_session()?;
    let context = session
        .spawn_context()
        .ok_or(TestError::Missing("the root has a spawn context"))?;
    assert_eq!(
        context.allowed_child_orchestrators,
        [harw_agent_dsl::ir_v2::ANY_CHILD_ORCHESTRATOR]
    );
    let targets = run.targets(&run.root())?;
    for name in BUILTIN_CHILD_ORCHESTRATORS {
        assert!(targets.get(name).is_some(), "{name}");
    }
    Ok(())
}
