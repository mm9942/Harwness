//! Default-Einstieg von `harw`: Root-Space sicherstellen, Onboarding-Stand
//! prüfen und den Chat über die gemeinsame Runtime-Montage starten.
//!
//! # Beschreibung
//! Fluss: Home auflösen → scaffolden → Konfiguration über
//! [`harw_runtime::load_config`] laden (mit Repo-Vertrauensprüfung) → bei
//! unvollständigem Onboarding den Wizard fahren und neu laden → die
//! Eingangsbeschreibung ([`RuntimeSpec`]) um Modus und aktiven Agenten
//! ergänzen (CONTRACTS-W2d2 E6: der Aufrufer löst beides auf) → Montage über
//! [`RuntimeAssembly::builder`].
//!
//! Dieses Modul montiert **nichts** mehr selbst: Registry, Sandbox,
//! Spawn-Kontext, Kind-Spawner, Freigabekette und Modell-Tool-Fläche entstehen
//! ausschließlich in `harw-runtime` aus dem Einstiegsprofil
//! ([`EntryKind::Tui`] bzw. [`EntryKind::OneShot`]). `chat.rs` liefert nur die
//! Zutaten, die allein die Composition-Root kennt (CONTRACTS-W2d2 §2 C1):
//!
//! - Speicher: durabler Transkript-Speicher und Job-Speicher des aktiven
//!   Profils, Gedächtnis ([`build_memory`]), `secrets:`-Resolver.
//! - Planungsdienste und Ziel-Kontext aus [`ChatStartup`] — für ein
//!   gewöhnliches Projekt von `main.rs` genau einmal geöffnet und hier nur
//!   durchgereicht, sonst nach der Projektauflösung hier geöffnet
//!   ([`DeferredPlanning`]); der Ziel-Kontext gelangt über den privaten
//!   `GoalContextContributor` in die Registry (E11).
//!
//! # Zweige
//! - **Interaktiv** (kein `initial_prompt`): `ChatTuiFactory` implementiert
//!   [`TuiAssemblyFactory`]; dieselbe Fabrik baut die Start-Montage und jede
//!   `/resume`-Montage (E2). Übergabe an [`harw_tui::run_tui`].
//! - **One-shot** (`initial_prompt`): [`EntryKind::OneShot`] mit Modus
//!   (Befund F-154), ein Turn, Antwort auf stdout. Rückfragen löst das Profil
//!   (`AskResolution::RejectTurn`) bereits in der Kette ab; der Zweig
//!   `AwaitingApproval` bleibt defensiv und lehnt ab.
//!
//! # Nebenläufigkeit
//! Synchroner Einstieg. Der One-shot-Zweig startet eine eigene
//! `current_thread`-Tokio-Runtime; der interaktive Zweig überlässt das
//! [`harw_tui::run_tui`]. Die erste Montage entsteht vor dieser Runtime und
//! deshalb im Kontext einer eigenen (`ChatBackground`): deren Aufgaben, etwa
//! die Wiederaufnahme von Jobs, laufen auf einem eigenen Thread, sobald die
//! Oberfläche antworten kann, und bis die TUI endet. Spätere Montagen nutzen
//! die Runtime der TUI. Geteilte Speicher liegen als `Arc` in
//! `ChatRuntimeInputs` und werden je Montage nur per `Arc::clone` weitergegeben
//! — ein `/resume` öffnet nie einen zweiten Speicher auf demselben Verzeichnis.
//!
//! # Fehler
//! Alle Fehler sind menschenlesbare `String`s (Home, Scaffolding,
//! Konfiguration, Montage, TUI, Turn). Ein Provider-Fehler der Montage wird
//! auf den Onboarding-Hinweis abgebildet (`assembly_error`).
//!
//! # Beispiel
//! ```rust,ignore
//! let startup = ChatStartup {
//!     mode: InteractionMode::Chat,
//!     plan: None,
//!     goal_context: None,
//!     deferred_planning: None,
//!     approval: None,
//!     model: None,
//!     agent: None,
//! };
//! chat::run_chat(None, Some("Hallo".to_owned()), None, startup, chat::ChatOptions::default())?;
//! ```

use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use harw_agent_dsl::roles::AgentRoleId;
use harw_config::{ExternalUse, ResolvedConfig};
use harw_core::{
    ApprovalResolution, InteractionMode, ManagedAgentSpawner, ModelMessage, StateStore, TurnInput,
    TurnOutcome, resume_after_approval, run_turn,
};
use harw_extension_api::{ApprovalMode, ContextProvider};
use harw_home::{ProjectMemoryState, ResolvedHomeContext};
use harw_memory::facts::FactStore;
use harw_ops::model_admin::{ModelUseSource, SharedModelUseSource};
use harw_protocol::{SessionEvent, TurnEvent};
use harw_registry_defaults::ConfigAgents;
use harw_runtime::memory_wiring::{SessionFactStores, open_session_fact_stores};
use harw_runtime::{
    AssemblyContributor, AssemblyInputs, AssemblyParts, ConfigTrustReport, EntryKind, ModelSource,
    PlanServices, RootSession, RuntimeAssembly, RuntimeAssemblyBuilder, RuntimeError,
    RuntimeResult, RuntimeSpec, RuntimeStores, job_store_root, open_tier_store,
};
use harw_session_store::{
    HolderKind, JobStore, LastOrigin, SessionLease, SessionStoreError, TranscriptHead,
    TranscriptStore,
};
use harw_tui::{TuiAssemblyFactory, TuiResume, TuiRunOptions, TuiSessionWiring};
use harw_types::{IngressSurface, SessionId, ThreadRef};
use tokio::{runtime::Builder, sync::mpsc::UnboundedSender};

// Requests for device access of the gateway on this machine.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) mod access_source;

use crate::home::resolve_home;
use crate::resume::{
    metadata_unreadable_label, prompt_for_session, resolve_visible_session,
    session_matches_project, visible_sessions,
};
use crate::runtime_entry::{
    LocalMemory, configured_secret_resolver, local_principal, profile_memory_context,
    profile_sessions_root, runtime_spec, transcript_state_store,
};

const ONE_SHOT_APPROVAL_DENIAL: &str = "one-shot mode is non-interactive; approval-gated write or shell calls are denied. \
     Re-run `harw chat` without an initial prompt to review and approve the request interactively.";
const PROMPT_RESUME_CONFLICT: &str = "cannot combine an initial prompt with --resume; use --resume without a prompt for interactive session recovery, or omit --resume for one-shot mode.";
const RESUME_SELECTION_CANCELLED: &str =
    "session resume cancelled; no session was selected, so a new session was not started.";
const PERSONAL_WORK_ISOLATED: &str = "Persönliche Assistenten-Arbeit ist in einem Projekt mit eigenem Gedächtnis noch nicht verfügbar";
const GOAL_WITHOUT_MEMORY: &str =
    "`--goal` ist nicht möglich: Das Projekt-Gedächtnis ist zurzeit nicht benutzbar.";
const REMOTE_WORKSPACE_NEEDS_SESSION: &str = "cannot combine --remote-workspace with a session picker; name the session after --resume, or select the folder later with /remote-workspace use.";
// Die Fehler der Stores nennen den Pfad des Teils; diese Texte nicht.
const PART_PLANNING_FAILED: &str =
    "Die Planung des isolierten Projekts konnte nicht geöffnet werden.";
const PART_GOAL_FAILED: &str = "Das Ziel konnte im isolierten Projekt nicht angelegt werden.";
const JOB_LEDGER_UNRESOLVED: &str = "Der Job-Speicher des Projekts lässt sich nicht bestimmen.";

// Ein Ladestand, wie `harw_runtime::load_config_with_agents` ihn liefert.
type LoadedChatConfig = (ResolvedConfig, ConfigAgents, ConfigTrustReport);

// Die fail-closed Auflösung einer defensiv abgefangenen One-shot-Rückfrage.
fn one_shot_approval_rejection() -> ApprovalResolution {
    ApprovalResolution::Reject {
        reason: ONE_SHOT_APPROVAL_DENIAL.to_owned(),
    }
}

/// Startausstattung des Chats, von der Composition-Root (`main.rs`) gebaut.
///
/// # Description
/// CONTRACTS-W2d2 §1.3. `main.rs` löst `--mode` bzw. `[mode] default` zu
/// `mode` auf, öffnet für ein gewöhnliches Projekt die Planungsdienste
/// **genau einmal** und baut optional den Ziel-Kontext
/// (`harw_plan_bridge::GoalContextProvider`). `chat.rs` öffnet diese Dienste
/// dann nicht erneut — zwei Store-Instanzen auf derselben Datei wären ein
/// Datenverlust-Risiko. In jedem anderen Fall öffnet `main.rs` nichts und
/// setzt `deferred_planning`.
///
/// # Concurrency
/// `Clone`: `mode` ist `Copy`, `plan` besteht aus `Arc`s, `goal_context` ist
/// ein `Arc` — ein Klon teilt dieselben Dienste.
#[derive(Clone)]
pub(crate) struct ChatStartup {
    /// Interaktionsmodus der Wurzelsitzung (`RuntimeSpec::mode_override`).
    pub(crate) mode: InteractionMode,
    /// Planungsdienste; `None` lässt die Plan-Operationen unregistriert.
    pub(crate) plan: Option<PlanServices>,
    /// Kontext-Beitrag für jeden Turn (Ziel-Kontext); `None` heißt keiner.
    pub(crate) goal_context: Option<Arc<dyn ContextProvider>>,
    /// Vom Chat noch zu öffnende Planung; `None` heißt, `plan` und
    /// `goal_context` sind endgültig.
    pub(crate) deferred_planning: Option<DeferredPlanning>,
    /// Explizit gewählter Freigabemodus (`--approval`,
    /// `RuntimeSpec::approval_override`); `None` lässt die Konfiguration
    /// entscheiden.
    pub(crate) approval: Option<ApprovalMode>,
    /// Explizit gewähltes Modell (`--model`, `RuntimeSpec::model_override`)
    /// als Schlüssel, Modell-ID oder Alias; `None` lässt die Vorgabe stehen.
    pub(crate) model: Option<String>,
    /// Explizit gewählte Wurzel-Agentendefinition (`--agent`,
    /// `RuntimeSpec::active_agent`); gewinnt über
    /// `harness.active_agent_definition`. `None` lässt die Konfiguration
    /// entscheiden.
    pub(crate) agent: Option<String>,
}

/// Planung, die die Composition-Root nicht geöffnet hat, weil das Projekt dort
/// nicht als gewöhnlich feststand. Der Chat öffnet sie nach seiner Auflösung.
///
/// Ohne `Debug`: der Zielsatz ist Text der Nutzerin.
#[derive(Clone, Default)]
pub(crate) struct DeferredPlanning {
    /// Der Zielsatz aus `--goal`; der Chat legt ihn genau einmal an.
    pub(crate) goal: Option<String>,
}

/// Zusätzliche Chat-Flags, die `harw-cli/src/cli.rs::ChatArgs` heute noch
/// nicht alle trägt (Scope-Contract §5 Zeile B5: `--all`, `--verbose`,
/// `--add-dir`; diese Datei besitzt nur `resume.rs`/`chat.rs`, nicht
/// `cli.rs`). `Default` bildet exakt das heutige Verhalten ab (kein
/// Projektfilter-Override, keine ausführlichere TUI-Darstellung, keine
/// zusätzlichen Arbeitsverzeichnis-Wurzeln), damit `main.rs` bis zur
/// Ergänzung der fehlenden `ChatArgs`-Felder unverändert
/// `ChatOptions::default()` an [`run_chat`] übergeben kann — sobald `cli.rs`
/// die Felder ergänzt, genügt in `main.rs` je eine Zeile
/// (`all_projects: cli.chat.all`, `verbose: cli.chat.verbose`,
/// `add_dirs: cli.chat.add_dir`) an derselben Konstruktionsstelle.
#[derive(Debug, Clone, Default)]
pub(crate) struct ChatOptions {
    /// `--all`: `harw -r` ohne Selektor zeigt Sessions aller Projekte statt
    /// nur des aktuellen (Contract §4: "`harw -r` zeigt standardmäßig die
    /// Sessions des aktuellen Projekts, `harw -r --all` alle").
    pub(crate) all_projects: bool,
    /// `--verbose`: ausführlichere TUI-Darstellung beim Start (Plan Schritt 2,
    /// Ctrl+O-Äquivalent). Landet als `TuiRunOptions::verbose_tools` in der TUI;
    /// siehe dort für den erwarteten Abnehmer.
    pub(crate) verbose: bool,
    /// `--add-dir`: zusätzliche, für diese Sitzung freigegebene
    /// Arbeitsverzeichnis-Wurzeln, registriert über
    /// `harw_sandbox::ExtraRootsCell` ([`apply_extra_dirs`]).
    pub(crate) add_dirs: Vec<PathBuf>,
    pub(crate) remote_workspace: Option<PathBuf>,
}

/// Installs the process-wide command port (PL-93): `!`/`!!` and, as they
/// migrate, `shell.exec` and `latex.*` start their processes only through the
/// job runtime. Without a port (unsupported platform, store not creatable)
/// they report "no job runtime" instead of spawning anything themselves.
/// PL-97 E3: `[jobs] cgroup_root` and `[jobs] trampoline` (trusted layers
/// only) reach the host port here.
pub(crate) fn install_command_port(
    home: &std::path::Path,
    jobs: &harw_config::harness_config::JobsToml,
) {
    // First installer wins; `SessionJobs::open_with_port` uses the same place.
    harw_command::install_host(
        &harw_runtime::job_wiring::command_jobs_dir(home),
        &harw_runtime::job_wiring::host_port_options(jobs),
    );
}

/// Kürzt die Logs unter `<home>/logs`; ohne laufendes Gateway tut es sonst
/// niemand.
fn cap_worker_logs(home: &Path) {
    if let Err(error) = crate::lifecycle::cap_home_logs(home) {
        tracing::warn!(error = ?error.kind(), "work_driver.log_cap_failed");
    }
}

/// `launcher`, der die Logs vor jedem Start eines Workers begrenzt.
pub(crate) fn capped_launcher(
    home: &Path,
    launcher: harw_tui::WorkDriverLauncher,
) -> harw_tui::WorkDriverLauncher {
    let home = home.to_path_buf();
    Arc::new(
        move |work_id: &harw_types::WorkId, phase: harw_tui::WorkDriverLaunchPhase| {
            if phase == harw_tui::WorkDriverLaunchPhase::Launch {
                cap_worker_logs(&home);
            }
            launcher(work_id, phase)
        },
    )
}

/// Startet den Default-Chat-Pfad.
///
/// # Description
/// Validiert die Kombination aus Prompt und `--resume`, bereitet Home und
/// Konfiguration vor und verzweigt in den One-shot- bzw. interaktiven Pfad
/// (siehe Modul-Doku).
///
/// # Arguments
/// - `home_override` (`Option<PathBuf>`): expliziter Root-Space (`--home`).
/// - `initial_prompt` (`Option<String>`): einmaliger Prompt; ohne ihn wird der
///   interaktive Chat betreten.
/// - `resume_selection` (`Option<Option<String>>`): vorhandene Session
///   fortsetzen; ohne Selector wird sie interaktiv ausgewählt.
/// - `startup` (`ChatStartup`): Modus, Planungsdienste, Ziel-Kontext.
/// - `options` ([`ChatOptions`]): `--all`/`--verbose`/`--add-dir` (Schritt 7 /
///   Contract §5 Zeile B5), bis `cli.rs` die zugehörigen `ChatArgs`-Felder
///   ergänzt per [`ChatOptions::default`] aufrufbar.
///
/// # Returns
/// `Ok(())`, sobald der Turn ausgegeben bzw. die TUI beendet wurde.
///
/// # Errors
/// Ein `String` bei Konflikt Prompt/`--resume`, Home-Auflösung,
/// Scaffolding, Konfiguration, Onboarding, Montage, TUI oder Turn.
///
/// # Concurrency
/// Blockiert den aufrufenden Thread bis zum Ende des Chats.
///
/// # Examples
/// ```rust,ignore
/// run_chat(None, None, Some(None), startup, ChatOptions::default())?; // interaktive Session-Auswahl
/// ```
pub fn run_chat(
    home_override: Option<PathBuf>,
    initial_prompt: Option<String>,
    resume_selection: Option<Option<String>>,
    startup: ChatStartup,
    options: ChatOptions,
) -> Result<(), String> {
    validate_chat_mode(initial_prompt.as_deref(), resume_selection.as_ref())?;

    let home = resolve_home(home_override)?;
    crate::home::ensure_home(&home).map_err(|error| error.to_string())?;
    let cwd = std::env::current_dir().map_err(|error| format!("cwd: {error}"))?;
    let ChatOptions {
        all_projects,
        verbose,
        add_dirs,
        remote_workspace,
    } = options;

    let (entry, surface) = if initial_prompt.is_some() {
        (EntryKind::OneShot, IngressSurface::Cli)
    } else {
        (EntryKind::Tui, IngressSurface::Tui)
    };
    let spec = runtime_spec(entry, &home, &cwd, local_principal(surface));
    // Jedes erneute Laden ersetzt alle drei Teile: weitergereicht wird immer
    // der Stand nach dem letzten Schreiben.
    let (mut config, mut agents, mut trust) = load_chat_config(&spec)?;

    // Ein lokaler Chat braucht immer eine UIA. Fehlt die Auswahl, verwenden
    // wir eine vorhandene UIA oder erzeugen eine minimale lokale Definition;
    // danach wird die Konfiguration neu geladen, damit die Runtime exakt den
    // persistenten Profilwert validiert und montiert.
    if crate::uia_bootstrap::ensure_active_uia(&home, &config, &agents)?.is_some() {
        (config, agents, trust) = load_chat_config(&spec)?;
    }

    // Erststart-Fluss: nur wenn der Home-Workspace noch nicht einsatzbereit ist,
    // führt der Wizard durch die Einrichtung. „Einsatzbereit" heißt: die
    // `onboarding.seen`-Flags sind vollständig ODER es sind bereits ein
    // Default-Provider bzw. Provider gesetzt (robust gegen driftende Flags).
    if !crate::onboarding::workspace_setup_seen(&config) {
        if let crate::onboarding::FirstRun::Server(alias) = crate::onboarding::run_wizard(&home)? {
            // This computer is only a client now: there is no local chat.
            if initial_prompt.is_some() {
                return Err(format!(
                    "Der Prompt wurde nicht gesendet. Verbinden mit: harw attach --host {alias}"
                ));
            }
            let args = crate::cli::AttachArgs {
                in_process: false,
                rollover_preflight: false,
                rollover_recover: None,
                rollover_fetch: false,
                session: None,
                socket: None,
                host: Some(alias),
            };
            return crate::attach_cmd::run(&args, Some(home.clone()));
        }
        (config, agents, trust) = load_chat_config(&spec)?;
    }
    // Veraltete Credential-Pool-Einträge überspringt der Provider-Aufbau nur
    // mit `tracing::warn!` — zusätzlich sichtbar auf stderr, mit dem Befehl
    // zum Aufräumen (nie mit Verweis oder Secret).
    if let Some(hint) = crate::onboarding::stale_pool_hint(&config) {
        eprintln!("{hint}");
    }

    install_command_port(&home, &config.harness.jobs);

    match initial_prompt {
        Some(prompt) => {
            // One-shot path: reads the real `default_provider`/`default_model`
            // unmodified — the UIA model pin never applies here.
            let inputs = ChatRuntimeInputs::new(spec, &config, &agents, startup, verbose)?;
            run_one_shot(&inputs, &prompt, &add_dirs, remote_workspace.as_deref())
        }
        None => {
            // The interactive root receives its UIA provider/model selection
            // through `TuiSessionController`; keep the assembly config's
            // generic defaults untouched so one-shot and worker paths retain
            // their intentional defaults.
            //
            // Der Work-Driver findet den Teil eines isolierten Projekts über den
            // eingestellten Agenten.
            let other_agent = startup.agent.as_ref().is_some_and(|agent| {
                config.harness.active_agent_definition.as_ref() != Some(agent)
            });
            let started_agent = startup.agent.clone();
            // Die Beschreibung des Ladens: `new` ändert sie (z. B. `--model`).
            let loaded_spec = spec.clone();
            let inputs = ChatRuntimeInputs::new(spec, &config, &agents, startup, verbose)?;

            let local_memory = inputs.local_memory.clone();

            let sessions_root = profile_sessions_root(&home)?;
            let project_key = current_project_key(&cwd);
            // `-r` ohne Selektor am Terminal: die Auflösung liefert bewusst
            // keine Sitzung, die Auswahl übernimmt der Picker der TUI. Ohne
            // Terminal hat `prompt_for_session` bereits entschieden, dann
            // bleibt der Picker aus.
            let bare_resume = matches!(resume_selection, Some(None));
            // Bei `--resume` kann eine Auswahl beliebig lange offen stehen;
            // dann lädt die Montage selbst.
            let hand_over = resume_selection.is_none();
            let existing_session_id = resolve_startup_resume_selection(
                &sessions_root,
                resume_selection,
                project_key.as_deref(),
                all_projects,
                Some(&local_memory),
            )?;
            let open_picker_at_start = bare_resume && existing_session_id.is_none();
            if remote_workspace.is_some() && open_picker_at_start {
                return Err(REMOTE_WORKSPACE_NEEDS_SESSION.to_owned());
            }
            let mut factory = ChatTuiFactory::new(inputs, configured_model_source, add_dirs)
                .with_first_folder(remote_workspace);
            if hand_over {
                factory = factory.with_loaded_config(loaded_spec, (config.clone(), agents, trust));
            }
            let background = ChatBackground::new()?;
            let (assembly, wiring) =
                background.assemble(|| factory.assemble(existing_session_id))?;
            let options = TuiRunOptions {
                wiring,
                keybindings_path: harw_home::profile_dir(
                    &home,
                    &harw_home::active_profile_name(&home),
                )
                .ok()
                .map(|dir| dir.join(&config.harness.tui.keybindings_file)),
                verbose_tools: factory.verbose_tools(),
                resume: Some(TuiResume {
                    selector: Box::new(
                        ProfileResumeSelector::new(
                            sessions_root.clone(),
                            cwd.clone(),
                            all_projects,
                        )
                        .with_memory(local_memory.clone()),
                    ),
                    // Wurzel der Transcript-/Meta-Sidecars für den Picker
                    // (Nachbar-Slice, `harw-tui/src/runtime_root.rs`); dieselbe
                    // Wurzel, die `ProfileResumeSelector`/`discover_sessions`
                    // schon für dieses Profil verwenden.
                    session_store_root: sessions_root,
                    open_picker_at_start,
                    factory: Box::new(factory),
                }),
                fixed_agent: None,
            };
            // The profile ledger is shared by projects. Bind LIVE to the
            // same canonical workspace used by the detached launcher below.
            let activity_workspace = assembly
                .sandbox()
                .workspace()
                .canonical_root()
                .to_path_buf();
            let sources = harw_tui::TuiClientSources::default().with_work_driver_activity_filter(
                Arc::new(move |jobs, id| {
                    crate::chat_work_driver::ordinary_activity_matches(
                        jobs,
                        &activity_workspace,
                        id,
                    )
                }),
            );
            #[cfg(all(unix, feature = "onion-terminal-client"))]
            let sources = sources.with_terminals(Arc::new(
                crate::terminal_cmd::WorkspaceSources::new(home.clone()),
            ));
            #[cfg(all(unix, feature = "onion-operator-command-client"))]
            let sources = sources.with_operator_commands(Arc::new(
                crate::operator_command_cmd::WorkspaceSources::new(home.clone()),
            ));
            #[cfg(all(target_os = "linux", feature = "onion"))]
            let sources = sources.with_assistant(Arc::new(
                crate::attach_cmd::hosted::personal::AssistantSources::new(home.clone()),
            ));
            // Requests for device access, when this machine hosts the gateway.
            #[cfg(all(target_os = "linux", feature = "onion"))]
            let sources =
                match access_source::for_profile(&home, &harw_home::active_profile_name(&home)) {
                    Some(access) => sources.with_access_requests(access),
                    None => sources,
                };
            // Die Projekte dieses Rechners, nur für den Menschen am Terminal.
            let sources = match crate::local_projects::for_chat(
                &home,
                &local_memory,
                config
                    .harness
                    .session_listener
                    .share_new_project_root
                    .as_deref(),
                started_agent.as_deref(),
            ) {
                Some(projects) => sources.with_projects(projects),
                None => sources,
            };
            let sources = if config.harness.tools.plan.enabled
                && config.harness.tools.plan.persist
                && assembly
                    .sandbox()
                    .permissions()
                    .contains(harw_authority::Permission::ExecuteProcess)
                // Mit einem anderen `--agent` fände er einen fremden Teil.
                && !(local_memory.is_isolated() && other_agent)
            {
                // `launcher` nimmt offene Starts sofort wieder auf.
                cap_worker_logs(&home);
                let launcher = crate::chat_work_driver::launcher(
                    &home,
                    harw_home::active_profile_name(&home),
                    assembly.sandbox().workspace().canonical_root(),
                );
                sources.with_work_driver(capped_launcher(&home, launcher))
            } else {
                sources
            };
            let running = background.drive(assembly.spawner().cloned())?;
            let result = harw_tui::run_tui_with_sources(assembly, options, sources)
                .map_err(|error| error.to_string());
            drop(running);
            result
        }
    }
}

/// Assembles a fresh scoped work lane through the standard interactive CLI
/// factory. The caller has independently selected and authorized the binding.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn assemble_personal_uia_work(
    spec: RuntimeSpec,
    startup: ChatStartup,
    root_id: SessionId,
    definition: harw_protocol::uia::DefinitionRef,
    route: harw_session_host::uia_catalog::PersonalUiaModelRoute,
    admission: harw_runtime::model::PersonalWorkAdmission,
    driver: Option<Arc<dyn harw_ops::work_driver::personal::PersonalDriverControl>>,
) -> Result<(Arc<RuntimeAssembly>, TuiSessionWiring), String> {
    // Die veränderte Kopie geht nicht an die Montage; sie lädt selbst.
    let (mut config, agents, _trust) = load_chat_config(&spec)?;
    config.harness.active_agent_definition = None;
    install_command_port(&spec.home, &config.harness.jobs);
    let setup = crate::setup_cmd::proposal_contributor(&spec.home, root_id.clone());
    let inputs = ChatRuntimeInputs::new_resolving(
        spec,
        &config,
        &agents,
        startup,
        false,
        MemoryUse::Resolve,
        |home, config| {
            crate::secret_store::open_personal_uia_secret_resolver(home, config, &route.provider)
                .map(|resolver| {
                    resolver.map(|resolver| {
                        Arc::new(resolver)
                            as Arc<dyn harw_provider_http::SecretResolver + Send + Sync>
                    })
                })
        },
    )?;
    let factory = ChatTuiFactory::new(inputs, configured_model_source, Vec::new());
    factory.assemble_with(Some(root_id), |builder| {
        builder
            .personal_work(definition, route.provider, route.model, admission)
            .personal_driver_control(driver)
            .contributor(setup)
    })
}

// Lädt die Konfiguration mit Vertrauensbericht samt gesenkten
// Agentendefinitionen; die erste Montage des interaktiven Chats übernimmt den
// Stand, wenn er für sie noch gilt.
fn load_chat_config(spec: &RuntimeSpec) -> Result<LoadedChatConfig, String> {
    harw_runtime::load_config_with_agents(spec).map_err(|error| error.to_string())
}

// Die Modellquelle des produktiven Pfads: der konfigurierte HTTP-Provider.
fn configured_model_source() -> ModelSource {
    ModelSource::Configured
}

/// Prevents one-shot invocations from silently discarding a requested resume.
///
/// A prompt selects the non-interactive one-shot path, while `--resume`
/// requires the interactive TUI. Keeping this check before home/config work
/// makes the failure deterministic and avoids any session-side effect.
fn validate_chat_mode(
    initial_prompt: Option<&str>,
    resume_selection: Option<&Option<String>>,
) -> Result<(), String> {
    if initial_prompt.is_some() && resume_selection.is_some() {
        return Err(PROMPT_RESUME_CONFLICT.to_owned());
    }

    Ok(())
}

/// Was ein Lauf mit dem aufgelösten Projekt-Gedächtnis tut.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MemoryUse {
    /// Chat und One-shot: registrieren, Projekt-Home anlegen, Speicher öffnen.
    Open,
    /// Persönliche UIA-Arbeit: nur auflösen. Sie bleibt auf dem Ledger des
    /// Profils, öffnet keine Fakten und ist in einem isolierten Projekt nicht
    /// verfügbar.
    #[cfg_attr(not(all(target_os = "linux", feature = "onion")), allow(dead_code))]
    Resolve,
}

/// Alle Zutaten einer Chat-Montage, die über mehrere Montagen geteilt werden.
///
/// # Description
/// Entsteht einmal je Prozess. Speicher, Gedächtnis und Resolver sind hier
/// bereits geöffnet, damit Start- und `/resume`-Montagen dieselben Instanzen
/// teilen (`Arc::clone`), statt Verzeichnisse erneut zu öffnen.
///
/// # Concurrency
/// Nur `Arc`s und Werttypen; wird von `ChatTuiFactory` besessen und
/// ausschließlich gelesen.
struct ChatRuntimeInputs {
    // Eingangsbeschreibung inkl. aufgelöstem Modus und aktivem Agenten.
    spec: RuntimeSpec,
    // Das aufgelöste Projekt-Gedächtnis; alle Projektspeicher unten stammen
    // daraus. Jede Montage prüft ihre Sitzung dagegen.
    local_memory: LocalMemory,
    // Planungsdienste und Ziel-Kontext aus der Composition-Root bzw. aus
    // `project_planning`; `deferred_planning` ist hier immer `None`.
    startup: ChatStartup,
    // Durabler Transkript-Speicher des aktiven Profils.
    state_store: Arc<dyn StateStore>,
    // Derselbe Speicher als Turn-Wächter (Lease je Turn, Kopfprüfung); die
    // Montage meldet ihm ihre Wurzelsitzung an (`adopt_root`).
    turn_guard: Arc<TurnGuardStateStore>,
    // Job-Speicher des aktiven Profils bzw. des isolierten Projekts.
    job_store: Arc<JobStore>,
    // Gedächtnis des aktiven Profils bzw. des isolierten Projekts, falls es
    // geöffnet werden konnte.
    memory: Option<Arc<dyn harw_memory::Memory>>,
    // `secrets:`-Resolver, falls die Konfiguration einen verlangt.
    secret_resolver: Option<Arc<dyn harw_provider_http::SecretResolver + Send + Sync>>,
    // Projekt-Fakten-Wurzel (Memory v3, `docs/design/memory-v3-ltm.md` §2/§4),
    // `<projekt>/.harw/memories` bzw. die des isolierten Projekts. Über
    // `chat_builder` → `RuntimeAssemblyBuilder::fact_stores` an die Montage
    // gebunden (Addendum B, Agent MEM-RUNTIME); die Montage öffnet ohne diesen
    // Wert selbst eine Projekt-Vorgabe unter `home_project.memories_dir()`,
    // dieser bereits geöffnete Store spart ihr das doppelte Öffnen.
    project_facts: Option<Arc<FactStore>>,
    // Globale Fakten-Wurzel (`<home>/profiles/<profil>/memories`), analog zu
    // `project_facts`; Projekt geht laut Design §4 im Lesepfad vor. Bei einem
    // isolierten Projekt immer `None`.
    global_facts: Option<Arc<FactStore>>,
    // `--verbose` (Contract §5 Zeile B5, Plan Schritt 2 Ctrl+O-Äquivalent):
    // wird über `ChatTuiFactory::verbose_tools` als
    // `TuiRunOptions::verbose_tools` an die TUI gereicht.
    verbose: bool,
    // `harness.default_provider` zum Startzeitpunkt; nur für den Hinweis in
    // `assembly_error` (welcher Provider, welche `auth.toml`).
    default_provider: Option<String>,
}

impl ChatRuntimeInputs {
    // Ergänzt `spec` um Modus und aktiven Agenten (E6), öffnet die
    // profilgebundenen Speicher genau einmal und hält `verbose` sowie die
    // Projekt-/Global-Fakten-Wurzeln für die Montage bereit.
    fn new(
        spec: RuntimeSpec,
        config: &ResolvedConfig,
        agents: &ConfigAgents,
        startup: ChatStartup,
        verbose: bool,
    ) -> Result<Self, String> {
        Self::new_resolving(
            spec,
            config,
            agents,
            startup,
            verbose,
            MemoryUse::Open,
            configured_secret_resolver,
        )
    }

    fn new_resolving(
        mut spec: RuntimeSpec,
        config: &ResolvedConfig,
        agents: &ConfigAgents,
        mut startup: ChatStartup,
        verbose: bool,
        memory_use: MemoryUse,
        resolve: impl FnOnce(
            &Path,
            &ResolvedConfig,
        ) -> Result<
            Option<Arc<dyn harw_provider_http::SecretResolver + Send + Sync>>,
            String,
        >,
    ) -> Result<Self, String> {
        spec.mode_override = Some(startup.mode);
        spec.approval_override = startup.approval;
        spec.model_override = startup.model.clone();
        if startup.approval == Some(ApprovalMode::FullAccess) {
            eprintln!(
                "Warnung: Freigabemodus „full“ aktiv – Schreib- und Shell-Aktionen \
                 laufen in dieser Sitzung ohne Rückfrage."
            );
        }
        // `--agent` gewinnt über `harness.active_agent_definition`.
        spec.active_agent = startup
            .agent
            .clone()
            .or_else(|| config.harness.active_agent_definition.clone());

        let home = spec.home.clone();
        let sessions_root = profile_sessions_root(&home)?;
        // Vor jedem Projektspeicher: welches Projekt ist es, und darf dieser
        // Lauf hier arbeiten? Die Identität hängt am eben gesetzten Agenten.
        let local_memory = match memory_use {
            MemoryUse::Open => LocalMemory::open(&spec, config, agents, &sessions_root)?,
            MemoryUse::Resolve => {
                let memory = LocalMemory::resolve(&spec, config, agents, &sessions_root)?;
                if memory.is_isolated() {
                    return Err(PERSONAL_WORK_ISOLATED.to_owned());
                }
                memory
            }
        };
        let context = local_memory.context();
        let deferred = startup.deferred_planning.take();
        if deferred.is_some() || local_memory.is_isolated() {
            let goal = deferred.and_then(|deferred| deferred.goal);
            (startup.plan, startup.goal_context) =
                project_planning(context, config, goal.as_deref())?;
        }
        let turn_guard = Arc::new(TurnGuardStateStore::new(
            transcript_state_store(&sessions_root, cli_thread_for_session),
            sessions_root,
        ));
        let state_store: Arc<dyn StateStore> = turn_guard.clone();
        let job_store = Arc::new(JobStore::new(
            &job_store_root(context).ok_or(JOB_LEDGER_UNRESOLVED)?,
        ));
        let memory = build_memory(context, config, agents);
        let secret_resolver = resolve(&home, config)?;
        let SessionFactStores {
            project: project_facts,
            global: global_facts,
            ..
        } = match memory_use {
            MemoryUse::Open => open_session_fact_stores(context),
            MemoryUse::Resolve => SessionFactStores::default(),
        };

        Ok(Self {
            spec,
            local_memory,
            startup,
            state_store,
            turn_guard,
            job_store,
            memory,
            secret_resolver,
            project_facts,
            global_facts,
            verbose,
            default_provider: config.harness.default_provider.clone(),
        })
    }
}

/// Baut Plan-Dienste und Ziel-Kontext im aufgelösten Projekt-Home, bei einem
/// isolierten Projekt also in dessen Teil, und legt `goal` dort an.
///
/// Ohne Schreibwurzel wird nichts geöffnet.
///
/// # Errors
/// Dienste nicht zu öffnen, leerer Zielsatz, `goal` ohne Planungsfläche oder
/// ohne benutzbares Projekt-Gedächtnis, oder das Ziel wird abgelehnt. Kein Text
/// nennt den Teil.
fn project_planning(
    context: &ResolvedHomeContext,
    config: &ResolvedConfig,
    goal: Option<&str>,
) -> Result<(Option<PlanServices>, Option<Arc<dyn ContextProvider>>), String> {
    if context.memory.write_root().is_none() {
        return match goal {
            Some(_) => Err(GOAL_WITHOUT_MEMORY.to_owned()),
            None => Ok((None, None)),
        };
    }
    let isolated = context.memory.state() == ProjectMemoryState::Isolated;
    let services = crate::build_plan_services(
        &context.project_home,
        &crate::plan_tool_config_from_section(&config.harness.tools.plan)?,
        crate::DEFAULT_PLAN_SPACE,
        crate::DEFAULT_GOAL_SPACE,
    )
    .map_err(|error| {
        if isolated {
            PART_PLANNING_FAILED.to_owned()
        } else {
            error
        }
    })?;
    if let Some(goal) = goal {
        // Mit Store und Zielsatz kann nur noch ein Store ablehnen.
        let from_store = services.goal.is_some() && !goal.trim().is_empty();
        crate::announce_startup_goal(&services, goal).map_err(|error| {
            if isolated && from_store {
                PART_GOAL_FAILED.to_owned()
            } else {
                error
            }
        })?;
    }
    let plan = services.to_runtime();
    let goal_context = plan.as_ref().map(|plan| {
        Arc::new(harw_plan_bridge::GoalContextProvider::new(
            Arc::clone(&plan.goal),
            Arc::clone(&plan.plan),
        )) as Arc<dyn ContextProvider>
    });
    Ok((plan, goal_context))
}

// Setzt den Builder einer Chat-Montage zusammen: Modell, Resolver, Speicher,
// Planungsdienste, Gedächtnis und Ziel-Kontext. Ereigniskanal und
// Wurzelkennung ergänzt der jeweilige Zweig.
fn chat_builder(inputs: &ChatRuntimeInputs, model: ModelSource) -> RuntimeAssemblyBuilder {
    let mut builder = RuntimeAssembly::builder(inputs.spec.clone())
        .model(model)
        .stores(RuntimeStores {
            state_store: Arc::clone(&inputs.state_store),
            job_store: Some(Arc::clone(&inputs.job_store)),
            approval_store: None,
        });
    if let Some(resolver) = inputs.secret_resolver.as_ref() {
        builder = builder.secret_resolver(Arc::clone(resolver));
    }
    // Live-Modellwechsel: wechselt die Sitzung auf einen Provider mit
    // `secrets:`-Referenz, öffnet die Montage den versiegelten Speicher
    // nachträglich (beim Start wird er nur für den Vorgabe-Provider geöffnet).
    builder = builder.secret_resolver_opener(secret_resolver_opener(&inputs.spec.home));
    if let Some(plan) = inputs.startup.plan.as_ref() {
        builder = builder.plan_services(plan.clone());
    }
    if let Some(memory) = inputs.memory.as_ref() {
        builder = builder.memory(Arc::clone(memory));
    }
    builder = builder.fact_stores(inputs.project_facts.clone(), inputs.global_facts.clone());
    if let Some(provider) = inputs.startup.goal_context.as_ref() {
        builder = builder.contributor(Arc::new(GoalContextContributor {
            provider: Arc::clone(provider),
        }));
    }
    #[cfg(all(unix, feature = "onion-files-client"))]
    if let Some(hosts) = crate::host_files::contributor(&inputs.spec.home) {
        builder = builder.contributor(hosts);
    }
    builder
}

// Öffner für den `secrets:`-Resolver eines Live-Modellwechsels: derselbe Weg
// wie beim Start (`secret_store::open_configured_secret_resolver`), nur erst
// dann, wenn ein Wechsel ihn braucht.
fn secret_resolver_opener(home: &Path) -> Arc<harw_runtime::live_model::SecretResolverOpener> {
    let home = home.to_path_buf();
    Arc::new(
        move |config: &ResolvedConfig| -> Result<Option<harw_runtime::live_model::SharedSecretResolver>, String> {
            crate::secret_store::open_configured_secret_resolver(&home, config).map(|resolver| {
                resolver.map(|resolver| {
                    Arc::new(resolver) as harw_runtime::live_model::SharedSecretResolver
                })
            })
        },
    )
}

// Bildet einen Montagefehler auf eine menschenlesbare Meldung ab; ein
// Provider-Fehler nennt den Provider und die `auth.toml` des Homes (dort
// liegt `credential_pool.<provider>`) und verweist auf das Onboarding.
fn assembly_error(inputs: &ChatRuntimeInputs, error: RuntimeError) -> String {
    match error {
        RuntimeError::Provider { detail } => provider_setup_error(
            &detail,
            inputs.default_provider.as_deref(),
            &harw_home::auth_path(&inputs.spec.home),
        ),
        other => other.to_string(),
    }
}

// Text der Provider-Startfehlermeldung; getrennt, damit er ohne Montage
// testbar ist.
fn provider_setup_error(detail: &str, provider: Option<&str>, auth_path: &Path) -> String {
    let provider = provider.unwrap_or("<default_provider>");
    format!(
        "Provider-Einrichtung unvollständig: {detail}. Prüfe den Verweis in \
         providers/{provider}.toml und den Eintrag credential_pool.{provider} in {} \
         oder führe harw onboard erneut aus.",
        auth_path.display()
    )
}

/// Hängt den Ziel-Kontext der Composition-Root in die Wurzel-Registry.
///
/// # Description
/// CONTRACTS-W2d2 E11. Additiv und rechteneutral: registriert genau einen
/// [`ContextProvider`] über `ExtensionRegistryBuilder::context_provider`
/// (inkl. Namensraum-Kollisionsprüfung). Scheitert die Registrierung, bricht
/// die Montage ab; der dabei geleerte Registry-Bauer wird nie verwendet.
///
/// # Concurrency
/// `Send + Sync`: hält nur ein `Arc<dyn ContextProvider>`.
struct GoalContextContributor {
    // Der von `main.rs` gebaute Kontext-Provider.
    provider: Arc<dyn ContextProvider>,
}

impl AssemblyContributor for GoalContextContributor {
    fn contribute(
        &self,
        _inputs: &AssemblyInputs<'_>,
        parts: &mut AssemblyParts,
    ) -> RuntimeResult<()> {
        let registry = std::mem::take(&mut parts.registry);
        parts.registry = registry
            .context_provider(Arc::clone(&self.provider))
            .map_err(|error| RuntimeError::Registry {
                detail: format!("could not register the goal context provider: {error}"),
            })?;
        Ok(())
    }
}

/// Baut Montagen für den interaktiven Chat — beim Start und bei `/resume`.
///
/// # Description
/// CONTRACTS-W2d2 E2. Jede Montage bekommt ein frisches
/// [`TuiSessionWiring`] (Controller + Ereigniskanal), eine optional gewählte
/// Wurzelkennung und dieselben geteilten Speicher aus `ChatRuntimeInputs`.
///
/// # Concurrency
/// Zustandslos außer Lesezugriff auf `self`.
struct ChatTuiFactory {
    // Geteilte Zutaten aller Montagen dieses Prozesses.
    inputs: ChatRuntimeInputs,
    // Quelle des Wurzel-Modells je Montage (produktiv: `Configured`).
    model: fn() -> ModelSource,
    // `--add-dir`-Wurzeln (Contract §5 Zeile B5); jede Montage bekommt eine
    // frische `harw_sandbox::ExtraRootsCell` (siehe `RuntimeServices`), daher
    // registriert [`Self::assemble`] sie bei jedem Aufruf erneut — sonst
    // gingen sie bei jedem `/resume` verloren.
    add_dirs: Vec<PathBuf>,
    // Remote-Ordner aus `--remote-workspace`; nur die erste Montage nimmt ihn.
    first_folder: std::sync::Mutex<Option<PathBuf>>,
    // Beim Start geladene Konfiguration samt ihrer Beschreibung; nur die erste
    // Montage nimmt sie, `/new` und `/resume` lesen den aktuellen Stand.
    loaded: std::sync::Mutex<Option<(RuntimeSpec, LoadedChatConfig)>>,
}

impl ChatTuiFactory {
    /// Returns the CLI verbosity selected for every runtime assembled by this factory.
    fn verbose_tools(&self) -> bool {
        self.inputs.verbose
    }

    // Übernimmt die Zutaten, die Modellquelle und die `--add-dir`-Wurzeln.
    fn new(inputs: ChatRuntimeInputs, model: fn() -> ModelSource, add_dirs: Vec<PathBuf>) -> Self {
        Self {
            inputs,
            model,
            add_dirs,
            first_folder: std::sync::Mutex::new(None),
            loaded: std::sync::Mutex::new(None),
        }
    }

    // Der Agent der ersten Montage darf diesen Remote-Ordner lesen.
    fn with_first_folder(mut self, folder: Option<PathBuf>) -> Self {
        self.first_folder = std::sync::Mutex::new(folder);
        self
    }

    // Die erste Montage übernimmt diesen mit `spec` geladenen Stand.
    fn with_loaded_config(mut self, spec: RuntimeSpec, loaded: LoadedChatConfig) -> Self {
        self.loaded = std::sync::Mutex::new(Some((spec, loaded)));
        self
    }

    fn take_loaded_config(&self) -> Option<(RuntimeSpec, LoadedChatConfig)> {
        self.loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn take_first_folder(&self) -> Option<PathBuf> {
        self.first_folder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn assemble_with(
        &self,
        root_session_id: Option<SessionId>,
        configure: impl FnOnce(RuntimeAssemblyBuilder) -> RuntimeAssemblyBuilder,
    ) -> Result<(Arc<RuntimeAssembly>, TuiSessionWiring), String> {
        self.inputs
            .local_memory
            .check_session(root_session_id.as_ref())?;
        let wiring = TuiSessionWiring::new();
        #[cfg(all(unix, feature = "onion-agent-tools-client"))]
        let wiring = wiring.with_remote_workspace(crate::tool_cmd::remote::tui_runner(
            self.inputs.spec.home.clone(),
            None,
        ));
        let mut builder = configure(wiring.install(chat_builder(&self.inputs, (self.model)())));
        if let Some(id) = root_session_id {
            builder = builder.root_session_id(id);
        }
        if let Some((spec, loaded)) = self.take_loaded_config() {
            builder = builder.with_loaded_config(&spec, loaded);
        }
        let assembly = builder
            .build()
            .map_err(|error| assembly_error(&self.inputs, error))?;
        apply_extra_dirs(&assembly, &self.add_dirs);
        self.inputs
            .turn_guard
            .adopt_root(assembly.root_session_id());
        tag_session_project(
            &self.inputs.spec.home,
            &self.inputs.spec.cwd,
            assembly.root_session_id(),
        );
        tracing::info!(
            session_id = %assembly.root_session_id(),
            "chat.tui.assembled"
        );
        Ok((Arc::new(assembly), wiring))
    }
}

/// Wie oft der Hintergrund-Thread prüft, ob die Oberfläche bereit ist.
const SCREEN_READY_POLL: Duration = Duration::from_millis(10);
/// So lange wartet das Beenden höchstens auf blockierende Hintergrundarbeit.
const BACKGROUND_STOP_LIMIT: Duration = Duration::from_secs(2);

/// Laufzeit der Hintergrundarbeit der ersten Montage.
///
/// # Description
/// Die Montage startet Job-Wiederaufnahme, Kind-Reaper und Job-Meldungen mit
/// `tokio::spawn`. In dieser `current_thread`-Runtime bleiben sie eingereiht,
/// bis [`Self::drive`] sie antreibt: eine gescheiterte Montage hat dann noch
/// keinen Job übernommen.
struct ChatBackground {
    runtime: tokio::runtime::Runtime,
}

impl ChatBackground {
    fn new() -> Result<Self, String> {
        Builder::new_current_thread()
            .enable_all()
            .build()
            .map(|runtime| Self { runtime })
            .map_err(|error| format!("could not start local runtime: {error}"))
    }

    // Nur `enter`, kein `block_on`: die Montage darf selbst blockieren.
    fn assemble<T>(&self, build: impl FnOnce() -> T) -> T {
        let _context = self.runtime.enter();
        build()
    }

    /// Treibt die eingereihten Aufgaben auf einem eigenen Thread an, sobald
    /// die Oberfläche Freigabe-Fragen von Kindern annimmt. Ohne `spawner`
    /// beginnt er sofort.
    ///
    /// # Errors
    /// Der Thread lässt sich nicht starten; dann lief keine Aufgabe.
    fn drive(
        self,
        spawner: Option<Arc<ManagedAgentSpawner>>,
    ) -> Result<RunningChatBackground, String> {
        let runtime = self.runtime;
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let (finished_tx, finished) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("harw-chat-jobs".to_owned())
            .spawn(move || {
                let mut ready = true;
                // Die Referenz endet vor dem Antreiben: sonst überlebte eine
                // mit `/new` ersetzte Montage in diesem Thread.
                if let Some(spawner) = spawner {
                    while !spawner.child_approvals_relayable() {
                        if !matches!(
                            stopped.try_recv(),
                            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                        ) {
                            ready = false;
                            break;
                        }
                        std::thread::sleep(SCREEN_READY_POLL);
                    }
                }
                if ready {
                    runtime.block_on(async {
                        let _ = stopped.await;
                    });
                }
                runtime.shutdown_timeout(BACKGROUND_STOP_LIMIT);
                drop(finished_tx);
            })
            .map_err(|error| format!("could not start background thread: {error}"))?;
        Ok(RunningChatBackground {
            stop: Some(stop),
            finished,
        })
    }
}

/// Die angetriebene Hintergrundarbeit; `Drop` beendet sie mit Zeitgrenze.
struct RunningChatBackground {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    // Schließt, sobald der Thread fertig ist.
    finished: std::sync::mpsc::Receiver<()>,
}

impl Drop for RunningChatBackground {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        // Kein `join`: ein blockiertes Werkzeug darf das Beenden nicht aufhalten.
        let limit = BACKGROUND_STOP_LIMIT + Duration::from_secs(1);
        if self.finished.recv_timeout(limit) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            tracing::warn!("chat.background.stop_timeout");
        }
    }
}

// Angenommene Fäden aus `/dream review` warten bei den Vorschlägen der hier
// beheimateten Assistentin.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn bind_follow_ups(home: &Path, assembly: &RuntimeAssembly) {
    if !assembly
        .services()
        .bind_follow_up_sink(crate::personal_uia_intents::follow_up_sink(home))
    {
        tracing::warn!("chat.follow_ups.already_bound");
    }
}

#[cfg(not(all(target_os = "linux", feature = "onion")))]
fn bind_follow_ups(_home: &Path, _assembly: &RuntimeAssembly) {}

// Modellverweise der persönlichen UIAs für die Slash-Kommandos einer Montage.
// Ihr Profil-Home steht erst nach dem Bau fest; bis dahin ist die Quelle nicht
// lesbar, und es wird nichts entfernt.
#[derive(Default)]
struct AssemblyModelUses(OnceLock<SharedModelUseSource>);

impl AssemblyModelUses {
    fn bind(&self, home: &ResolvedHomeContext) {
        if self
            .0
            .set(crate::models::model_use_source::shared(home))
            .is_err()
        {
            tracing::warn!("chat.model_uses.already_bound");
        }
    }
}

impl ModelUseSource for AssemblyModelUses {
    fn uses(&self) -> Result<Vec<ExternalUse>, String> {
        self.0.get().map_or_else(
            || Err("model use source is not bound".to_owned()),
            |source| source.uses(),
        )
    }

    fn with_stable_uses(
        &self,
        home: &ResolvedHomeContext,
        action: &mut dyn FnMut(),
    ) -> Result<(), String> {
        self.0
            .get()
            .ok_or_else(|| "model use source is not bound".to_owned())?
            .with_stable_uses(home, action)
    }
}

impl TuiAssemblyFactory for ChatTuiFactory {
    fn assemble(
        &self,
        root_session_id: Option<SessionId>,
    ) -> Result<(Arc<RuntimeAssembly>, TuiSessionWiring), String> {
        let first_folder = self.take_first_folder();
        // Nur der interaktive lokale Chat; One-shot und die persönliche
        // Arbeitsspur gehen nicht durch diese Methode.
        let model_uses = Arc::new(AssemblyModelUses::default());
        let shared_uses: SharedModelUseSource = model_uses.clone();
        #[cfg(all(unix, feature = "onion-agent-tools-client"))]
        {
            use harw_local_host::remote_folder::{RemoteFolderChoice, RemoteFolderTools};

            use crate::tool_cmd::remote::{tui_runner, use_folder_at_start};

            // Je Montage eine eigene Auswahl: ein Sitzungswechsel beendet sie.
            let tools = RemoteFolderTools::new(RemoteFolderChoice::default());
            let (assembly, wiring) = self.assemble_with(root_session_id, |builder| {
                builder
                    .with_model_use_source(shared_uses)
                    .contributor(tools.contributor())
            })?;
            model_uses.bind(assembly.home_context());
            tools.bind(&assembly);
            bind_follow_ups(&self.inputs.spec.home, &assembly);
            let home = self.inputs.spec.home.clone();
            if let Some(path) = first_folder {
                use_folder_at_start(home.clone(), tools.clone(), path)?;
            }
            Ok((
                assembly,
                wiring.with_remote_workspace(tui_runner(home, Some(tools))),
            ))
        }
        #[cfg(not(all(unix, feature = "onion-agent-tools-client")))]
        {
            if first_folder.is_some() {
                return Err("this build cannot read remote workspaces".to_owned());
            }
            let (assembly, wiring) = self.assemble_with(root_session_id, |builder| {
                builder.with_model_use_source(shared_uses)
            })?;
            model_uses.bind(assembly.home_context());
            bind_follow_ups(&self.inputs.spec.home, &assembly);
            Ok((assembly, wiring))
        }
    }
}

/// CLI-owned bridge from durable profile transcripts to the TUI `/resume`
/// runtime boundary.
///
/// # Projektfilter (Schritt 7, Contract §5 Zeile B5)
/// `runtime_root.rs` (Nachbar-Slice B3) baut `SessionEntry`s bereits selbst
/// aus `available_sessions()` (unverändert, dieser Trait-Methode) plus
/// `TuiResume::session_store_root` (siehe dessen `session_entries`-Helfer
/// und `app.push_line`-Aufrufer `app.open_session_picker`) — dieser Typ
/// liefert also **keinen** eigenen `Vec<SessionEntry>`-Baustein, sondern
/// wendet den Projektfilter direkt auf die von `available_sessions()`
/// gelieferte ID-Liste an. Ein späteres `Ctrl+A` (`SessionPicker::show_all`)
/// kann diesen Filter zur Laufzeit noch nicht umschalten, da
/// `ResumeSessionSelector::available_sessions` keinen `all`-Parameter
/// entgegennimmt; `self.all` gilt bis dahin nur für den Startwert aus
/// `--all`.
struct ProfileResumeSelector {
    sessions_root: PathBuf,
    // Arbeitsverzeichnis des Prozesses; nötig, um den Projekt-Schlüssel für
    // den Filter in [`ResumeSessionSelector::available_sessions`] zu
    // ermitteln (Schritt 7 Projektfilter).
    cwd: PathBuf,
    // `--all` (Contract §5 Zeile B5): hebt den Projektfilter auf.
    all: bool,
    // Das Projekt-Gedächtnis des Chats. Ein isoliertes Projekt zeigt nur seine
    // eigenen Sitzungen; `None` (nur Tests) prüft nichts.
    memory: Option<LocalMemory>,
}

impl ProfileResumeSelector {
    fn new(sessions_root: PathBuf, cwd: PathBuf, all: bool) -> Self {
        Self {
            sessions_root,
            cwd,
            all,
            memory: None,
        }
    }

    fn with_memory(mut self, memory: LocalMemory) -> Self {
        self.memory = Some(memory);
        self
    }

    fn discover(&self) -> Result<Vec<crate::resume::DiscoveredSession>, String> {
        visible_sessions(&self.sessions_root, self.memory.as_ref())
    }
}

impl harw_tui::app::ResumeSessionSelector for ProfileResumeSelector {
    fn available_sessions(&self) -> Result<Vec<SessionId>, String> {
        let project_key = current_project_key(&self.cwd);
        // Die Sitzungen eines isolierten Projekts sind schon genau seine.
        let unfiltered = self.all || self.memory.as_ref().is_some_and(LocalMemory::is_isolated);
        Ok(self
            .discover()?
            .into_iter()
            .filter(|session| {
                unfiltered || session_matches_project(session, project_key.as_deref())
            })
            // Runde 5, Teil H: Sitzungen ohne jeden Turn (z. B. Platzhalter
            // früherer Starts) blendet der Picker aus; `--all` und eine
            // explizite ID (`resolve_session`) erreichen sie weiterhin.
            .filter(|session| self.all || !crate::resume::is_empty_session(session))
            .map(|session| session.id)
            .collect())
    }

    fn resolve_session(&self, selector: &str) -> Result<SessionId, String> {
        // Die Prüfung gehört hierher: die TUI schreibt `last_opened_at`, bevor
        // sie die Sitzung montiert.
        let sessions = self.discover()?;
        resolve_visible_session(
            &self.sessions_root,
            &sessions,
            selector,
            self.memory.as_ref(),
        )
    }
}

/// Ermittelt den Projekt-Schlüssel des aktuellen Arbeitsverzeichnisses für
/// den `-r`-Projektfilter (Contract §3/§4).
///
/// # Returns
/// `None` bei Erkennungsfehlern (z. B. `cwd` nicht kanonisierbar) — der
/// Filter behandelt das dann symmetrisch zu Sessions ohne `project_key`
/// (siehe [`crate::resume::session_matches_project`]).
fn current_project_key(cwd: &Path) -> Option<String> {
    match harw_home::project::discover_project(cwd, &[]) {
        Ok(project) => Some(harw_home::project::project_key(&project.root)),
        Err(error) => {
            tracing::warn!(%error, "resume: konnte Projekt-Schlüssel nicht ermitteln");
            None
        }
    }
}

// Ordnet eine Session einmalig dem Projekt des Arbeitsverzeichnisses zu, damit
// der `-r`-Projektfilter sie wiederfindet. Eine bereits zugeordnete Session
// behält ihr Projekt (ein `--all`-Resume aus einem anderen Projekt hängt sie
// nicht um). Best-effort: Fehler werden geloggt und blockieren den Start nie.
// Bei einem isolierten Projekt zählt dessen eingetragener Ordner.
fn tag_session_project(home: &Path, cwd: &Path, session_id: &SessionId) {
    let project = match harw_home::project::discover_project(cwd, &[]) {
        Ok(project) => project,
        Err(error) => {
            tracing::warn!(%error, "resume: Projekt für Session-Zuordnung nicht erkannt");
            return;
        }
    };
    let project_root = match profile_memory_context(home, cwd) {
        Ok(context) if context.memory.state() == ProjectMemoryState::Isolated => {
            context.memory.project_root().to_path_buf()
        }
        Ok(_) => project.root,
        Err(error) => {
            tracing::warn!(%error, "resume: Projekt für Session-Zuordnung nicht prüfbar");
            return;
        }
    };
    let sessions_root = match profile_sessions_root(home) {
        Ok(root) => root,
        Err(error) => {
            tracing::warn!(%error, "resume: Session-Verzeichnis nicht auflösbar");
            return;
        }
    };
    match harw_session_store::meta::load_or_derive(&sessions_root, session_id) {
        Ok(meta) if meta.project_key.is_some() => {}
        Ok(_) => {
            let key = harw_home::project::project_key(&project_root);
            if let Err(error) = harw_session_store::meta::set_project(
                &sessions_root,
                session_id,
                Some(cwd),
                Some(&project_root),
                Some(&key),
            ) {
                tracing::warn!(session = %session_id, %error, "resume: Projekt-Zuordnung nicht gespeichert");
            }
        }
        Err(error) => {
            tracing::warn!(session = %session_id, %error, "resume: Session-Meta nicht lesbar");
        }
    }
}

/// Registriert `--add-dir`-Wurzeln sitzungsweit über
/// `assembly.services().extra_roots()` (`harw_sandbox::ExtraRootsCell`,
/// bereits von A8/B1 bereitgestellt).
///
/// # Description
/// Ein abgelehnter Kandidat (z. B. `TooMany`, `AncestorOfPrimary`) wird nur
/// mit `tracing::warn!` gemeldet — ein ungültiges `--add-dir` darf den
/// Chatstart nicht verhindern, analog zu [`build_memory`].
fn apply_extra_dirs(assembly: &RuntimeAssembly, add_dirs: &[PathBuf]) {
    if add_dirs.is_empty() {
        return;
    }
    let primary_root = assembly.spec().cwd.clone();
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    let extra_roots = assembly.services().extra_roots();
    for dir in add_dirs {
        if let Err(error) = extra_roots.add(dir, false, &primary_root, user_home.as_deref()) {
            tracing::warn!(
                path = %dir.display(),
                %error,
                "--add-dir: Wurzel wurde nicht registriert"
            );
        }
    }
}

/// Resolves startup `--resume` input without allowing a selector to fall back
/// to a freshly-created session.
///
/// # Description
/// `Some(None)` (bare `-r`) unterscheidet zwei Fälle: an einem Terminal gibt
/// diese Funktion `Ok(None)` zurück (frische Sitzung; die eigentliche
/// Auswahl übernimmt der TUI-Picker über `TuiResume::selector`, dessen
/// `available_sessions()` denselben Projektfilter anwendet, siehe
/// [`ProfileResumeSelector`]). Ohne Terminal (Pipes, nicht-interaktive Tests)
/// bleibt [`prompt_for_session`] der einzig mögliche Weg und respektiert
/// denselben Projektfilter wie der Picker.
///
/// Mit `memory` sind in einem isolierten Projekt nur dessen eigene Sitzungen
/// wählbar, auch mit `--all`, und jede gewählte Sitzung wird geprüft
/// ([`LocalMemory::check_session`]).
fn resolve_startup_resume_selection(
    sessions_root: &Path,
    resume_selection: Option<Option<String>>,
    current_project_key: Option<&str>,
    all_projects: bool,
    memory: Option<&LocalMemory>,
) -> Result<Option<SessionId>, String> {
    let Some(selector) = resume_selection else {
        return Ok(None);
    };

    let sessions = visible_sessions(sessions_root, memory)?;
    match selector {
        Some(selector) => {
            resolve_visible_session(sessions_root, &sessions, &selector, memory).map(Some)
        }
        None if std::io::stdin().is_terminal() => {
            // Ein Terminal bekommt den Vollbild-Picker der TUI statt eines
            // blockierenden stdin-Prompts vor dem eigentlichen Start (siehe
            // Funktions- und `prompt_for_session`-Doku).
            Ok(None)
        }
        None => {
            let unfiltered = all_projects || memory.is_some_and(LocalMemory::is_isolated);
            let filtered: Vec<crate::resume::DiscoveredSession> = sessions
                .into_iter()
                .filter(|session| {
                    unfiltered || session_matches_project(session, current_project_key)
                })
                .collect();
            let unreadable = memory.map_or("metadata unreadable", |memory| {
                metadata_unreadable_label(&memory.context().home)
            });
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            let id =
                prompt_for_session(&filtered, unreadable, &mut stdin.lock(), &mut stdout.lock())
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| RESUME_SELECTION_CANCELLED.to_owned())?;
            if let Some(memory) = memory {
                memory.check_session(Some(&id))?;
            }
            Ok(Some(id))
        }
    }
}

/// Baut das persistente Memory-Backend für die Chat-Session.
///
/// # Beschreibung
/// Ist eine aktive UIA konfiguriert (`config.harness.active_uia_definition`
/// löst über `agents.agent_definition_dirs`/`agents.executable_agents` auf
/// eine Definition mit `role = "user-interface"` auf), öffnet diese Funktion
/// einen [`harw_memory::FileMemoryStore`] unter `<agent_dir>/memory/` — dem
/// **eigenen** Gedächtnis dieser UIA (Structure Plan §3: "jede UIA-Identität
/// hat ihr eigenes Gedächtnis"). Sonst (kein aktiver Agent, Agent nicht
/// auflösbar, oder eine andere Rolle) fällt sie auf die bisherige globale
/// Wurzel `<home>/profiles/<active-profile>/memories/` zurück — unverändertes
/// Verhalten für Root-Orchestrator-/Worker-Einstiege.
///
/// Ein isoliertes Projekt hat unabhängig davon seinen eigenen Speicher
/// ([`open_tier_store`]); beide Wurzeln oben bleiben dann unberührt.
///
/// Gibt in jedem Fall einen `Arc<dyn harw_memory::Memory>` zurück. Schlägt das
/// Öffnen fehl oder ist die Projekt-Registry beschädigt, fällt die Funktion auf
/// `None` zurück — die `/memory`-Op meldet dann `NotAvailable`, der restliche
/// Chat läuft weiter.
fn build_memory(
    context: &ResolvedHomeContext,
    config: &ResolvedConfig,
    agents: &ConfigAgents,
) -> Option<Arc<dyn harw_memory::Memory>> {
    let ordinary_root = uia_agent_memory_root(config, agents)
        .unwrap_or_else(|| context.profile_dir.join("memories"));
    open_tier_store(context, &ordinary_root).map(|store| store as Arc<dyn harw_memory::Memory>)
}

/// Liefert `<agent_dir>/memory/`, wenn eine aktive UIA konfiguriert ist,
/// sonst `None`.
///
/// # Beschreibung
/// Löst `config.harness.active_uia_definition` (dieselbe Konfiguration, die
/// `harw-runtime`s `resolve_active_uia` für die Registry-Montage verwendet)
/// über `agents.agent_definition_dirs` auf den Agentenordner auf. Zur
/// Vorsicht wird zusätzlich über `agents.executable_agents` die Rolle
/// geprüft: nur `role = AgentRoleId::UserInterface` liefert einen Pfad — ein
/// Root-Orchestrator- oder Worker-Einstieg (keine `active_uia_definition`,
/// oder eine unerwartet andere Rolle) behält die globale Profil-Root.
fn uia_agent_memory_root(config: &ResolvedConfig, agents: &ConfigAgents) -> Option<PathBuf> {
    let definition_id = config.harness.active_uia_definition.as_deref()?;
    let is_uia = agents
        .executable_agents
        .get(definition_id)
        .map(|ir| ir.role() == AgentRoleId::UserInterface)
        .unwrap_or(false);
    if !is_uia {
        return None;
    }
    let agent_dir = agents.agent_definition_dirs.get(definition_id)?;
    Some(agent_dir.join("memory"))
}

/// Ordnet jede lokale CLI-Session stabil ihrem Transcript-Thread zu.
///
/// Der Präfix trennt die lokale CLI-Provenienz von anderen Ingressen;
/// der unveränderte `SessionId`-Anteil macht die Zuordnung nach einem Prozess-
/// Neustart reproduzierbar.
fn cli_thread_for_session(session_id: &SessionId) -> ThreadRef {
    ThreadRef::from_str(format!("cli-session:{}", session_id.as_str()))
}

// Montiert den One-shot-Lauf. `events` geht an den Builder (der Kind-Spawner
// von `SpawnerPolicy::BuiltinRoles` braucht ihn beim Bau) und muss danach
// derselbe Sender sein, der an `new_root_session` geht.
fn one_shot_assembly(
    inputs: &ChatRuntimeInputs,
    model: ModelSource,
    events: UnboundedSender<SessionEvent>,
) -> Result<RuntimeAssembly, String> {
    chat_builder(inputs, model)
        .session_events(events)
        .build()
        .map_err(|error| assembly_error(inputs, error))
}

/// Hinweis, wenn der Transcript-Kopf seit dem eigenen Stand gewachsen ist.
fn head_moved_message(new_entries: u64) -> String {
    format!(
        "Session wurde auf dem Handy weitergeführt ({new_entries} neue Einträge). /resume lädt neu."
    )
}

/// Hinweis, wenn ein anderer Schreiber die Besitz-Sperre der Session hält.
fn lease_held_message(holder: Option<HolderKind>) -> &'static str {
    match holder {
        Some(HolderKind::Gateway) => "Läuft gerade auf dem Gateway (Handy)",
        Some(HolderKind::Tui) => "Läuft gerade in einer anderen TUI",
        Some(HolderKind::Job) => "Ein Job schreibt gerade in diese Session",
        _ => "Die Session wird gerade von einem anderen Schreiber verwendet",
    }
}

fn rejection(text: &str) -> harw_core::state_store::StateStoreError {
    harw_core::state_store::StateStoreError::SessionStore(SessionStoreError::Io(
        std::io::Error::other(text.to_owned()),
    ))
}

// Zustand je angemeldeter Wurzelsitzung.
#[derive(Default)]
struct GuardSlot {
    // Eigener Stand des Transcript-Kopfs (nach dem letzten eigenen Schreiben
    // bzw. beim Laden); `None`, solange noch keiner bekannt ist.
    known: Option<TranscriptHead>,
    // Turn-Lease, solange ein Turn dieses Prozesses läuft.
    lease: Option<SessionLease>,
}

/// Turn-Wächter der TUI: Besitz-Sperre je Turn und Kopfprüfung davor.
///
/// # Beschreibung
/// Dünner Dekorator um den Profil-[`StateStore`] (Plan §3.5). Für Sitzungen,
/// die die Montage per [`Self::adopt_root`] angemeldet hat (nur Wurzeln, nie
/// Kind-Sitzungen):
///
/// - Turn-Beginn (erstes `UserMessage`-Item): [`SessionLease`] mit
///   [`HolderKind::Tui`] nehmen und den Transcript-Kopf gegen den eigenen
///   Stand prüfen. Fremd belegt oder Kopf weitergewandert -> der Turn wird
///   abgelehnt (nichts geschrieben), mit Hinweis auf `/resume`.
/// - Turn-Ende ([`StateStore::save_session_state`], von der TUI an jeder
///   Turn-Grenze gerufen): Stand nachziehen, `last_origin = tui` setzen,
///   Lease freigeben.
///
/// Alle übrigen Methoden gehen unverändert an den inneren Speicher.
///
/// # Nebenläufigkeit
/// Ein `std::sync::Mutex` über der Slot-Tabelle, nie über einen `.await`
/// gehalten. Datei-I/O (stat, kurzer Lock) ist klein und läuft inline.
struct TurnGuardStateStore {
    inner: Arc<dyn StateStore>,
    sessions_root: PathBuf,
    slots: std::sync::Mutex<std::collections::HashMap<String, GuardSlot>>,
}

impl TurnGuardStateStore {
    fn new(inner: Arc<dyn StateStore>, sessions_root: PathBuf) -> Self {
        Self {
            inner,
            sessions_root,
            slots: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn lock_slots(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, GuardSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn current_head(&self, session: &SessionId) -> Option<TranscriptHead> {
        harw_session_store::head(&TranscriptStore::new(&self.sessions_root), session).ok()
    }

    /// Meldet eine Wurzelsitzung an und merkt sich den aktuellen Kopf als
    /// eigenen Stand. Mehrfaches Anmelden setzt den Stand neu (`/resume`).
    fn adopt_root(&self, session: &SessionId) {
        let head = self.current_head(session);
        let mut slots = self.lock_slots();
        let slot = slots.entry(session.as_str().to_owned()).or_default();
        if slot.lease.is_none() {
            slot.known = head;
        }
    }

    fn is_root(&self, session: &SessionId) -> bool {
        self.lock_slots().contains_key(session.as_str())
    }

    /// Turn-Beginn: Lease nehmen, Kopf prüfen. `Ok` auch, wenn die Lease schon
    /// zu diesem Turn gehört.
    fn begin_turn(&self, session: &SessionId) -> harw_core::state_store::StateStoreResult<()> {
        let mut slots = self.lock_slots();
        let Some(slot) = slots.get_mut(session.as_str()) else {
            return Ok(());
        };
        if slot.lease.is_some() {
            return Ok(());
        }
        let lease = match SessionLease::acquire(&self.sessions_root, session, HolderKind::Tui) {
            Ok(lease) => lease,
            Err(SessionStoreError::LeaseHeld { holder, .. }) => {
                return Err(rejection(lease_held_message(holder.map(|h| h.kind))));
            }
            Err(error) => return Err(error.into()),
        };
        let now = self.current_head(session);
        if let (Some(known), Some(now)) = (slot.known, now)
            && known.next_sequence != now.next_sequence
        {
            // `lease` fällt hier und gibt die Sperre wieder frei.
            let new_entries = now.next_sequence.saturating_sub(known.next_sequence);
            return Err(rejection(&head_moved_message(new_entries)));
        }
        if slot.known.is_none() {
            slot.known = now;
        }
        slot.lease = Some(lease);
        Ok(())
    }

    /// Stand der Sitzung vor einem Schreiben; `Some(next_sequence)` nur, wenn
    /// keine Turn-Lease gehalten wird (dann zieht `after_write` den Stand nur
    /// nach, wenn niemand dazwischen geschrieben hat).
    fn before_write(&self, session: &SessionId) -> Option<u64> {
        if !self.is_root(session) {
            return None;
        }
        let leased = self
            .lock_slots()
            .get(session.as_str())
            .is_some_and(|slot| slot.lease.is_some());
        if leased {
            return None;
        }
        self.current_head(session).map(|head| head.next_sequence)
    }

    /// Zieht den eigenen Stand nach einem erfolgreichen Schreiben nach.
    fn after_write(&self, session: &SessionId, before: Option<u64>) {
        if !self.is_root(session) {
            return;
        }
        let head = self.current_head(session);
        let mut slots = self.lock_slots();
        let Some(slot) = slots.get_mut(session.as_str()) else {
            return;
        };
        let unchanged_by_others = slot.lease.is_some()
            || matches!((before, slot.known), (Some(b), Some(k)) if b == k.next_sequence);
        if unchanged_by_others && head.is_some() {
            slot.known = head;
        }
    }

    /// Turn-Ende: Stand nachziehen, `last_origin = tui`, Lease freigeben.
    /// Ohne gehaltene Lease (kein Turn lief) passiert nichts.
    fn end_turn(&self, session: &SessionId) {
        let head = self.current_head(session);
        let lease = {
            let mut slots = self.lock_slots();
            let Some(slot) = slots.get_mut(session.as_str()) else {
                return;
            };
            let Some(lease) = slot.lease.take() else {
                return;
            };
            if head.is_some() {
                slot.known = head;
            }
            lease
        };
        if let Err(error) = harw_session_store::meta::set_last_origin(
            &self.sessions_root,
            session,
            LastOrigin::Tui,
            jiff::Timestamp::now(),
        ) {
            tracing::warn!(session = %session, %error, "chat: last_origin nicht gespeichert");
        }
        drop(lease);
    }
}

impl StateStore for TurnGuardStateStore {
    fn archive_journal_binding(
        &self,
        sid: &SessionId,
    ) -> Option<(std::path::PathBuf, harw_types::ThreadRef)> {
        self.inner.archive_journal_binding(sid)
    }

    fn record_agent_orchestration<'a>(
        &'a self,
        sid: &'a SessionId,
        event: &'a harw_protocol::AgentOrchestrationEvent,
    ) -> harw_extension_api::ExtFuture<'a, harw_core::state_store::StateStoreResult<()>> {
        Box::pin(async move {
            let before = self.before_write(sid);
            self.inner.record_agent_orchestration(sid, event).await?;
            self.after_write(sid, before);
            Ok(())
        })
    }

    fn load_agent_orchestration<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> harw_extension_api::ExtFuture<
        'a,
        harw_core::state_store::StateStoreResult<Vec<harw_protocol::AgentOrchestrationEvent>>,
    > {
        self.inner.load_agent_orchestration(sid)
    }

    fn save_turn<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a harw_protocol::TurnItem,
    ) -> harw_extension_api::ExtFuture<'a, harw_core::state_store::StateStoreResult<()>> {
        Box::pin(async move {
            if matches!(item, harw_protocol::TurnItem::UserMessage(_)) {
                self.begin_turn(sid)?;
            }
            let before = self.before_write(sid);
            self.inner.save_turn(sid, item).await?;
            self.after_write(sid, before);
            Ok(())
        })
    }

    fn load_history<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> harw_extension_api::ExtFuture<
        'a,
        harw_core::state_store::StateStoreResult<harw_core::ConversationHistory>,
    > {
        Box::pin(async move {
            // Wer lädt, hat danach den Stand dieses Kopfs (Start, `/resume`).
            // Den Kopf VOR dem Laden merken: ein Schreiben währenddessen fällt
            // dann bei der nächsten Prüfung auf.
            let head = self.current_head(sid);
            let history = self.inner.load_history(sid).await?;
            let mut slots = self.lock_slots();
            if let Some(slot) = slots.get_mut(sid.as_str())
                && slot.lease.is_none()
                && head.is_some()
            {
                slot.known = head;
            }
            Ok(history)
        })
    }

    fn save_history<'a>(
        &'a self,
        sid: &'a SessionId,
        history: &'a harw_core::ConversationHistory,
    ) -> harw_extension_api::ExtFuture<'a, harw_core::state_store::StateStoreResult<()>> {
        Box::pin(async move {
            let before = self.before_write(sid);
            self.inner.save_history(sid, history).await?;
            self.after_write(sid, before);
            Ok(())
        })
    }

    fn save_session_state<'a>(
        &'a self,
        sid: &'a SessionId,
        state: &'a harw_core::state_store::SessionStateSnapshot,
    ) -> harw_extension_api::ExtFuture<'a, harw_core::state_store::StateStoreResult<()>> {
        Box::pin(async move {
            let before = self.before_write(sid);
            let written = self.inner.save_session_state(sid, state).await;
            if written.is_ok() {
                self.after_write(sid, before);
            }
            // Die TUI ruft das an jeder Turn-Grenze: der Turn ist zu Ende,
            // auch wenn das Schreiben des Zustands scheiterte.
            self.end_turn(sid);
            written
        })
    }

    fn load_session_state<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> harw_extension_api::ExtFuture<
        'a,
        harw_core::state_store::StateStoreResult<
            Option<harw_core::state_store::SessionStateSnapshot>,
        >,
    > {
        self.inner.load_session_state(sid)
    }

    fn record_usage<'a>(
        &'a self,
        sid: &'a SessionId,
        round: &'a harw_core::UsageRound,
    ) -> harw_extension_api::ExtFuture<'a, harw_core::state_store::StateStoreResult<()>> {
        Box::pin(async move {
            let before = self.before_write(sid);
            self.inner.record_usage(sid, round).await?;
            self.after_write(sid, before);
            Ok(())
        })
    }

    fn record_drift<'a>(
        &'a self,
        sid: &'a SessionId,
        event: &'a harw_core::DriftEvent,
    ) -> harw_extension_api::ExtFuture<'a, harw_core::state_store::StateStoreResult<()>> {
        Box::pin(async move {
            let before = self.before_write(sid);
            self.inner.record_drift(sid, event).await?;
            self.after_write(sid, before);
            Ok(())
        })
    }

    fn record_skill_injection<'a>(
        &'a self,
        sid: &'a SessionId,
        record: &'a harw_session_store::InjectionRecord,
    ) -> harw_extension_api::ExtFuture<'a, harw_core::state_store::StateStoreResult<()>> {
        Box::pin(async move {
            let before = self.before_write(sid);
            self.inner.record_skill_injection(sid, record).await?;
            self.after_write(sid, before);
            Ok(())
        })
    }

    fn load_skill_injections<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> harw_extension_api::ExtFuture<
        'a,
        harw_core::state_store::StateStoreResult<Vec<harw_session_store::InjectionRecord>>,
    > {
        self.inner.load_skill_injections(sid)
    }

    fn load_active_skill_injections<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> harw_extension_api::ExtFuture<
        'a,
        harw_core::state_store::StateStoreResult<Vec<harw_session_store::InjectionRecord>>,
    > {
        self.inner.load_active_skill_injections(sid)
    }
}

// Führt genau einen Turn über die One-shot-Montage aus und druckt die Antwort.
fn run_one_shot(
    inputs: &ChatRuntimeInputs,
    prompt: &str,
    add_dirs: &[PathBuf],
    remote_workspace: Option<&Path>,
) -> Result<(), String> {
    inputs.local_memory.check_session(None)?;
    // The tools for enrolled hosts need a second thread as well.
    let hosts = cfg!(all(unix, feature = "onion-files-client"));
    let mut builder = if hosts || remote_workspace.is_some() {
        let mut builder = Builder::new_multi_thread();
        builder.worker_threads(2);
        builder
    } else {
        Builder::new_current_thread()
    };
    let runtime = builder
        .enable_all()
        .build()
        .map_err(|error| format!("could not start local runtime: {error}"))?;

    // Kein Renderer konsumiert die Ereignisse; die Empfänger bleiben bis zum
    // Ende gebunden, damit Sendungen nicht an einem geschlossenen Kanal enden.
    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
    let (turn_tx, _turn_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();

    #[cfg(all(unix, feature = "onion-agent-tools-client"))]
    let assembly = if let Some(path) = remote_workspace {
        let remote = runtime.block_on(async {
            let cancellation = harw_session_remote::ConnectCancellation::new();
            tokio::select! {
                biased;
                signal = tokio::signal::ctrl_c() => {
                    cancellation.cancel();
                    signal.map_err(|error| error.to_string())?;
                    Err("Remote-Workspace-Auswahl abgebrochen".to_owned())
                },
                remote = crate::tool_cmd::remote::connect_catalog(&inputs.spec.home, path, &cancellation) => remote,
            }
        })?;
        chat_builder(inputs, ModelSource::Configured)
            .session_events(event_tx.clone())
            .mixed_workspace(remote)
            .build()
            .map_err(|error| assembly_error(inputs, error))?
    } else {
        one_shot_assembly(inputs, ModelSource::Configured, event_tx.clone())?
    };
    #[cfg(not(all(unix, feature = "onion-agent-tools-client")))]
    let assembly = one_shot_assembly(inputs, ModelSource::Configured, event_tx.clone())?;
    apply_extra_dirs(&assembly, add_dirs);
    let root_id = assembly.root_session_id().clone();
    inputs.turn_guard.adopt_root(&root_id);
    tag_session_project(&inputs.spec.home, &inputs.spec.cwd, &root_id);
    let RootSession { mut session, .. } = assembly
        .new_root_session(root_id.clone(), event_tx, turn_tx, None)
        .map_err(|error| assembly_error(inputs, error))?;

    let result = runtime.block_on(async {
        let model = assembly.model().as_ref();
        let state_store = assembly.state_store().as_ref();
        match run_turn(&mut session, model, state_store, TurnInput::user(prompt))
            .await
            .map_err(|error| error.to_string())?
        {
            TurnOutcome::Completed => {}
            TurnOutcome::AwaitingChild { .. } => {
                return Err("provider unexpectedly paused a turn".to_owned());
            }
            // Terminale Ausgänge: der Lauf endet ohne Antwort, und der Grund
            // gehört in die Meldung statt in ein stilles „fertig".
            TurnOutcome::Cancelled { reason } => {
                return Err(format!("turn was cancelled: {reason:?}"));
            }
            TurnOutcome::Truncated => {
                return Err("model output was truncated".to_owned());
            }
            TurnOutcome::Refused { detail } => {
                return Err(match detail {
                    Some(detail) => format!("model refused to answer: {detail}"),
                    None => "model refused to answer".to_owned(),
                });
            }
            TurnOutcome::Failed { reason } => {
                return Err(format!("turn failed: {reason}"));
            }
            TurnOutcome::AwaitingApproval { .. } => {
                // Defensiv: `AskResolution::RejectTurn` lehnt Rückfragen schon
                // in der Kette ab. Kommt dennoch eine an, wird sie abgelehnt,
                // nie implizit freigegeben; `resume_after_approval` prüft den
                // Akteur gegen die offene Anfrage.
                let Some(actor) = assembly.principal().approval_actor() else {
                    return Err(ONE_SHOT_APPROVAL_DENIAL.to_owned());
                };
                // Das Ergebnis des abgelehnten Turns ist unerheblich: der Lauf
                // endet ohnehin mit der Ablehnungsmeldung; Fehler propagieren.
                let _rejected_outcome = resume_after_approval(
                    &mut session,
                    model,
                    state_store,
                    actor,
                    one_shot_approval_rejection(),
                )
                .await
                .map_err(|error| error.to_string())?;
                return Err(ONE_SHOT_APPROVAL_DENIAL.to_owned());
            }
        }

        session
            .history()
            .to_model_messages()
            .into_iter()
            .rev()
            .find_map(|message| match message {
                ModelMessage::Assistant { text } => Some(text),
                _ => None,
            })
            .ok_or_else(|| "provider produced no assistant response".to_owned())
    });
    assembly.close_session(&root_id);

    // Ein One-shot-Lauf hat keine TUI-Turn-Grenze: Lease und Herkunft hier
    // abschließen.
    inputs.turn_guard.end_turn(&root_id);
    let reply = result?;
    println!("{reply}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_entry::memory_fixture::{World, part_name, tree};
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_core::{
        ModelError, ModelFuture, ModelProvider, ModelRequest, ModelResponse, ToolCallResult,
    };
    use harw_extension_api::{ContextFragment, ExtFuture, ToolCall, ToolName, TurnInputContext};
    use harw_protocol::TurnItem;
    use harw_session_store::TranscriptStore;
    use harw_types::ToolCallId;
    use std::io::Write as _;

    const TEST_GOAL_NAMESPACE: &str = "chat-test.goal";

    #[test]
    fn provider_setup_error_names_provider_and_auth_toml() {
        let message = provider_setup_error(
            "could not resolve credential",
            Some("openai"),
            Path::new("/tmp/harw-home/auth.toml"),
        );
        assert!(message.contains("credential_pool.openai"));
        assert!(message.contains("/tmp/harw-home/auth.toml"));
        assert!(message.contains("providers/openai.toml"));
        assert!(message.contains("harw onboard"));
    }

    /// Kontext-Provider ohne Beitrag, erkennbar an seinem Namensraum.
    struct TestGoalContext;

    impl ContextProvider for TestGoalContext {
        fn contribute<'a>(
            &'a self,
            _ctx: &'a TurnInputContext,
        ) -> ExtFuture<'a, Vec<ContextFragment>> {
            Box::pin(async { Vec::new() })
        }

        fn namespace(&self) -> &'static str {
            TEST_GOAL_NAMESPACE
        }
    }

    /// Temp-Home (gescaffoldet) und Temp-Projekt mit Marker.
    struct ChatFixture {
        _dir: tempfile::TempDir,
        home: PathBuf,
        cwd: PathBuf,
    }

    fn chat_fixture() -> TestResult<ChatFixture> {
        let dir = tempfile::tempdir().map_err(ctx("create fixture directory"))?;
        let home = dir.path().join("home");
        let cwd = dir.path().join("project");
        harw_home::ensure_home(&home).map_err(ctx("scaffold home"))?;
        std::fs::create_dir_all(&cwd).map_err(ctx("create project directory"))?;
        // Projekt-Marker, damit die Projekterkennung genau hier stehen bleibt.
        std::fs::write(cwd.join("Cargo.toml"), "[workspace]\n")
            .map_err(ctx("write project marker"))?;
        write_fixture_uia(&home)?;
        Ok(ChatFixture {
            _dir: dir,
            home,
            cwd,
        })
    }

    /// Legt eine minimale, gültige UIA (`role = "user-interface"`) im
    /// Standardprofil des Test-`home` an und aktiviert sie über
    /// `harness.active_uia_definition`.
    ///
    /// # Beschreibung
    /// Seit dem UIA-Vertrag (siehe `resolve_active_uia` in
    /// `harw-runtime/src/assembly.rs`) montieren `EntryKind::Tui` und
    /// `EntryKind::OneShot` nur mit einer konfigurierten UIA (fail-closed,
    /// `RuntimeError::Registry`). `chat_fixture` deckt beide Einstiege ab und
    /// muss deshalb selbst eine bereitstellen, statt implizit auf einen
    /// Bootstrap außerhalb dieser Crate (`harw-cli/src/uia_bootstrap.rs`) zu
    /// vertrauen. Layout und Inhalt spiegeln exakt `write_generated_uia` dort
    /// sowie `harw-runtime`s eigene Test-Fixtures (`assembly.rs`,
    /// `tests/rights_matrix.rs`):
    /// `<home>/profiles/default/agents/fixture-uia/definition.toml` plus eine
    /// Zeile `active_uia_definition = "<id>"`, dem von `ensure_home`
    /// geschriebenen Profil-`config.toml` vorangestellt (statt sie ans
    /// Dateiende anzuhängen), damit dessen restlicher Inhalt erhalten bleibt
    /// — das aktive Profil ohne `active_profile`-Datei ist `"default"`
    /// (`harw_home::active_profile_name`).
    ///
    /// `PROFILE_CONFIG_TEMPLATE` (`harw-home/src/scaffold.rs`) endet mit
    /// einer offenen `[mcp_listener]`-Tabelle. In TOML gehört ein
    /// schlüssellos vorangestelltes `key = value` nach einem
    /// Tabellenkopf zur zuletzt geöffneten Tabelle — ein Anhängen ans
    /// Dateiende hätte `active_uia_definition` also fälschlich in
    /// `[mcp_listener]` platziert und (mit `deny_unknown_fields`) einen
    /// Parse-Fehler ausgelöst. Voranstellen hält den Schlüssel auf
    /// Root-Ebene, wo `HarnessConfig::active_uia_definition` ihn erwartet.
    fn write_fixture_uia(home: &Path) -> TestResult {
        let profile_dir = home.join("profiles").join("default");
        let agent_dir = profile_dir.join("agents").join("fixture-uia");
        std::fs::create_dir_all(&agent_dir).map_err(ctx("fixture uia dir"))?;
        std::fs::write(
            agent_dir.join("definition.toml"),
            "schema = \"harwness.agent/v1\"\nid = \"harwness.agent.fixture-uia@1\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\n",
        )
        .map_err(ctx("fixture uia definition"))?;
        let config_path = profile_dir.join("config.toml");
        let existing = std::fs::read_to_string(&config_path)
            .map_err(ctx("read profile config for the fixture UIA"))?;
        let updated =
            format!("active_uia_definition = \"harwness.agent.fixture-uia@1\"\n\n{existing}");
        std::fs::write(&config_path, updated)
            .map_err(ctx("prepend active_uia_definition to profile config"))?;
        Ok(())
    }

    fn fixture_inputs(
        fixture: &ChatFixture,
        entry: EntryKind,
        surface: IngressSurface,
        startup: ChatStartup,
    ) -> TestResult<ChatRuntimeInputs> {
        let spec = runtime_spec(entry, &fixture.home, &fixture.cwd, local_principal(surface));
        let (config, agents, _) = load_chat_config(&spec).map_err(ctx("load fixture config"))?;
        ChatRuntimeInputs::new(spec, &config, &agents, startup, false)
            .map_err(ctx("build chat inputs"))
    }

    fn startup(mode: InteractionMode) -> ChatStartup {
        ChatStartup {
            mode,
            plan: None,
            goal_context: None,
            deferred_planning: None,
            approval: None,
            model: None,
            agent: None,
        }
    }

    fn echo_model_source() -> ModelSource {
        ModelSource::Echo("chat test reply".to_owned())
    }

    /// Model id of the fixture model that tests driving a real turn configure.
    const FIXTURE_MODEL_ID: &str = "chat-fixture";

    /// Explicit context window (tokens) of [`FIXTURE_MODEL_ID`].
    ///
    /// # Description
    /// `chat_fixture` configures no model. An assembly with an injected
    /// provider (`ModelSource::Override`, not the offline echo) then falls
    /// back to `harw_runtime::assembly::UNKNOWN_MODEL_CONTEXT_WINDOW_TOKENS`
    /// (32,768 tokens, warning `runtime.context_window.no_model`), which
    /// leaves 27,853 tokens for a request after the 4,915-token answer
    /// reserve. The explicit window keeps the schema budget and policy
    /// tests independent of that fallback. A separate test checks that the
    /// first request with progressive discovery fits the fallback window.
    const FIXTURE_MODEL_CONTEXT_WINDOW_TOKENS: u64 = 200_000;

    /// Makes [`FIXTURE_MODEL_ID`] with [`FIXTURE_MODEL_CONTEXT_WINDOW_TOKENS`]
    /// the default model of the fixture's active profile.
    ///
    /// # Description
    /// Writes `profiles/default/models/chat-fixture.toml` and prepends
    /// `default_model` to the profile `config.toml` (prepended for the same
    /// reason as in `write_fixture_uia`: the scaffolded template ends in an
    /// open table). The model names a provider that is not configured: the
    /// callers drive the root through `ModelSource::Override`, and a dangling
    /// provider reference is only a non-fatal catalog diagnostic.
    fn configure_fixture_model(fixture: &ChatFixture) -> TestResult {
        let profile_dir = fixture.home.join("profiles").join("default");
        std::fs::write(
            profile_dir
                .join("models")
                .join(format!("{FIXTURE_MODEL_ID}.toml")),
            format!(
                "id = \"{FIXTURE_MODEL_ID}\"\nprovider = \"{FIXTURE_MODEL_ID}\"\n\
                 context_window = {FIXTURE_MODEL_CONTEXT_WINDOW_TOKENS}\n"
            ),
        )
        .map_err(ctx("write fixture model"))?;
        let config_path = profile_dir.join("config.toml");
        let existing = std::fs::read_to_string(&config_path)
            .map_err(ctx("read profile config for the fixture model"))?;
        std::fs::write(
            &config_path,
            format!("default_model = \"{FIXTURE_MODEL_ID}\"\n{existing}"),
        )
        .map_err(ctx("prepend default_model to profile config"))?;
        Ok(())
    }

    fn write_transcript(sessions_root: &Path, session_id: &str) -> TestResult {
        std::fs::create_dir_all(sessions_root).map_err(ctx("create sessions directory"))?;
        std::fs::write(sessions_root.join(format!("{session_id}.jsonl")), "{}\n")
            .map_err(ctx("write transcript"))?;
        Ok(())
    }

    #[test]
    fn one_shot_approval_denial_is_actionable_and_fail_closed() {
        assert_eq!(
            one_shot_approval_rejection(),
            ApprovalResolution::Reject {
                reason: ONE_SHOT_APPROVAL_DENIAL.to_owned(),
            }
        );
        assert!(ONE_SHOT_APPROVAL_DENIAL.contains("harw chat"));
    }

    /// Ledger und Tier-Speicher eines gewöhnlichen Projekts liegen im aktiven
    /// Profil, nicht im Standardprofil.
    #[test]
    fn ordinary_stores_belong_to_the_active_profile() -> TestResult {
        let world = World::new()?;
        let folder = world.folder("shop")?;
        std::fs::write(harw_home::active_profile_path(&world.home), "analysis\n")
            .map_err(ctx("select analysis profile"))?;
        let analysis = world.home.join("profiles/analysis");

        let context =
            profile_memory_context(&world.home, &folder).map_err(TestError::Unexpected)?;
        let ledger = job_store_root(&context).ok_or(TestError::Missing("ledger"))?;
        assert_eq!(JobStore::new(&ledger).root(), analysis.join("jobs"));

        let memory = build_memory(
            &context,
            &ResolvedConfig::default(),
            &ConfigAgents::default(),
        );
        assert!(memory.is_some());
        assert!(analysis.join("memories/warm").is_dir());
        Ok(())
    }

    fn world_inputs(
        world: &World,
        folder: &Path,
        startup: ChatStartup,
    ) -> TestResult<ChatRuntimeInputs> {
        let spec = runtime_spec(
            EntryKind::Tui,
            &world.home,
            folder,
            local_principal(IngressSurface::Tui),
        );
        let (config, agents, _) = load_chat_config(&spec).map_err(ctx("load world config"))?;
        ChatRuntimeInputs::new(spec, &config, &agents, startup, false)
            .map_err(ctx("build chat inputs"))
    }

    /// Alles im Profil außer den Projektteilen und den Sitzungen.
    fn shared_profile(world: &World) -> TestResult<Vec<PathBuf>> {
        let profile = world.profile_dir();
        let mut paths = tree(&profile)?;
        paths.retain(|path| {
            !path.starts_with(profile.join("project-parts"))
                && !path.starts_with(profile.join("sessions"))
        });
        Ok(paths)
    }

    #[test]
    fn isolated_inputs_open_every_store_in_the_part() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        // Auch fertig übergebene Plan-Dienste eines anderen Ordners dienen hier
        // nie.
        let elsewhere = world.folder("elsewhere")?;
        let project =
            harw_home::project::discover_project(&elsewhere, &[]).map_err(ctx("discover"))?;
        let plan_config =
            crate::plan_tool_config_from_section(&harw_config::PlanSection::default())
                .map_err(TestError::Unexpected)?;
        let given = crate::build_plan_services(
            &harw_home::project::ProjectHome::at(&project),
            &plan_config,
            crate::DEFAULT_PLAN_SPACE,
            crate::DEFAULT_GOAL_SPACE,
        )
        .map_err(TestError::Unexpected)?
        .to_runtime()
        .ok_or(TestError::Missing("plan services"))?;
        let given_plan = Arc::clone(&given.plan);
        world.sessions()?;
        let (repository, profile) = (tree(&garden)?, shared_profile(&world)?);

        let inputs = world_inputs(
            &world,
            &garden,
            ChatStartup {
                plan: Some(given),
                ..startup(InteractionMode::Chat)
            },
        )?;

        assert!(inputs.local_memory.is_isolated());
        let layout = inputs.local_memory.context().memory.part_layout();
        let layout = layout.ok_or(TestError::Missing("part layout"))?;
        assert_eq!(
            inputs.job_store.root().parent(),
            Some(layout.root.as_path())
        );
        assert!(inputs.memory.is_some() && layout.tier.join("warm").is_dir());
        assert!(inputs.project_facts.is_some() && inputs.global_facts.is_none());
        let plan = inputs
            .startup
            .plan
            .as_ref()
            .ok_or(TestError::Missing("plan services of the part"))?;
        assert!(!Arc::ptr_eq(&plan.plan, &given_plan));
        assert!(inputs.startup.goal_context.is_some());
        let plans = inputs.local_memory.context().project_home.plans_dir();
        assert!(plans.starts_with(&layout.root) && plans.is_dir());

        assert_eq!(tree(&garden)?, repository);
        assert_eq!(shared_profile(&world)?, profile);
        Ok(())
    }

    #[test]
    fn ordinary_inputs_keep_their_paths_and_plan_services() -> TestResult {
        let world = World::new()?;
        let shop = world.folder("shop")?;
        let goal_context: Arc<dyn ContextProvider> = Arc::new(TestGoalContext);
        let given = ChatStartup {
            goal_context: Some(Arc::clone(&goal_context)),
            ..startup(InteractionMode::Chat)
        };
        let inputs = world_inputs(&world, &shop, given)?;

        let profile = world.profile_dir();
        assert!(!inputs.local_memory.is_isolated());
        assert_eq!(inputs.job_store.root(), profile.join("jobs"));
        assert!(inputs.memory.is_some());
        assert!(profile.join("agents/memory-uia/memory/warm").is_dir());
        assert!(inputs.project_facts.is_some() && inputs.global_facts.is_some());
        assert!(shop.join(".harw/memories").is_dir());
        assert!(!profile.join("project-parts").exists());
        let kept = inputs
            .startup
            .goal_context
            .as_ref()
            .ok_or(TestError::Missing("goal context"))?;
        assert!(Arc::ptr_eq(kept, &goal_context));
        Ok(())
    }

    #[test]
    fn a_damaged_registry_keeps_the_chat_without_project_memory() -> TestResult {
        let world = World::new()?;
        let shop = world.folder("shop")?;
        world.damage_registry()?;
        let inputs = world_inputs(&world, &shop, startup(InteractionMode::Chat))?;
        assert_eq!(inputs.job_store.root(), world.profile_dir().join("jobs"));
        assert!(inputs.memory.is_none());
        assert!(inputs.project_facts.is_none() && inputs.global_facts.is_none());
        assert!(tree(&shop)?.is_empty());
        Ok(())
    }

    fn deferred(goal: Option<&str>) -> ChatStartup {
        ChatStartup {
            deferred_planning: Some(DeferredPlanning {
                goal: goal.map(str::to_owned),
            }),
            ..startup(InteractionMode::Chat)
        }
    }

    #[test]
    fn a_deferred_goal_is_created_in_the_part() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let repository = tree(&garden)?;

        let inputs = world_inputs(&world, &garden, deferred(Some("Beete anlegen")))?;

        assert!(inputs.startup.deferred_planning.is_none());
        assert!(inputs.startup.goal_context.is_some());
        let plan = inputs
            .startup
            .plan
            .as_ref()
            .ok_or(TestError::Missing("plan services of the part"))?;
        let goal = plan.goal.current().map_err(ctx("read goal"))?;
        assert_eq!(goal.statement, "Beete anlegen");
        assert!(goal.plan_id.is_some() && goal.plan_revision.is_some());
        let context = inputs.local_memory.context();
        let layout = context.memory.part_layout();
        let layout = layout.ok_or(TestError::Missing("part layout"))?;
        let plans = context.project_home.plans_dir();
        assert!(plans.starts_with(&layout.root) && plans.is_dir());
        assert_eq!(tree(&garden)?, repository);
        Ok(())
    }

    /// Stand das Projekt erst im Chat als gewöhnlich fest, geht das Ziel nicht
    /// verloren.
    #[test]
    fn a_deferred_goal_of_an_ordinary_project_is_created_in_its_folder() -> TestResult {
        let world = World::new()?;
        let shop = world.folder("shop")?;

        let inputs = world_inputs(&world, &shop, deferred(Some("Regal bauen")))?;

        let plan = inputs
            .startup
            .plan
            .as_ref()
            .ok_or(TestError::Missing("plan services"))?;
        let goal = plan.goal.current().map_err(ctx("read goal"))?;
        assert_eq!(goal.statement, "Regal bauen");
        assert!(shop.join(".harw/plans").is_dir());
        Ok(())
    }

    #[test]
    fn a_damaged_registry_refuses_a_goal_and_opens_no_plans() -> TestResult {
        let world = World::new()?;
        let shop = world.folder("shop")?;
        world.damage_registry()?;

        let error = world_inputs(&world, &shop, deferred(Some("Regal bauen")))
            .err()
            .ok_or(TestError::Missing("refusal"))?;
        assert!(error.to_string().contains(GOAL_WITHOUT_MEMORY), "{error}");
        assert!(tree(&shop)?.is_empty());

        let inputs = world_inputs(&world, &shop, deferred(None))?;
        assert!(inputs.startup.plan.is_none() && inputs.startup.goal_context.is_none());
        assert!(tree(&shop)?.is_empty());
        Ok(())
    }

    #[test]
    fn an_empty_goal_in_an_isolated_project_keeps_its_own_message() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let part = part_name(&world.memory(&garden)?)?;

        let error = world_inputs(&world, &garden, deferred(Some("  ")))
            .err()
            .ok_or(TestError::Missing("refusal"))?
            .to_string();

        assert!(error.contains("nicht-leeren Zielsatz"), "{error}");
        assert!(!error.contains(&part), "{error}");
        Ok(())
    }

    #[test]
    fn a_capped_launcher_shortens_the_log_only_before_a_launch() -> TestResult {
        use harw_tui::WorkDriverLaunchPhase;

        let home = tempfile::tempdir().map_err(ctx("create home"))?;
        let logs = harw_home::paths::logs_dir(home.path());
        std::fs::create_dir_all(&logs).map_err(ctx("create logs"))?;
        let log = logs.join("work-driver.log");
        let oversized = 8 * 1024 * 1024 + 1;
        std::fs::File::create(&log)
            .and_then(|file| file.set_len(oversized))
            .map_err(ctx("write log"))?;
        let size = || {
            std::fs::metadata(&log)
                .map(|meta| meta.len())
                .map_err(ctx("log size"))
        };
        let launcher = capped_launcher(
            home.path(),
            Arc::new(
                |_: &harw_types::WorkId, phase: WorkDriverLaunchPhase| match phase {
                    WorkDriverLaunchPhase::Prepare => Ok(()),
                    WorkDriverLaunchPhase::Launch => Err("kein Worker".to_owned()),
                },
            ),
        );
        let work = harw_types::WorkId::from_str("work-1");

        assert_eq!(launcher(&work, WorkDriverLaunchPhase::Prepare), Ok(()));
        assert_eq!(size()?, oversized);
        assert_eq!(
            launcher(&work, WorkDriverLaunchPhase::Launch),
            Err("kein Worker".to_owned())
        );
        assert!(size()? < oversized);
        Ok(())
    }

    /// Eine Sitzung läuft nur in ihrem Projekt weiter. Die Ablehnung nennt
    /// dessen Ordner, nie den Teil, und ändert die Sitzung nicht.
    #[test]
    fn a_session_of_another_project_is_refused_on_every_way_in() -> TestResult {
        use harw_tui::app::ResumeSessionSelector;

        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let shop = world.folder("shop")?;
        let own = world.session(&garden, "garden-1")?;
        let ordinary = world.session(&shop, "shop-1")?;
        let sessions = world.sessions()?;
        let part = part_name(&world.memory(&garden)?)?;

        for (folder, visible, hidden) in [(&garden, &own, &ordinary), (&shop, &ordinary, &own)] {
            let inputs = world_inputs(&world, folder, startup(InteractionMode::Chat))?;
            let memory = inputs.local_memory.clone();
            let opened = || {
                harw_session_store::meta::peek(&sessions, hidden)
                    .map(|meta| meta.last_opened_at)
                    .map_err(ctx("peek"))
            };
            let before = opened()?;
            let key = current_project_key(folder);
            for all in [false, true] {
                let selector =
                    ProfileResumeSelector::new(sessions.clone(), folder.to_path_buf(), all)
                        .with_memory(memory.clone());
                assert_eq!(
                    selector
                        .available_sessions()
                        .map_err(TestError::Unexpected)?,
                    vec![visible.clone()]
                );
                assert_eq!(
                    selector
                        .resolve_session(visible.as_str())
                        .map_err(TestError::Unexpected)?,
                    *visible
                );
                let start = |wanted: &str| {
                    resolve_startup_resume_selection(
                        &sessions,
                        Some(Some(wanted.to_owned())),
                        key.as_deref(),
                        all,
                        Some(&memory),
                    )
                };
                assert_eq!(
                    start(visible.as_str()).map_err(TestError::Unexpected)?,
                    Some(visible.clone())
                );
                for error in [
                    selector.resolve_session(hidden.as_str()).err(),
                    start(hidden.as_str()).err(),
                ] {
                    let error = error.ok_or(TestError::Missing("refusal"))?;
                    assert!(error.contains(&garden.display().to_string()), "{error}");
                    assert!(!error.contains(&part), "{error}");
                }
            }
            let factory = ChatTuiFactory::new(inputs, echo_model_source, Vec::new());
            let error = factory
                .assemble(Some(hidden.clone()))
                .err()
                .ok_or(TestError::Missing("assembly refusal"))?;
            assert!(error.contains(&garden.display().to_string()), "{error}");
            assert!(!error.contains(&part), "{error}");
            assert_eq!(opened()?, before);
        }
        Ok(())
    }

    #[test]
    fn prompt_and_resume_are_mutually_exclusive() -> TestResult {
        let result = validate_chat_mode(Some("continue this"), Some(&None));
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "prompt plus interactive resume must be rejected".into(),
            ));
        };

        assert_eq!(error, PROMPT_RESUME_CONFLICT);
        Ok(())
    }

    #[test]
    fn one_shot_and_interactive_resume_modes_are_individually_allowed() {
        assert!(validate_chat_mode(Some("one shot"), None).is_ok());
        assert!(validate_chat_mode(None, Some(&None)).is_ok());
        assert!(validate_chat_mode(None, Some(&Some("session-42".to_owned()))).is_ok());
    }

    #[test]
    fn explicit_startup_resume_uses_the_discovered_session_id() -> TestResult {
        let sessions = tempfile::tempdir().map_err(ctx("create sessions directory"))?;
        write_transcript(sessions.path(), "session-42")?;

        let selected = resolve_startup_resume_selection(
            sessions.path(),
            Some(Some("session-42".to_owned())),
            None,
            false,
            None,
        )
        .map_err(ctx("resolve explicit session"))?;

        assert_eq!(selected, Some(SessionId::from_str("session-42")));
        Ok(())
    }

    #[test]
    fn unknown_startup_resume_selector_fails_closed() -> TestResult {
        let sessions = tempfile::tempdir().map_err(ctx("create sessions directory"))?;
        write_transcript(sessions.path(), "session-42")?;

        let result = resolve_startup_resume_selection(
            sessions.path(),
            Some(Some("missing".to_owned())),
            None,
            false,
            None,
        );
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "unknown selector must not create a new session".into(),
            ));
        };

        assert!(error.contains("unbekannte Session-Auswahl"));
        Ok(())
    }

    #[test]
    fn no_resume_selection_preserves_new_session_startup() -> TestResult {
        let sessions = tempfile::tempdir().map_err(ctx("create sessions directory"))?;

        assert_eq!(
            resolve_startup_resume_selection(sessions.path(), None, None, false, None)
                .map_err(ctx("no resume request is valid"))?,
            None
        );
        Ok(())
    }

    // Ein `-r` ohne Wert an einem Terminal darf nicht mehr blockierend über
    // stdin auflösen — das übernimmt seit Schritt 7 der TUI-Picker über
    // `ProfileResumeSelector::available_sessions`. Da `cargo test` selbst
    // typischerweise ohne TTY läuft, dokumentiert dieser Test nur den
    // Nicht-TTY-Zweig: er respektiert denselben Projektfilter wie der
    // Picker, statt alle Sessions unbesehen anzuzeigen.
    #[test]
    fn bare_resume_without_a_tty_prompts_only_over_sessions_matching_the_project_filter()
    -> TestResult {
        let sessions_dir = tempfile::tempdir().map_err(ctx("create sessions directory"))?;
        // Leere Datei (kein `{}`-Inhalt wie `write_transcript`): ein leeres
        // Transcript lässt `meta::load_or_derive` einen frischen Sidecar
        // ableiten, statt an einem nicht-parsbaren Datensatz zu scheitern.
        std::fs::File::create(sessions_dir.path().join("session-other-project.jsonl"))
            .map_err(ctx("create empty transcript for meta derivation"))?;
        harw_session_store::meta::set_project(
            sessions_dir.path(),
            &SessionId::from_str("session-other-project"),
            None,
            None,
            Some("other-project-key"),
        )
        .map_err(ctx("tag session with a foreign project key"))?;

        assert!(
            !std::io::stdin().is_terminal(),
            "test runners are expected to run without a TTY; \
             this test only covers the non-TTY fallback branch"
        );

        // Der Projektfilter greift bereits vor `prompt_for_session`: die
        // einzige Session gehört zu einem anderen Projekt, die gefilterte
        // Liste ist leer, und `prompt_for_session` lehnt eine leere Liste
        // mit `ResumeError::NoSessions` ab, statt stdin überhaupt zu lesen.
        let result = resolve_startup_resume_selection(
            sessions_dir.path(),
            Some(None),
            Some("current-project-key"),
            false,
            None,
        );
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "no session matches the current project".into(),
            ));
        };

        assert!(
            error.contains("keine dauerhaften Sessions gefunden"),
            "{error}"
        );
        Ok(())
    }

    // `ProfileResumeSelector::available_sessions` ist der reale Abnehmer des
    // Projektfilters: `runtime_root.rs` (B3) baut `SessionEntry`s direkt aus
    // dieser Liste plus `TuiResume::session_store_root`, ohne einen eigenen
    // `Vec<SessionEntry>`-Baustein von hier entgegenzunehmen.
    #[test]
    fn profile_resume_selector_filters_available_sessions_by_project_unless_all() -> TestResult {
        use harw_tui::app::ResumeSessionSelector;

        let project_dir = tempfile::tempdir().map_err(ctx("create project directory"))?;
        let sessions_dir = tempfile::tempdir().map_err(ctx("create sessions directory"))?;
        std::fs::File::create(sessions_dir.path().join("in-project.jsonl"))
            .map_err(ctx("create empty transcript for meta derivation"))?;
        std::fs::File::create(sessions_dir.path().join("other-project.jsonl"))
            .map_err(ctx("create empty transcript for meta derivation"))?;

        let current_key = current_project_key(project_dir.path()).ok_or(TestError::Missing(
            "a real directory always yields a project key",
        ))?;
        harw_session_store::meta::set_project(
            sessions_dir.path(),
            &SessionId::from_str("in-project"),
            None,
            None,
            Some(current_key.as_str()),
        )
        .map_err(ctx("tag in-project session with the current project key"))?;
        harw_session_store::meta::set_project(
            sessions_dir.path(),
            &SessionId::from_str("other-project"),
            None,
            None,
            Some("some-other-project-key"),
        )
        .map_err(ctx("tag other-project session with a foreign project key"))?;
        // Runde 5, Teil H: der Picker blendet Sitzungen ohne Turn aus — die
        // beiden getaggten Sitzungen bekommen deshalb je eine Runde.
        for id in ["in-project", "other-project"] {
            harw_session_store::meta::add_usage_round(
                sessions_dir.path(),
                &SessionId::from_str(id),
                &harw_types::TokenUsage::default(),
            )
            .map_err(ctx("record one round"))?;
        }

        let filtered = ProfileResumeSelector::new(
            sessions_dir.path().to_path_buf(),
            project_dir.path().to_path_buf(),
            false,
        );
        assert_eq!(
            filtered
                .available_sessions()
                .map_err(ctx("list filtered sessions"))?,
            vec![SessionId::from_str("in-project")]
        );

        let unfiltered = ProfileResumeSelector::new(
            sessions_dir.path().to_path_buf(),
            project_dir.path().to_path_buf(),
            true,
        );
        let mut all_ids = unfiltered
            .available_sessions()
            .map_err(ctx("list all sessions with --all"))?;
        all_ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        assert_eq!(
            all_ids,
            vec![
                SessionId::from_str("in-project"),
                SessionId::from_str("other-project"),
            ]
        );
        Ok(())
    }

    #[test]
    fn test_tag_session_project_tags_an_untagged_session() -> TestResult {
        let fixture = chat_fixture()?;
        let sessions_root =
            profile_sessions_root(&fixture.home).map_err(ctx("resolve sessions root"))?;
        std::fs::create_dir_all(&sessions_root).map_err(ctx("create sessions directory"))?;
        std::fs::File::create(sessions_root.join("sess-untagged.jsonl"))
            .map_err(ctx("create empty transcript for meta derivation"))?;
        let session_id = SessionId::from_str("sess-untagged");

        tag_session_project(&fixture.home, &fixture.cwd, &session_id);

        let meta = harw_session_store::meta::load_or_derive(&sessions_root, &session_id)
            .map_err(ctx("load meta after tagging"))?;
        let expected_key = current_project_key(&fixture.cwd).ok_or(TestError::Missing(
            "fixture cwd always yields a project key",
        ))?;
        assert_eq!(meta.project_key.as_deref(), Some(expected_key.as_str()));
        assert_eq!(meta.cwd.as_deref(), Some(fixture.cwd.as_path()));
        assert!(meta.project_root.is_some());
        Ok(())
    }

    #[test]
    fn tag_session_project_names_the_folder_of_an_isolated_project() -> TestResult {
        let world = World::new()?;
        let garden = world.isolated("garden")?;
        let below = garden.join("beds");
        std::fs::create_dir(&below).map_err(ctx("subfolder"))?;
        let sessions = world.sessions()?;
        let session_id = SessionId::from_str("garden-1");
        let memory = world.memory(&below)?;
        harw_runtime::bind_new_session(memory.context(), &sessions, &session_id)
            .map_err(ctx("bind session"))?;

        tag_session_project(&world.home, &below, &session_id);

        let meta = harw_session_store::meta::peek(&sessions, &session_id)
            .map_err(ctx("load meta after tagging"))?;
        assert_eq!(meta.project_root.as_deref(), Some(garden.as_path()));
        assert_eq!(
            meta.project_key,
            Some(harw_home::project::project_key(&garden))
        );
        assert_eq!(meta.cwd.as_deref(), Some(below.as_path()));
        Ok(())
    }

    #[test]
    fn test_tag_session_project_does_not_overwrite_an_existing_different_key() -> TestResult {
        let fixture = chat_fixture()?;
        let sessions_root =
            profile_sessions_root(&fixture.home).map_err(ctx("resolve sessions root"))?;
        std::fs::create_dir_all(&sessions_root).map_err(ctx("create sessions directory"))?;
        std::fs::File::create(sessions_root.join("sess-already-tagged.jsonl"))
            .map_err(ctx("create empty transcript for meta derivation"))?;
        let session_id = SessionId::from_str("sess-already-tagged");
        harw_session_store::meta::set_project(
            &sessions_root,
            &session_id,
            None,
            None,
            Some("pre-existing-key"),
        )
        .map_err(ctx("pre-tag session with a foreign project key"))?;

        tag_session_project(&fixture.home, &fixture.cwd, &session_id);

        let meta = harw_session_store::meta::load_or_derive(&sessions_root, &session_id)
            .map_err(ctx("load meta after tagging attempt"))?;
        assert_eq!(meta.project_key.as_deref(), Some("pre-existing-key"));
        Ok(())
    }

    #[test]
    fn test_tag_session_project_with_nonexistent_cwd_leaves_meta_untouched() -> TestResult {
        let fixture = chat_fixture()?;
        let sessions_root =
            profile_sessions_root(&fixture.home).map_err(ctx("resolve sessions root"))?;
        std::fs::create_dir_all(&sessions_root).map_err(ctx("create sessions directory"))?;
        std::fs::File::create(sessions_root.join("sess-missing-cwd.jsonl"))
            .map_err(ctx("create empty transcript for meta derivation"))?;
        let session_id = SessionId::from_str("sess-missing-cwd");
        let missing_cwd = fixture.cwd.join("does-not-exist");

        tag_session_project(&fixture.home, &missing_cwd, &session_id);

        let meta = harw_session_store::meta::load_or_derive(&sessions_root, &session_id)
            .map_err(ctx("load meta after failed tagging attempt"))?;
        assert_eq!(meta.project_key, None);
        assert_eq!(meta.cwd, None);
        assert_eq!(meta.project_root, None);
        Ok(())
    }

    // Bugfix: `harw -r` ohne `--all` zeigte zuvor auch Alt-Sessions ohne
    // `project_key` in jedem Projekt (der Filter behandelte ein fehlendes
    // `project_key` bisher als Universal-Treffer). Eine untagged Alt-Session,
    // deren Transcript keinen per Backfill auflösbaren Projekt-Root enthält
    // (hier: leeres Transcript), bleibt jetzt nur noch über `--all`
    // erreichbar — analog zu einer Session mit einem fremden `project_key`.
    #[test]
    fn test_profile_resume_selector_available_sessions_excludes_untagged_legacy_session_without_all()
    -> TestResult {
        use harw_tui::app::ResumeSessionSelector;

        let project_dir = tempfile::tempdir().map_err(ctx("create project directory"))?;
        let sessions_dir = tempfile::tempdir().map_err(ctx("create sessions directory"))?;
        std::fs::File::create(sessions_dir.path().join("in-project.jsonl"))
            .map_err(ctx("create empty transcript for meta derivation"))?;
        std::fs::File::create(sessions_dir.path().join("legacy-untagged.jsonl"))
            .map_err(ctx("create empty transcript for meta derivation"))?;
        std::fs::File::create(sessions_dir.path().join("other-project.jsonl"))
            .map_err(ctx("create empty transcript for meta derivation"))?;

        let current_key = current_project_key(project_dir.path()).ok_or(TestError::Missing(
            "a real directory always yields a project key",
        ))?;
        harw_session_store::meta::set_project(
            sessions_dir.path(),
            &SessionId::from_str("in-project"),
            None,
            None,
            Some(current_key.as_str()),
        )
        .map_err(ctx("tag in-project session with the current project key"))?;
        harw_session_store::meta::set_project(
            sessions_dir.path(),
            &SessionId::from_str("other-project"),
            None,
            None,
            Some("some-other-project-key"),
        )
        .map_err(ctx("tag other-project session with a foreign project key"))?;
        // Runde 5, Teil H: der Picker blendet Sitzungen ohne Turn aus — die
        // beiden getaggten Sitzungen bekommen deshalb je eine Runde.
        for id in ["in-project", "other-project"] {
            harw_session_store::meta::add_usage_round(
                sessions_dir.path(),
                &SessionId::from_str(id),
                &harw_types::TokenUsage::default(),
            )
            .map_err(ctx("record one round"))?;
        }
        // `legacy-untagged` gets no `set_project` call and an empty
        // transcript: `meta::load_or_derive` leaves `project_key` as `None`,
        // and `crate::resume::backfill_project_key` finds no path candidate
        // to backfill from, matching a real legacy session whose transcript
        // predates any absolute-path tool usage.

        let filtered = ProfileResumeSelector::new(
            sessions_dir.path().to_path_buf(),
            project_dir.path().to_path_buf(),
            false,
        );
        let visible_ids = filtered
            .available_sessions()
            .map_err(ctx("list filtered sessions"))?;
        assert_eq!(visible_ids, vec![SessionId::from_str("in-project")]);

        let all = ProfileResumeSelector::new(
            sessions_dir.path().to_path_buf(),
            project_dir.path().to_path_buf(),
            true,
        );
        let mut all_ids = all
            .available_sessions()
            .map_err(ctx("list all sessions with --all"))?;
        all_ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        assert_eq!(
            all_ids,
            vec![
                SessionId::from_str("in-project"),
                SessionId::from_str("legacy-untagged"),
                SessionId::from_str("other-project"),
            ]
        );
        Ok(())
    }

    /// Runde 5, Teil H: Sitzungen ohne jeden Turn (Platzhalter früherer
    /// Starts) erscheinen nicht im Picker, bleiben aber über `--all` und eine
    /// explizite ID erreichbar.
    #[test]
    fn profile_resume_selector_hides_sessions_without_turns_unless_all() -> TestResult {
        use harw_tui::app::ResumeSessionSelector;

        let project_dir = tempfile::tempdir().map_err(ctx("create project directory"))?;
        let sessions_dir = tempfile::tempdir().map_err(ctx("create sessions directory"))?;
        let current_key = current_project_key(project_dir.path()).ok_or(TestError::Missing(
            "a real directory always yields a project key",
        ))?;
        for id in ["worked", "placeholder"] {
            std::fs::File::create(sessions_dir.path().join(format!("{id}.jsonl")))
                .map_err(ctx("create transcript"))?;
            harw_session_store::meta::set_project(
                sessions_dir.path(),
                &SessionId::from_str(id),
                None,
                None,
                Some(current_key.as_str()),
            )
            .map_err(ctx("tag session with the current project"))?;
        }
        for _ in 0..19 {
            harw_session_store::meta::add_usage_round(
                sessions_dir.path(),
                &SessionId::from_str("worked"),
                &harw_types::TokenUsage::default(),
            )
            .map_err(ctx("record a round"))?;
        }

        let filtered = ProfileResumeSelector::new(
            sessions_dir.path().to_path_buf(),
            project_dir.path().to_path_buf(),
            false,
        );
        assert_eq!(
            filtered
                .available_sessions()
                .map_err(ctx("list filtered sessions"))?,
            vec![SessionId::from_str("worked")]
        );
        // Explizite ID: weiterhin auflösbar.
        assert_eq!(
            filtered
                .resolve_session("placeholder")
                .map_err(ctx("resolve an empty session by id"))?,
            SessionId::from_str("placeholder")
        );

        let all = ProfileResumeSelector::new(
            sessions_dir.path().to_path_buf(),
            project_dir.path().to_path_buf(),
            true,
        );
        let mut all_ids = all
            .available_sessions()
            .map_err(ctx("list all sessions with --all"))?;
        all_ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        assert_eq!(
            all_ids,
            vec![
                SessionId::from_str("placeholder"),
                SessionId::from_str("worked"),
            ]
        );
        Ok(())
    }

    #[test]
    fn cli_thread_mapping_is_deterministic_and_scoped_to_cli() {
        let session = SessionId::from_str("session-123");

        assert_eq!(
            cli_thread_for_session(&session),
            ThreadRef::from_str("cli-session:session-123")
        );
        assert_eq!(
            cli_thread_for_session(&session),
            cli_thread_for_session(&session)
        );
    }

    #[test]
    fn test_transcript_state_store_persists_cli_turns_in_the_active_profile_sessions_root()
    -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("create home directory"))?;
        harw_home::ensure_home(home.path()).map_err(ctx("scaffold home"))?;
        let sessions_root =
            profile_sessions_root(home.path()).map_err(ctx("resolve sessions root"))?;
        let store = transcript_state_store(&sessions_root, cli_thread_for_session);
        let session = SessionId::from_str("session-123");
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("persist this turn");
        let item = history
            .items()
            .first()
            .ok_or(TestError::Missing("history has a turn item"))?;
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(ctx("build test runtime"))?;

        runtime
            .block_on(store.save_turn(&session, item))
            .map_err(ctx("persist turn through transcript adapter"))?;

        let records = TranscriptStore::new(&sessions_root)
            .reader(&session)
            .map_err(ctx("open CLI transcript"))?
            .collect::<harw_session_store::SessionStoreResult<Vec<_>>>()
            .map_err(ctx("read CLI transcript"))?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].thread, cli_thread_for_session(&session));
        Ok(())
    }

    #[test]
    fn test_chat_inputs_carry_approval_and_model_overrides() -> TestResult {
        let fixture = chat_fixture()?;
        let with_overrides = ChatStartup {
            approval: Some(ApprovalMode::AlwaysAsk),
            model: Some("irgendein-modell".to_owned()),
            ..startup(InteractionMode::Chat)
        };
        let inputs = fixture_inputs(
            &fixture,
            EntryKind::OneShot,
            IngressSurface::Cli,
            with_overrides,
        )?;
        assert_eq!(inputs.spec.approval_override, Some(ApprovalMode::AlwaysAsk));
        assert_eq!(
            inputs.spec.model_override.as_deref(),
            Some("irgendein-modell")
        );

        let plain = fixture_inputs(
            &fixture,
            EntryKind::OneShot,
            IngressSurface::Cli,
            startup(InteractionMode::Chat),
        )?;
        assert_eq!(plain.spec.approval_override, None);
        assert_eq!(plain.spec.model_override, None);
        Ok(())
    }

    #[test]
    fn test_chat_inputs_agent_flag_overrides_configured_agent() -> TestResult {
        let fixture = chat_fixture()?;
        let plain = fixture_inputs(
            &fixture,
            EntryKind::OneShot,
            IngressSurface::Cli,
            startup(InteractionMode::Chat),
        )?;
        let configured = plain.spec.active_agent.clone();

        let with_agent = ChatStartup {
            agent: Some("planner".to_owned()),
            ..startup(InteractionMode::Chat)
        };
        let inputs = fixture_inputs(
            &fixture,
            EntryKind::OneShot,
            IngressSurface::Cli,
            with_agent,
        )?;
        assert_eq!(inputs.spec.active_agent.as_deref(), Some("planner"));
        assert_ne!(
            configured.as_deref(),
            Some("planner"),
            "die Fixture darf `planner` nicht schon konfigurieren"
        );
        Ok(())
    }

    #[test]
    fn test_goal_context_contributor_registers_provider() -> TestResult {
        let fixture = chat_fixture()?;
        let goal_context: Arc<dyn ContextProvider> = Arc::new(TestGoalContext);
        let with_goal = ChatStartup {
            goal_context: Some(goal_context),
            ..startup(InteractionMode::Chat)
        };
        let inputs = fixture_inputs(&fixture, EntryKind::OneShot, IngressSurface::Cli, with_goal)?;
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
        let (turn_tx, _turn_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();

        let assembly = one_shot_assembly(&inputs, echo_model_source(), event_tx.clone())
            .map_err(ctx("assemble one-shot runtime with goal context"))?;
        let root = assembly
            .new_root_session(assembly.root_session_id().clone(), event_tx, turn_tx, None)
            .map_err(ctx("create root session"))?;

        let registered = root
            .session
            .registry()
            .context_providers()
            .iter()
            .filter(|provider| provider.namespace() == TEST_GOAL_NAMESPACE)
            .count();
        assert_eq!(
            registered, 1,
            "the goal context must be registered exactly once"
        );

        let without_goal = fixture_inputs(
            &fixture,
            EntryKind::OneShot,
            IngressSurface::Cli,
            startup(InteractionMode::Chat),
        )?;
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
        let (turn_tx, _turn_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let baseline = one_shot_assembly(&without_goal, echo_model_source(), event_tx.clone())
            .map_err(ctx("assemble one-shot runtime without goal context"))?;
        let baseline_root = baseline
            .new_root_session(baseline.root_session_id().clone(), event_tx, turn_tx, None)
            .map_err(ctx("create baseline root session"))?;
        assert!(
            !baseline_root
                .session
                .registry()
                .context_providers()
                .iter()
                .any(|provider| provider.namespace() == TEST_GOAL_NAMESPACE),
            "without a goal context no such provider may appear"
        );
        Ok(())
    }

    #[test]
    fn test_one_shot_assembly_applies_mode_and_config_policy() -> TestResult {
        let fixture = chat_fixture()?;
        // `[policy]` gehört ins **Profil**-`config.toml`, nicht ins
        // Root-`config.toml` von `fixture.home`: `discover_config_with_restricted`
        // (`harw-config/src/discovery.rs`) läuft `layers` (Root, dann aktives
        // Profil) in aufsteigender Präzedenz durch und ersetzt bei jedem
        // Layer, das ein `config.toml` hat, `resolved.harness` **vollständig**
        // durch die frisch aus diesem Layer geparste `HarnessConfig`
        // (`resolved.harness = cfg;`). Nur eine explizite Handvoll Felder
        // (`default_provider`, `default_model`, `active_uia_definition`,
        // `onboarding`, `internal_models`) wird dabei vom vorherigen Layer
        // fortgeschrieben — `policy` gehört nicht dazu. Das von
        // `harw_home::ensure_home` gescaffoldete Profil-`config.toml`
        // (`PROFILE_CONFIG_TEMPLATE`) kennt kein `[policy]`, deserialisiert es
        // also als leer, und dieser leere Wert überschreibt beim Profil-Layer
        // (dem letzten Layer hier, da `chat_fixture()` kein `.harw` im Projekt
        // anlegt) das `require_approval_for`, das dieser Test zuvor nur ins
        // Root-`config.toml` geschrieben hatte — die Kette sah darum nie etwas
        // davon (`snapshot.config_policy_tools` blieb `[]`). Ein Schreiben ins
        // Root-`config.toml` bliebe also wirkungslos, solange ein Profil-Layer
        // danach folgt; das Profil-`config.toml` ist die Datei, die
        // `one_shot_assembly` für `[policy]` tatsächlich liest.
        let profile_config_path = fixture
            .home
            .join("profiles")
            .join("default")
            .join("config.toml");
        let mut config_file = std::fs::OpenOptions::new()
            .append(true)
            .open(&profile_config_path)
            .map_err(ctx("open profile config"))?;
        config_file
            .write_all(b"\n[policy]\nrequire_approval_for = [\"fs.write\"]\n")
            .map_err(ctx("append approval policy"))?;
        drop(config_file);
        let inputs = fixture_inputs(
            &fixture,
            EntryKind::OneShot,
            IngressSurface::Cli,
            startup(InteractionMode::Explore),
        )?;
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
        let (turn_tx, _turn_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();

        let assembly = one_shot_assembly(&inputs, echo_model_source(), event_tx.clone())
            .map_err(ctx("assemble one-shot runtime"))?;
        let snapshot = assembly.rights_snapshot();
        assert_eq!(snapshot.entry, EntryKind::OneShot);
        assert!(
            snapshot
                .config_policy_tools
                .iter()
                .any(|tool| tool == "fs.write"),
            "[policy] require_approval_for must reach the one-shot chain: {:?}",
            snapshot.config_policy_tools
        );
        assert_eq!(
            assembly.spec().mode_override,
            Some(InteractionMode::Explore)
        );

        let root = assembly
            .new_root_session(assembly.root_session_id().clone(), event_tx, turn_tx, None)
            .map_err(ctx("create root session"))?;
        assert_eq!(root.session.mode(), InteractionMode::Explore);
        Ok(())
    }

    #[test]
    fn test_chat_tui_factory_uses_selected_root_session_id() -> TestResult {
        let fixture = chat_fixture()?;
        let inputs = fixture_inputs(
            &fixture,
            EntryKind::Tui,
            IngressSurface::Tui,
            startup(InteractionMode::Chat),
        )?;
        let factory = ChatTuiFactory::new(inputs, echo_model_source, Vec::new());
        let selected = SessionId::from_str("session-42");

        let (resumed, _wiring) = factory
            .assemble(Some(selected.clone()))
            .map_err(ctx("assemble with a selected root session"))?;
        assert_eq!(resumed.root_session_id(), &selected);
        assert_eq!(resumed.spec().entry, EntryKind::Tui);

        let (fresh, _fresh_wiring) = factory
            .assemble(None)
            .map_err(ctx("assemble a fresh session"))?;
        assert_ne!(fresh.root_session_id(), &selected);
        assert!(
            Arc::ptr_eq(resumed.state_store(), fresh.state_store()),
            "every assembly of one factory must share the same transcript store"
        );
        Ok(())
    }

    /// Lädt wie `run_chat` und gibt den Stand an die Fabrik weiter.
    fn handing_over_factory(
        fixture: &ChatFixture,
        startup: ChatStartup,
        after_load: impl FnOnce() -> TestResult,
    ) -> TestResult<ChatTuiFactory> {
        let spec = runtime_spec(
            EntryKind::Tui,
            &fixture.home,
            &fixture.cwd,
            local_principal(IngressSurface::Tui),
        );
        let loaded = load_chat_config(&spec).map_err(ctx("load fixture config"))?;
        let inputs = ChatRuntimeInputs::new(spec.clone(), &loaded.0, &loaded.1, startup, false)
            .map_err(ctx("build chat inputs"))?;
        after_load()?;
        Ok(ChatTuiFactory::new(inputs, echo_model_source, Vec::new())
            .with_loaded_config(spec, loaded))
    }

    /// Ersetzt das von `configure_fixture_model` gesetzte Vorgabemodell.
    fn replace_default_model(fixture: &ChatFixture, model: &str) -> TestResult {
        let path = fixture.home.join("profiles/default/config.toml");
        let existing = std::fs::read_to_string(&path).map_err(ctx("read profile config"))?;
        std::fs::write(
            &path,
            existing.replace(
                &format!("default_model = \"{FIXTURE_MODEL_ID}\""),
                &format!("default_model = \"{model}\""),
            ),
        )
        .map_err(ctx("replace default_model"))
    }

    #[test]
    fn only_the_first_assembly_takes_the_loaded_config() -> TestResult {
        let fixture = chat_fixture()?;
        configure_fixture_model(&fixture)?;
        // Schon vor dem Laden da, sonst lädt die Montage zu Recht neu.
        std::fs::create_dir_all(fixture.cwd.join(".harw")).map_err(ctx("repo .harw"))?;
        let factory = handing_over_factory(&fixture, startup(InteractionMode::Chat), || {
            replace_default_model(&fixture, "changed-model")
        })?;

        let (first, _wiring) = factory.assemble(None).map_err(ctx("first assembly"))?;
        assert_eq!(
            first.config().harness.default_model.as_deref(),
            Some(FIXTURE_MODEL_ID)
        );
        let (second, _wiring) = factory.assemble(None).map_err(ctx("second assembly"))?;
        assert_eq!(
            second.config().harness.default_model.as_deref(),
            Some("changed-model")
        );
        Ok(())
    }

    #[test]
    fn only_the_interactive_chat_gets_the_model_use_source() -> TestResult {
        let fixture = chat_fixture()?;
        configure_fixture_model(&fixture)?;
        let factory = handing_over_factory(&fixture, startup(InteractionMode::Chat), || Ok(()))?;
        let source = |assembly: &RuntimeAssembly, surface| {
            assembly
                .services()
                .service_map(surface)
                .get::<SharedModelUseSource>()
                .cloned()
        };

        let (chat, _wiring) = factory.assemble(None).map_err(ctx("chat assembly"))?;
        let bound = source(&chat, harw_runtime::ServiceSurface::Slash)
            .ok_or(TestError::Missing("model use source"))?;
        // Gebunden und lesbar: ohne Speicher gibt es keine Verweise.
        assert_eq!(bound.uses(), Ok(Vec::new()));
        assert!(source(&chat, harw_runtime::ServiceSurface::ModelTool).is_none());

        let (other, _wiring) = factory
            .assemble_with(None, |builder| builder)
            .map_err(ctx("assembly without the source"))?;
        assert!(source(&other, harw_runtime::ServiceSurface::Slash).is_none());
        Ok(())
    }

    #[test]
    fn an_unbound_model_use_source_is_unreadable() {
        assert!(AssemblyModelUses::default().uses().is_err());
    }

    #[test]
    fn assembly_model_uses_forwards_the_profile_and_holds_the_write_guard() -> TestResult {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Probe {
            expected: ResolvedHomeContext,
            busy: AtomicBool,
            held: AtomicBool,
        }

        impl ModelUseSource for Probe {
            fn uses(&self) -> Result<Vec<ExternalUse>, String> {
                Ok(Vec::new())
            }

            fn with_stable_uses(
                &self,
                home: &ResolvedHomeContext,
                action: &mut dyn FnMut(),
            ) -> Result<(), String> {
                assert!(std::ptr::eq(home, &self.expected));
                if self.busy.load(Ordering::SeqCst) {
                    return Err("busy".to_owned());
                }
                self.held.store(true, Ordering::SeqCst);
                action();
                self.held.store(false, Ordering::SeqCst);
                Ok(())
            }
        }

        let fixture = chat_fixture()?;
        let project = harw_home::project::discover_project(&fixture.cwd, &[])
            .map_err(ctx("discover project"))?;
        let probe = Arc::new(Probe {
            expected: ResolvedHomeContext::new(&fixture.home, "default".to_owned(), project)
                .map_err(ctx("resolve profile"))?,
            busy: AtomicBool::new(false),
            held: AtomicBool::new(false),
        });
        let source = AssemblyModelUses::default();
        let home = &probe.expected;
        let mut calls = 0;
        assert!(source.with_stable_uses(home, &mut || calls += 1).is_err());
        assert_eq!(calls, 0);
        assert!(source.0.set(probe.clone()).is_ok());
        assert_eq!(
            source.with_stable_uses(home, &mut || {
                assert!(probe.held.load(Ordering::SeqCst));
                calls += 1;
            }),
            Ok(())
        );
        assert_eq!(calls, 1);
        assert!(!probe.held.load(Ordering::SeqCst));
        probe.busy.store(true, Ordering::SeqCst);
        assert_eq!(
            source.with_stable_uses(home, &mut || calls += 1),
            Err("busy".to_owned())
        );
        assert_eq!(calls, 1);
        Ok(())
    }

    #[test]
    fn a_first_start_in_a_project_reports_the_new_settings_folder() -> TestResult {
        let fixture = chat_fixture()?;
        let factory = handing_over_factory(&fixture, startup(InteractionMode::Chat), || Ok(()))?;
        let (assembly, _wiring) = factory.assemble(None).map_err(ctx("first assembly"))?;
        assert!(assembly.trust_report().has_untrusted_repo());
        Ok(())
    }

    #[test]
    fn a_chosen_model_is_not_lost_by_the_hand_over() -> TestResult {
        let fixture = chat_fixture()?;
        configure_fixture_model(&fixture)?;
        replace_default_model(&fixture, "other-model")?;
        std::fs::create_dir_all(fixture.cwd.join(".harw")).map_err(ctx("repo .harw"))?;
        let mut chosen = startup(InteractionMode::Chat);
        chosen.model = Some(FIXTURE_MODEL_ID.to_owned());
        let factory = handing_over_factory(&fixture, chosen, || Ok(()))?;
        let (assembly, _wiring) = factory.assemble(None).map_err(ctx("first assembly"))?;
        assert_eq!(
            assembly.config().harness.default_model.as_deref(),
            Some(FIXTURE_MODEL_ID)
        );
        Ok(())
    }

    // ---- Hintergrundarbeit der ersten Montage ----

    /// Oberfläche, die Fragen annimmt, aber keine beantwortet.
    struct SilentScreen;

    impl harw_core::child_approval::ChildApprovalBroker for SilentScreen {
        fn submit(
            &self,
            _request: harw_core::child_approval::ChildApprovalRequest,
        ) -> Option<tokio::sync::oneshot::Receiver<harw_core::child_approval::ChildApprovalAnswer>>
        {
            None
        }
    }

    /// Frische Zutaten wie in einem neuen Prozess.
    fn restart_inputs(fixture: &ChatFixture) -> TestResult<ChatRuntimeInputs> {
        fixture_inputs(
            fixture,
            EntryKind::Tui,
            IngressSurface::Tui,
            startup(InteractionMode::Chat),
        )
    }

    /// Startet den Chat wie `run_chat`, nur ohne Oberfläche.
    fn start_chat(
        inputs: ChatRuntimeInputs,
        root: &SessionId,
    ) -> TestResult<(
        RunningChatBackground,
        Arc<RuntimeAssembly>,
        TuiSessionWiring,
    )> {
        let factory = ChatTuiFactory::new(inputs, echo_model_source, Vec::new());
        let background = ChatBackground::new().map_err(ctx("build background runtime"))?;
        let (assembly, wiring) = background
            .assemble(|| factory.assemble(Some(root.clone())))
            .map_err(ctx("assemble the restarted chat"))?;
        let running = background
            .drive(assembly.spawner().cloned())
            .map_err(ctx("drive the background work"))?;
        Ok((running, assembly, wiring))
    }

    /// Hinterlässt einen Job, dessen Prozess nach der Antwort des Kindes und
    /// vor dem Abschluss endete: `Running` mit abgelaufener Lease.
    fn leave_interrupted_job(
        fixture: &ChatFixture,
        root: &SessionId,
        answer: &str,
    ) -> TestResult<(SessionId, harw_types::WorkId)> {
        use harw_extension_api::{AgentSpawner, SpawnInput};
        use harw_job_runtime::{Budget, Job, JobKind, JobScope, RetryPolicy, StoredJob};
        use jiff::SignedDuration;

        let inputs = restart_inputs(fixture)?;
        let jobs = Arc::clone(&inputs.job_store);
        let transcripts = Arc::clone(&inputs.state_store);
        let factory = ChatTuiFactory::new(inputs, echo_model_source, Vec::new());
        // Ohne Runtime montiert: dieser Prozess nimmt selbst nichts wieder auf.
        let (assembly, _wiring) = factory
            .assemble(Some(root.clone()))
            .map_err(ctx("assemble the first process"))?;
        let spawner = assembly
            .spawner()
            .ok_or(TestError::Missing("managed child spawner"))?;
        let child = block_on(spawner.spawn_child(
            "root-orchestrator",
            SpawnInput {
                parent_session_id: root.clone(),
                handoff_call_id: ToolCallId::new(),
                instructions: None,
                context: serde_json::json!({"task": "restart"}),
                ceiling: None,
            },
            assembly.sandbox().clone(),
            None,
        ))?
        .map_err(ctx("admit the child"))?;
        let snapshot = spawner
            .child_recovery_view(&child)
            .ok_or(TestError::Missing("child recovery view"))?;
        let reply = TurnItem::AssistantMessage(harw_protocol::AssistantMessageItem {
            id: harw_types::ItemId::new(),
            content: vec![harw_protocol::ContentPart::Text {
                text: answer.to_owned(),
            }],
            phase: None,
        });
        for item in [user_item("restart")?, reply] {
            block_on(transcripts.save_turn(&child, &item))?
                .map_err(ctx("save the child transcript"))?;
        }

        let submitted = jiff::Timestamp::now()
            .checked_sub(SignedDuration::from_secs(300))
            .map_err(ctx("submission time"))?;
        let work_id = harw_types::WorkId::new();
        let retry = RetryPolicy::try_new(3, SignedDuration::ZERO, 1.0, SignedDuration::ZERO)
            .map_err(ctx("retry policy"))?;
        let workspace = assembly.sandbox().workspace();
        jobs.admit(&StoredJob {
            job: Job::new(
                work_id.clone(),
                JobKind::Custom("agent".to_owned()),
                Budget::unbounded(),
                retry,
                submitted,
            ),
            scope: JobScope::new(
                workspace.tenant().clone(),
                workspace.workspace().clone(),
                harw_types::ApprovalActor::Operator {
                    id: "chat-test".to_owned(),
                },
            ),
            input: serde_json::json!({
                "kind": "agent",
                "child_id": child.as_str(),
                "task": "restart",
                "recovery": {
                    "schema": "harw.agent-job.recovery/v1",
                    "snapshot": snapshot,
                },
                "root_session_id": root.as_str(),
            }),
            submitted_at: submitted,
            not_before: submitted,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        })
        .map_err(ctx("admit the job"))?;
        spawner
            .bind_child_job_owner(&child, &work_id)
            .map_err(ctx("bind the job to the child"))?;
        jobs.mark_ready(&work_id, submitted)
            .map_err(ctx("ready the job"))?;
        jobs.claim(
            &work_id,
            &harw_session_store::ClaimRequest {
                worker_id: "harw-agent-runtime".to_owned(),
                lease_ttl: SignedDuration::from_secs(30),
                now: submitted,
            },
        )
        .map_err(ctx("claim the job"))?;
        Ok((child, work_id))
    }

    #[test]
    fn a_job_left_by_a_dead_process_is_settled_and_delivered_once_after_a_restart() -> TestResult {
        use harw_core::BackgroundStatus;
        use harw_job_runtime::{JobOutcome, JobState};

        const ANSWER: &str = "finished before the crash";
        let fixture = chat_fixture()?;
        let root = SessionId::from_str("session-restart");
        let (child, work_id) = leave_interrupted_job(&fixture, &root, ANSWER)?;

        // Der Neustart: nichts beginnt, bevor die Oberfläche bereit ist.
        let inputs = restart_inputs(&fixture)?;
        let jobs = Arc::clone(&inputs.job_store);
        let (running, assembly, wiring) = start_chat(inputs, &root)?;
        let spawner = assembly
            .spawner()
            .ok_or(TestError::Missing("managed child spawner"))?;
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            jobs.get(&work_id)
                .map_err(ctx("job before the screen"))?
                .job
                .state,
            JobState::Running,
            "nothing is recovered before the screen can answer"
        );
        spawner.attach_child_approval_broker(Arc::new(SilentScreen));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !spawner.background_children().has_notices(&root)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }

        let notices = spawner.background_children().take_notices(&root);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].child, child);
        assert_eq!(notices[0].status, BackgroundStatus::Completed);
        assert_eq!(notices[0].text, ANSWER);
        let settled = jobs.get(&work_id).map_err(ctx("settled job"))?;
        assert_eq!(settled.job.state, JobState::Completed);
        let Some(JobOutcome::Succeeded { result }) = settled
            .completion
            .as_ref()
            .map(|completion| &completion.outcome)
        else {
            return Err(TestError::Missing("result of the recovered job"));
        };
        assert_eq!(result["recovered_without_replay"], true);
        drop((running, assembly, wiring));

        // Ein weiterer Neustart führt nichts erneut aus und meldet nichts erneut.
        let inputs = restart_inputs(&fixture)?;
        let jobs = Arc::clone(&inputs.job_store);
        let (_running, assembly, _wiring) = start_chat(inputs, &root)?;
        let spawner = assembly
            .spawner()
            .ok_or(TestError::Missing("managed child spawner"))?;
        spawner.attach_child_approval_broker(Arc::new(SilentScreen));
        std::thread::sleep(Duration::from_millis(500));
        assert!(!spawner.background_children().has_notices(&root));
        assert_eq!(
            jobs.get(&work_id)
                .map_err(ctx("job after another restart"))?,
            settled
        );
        Ok(())
    }

    #[test]
    fn a_background_that_never_ran_starts_nothing() -> TestResult {
        use std::sync::atomic::{AtomicBool, Ordering};

        let started = Arc::new(AtomicBool::new(false));
        let background = ChatBackground::new().map_err(ctx("build background runtime"))?;
        let flag = Arc::clone(&started);
        drop(background.assemble(|| {
            tokio::spawn(async move {
                flag.store(true, Ordering::SeqCst);
            })
        }));
        drop(background);
        assert!(!started.load(Ordering::SeqCst));
        Ok(())
    }

    /// Liefert eine vorprogrammierte Folge von Model-Antworten, eine pro Aufruf
    /// (Muster aus `harw-core/tests/turn_loop.rs::ScriptedModel`).
    struct ScriptedModel {
        responses: std::sync::Mutex<std::collections::VecDeque<ModelResponse>>,
        requests: std::sync::Mutex<Vec<Vec<harw_tools::ToolSpec>>>,
    }

    impl ScriptedModel {
        fn new(responses: Vec<ModelResponse>) -> Self {
            Self {
                responses: std::sync::Mutex::new(responses.into_iter().collect()),
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl ModelProvider for ScriptedModel {
        fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
            self.requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request.tools);
            // Test-Double: ein vergifteter Mutex kann hier nur entstehen, wenn
            // ein früherer Aufruf paniken würde — das gibt es in diesem
            // Modul nicht mehr (Bible R087/R165). `into_inner` gewinnt den
            // Guard trotzdem zurück, statt zu paniken.
            let next = self
                .responses
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front();
            Box::pin(async move { next.ok_or(ModelError::EmptyResponse) })
        }
    }

    // Befund C8: ein one-shot-Turn ohne interaktiven Responder darf einen
    // per `[policy] require_approval_for` gesperrten Tool-Call nicht in
    // `AwaitingApproval` pausieren lassen — `AskResolution::RejectTurn`
    // (harw-runtime/src/spec.rs:114-115) hängt für `EntryKind::OneShot` eine
    // `AskResolutionPolicy` in die Freigabekette, die jede Rückfrage ohne
    // Responder sofort ablehnt (harw-runtime/src/approval.rs ~:201-211:
    // `would_ask` → `Deny`, nie `AskUser`, wenn niemand antworten kann).
    #[test]
    fn test_one_shot_policy_gated_tool_call_is_denied_without_pausing() -> TestResult {
        let fixture = chat_fixture()?;
        configure_fixture_model(&fixture)?;
        let mut config_file = std::fs::OpenOptions::new()
            .append(true)
            .open(fixture.home.join("config.toml"))
            .map_err(ctx("open home config"))?;
        config_file
            .write_all(b"\n[policy]\nrequire_approval_for = [\"fs.write\"]\n")
            .map_err(ctx("append approval policy"))?;
        drop(config_file);

        // Dieser Test prüft die Freigabekette, nicht die Kontextgrenze. Der
        // ScriptedModel hat ein explizites Fenster für die vollständige
        // Werkzeugfläche; Override darf in Produktion weiterhin auf das
        // konservative 32k-Fenster für unbekannte Modelle zurückfallen.
        let models_dir = fixture.home.join("models");
        std::fs::create_dir_all(&models_dir).map_err(ctx("create fixture models directory"))?;
        std::fs::write(
            models_dir.join("policy-test.toml"),
            "id = \"policy-test\"\nprovider = \"scripted\"\ncontext_window = 131072\n",
        )
        .map_err(ctx("write scripted model context window"))?;
        let mut policy_startup = startup(InteractionMode::Chat);
        policy_startup.model = Some("policy-test".to_owned());
        let inputs = fixture_inputs(
            &fixture,
            EntryKind::OneShot,
            IngressSurface::Cli,
            policy_startup,
        )?;
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
        let (turn_tx, _turn_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();

        let gated_call_id = ToolCallId::new();
        let model: Arc<dyn ModelProvider> = Arc::new(ScriptedModel::new(vec![
            ModelResponse {
                message: None,
                tool_calls: vec![ToolCall {
                    id: gated_call_id.clone(),
                    name: ToolName::new("fs.write"),
                    arguments: serde_json::json!({"path": "note.txt", "content": "hi"}),
                }],
                ..Default::default()
            },
            ModelResponse::text("the write request was not carried out"),
        ]));

        let assembly = one_shot_assembly(&inputs, ModelSource::Override(model), event_tx.clone())
            .map_err(ctx(
            "assemble one-shot runtime with a scripted, policy-gated tool call",
        ))?;
        let mut root = assembly
            .new_root_session(assembly.root_session_id().clone(), event_tx, turn_tx, None)
            .map_err(ctx("create root session"))?;

        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(ctx("build test runtime"))?;
        let outcome = runtime
            .block_on(run_turn(
                &mut root.session,
                assembly.model().as_ref(),
                assembly.state_store().as_ref(),
                TurnInput::user("please write the file"),
            ))
            .map_err(ctx(
                "a rejected turn still runs to completion, it never errors out",
            ))?;

        assert!(
            matches!(outcome, TurnOutcome::Completed),
            "one-shot's AskResolution::RejectTurn must deny the gated call outright \
             instead of pausing into AwaitingApproval without a responder: {outcome:?}"
        );

        let denial = root
            .session
            .history()
            .items()
            .iter()
            .find_map(|item| match item {
                TurnItem::ToolResult(result) if result.call_id == gated_call_id => {
                    Some(result.result.clone())
                }
                _ => None,
            })
            .ok_or(TestError::Missing(
                "the gated tool call must have produced a tool result in history",
            ))?;
        match denial {
            ToolCallResult::Error { message } => assert!(
                message.contains("denied"),
                "the tool result must record the denial: {message}"
            ),
            ToolCallResult::Success { .. } => {
                return Err(TestError::Unexpected(
                    "a policy-gated fs.write must never be dispatched without an interactive responder".into(),
                ));
            }
        }
        Ok(())
    }

    /// Compact JSON bytes per provider request, as counted by the preflight
    /// estimator. The old eager Full root used 98,635 bytes for 101 schemas.
    /// Keep its 100 KiB limit for both startup and discovery follow-up rounds.
    const FULL_ROOT_TOOL_SPEC_BUDGET_BYTES: u64 = 100 * 1024;

    #[test]
    fn test_full_root_tool_specs_stay_within_the_pinned_budget() -> TestResult {
        let fixture = chat_fixture()?;
        configure_fixture_model(&fixture)?;
        let inputs = fixture_inputs(
            &fixture,
            EntryKind::OneShot,
            IngressSurface::Cli,
            startup(InteractionMode::Chat),
        )?;
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
        let (turn_tx, _turn_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let recorder = Arc::new(ScriptedModel::new(vec![
            ModelResponse {
                tool_calls: vec![ToolCall {
                    id: ToolCallId::new(),
                    name: ToolName::new(harw_tools::discovery::TOOL_DISCOVER_NAME),
                    arguments: serde_json::json!({"query": "fs.write"}),
                }],
                stop: harw_core::model::StopReason::ToolUse,
                ..Default::default()
            },
            ModelResponse::text("recorded"),
        ]));
        let model: Arc<dyn ModelProvider> = recorder.clone();
        let assembly = one_shot_assembly(&inputs, ModelSource::Override(model), event_tx.clone())
            .map_err(ctx("assemble one-shot runtime with a recording model"))?;
        let mut root = assembly
            .new_root_session(assembly.root_session_id().clone(), event_tx, turn_tx, None)
            .map_err(ctx("create root session"))?;
        // Chat admits the Full catalog. Progressive discovery controls which
        // of those schemas are actually attached to a given model request.
        let catalog = harw_core::turn_loop::collect_tools(&root.session)
            .map_err(ctx("collect admitted one-shot tools"))?;
        let harw_tools::ToolSpec::Function(admitted) = catalog
            .iter()
            .find(|tool| tool.name() == "fs.write")
            .ok_or(TestError::Missing("fs.write in the Full Chat catalog"))?;
        let window = root
            .session
            .auto_compact()
            .map(harw_core::AutoCompactPolicy::context_window_tokens);
        assert_eq!(
            window,
            Some(FIXTURE_MODEL_CONTEXT_WINDOW_TOKENS),
            "the fixture model's configured window must reach the root session"
        );

        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(ctx("build test runtime"))?;
        let outcome = runtime
            .block_on(run_turn(
                &mut root.session,
                assembly.model().as_ref(),
                assembly.state_store().as_ref(),
                TurnInput::user("Look up the fs.write schema without writing a file."),
            ))
            .map_err(ctx("complete one-shot discovery"))?;
        assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");

        let requests = recorder
            .requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let [first, selected] = requests.as_slice() else {
            return Err(TestError::Unexpected(format!(
                "expected discovery and one follow-up request, got {}",
                requests.len()
            )));
        };
        for name in [
            harw_tools::discovery::TOOL_DISCOVER_NAME,
            harw_tools::spec::TOOL_DESCRIBE_NAME,
        ] {
            assert!(
                first.iter().any(|tool| tool.name() == name),
                "missing {name}"
            );
        }
        assert!(!first.iter().any(|tool| tool.name() == "fs.write"));
        let harw_tools::ToolSpec::Function(revealed) = selected
            .iter()
            .find(|tool| tool.name() == "fs.write")
            .ok_or(TestError::Missing("fs.write schema after discovery"))?;
        assert_eq!(revealed.parameters, admitted.parameters);
        assert_eq!(revealed.strict, admitted.strict);
        assert_eq!(selected.len(), first.len() + 1);
        assert!(first.iter().all(|tool| selected.contains(tool)));
        assert_root_tool_spec_budget(first)?;
        assert_root_tool_spec_budget(selected)
    }

    fn assert_root_tool_spec_budget(tools: &[harw_tools::ToolSpec]) -> TestResult {
        let mut total = 0_u64;
        let mut families = std::collections::BTreeMap::<&str, (usize, u64)>::new();
        for tool in tools {
            let name = tool.name();
            let encoded = serde_json::to_vec(tool).map_err(ctx("serialize model tool spec"))?;
            let bytes = u64::try_from(encoded.len()).unwrap_or(u64::MAX);
            total = total.saturating_add(bytes);
            let family = name.split_once('.').map_or(name, |(family, _)| family);
            let entry = families.entry(family).or_default();
            entry.0 += 1;
            entry.1 = entry.1.saturating_add(bytes);
        }
        let mut largest = families.into_iter().collect::<Vec<_>>();
        largest.sort_by_key(|(_, (_, bytes))| std::cmp::Reverse(*bytes));
        let summary = largest
            .iter()
            .take(5)
            .map(|(family, (count, bytes))| format!("{family}: {count} tools, {bytes} B"))
            .collect::<Vec<_>>()
            .join("; ");
        let tokens = harw_core::context_budget::TokenCalibration::default().bytes_to_tokens(total);
        assert!(
            total <= FULL_ROOT_TOOL_SPEC_BUDGET_BYTES,
            "the Full root sends {} tool specs in {total} bytes (about {tokens} estimated \
             tokens), over the pinned {FULL_ROOT_TOOL_SPEC_BUDGET_BYTES} bytes; largest \
             families: {summary}. Raise the bound only on purpose (see its doc comment).",
            tools.len()
        );
        Ok(())
    }

    // With progressive discovery enabled, an unknown model must be able to
    // start a Chat turn in its ordinary 32k window.
    #[test]
    fn test_full_root_first_round_fits_the_unknown_model_fallback_window() -> TestResult {
        let fixture = chat_fixture()?;
        let inputs = fixture_inputs(
            &fixture,
            EntryKind::OneShot,
            IngressSurface::Cli,
            startup(InteractionMode::Chat),
        )?;
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
        let (turn_tx, _turn_rx) = tokio::sync::mpsc::unbounded_channel::<TurnEvent>();
        let model: Arc<dyn ModelProvider> =
            Arc::new(ScriptedModel::new(vec![ModelResponse::text("recorded")]));
        let assembly = one_shot_assembly(&inputs, ModelSource::Override(model), event_tx.clone())
            .map_err(ctx("assemble one-shot runtime without a configured model"))?;
        let mut root = assembly
            .new_root_session(assembly.root_session_id().clone(), event_tx, turn_tx, None)
            .map_err(ctx("create root session"))?;
        let window = root
            .session
            .auto_compact()
            .map(harw_core::AutoCompactPolicy::context_window_tokens);
        assert_eq!(
            window,
            Some(32_768),
            "without a configured model the root must use the unknown-model fallback window"
        );

        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(ctx("build test runtime"))?;
        let outcome = runtime
            .block_on(run_turn(
                &mut root.session,
                assembly.model().as_ref(),
                assembly.state_store().as_ref(),
                TurnInput::user("list the project files"),
            ))
            .map_err(ctx(
                "the first round of a Full root must fit the 32k fallback window",
            ))?;
        assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
        Ok(())
    }

    // ---- Turn-Wächter (Plan §3.5, Abnahme S6) ----

    fn guard_fixture(root: &Path) -> Arc<TurnGuardStateStore> {
        Arc::new(TurnGuardStateStore::new(
            transcript_state_store(root, cli_thread_for_session),
            root.to_path_buf(),
        ))
    }

    fn user_item(text: &str) -> TestResult<TurnItem> {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text(text);
        history
            .items()
            .first()
            .cloned()
            .ok_or(TestError::Missing("history has a turn item"))
    }

    fn block_on<F: std::future::Future>(future: F) -> TestResult<F::Output> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(ctx("build test runtime"))?;
        Ok(runtime.block_on(future))
    }

    /// Simuliert einen fremden Halter (anderer Dateikopf, wie ein zweiter
    /// Prozess): sperrt `<id>.lease` über ein eigenes Handle.
    fn hold_foreign_lease(root: &Path, session: &SessionId) -> TestResult<std::fs::File> {
        let path = harw_session_store::lease_path(root, session).map_err(ctx("lease path"))?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(ctx("open foreign lease"))?;
        file.try_lock()
            .map_err(|error| TestError::Unexpected(format!("foreign lock: {error:?}")))?;
        file.write_all(br#"{"holder":"gateway","pid":1,"since":"2026-11-22T10:00:00Z"}"#)
            .map_err(ctx("write foreign holder"))?;
        file.sync_data().map_err(ctx("sync foreign holder"))?;
        Ok(file)
    }

    #[test]
    fn parallel_turns_tui_and_host_exactly_one_runs() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("create sessions dir"))?;
        let session = SessionId::from_str("sess-parallel");
        let guard = guard_fixture(dir.path());
        guard.adopt_root(&session);
        let item = user_item("hello")?;

        // Das Gateway hält die Lease: der TUI-Turn wird abgelehnt, nichts geschrieben.
        let foreign = hold_foreign_lease(dir.path(), &session)?;
        let rejected = block_on(guard.save_turn(&session, &item))?;
        let message = rejected
            .err()
            .ok_or(TestError::Missing(
                "turn must be rejected while the gateway holds the lease",
            ))?
            .to_string();
        assert!(
            message.contains("Läuft gerade auf dem Gateway (Handy)"),
            "{message}"
        );
        let head = harw_session_store::head(&TranscriptStore::new(dir.path()), &session)
            .map_err(ctx("read head"))?;
        assert_eq!(head.next_sequence, 0);
        assert!(SessionLease::held_here(dir.path(), &session).is_none());

        // Frei: der TUI-Turn läuft und hält die Lease bis zur Turn-Grenze.
        drop(foreign);
        block_on(guard.save_turn(&session, &item))?.map_err(ctx("TUI turn after release"))?;
        assert!(SessionLease::held_here(dir.path(), &session).is_some());
        guard.end_turn(&session);
        assert!(SessionLease::held_here(dir.path(), &session).is_none());
        Ok(())
    }

    #[test]
    fn open_tui_rejects_after_phone_turn() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("create sessions dir"))?;
        let session = SessionId::from_str("sess-handover");
        let guard = guard_fixture(dir.path());
        let item = user_item("from the terminal")?;
        block_on(guard.save_turn(&session, &item))?.map_err(ctx("unadopted pass-through"))?;
        guard.adopt_root(&session);

        // Das Handy schreibt über einen unabhängigen Speicher (anderer Prozess).
        let phone = transcript_state_store(dir.path(), cli_thread_for_session);
        block_on(phone.save_turn(&session, &user_item("from the phone")?))?
            .map_err(ctx("phone turn"))?;

        let rejected = block_on(guard.save_turn(&session, &item))?;
        let message = rejected
            .err()
            .ok_or(TestError::Missing(
                "open TUI must reject after a phone turn",
            ))?
            .to_string();
        assert!(message.contains(&head_moved_message(1)), "{message}");
        // Die abgelehnte Prüfung hält keine Lease zurück.
        assert!(SessionLease::held_here(dir.path(), &session).is_none());

        // `/resume` lädt neu: danach läuft der Turn wieder.
        block_on(guard.load_history(&session))?.map_err(ctx("reload history"))?;
        block_on(guard.save_turn(&session, &item))?.map_err(ctx("turn after reload"))?;
        guard.end_turn(&session);
        Ok(())
    }

    #[test]
    fn turn_end_records_tui_origin_and_keeps_own_writes_from_tripping() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("create sessions dir"))?;
        let session = SessionId::from_str("sess-origin");
        let guard = guard_fixture(dir.path());
        guard.adopt_root(&session);
        let item = user_item("first")?;

        block_on(guard.save_turn(&session, &item))?.map_err(ctx("first turn"))?;
        guard.end_turn(&session);
        let meta = harw_session_store::meta::load_or_derive(dir.path(), &session)
            .map_err(ctx("load meta"))?;
        assert_eq!(meta.last_origin, Some(LastOrigin::Tui));
        assert!(meta.last_activity_at.is_some());

        // Eigene Schreiber ziehen den Stand nach: der nächste Turn wird nicht abgelehnt.
        block_on(guard.save_turn(&session, &item))?.map_err(ctx("second own turn"))?;
        guard.end_turn(&session);
        Ok(())
    }

    #[test]
    fn child_sessions_pass_through_without_lease() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("create sessions dir"))?;
        let child = SessionId::from_str("sess-child");
        let guard = guard_fixture(dir.path());
        block_on(guard.save_turn(&child, &user_item("task")?))?.map_err(ctx("child turn"))?;
        assert!(SessionLease::held_here(dir.path(), &child).is_none());
        Ok(())
    }
}
