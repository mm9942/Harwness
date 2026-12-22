//! Runde 9, E7: der echte [`SpawnerDriver`]-Pfad in der Kette
//! UIA → `matrix-game-master` (Kind) → Sitz-Agenten.
//!
//! Live-Befund: jeder Sitz-Aufruf scheiterte mit „Spawn fehlgeschlagen:
//! unknown child parent: <game-master>“, weil die Session des Game Masters
//! während seines Turns (in dem `matrix.run` läuft) nicht im Manager lag. Die
//! Tests bauen genau diese Kette nach: eine externe UIA-Wurzel, der Game
//! Master als ihr admittiertes Kind, dessen Turn ein Werkzeug ruft, das wie
//! `matrix.run` den [`OpContext`] aus dem Ausführungskontext baut und
//! [`MatrixRun::step`] mit dem echten Spawner fährt. Die Sitze sind echte
//! Kind-Agenten mit einem geskripteten Modell.
//!
//! Game Master und Sitze tragen ihre eingebauten Definitionen. Die Sitze
//! starten also nur, weil der Game Master sie in `[delegation] targets`
//! deklariert; sein Modell bekommt sie trotzdem nie angeboten.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, Weak};

use harw_agent_dsl::executable::ExecutableAgentIr;
use harw_agent_dsl::roles::AgentRoleId;
use harw_authority::{Permission, PermissionSet, WorkspaceRegistration, WorkspaceRegistry};
use harw_catalog::AgentSuggestions;
use harw_core::child_controller::{ChildLimits, ChildRegistryFactory};
use harw_core::{
    InMemoryStateStore, ModelFuture, ModelProvider, ModelRequest, ModelResponse, SessionActivation,
    SessionManager, SpawnContext,
};
use harw_core_bridge::OpContextCoreExt;
use harw_extension_api::{
    AgentSpawnError, ExtensionRegistry, ExtensionRegistryBuilder, SpawnInput, ToolProvider,
};
use harw_operations::ServiceMap;
use harw_tools::{
    FunctionToolSpec, JsonSchema, ToolCall, ToolExecutionContext, ToolExecutor, ToolExecutorFuture,
    ToolName, ToolOutput, ToolSpec,
};
use harw_types::{AgentRole, ApprovalActor, TenantId, TokenUsage};

use super::*;

/// Werkzeug des Game Masters im Test: spielt eine Runde. Es heißt wie das
/// echte `matrix.run`, denn die Definition des Game Masters lässt nur die dort
/// genannten Werkzeuge zu.
const STEP_TOOL: &str = "matrix.run";

/// Obergrenze der Phasen je Werkzeugaufruf (eine Runde hat höchstens sieben).
const MAX_STEPS: usize = 20;

/// Ein deklariertes Ziel, das der Game Master seinem Modell zeigen darf.
const VISIBLE_TARGET: &str = "evidence-collector";

/// Gemeinsamer Zustand zwischen Test und Werkzeug.
#[derive(Default)]
struct Shared {
    run: Mutex<Option<MatrixRun>>,
    reports: Mutex<Vec<StepReport>>,
    errors: Mutex<Vec<String>>,
    /// Die Werkzeuge jeder Modellanfrage des Game Masters.
    offered: Mutex<Vec<Vec<ToolSpec>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Sitz-Modell: liest den verlangten Vertrag aus dem letzten Turn-Prompt
/// und antwortet minimal gültig. Nur das Urteil des Umpires bleibt ungültig,
/// dann gilt das neutrale Ersatzurteil des Runners.
struct SeatModel;

fn seat_answer(contract: &str) -> String {
    match contract {
        "briefing_ack" => r#"{"ack":true,"intent":"Wir halten Kurs."}"#.to_owned(),
        "negotiation_request" => r#"{"requests":[]}"#.to_owned(),
        "negotiation_message" => r#"{"messages":[]}"#.to_owned(),
        "player_argument" => r#"{"action":"Die Fraktion verstärkt ihre Präsenz am Hafen.","pros":["Sie hat Leute vor Ort.","Die Lage verlangt Handeln."]}"#.to_owned(),
        "counter_argument" => r#"{"counters":[]}"#.to_owned(),
        "umpire_narration" => {
            r#"{"narrations":[],"round_summary":"Eine ruhige Runde."}"#.to_owned()
        }
        other => format!("unbekannter Vertrag `{other}`"),
    }
}

impl ModelProvider for SeatModel {
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        // Turn-Prompts enden mit „… nach Vertrag `<name>`.“; der letzte
        // Treffer im Verlauf ist der aktuelle Aufruf.
        let history = format!("{:?}", request.history);
        let contract = history
            .rsplit_once("nach Vertrag `")
            .and_then(|(_, rest)| rest.split('`').next())
            .unwrap_or_default()
            .to_owned();
        Box::pin(async move { Ok(ModelResponse::text(seat_answer(&contract))) })
    }
}

/// Modell des Game Masters: erst [`STEP_TOOL`], dann eine Textantwort. Hält
/// die angebotenen Werkzeuge jeder Anfrage fest.
struct GameMasterModel {
    calls: AtomicUsize,
    shared: Arc<Shared>,
}

impl ModelProvider for GameMasterModel {
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        lock(&self.shared.offered).push(request.tools);
        let round = self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if round == 0 {
                Ok(ModelResponse {
                    message: None,
                    tool_calls: vec![ToolCall {
                        id: ToolCallId::new(),
                        name: ToolName::new(STEP_TOOL),
                        arguments: json!({}),
                    }],
                    usage: TokenUsage::default(),
                    ..Default::default()
                })
            } else {
                Ok(ModelResponse::text("Runde gespielt."))
            }
        })
    }
}

/// Registry-Factory für Game Master, Sitze und Beleg-Worker.
struct ChainRegistry {
    slot: Arc<OnceLock<Weak<ManagedAgentSpawner>>>,
    store: Arc<dyn StateStore>,
    shared: Arc<Shared>,
    /// Die eingebauten Definitionen; die mitgelieferten Beleg-Worker haben
    /// hier keine, sie werden im Test auch nie gestartet.
    definitions: HashMap<String, ExecutableAgentIr>,
}

impl ChildRegistryFactory for ChainRegistry {
    fn build_registry(
        &self,
        role: &str,
        _input: &SpawnInput,
        _suggestions: Option<&AgentSuggestions>,
    ) -> Result<ExtensionRegistry, AgentSpawnError> {
        let builder = ExtensionRegistryBuilder::default();
        Ok(if role == role_names::MATRIX_GAME_MASTER {
            // Erst mit einem Spawner bietet der Turn-Loop Delegationsziele an.
            // Der Kreis Spawner → Sitzung → Registry → Spawner bleibt bis zum
            // Ende des Testprozesses bestehen.
            let spawner = self
                .slot
                .get()
                .and_then(Weak::upgrade)
                .ok_or_else(|| AgentSpawnError::new("kein Spawner"))?;
            builder
                .spawner(spawner)
                .tool_provider(Arc::new(StepTool {
                    slot: Arc::clone(&self.slot),
                    store: Arc::clone(&self.store),
                    shared: Arc::clone(&self.shared),
                }))
                .build()
        } else {
            builder.build()
        })
    }

    fn model_for(&self, role: &str) -> Result<Arc<dyn ModelProvider>, AgentSpawnError> {
        Ok(if role == role_names::MATRIX_GAME_MASTER {
            Arc::new(GameMasterModel {
                calls: AtomicUsize::new(0),
                shared: Arc::clone(&self.shared),
            })
        } else {
            Arc::new(SeatModel)
        })
    }

    fn executable_agent_ir(&self, role: &str) -> Option<&ExecutableAgentIr> {
        self.definitions.get(role)
    }
}

#[derive(Clone)]
struct StepTool {
    slot: Arc<OnceLock<Weak<ManagedAgentSpawner>>>,
    store: Arc<dyn StateStore>,
    shared: Arc<Shared>,
}

impl ToolProvider for StepTool {
    fn tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec::Function(FunctionToolSpec {
            name: ToolName::new(STEP_TOOL),
            description: "spielt Phasen wie matrix.run".to_owned(),
            parameters: JsonSchema::default(),
            strict: false,
        })]
    }

    fn executor(&self, name: &ToolName) -> Option<Arc<dyn ToolExecutor>> {
        (name.as_str() == STEP_TOOL).then(|| Arc::new(self.clone()) as Arc<dyn ToolExecutor>)
    }
}

impl ToolExecutor for StepTool {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        _call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let Some(spawner) = self.slot.get().and_then(Weak::upgrade) else {
                return Ok(ToolOutput::error("kein Spawner"));
            };
            // Wie `matrix_game_master_provider` in der Runtime: Sitzung,
            // Turn und Sandbox aus dem Ausführungskontext des Game Masters.
            let mut services = ServiceMap::new();
            <OpContext as OpContextCoreExt>::register_agent_tool_services(
                &mut services,
                spawner,
                Arc::clone(&self.store),
            );
            let ctx = OpContext::new(
                context.session_id().clone(),
                context.turn_id().clone(),
                context.sandbox().clone(),
                services,
            );
            let Some(mut run) = lock(&self.shared.run).take() else {
                return Ok(ToolOutput::error("kein Lauf"));
            };
            let mut lines = Vec::new();
            for _ in 0..MAX_STEPS {
                match run.step(&ctx).await {
                    Ok(report) => {
                        lines.push(report.summary());
                        let phase = report.phase;
                        lock(&self.shared.reports).push(report);
                        if phase == Phase::Rundenende {
                            break;
                        }
                    }
                    Err(error) => {
                        lock(&self.shared.errors).push(error.to_string());
                        break;
                    }
                }
            }
            *lock(&self.shared.run) = Some(run);
            Ok(ToolOutput::text(lines.join("\n")))
        })
    }
}

/// Test-Sandbox (nur lesend) über einem temporären Workspace.
fn chain_sandbox(root: &Path) -> Result<SandboxSpec, Box<dyn std::error::Error>> {
    std::fs::create_dir_all(root.join("ws"))?;
    let registry = WorkspaceRegistry::build(
        root,
        [WorkspaceRegistration {
            tenant: TenantId::from_str("test-tenant"),
            workspace: WorkspaceId::from_str("ws"),
            root: PathBuf::from("ws"),
        }],
    )?;
    let binding = registry.resolve(
        &TenantId::from_str("test-tenant"),
        &WorkspaceId::from_str("ws"),
    )?;
    Ok(SandboxSpec::from_resolved(
        binding,
        PermissionSet::from_policy([Permission::ReadWorkspace]),
    ))
}

/// Alle Kontext-Sektionen, die `definitions` deklarieren, plus die Zielliste
/// des Turn-Loops. Die Kontext-Decke der Wurzel muss sie enthalten, sonst
/// weist die Admission die Kinder ab.
fn declared_sections<'a>(
    definitions: impl IntoIterator<Item = &'a ExecutableAgentIr>,
) -> BTreeSet<String> {
    let mut sections = BTreeSet::from(["delegation.targets".to_owned()]);
    for definition in definitions {
        let program = definition.context_program();
        sections.extend(program.must_include().iter().cloned());
        sections.extend(
            program
                .section_detail()
                .iter()
                .map(|section| section.name().to_owned()),
        );
    }
    sections
}

/// Ergebnis einer Runde durch die Kette.
struct PlayedRound {
    reports: Vec<StepReport>,
    run: MatrixRun,
    /// Die Werkzeuge jeder Modellanfrage des Game Masters.
    offered: Vec<Vec<ToolSpec>>,
}

/// Spielt eine volle Runde durch die Kette UIA → Game Master → Sitze und
/// liefert Schritt-Berichte, Lauf und die Werkzeuge, die das Modell des Game
/// Masters sah.
async fn play_through_the_chain(
    max_children: usize,
) -> Result<PlayedRound, Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let sandbox = chain_sandbox(tmp.path())?;
    let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let manager = Arc::new(Mutex::new(SessionManager::new(events)));
    let slot: Arc<OnceLock<Weak<ManagedAgentSpawner>>> = Arc::new(OnceLock::new());
    let store: Arc<dyn StateStore> = Arc::new(InMemoryStateStore::new());
    let shared = Arc::new(Shared::default());
    *lock(&shared.run) = Some(run()?);
    let definitions =
        harw_registry_defaults::embedded_agents::builtin_agent_definitions(&HashMap::new())?;
    let definition = definitions
        .get(role_names::MATRIX_GAME_MASTER)
        .ok_or("Definition des Game Masters fehlt")?;
    let targets = definition
        .spawn_contract()
        .delegation_targets()
        .ok_or("Game Master deklariert keine Ziele")?
        .to_vec();
    let sections = declared_sections(
        std::iter::once(definition).chain(
            role_names::MATRIX_ROLES
                .iter()
                .filter_map(|seat| definitions.get(*seat)),
        ),
    );
    let factory: Arc<dyn ChildRegistryFactory> = Arc::new(ChainRegistry {
        slot: Arc::clone(&slot),
        store: Arc::clone(&store),
        shared: Arc::clone(&shared),
        definitions,
    });
    let limits = ChildLimits {
        max_active_children_per_parent: max_children,
        ..ChildLimits::conservative()
    };
    let agent = |name: &str| AgentRole::Agent {
        name: name.to_owned(),
    };
    let mut spawner = ManagedAgentSpawner::new(manager, limits).with_role(
        role_names::MATRIX_GAME_MASTER,
        agent(role_names::MATRIX_GAME_MASTER),
        AgentRoleId::RootOrchestrator,
        Arc::clone(&factory),
    );
    // Jedes deklarierte Ziel ist registriert: die vier Sitze und die
    // Beleg-Worker, die das Modell sehen darf.
    for target in &targets {
        spawner = spawner.with_role(
            target.as_str(),
            agent(target),
            AgentRoleId::Worker,
            Arc::clone(&factory),
        );
    }
    // Die UIA ist die extern gefahrene Wurzel (wie in der TUI).
    let uia = SessionId::new();
    let spawner = Arc::new(
        spawner
            .with_external_root_parent(
                uia.clone(),
                SpawnContext {
                    sandbox: sandbox.clone(),
                    suggestions: None,
                    capability_snapshot: None,
                    approval_actor: Some(ApprovalActor::Operator {
                        id: "uia".to_owned(),
                    }),
                    organizational_role: AgentRoleId::UserInterface,
                    allowed_child_orchestrators: Vec::new(),
                    trace: None,
                    ceiling: Some(serde_json::from_value(json!({
                        "sections": sections,
                        "max_trust": "instruction",
                        "budget": { "total": { "total": 1_000_000 }, "per_section": {} },
                    }))?),
                },
                None,
                SessionActivation::default(),
            )
            .map_err(|error| error.message)?,
    );
    slot.set(Arc::downgrade(&spawner))
        .map_err(|_| "Spawner-Slot doppelt gesetzt")?;

    // `transfer_to_matrix-game-master`: der Game Master ist Kind der UIA.
    let game_master = spawner
        .spawn_child_guarded(
            role_names::MATRIX_GAME_MASTER,
            SpawnInput {
                parent_session_id: uia,
                handoff_call_id: ToolCallId::new(),
                instructions: Some("Spiele das Szenario.".to_owned()),
                context: json!({}),
                ceiling: None,
            },
            sandbox,
            None,
        )
        .map_err(|error| error.message)?
        .keep();
    let result = spawner
        .run_child(&game_master, store.as_ref(), TurnInput::user("spiele"))
        .await
        .map_err(|error| error.message)?;
    assert!(
        matches!(result.outcome, TurnOutcome::Completed),
        "{:?}",
        result.outcome
    );
    let errors = lock(&shared.errors).clone();
    assert!(errors.is_empty(), "Schrittfehler: {errors:?}");
    let reports = std::mem::take(&mut *lock(&shared.reports));
    let offered = std::mem::take(&mut *lock(&shared.offered));
    let run = lock(&shared.run).take().ok_or("Lauf kam nicht zurück")?;
    Ok(PlayedRound {
        reports,
        run,
        offered,
    })
}

fn assert_seats_argued(reports: &[StepReport], run: &MatrixRun) {
    let phases: Vec<Phase> = reports.iter().map(|report| report.phase).collect();
    assert_eq!(phases.first(), Some(&Phase::Briefing), "{phases:?}");
    assert!(phases.contains(&Phase::Argumente), "{phases:?}");
    assert!(phases.contains(&Phase::Adjudikation), "{phases:?}");
    assert_eq!(phases.last(), Some(&Phase::Rundenende), "{phases:?}");
    for report in reports {
        assert!(report.technical_stop.is_none(), "{}", report.summary());
        if report.phase == Phase::Adjudikation {
            // Das Urteil ist absichtlich ungültig; gestartet und geantwortet
            // hat der Umpire trotzdem, und seine Erzählung gilt.
            let kinds: Vec<ForfeitKind> = report
                .forfeit_causes
                .iter()
                .map(|forfeit| forfeit.kind)
                .collect();
            assert_eq!(kinds, [ForfeitKind::InvalidAnswer], "{}", report.summary());
        } else {
            assert!(
                report.forfeits.is_empty(),
                "kein Sitz darf passen: {}",
                report.summary()
            );
        }
    }
    let briefing = reports.first().map_or(0, |report| report.calls);
    assert_eq!(briefing, 5, "4 Spieler + Umpire wurden gefragt");
    let arguments = run
        .log()
        .journal
        .entries()
        .filter(|entry| matches!(entry.kind, EntryKind::ArgumentRevealed { .. }))
        .count();
    assert_eq!(arguments, 4, "jeder Spieler brachte ein Argument vor");
    assert_eq!(
        run.log().state.outcomes.len(),
        4,
        "jedes Argument ist entschieden"
    );
    assert_eq!(run.status(), RunStatus::Running);
}

/// Das Modell des Game Masters sieht in keiner Anfrage einen Sitz: weder als
/// `transfer_to_<sitz>` noch als Ziel eines Sammelwerkzeugs. Ein sichtbares
/// Ziel belegt, dass die Anfragen überhaupt Delegationsziele tragen.
fn assert_seats_stay_hidden(offered: &[Vec<ToolSpec>]) -> TestResult {
    assert_eq!(offered.len(), 2, "vor und nach dem Werkzeugaufruf");
    let visible = format!("transfer_to_{VISIBLE_TARGET}");
    for tools in offered {
        let names: Vec<&str> = tools.iter().map(ToolSpec::name).collect();
        assert!(names.contains(&STEP_TOOL), "{names:?}");
        assert!(names.contains(&visible.as_str()), "{names:?}");
        let specs = serde_json::to_string(tools)?;
        for seat in role_names::MATRIX_ROLES {
            assert!(!specs.contains(seat), "{seat} ist sichtbar: {names:?}");
        }
    }
    Ok(())
}

/// Der Game Master als Kind der UIA startet seine Sitze; die Sitze antworten
/// und bringen Argumente vor (vorher: jeder Sitz passte in 14 ms).
#[tokio::test]
async fn seats_argue_when_the_game_master_is_a_child_of_the_uia() -> TestResult {
    let played =
        play_through_the_chain(ChildLimits::conservative().max_active_children_per_parent).await?;
    assert_seats_argued(&played.reports, &played.run);
    assert_seats_stay_hidden(&played.offered)
}

/// Weniger gleichzeitige Kinder als Sitze (Fan-out-Deckel des Modellprofils,
/// oft 3–4): der Treiber verdrängt den am längsten ruhenden Sitz, statt den
/// fünften Sitz 120 s warten und dann passen zu lassen.
#[tokio::test]
async fn seats_argue_under_a_fan_out_cap_below_the_seat_count() -> TestResult {
    let played = play_through_the_chain(3).await?;
    assert_seats_argued(&played.reports, &played.run);
    assert_seats_stay_hidden(&played.offered)
}
