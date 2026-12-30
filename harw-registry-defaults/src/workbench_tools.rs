//! `WorkbenchToolProvider` — die Modell-Werkzeuge der Workbench
//! (`docs/design/knowledge-surfaces.md` §5): `workbench.note` und
//! `workbench.hypothesis`.
//!
//! # Verantwortung
//! Das Modell darf seine eigene Arbeitsfläche beschreiben — Notizen und
//! Hypothesen, die über Turns hinweg sichtbar bleiben, ohne das
//! Themengedächtnis zu verschmutzen (§5.1). Beide Werkzeuge schreiben
//! ausschließlich in den **Sitzungs-Scope der aufrufenden Sitzung**
//! (`workbench/session:<session-id>/` unter
//! `harw_home::knowledge_dir(profile)`), abgeleitet aus
//! [`ToolExecutionContext::session_id`] — nie aus einem Argument. Es gibt
//! bewusst **kein** `workbench.pin`: Anheften löst Pfade auf und bleibt dem
//! Operator-Kommando `/workbench pin` vorbehalten.
//!
//! # Rechteklasse: „read-only-safe"
//! Die Werkzeuge verändern weder Workspace noch Host, starten nichts und
//! gehen nicht ins Netz; ihr einziger Effekt ist ein atomarer Schreibzugriff
//! in den harness-eigenen, sitzungsgebundenen Scratch-Bereich (flüchtig per
//! Design, §5.2 `session-lifetime`). Darum tragen sie
//! [`Permission::ReadWorkspace`] ([`WorkbenchToolProvider::TOOL_PERMISSIONS`]):
//! jede lesende Rolle darf sie nutzen, ohne dass ein Schreibrecht auf den
//! Workspace nötig wäre. Größenobergrenzen (`harw_knowledge::workbench::
//! MAX_NOTE_BYTES`/`MAX_LINE_BYTES`) begrenzen den Effekt.
//!
//! # Lesende Fläche (Runde 4, D1)
//! Getrennt davon, in eigenen Typen:
//! - [`WorkbenchReadToolProvider`] mit `workbench.show` — **rein lesend**,
//!   liefert Pins (nur Pfad + Notiz, nie Dateiinhalte), Hypothesen und das
//!   Notiz-Ende der aufrufenden Sitzung bzw. — mit `scope: "project"` — des
//!   bei der Montage festgelegten Projekts; gedeckelt auf
//!   [`WORKBENCH_SHOW_MAX_BYTES`]. Kein Argument wählt eine fremde Sitzung
//!   oder ein fremdes Projekt (SelfOnly-Semantik).
//! - [`WorkbenchContextProvider`] — Kontextbeitrag „Werkbank" (Pins + offene
//!   Hypothesen der Sitzung, gedeckelt auf [`WORKBENCH_CONTEXT_MAX_BYTES`]).
//!
//! # Projektgedächtnis (Plan 24)
//! Mit [`ToolMemory`] (`with_project_memory` aller drei Typen) benutzt ein
//! isoliertes Projekt nur die Workbench seines Anteils. Notizen und Hypothesen
//! werden abgelehnt, sobald die Sitzung aus einem freigegebenen Anteil eines
//! anderen Projekts gelesen hat. Die lesende Fläche zeigt nie fremde
//! Workbenches; ohne nutzbares Projektgedächtnis bleibt der Kontextbeitrag weg.
//!
//! # Nebenläufigkeit
//! `Send + Sync`; hält nur geteilte Speicher. Die Read-Modify-Write-
//! Zyklen serialisiert `harw_knowledge::workbench` prozessweit.
//!
//! # Fehler
//! Kein Aufruf gibt `Err` zurück: ungültige Argumente und Speicherfehler
//! werden als [`ToolOutput::error`] gemeldet.

use std::collections::BTreeMap;
use std::sync::Arc;

use harw_extension_api::contributors::{
    ContextOutput, ContextProvider, ContextRead, ContextReadRequest, ContextSourceRevision,
    ExtFuture,
};
use harw_extension_api::types::{ContextFragment, TurnInputContext};
use harw_extension_api::{
    ToolCall, ToolExecutionContext, ToolExecutor, ToolExecutorFuture, ToolName, ToolOutput,
    ToolSpec,
};
use harw_knowledge::workbench::{self, DigestOptions, Workbench, WorkbenchScope};
use harw_knowledge::{AgentId, KnowledgeStore};
use harw_tools::args::parse_args;
use harw_tools::schema_helpers::{object_schema_all_required, string_property};
use harw_tools::{FunctionToolSpec, Permission};
use serde::Deserialize;

use crate::memory_tools::{ToolMemory, guarded};
mod density_delivery;
pub use density_delivery::{WorkbenchDensityDelivery,WorkbenchDensityDeliveryTracker};

/// Name des Notiz-Werkzeugs.
pub const WORKBENCH_NOTE: &str = "workbench.note";

/// Name des Hypothesen-Werkzeugs.
pub const WORKBENCH_HYPOTHESIS: &str = "workbench.hypothesis";

/// Name des lesenden Werkzeugs.
pub const WORKBENCH_SHOW: &str = "workbench.show";

/// Obergrenze der Ausgabe von `workbench.show` in Bytes.
pub const WORKBENCH_SHOW_MAX_BYTES: usize = 4 * 1024;

/// Obergrenze des Kontextbeitrags „Werkbank" in Bytes.
pub const WORKBENCH_CONTEXT_MAX_BYTES: usize = 1536;

/// Namensraum und Fragment-Label des Kontextbeitrags.
pub const WORKBENCH_CONTEXT_NAMESPACE: &str = "workbench";

/// Notizzeilen, die `workbench.show` aus dem Tail zeigt.
const SHOW_NOTES_LINES: usize = 12;

/// Meldet einen erfolgreichen Schreibvorgang der Modell-Werkzeuge
/// (Runde 5, Teil C): `(session_id, scope)`, wobei `scope` die
/// Pfadkomponente des Workbench-Scopes ist (`session:<id>`).
///
/// # Beschreibung
/// Die Montage hängt hier `AgentEventHub::publish_knowledge(session,
/// "workbench", Some(scope))` ein, damit eine offene `/workbench`-Ansicht
/// sofort neu lädt. Als Rückruf statt als `AgentEventHub`, weil
/// `harw-registry-defaults` nicht von `harw-core` abhängt.
pub type WorkbenchChangeNotifier = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Die Workbench-Modell-Werkzeuge über einem geteilten Wissensspeicher.
#[derive(Clone)]
pub struct WorkbenchToolProvider {
    store: Arc<KnowledgeStore>,
    notifier: Option<WorkbenchChangeNotifier>,
    memory: Option<ToolMemory>,
}

impl std::fmt::Debug for WorkbenchToolProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkbenchToolProvider")
            .field("store", &self.store.root())
            .field("notifier", &self.notifier.is_some())
            .field("memory", &self.memory)
            .finish()
    }
}

impl WorkbenchToolProvider {
    /// Baut den Provider über dem Speicher der Montage.
    ///
    /// # Argumente
    /// - `store` (`Arc<KnowledgeStore>`): derselbe Speicher, den
    ///   `RuntimeServices::knowledge_store` auf Slash/Modell-Werkzeug legt.
    #[must_use]
    pub fn new(store: Arc<KnowledgeStore>) -> Self {
        Self {
            store,
            notifier: None,
            memory: None,
        }
    }

    /// Bindet das aufgelöste Projektgedächtnis der Sitzung; `None` ändert
    /// nichts.
    #[must_use]
    pub fn with_project_memory(mut self, memory: Option<ToolMemory>) -> Self {
        self.memory = memory;
        self
    }

    /// Hängt den Live-Update-Rückruf an (Runde 5, Teil C): nach jedem
    /// erfolgreichen `workbench.note`/`workbench.hypothesis` wird er mit
    /// Sitzungs-Id und Scope aufgerufen; fehlgeschlagene Aufrufe melden
    /// nichts.
    #[must_use]
    pub fn with_change_notifier(mut self, notifier: WorkbenchChangeNotifier) -> Self {
        self.notifier = Some(notifier);
        self
    }
}

// Notiz und Hypothese schreiben nur harness-eigene Workbench-Dateien
// (`ReadWorkspace`, siehe Moduldoku „read-only-safe"); kein Werkzeug ist
// parallelsicher (Standard `none`).
harw_tools::tool_provider! {
    impl for WorkbenchToolProvider as provider {
        WORKBENCH_NOTE => {
            spec: note_spec(),
            permission: Permission::ReadWorkspace,
            executor: WorkbenchExecutor {
                store: Arc::clone(&provider.store),
                tool: WorkbenchTool::Note,
                notifier: provider.notifier.clone(),
                memory: provider.memory.clone(),
            },
        },
        WORKBENCH_HYPOTHESIS => {
            spec: hypothesis_spec(),
            permission: Permission::ReadWorkspace,
            executor: WorkbenchExecutor {
                store: Arc::clone(&provider.store),
                tool: WorkbenchTool::Hypothesis,
                notifier: provider.notifier.clone(),
                memory: provider.memory.clone(),
            },
        },
    }
}

fn note_spec() -> ToolSpec {
    let mut props = BTreeMap::new();
    props.insert(
        "text".to_owned(),
        string_property("Notiztext (Markdown, höchstens 16 KiB)."),
    );
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(WORKBENCH_NOTE),
        description: "Hängt eine Notiz an die Workbench DIESER Sitzung an (NOTES.md): \
             Zwischenstände, Beobachtungen, nächste Schritte. Flüchtig per Design, \
             wird nicht ins Gedächtnis übernommen. Ändert keine Workspace-Datei."
            .to_owned(),
        parameters: object_schema_all_required(props),
        strict: true,
    })
}

fn hypothesis_spec() -> ToolSpec {
    let mut props = BTreeMap::new();
    let mut action = string_property(
        "\"add\" legt eine offene Hypothese an; \"confirm\"/\"reject\" entscheidet eine offene.",
    );
    action.enum_values = Some(vec![
        serde_json::json!("add"),
        serde_json::json!("confirm"),
        serde_json::json!("reject"),
    ]);
    props.insert("action".to_owned(), action);
    props.insert(
        "text".to_owned(),
        string_property(
            "Bei add: der einzeilige Hypothesentext. Bei confirm/reject: exakt der \
             Hypothesentext oder ihre Nummer als \"#<n>\".",
        ),
    );
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(WORKBENCH_HYPOTHESIS),
        description: "Pflegt die Hypothesenliste der Workbench DIESER Sitzung \
             (hypotheses.md): offene Vermutungen festhalten und später bestätigen oder \
             verwerfen. Eine entschiedene Hypothese kann nicht erneut entschieden werden."
            .to_owned(),
        parameters: object_schema_all_required(props),
        strict: true,
    })
}

/// Welches der beiden Werkzeuge ein Executor bedient.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkbenchTool {
    Note,
    Hypothesis,
}

struct WorkbenchExecutor {
    store: Arc<KnowledgeStore>,
    tool: WorkbenchTool,
    notifier: Option<WorkbenchChangeNotifier>,
    memory: Option<ToolMemory>,
}

impl WorkbenchExecutor {
    fn run(&self, session_id: &str, arguments: serde_json::Value) -> ToolOutput {
        let now = jiff::Timestamp::now();
        let name = match self.tool {
            WorkbenchTool::Note => WORKBENCH_NOTE,
            WorkbenchTool::Hypothesis => WORKBENCH_HYPOTHESIS,
        };
        let output = guarded(
            self.memory.as_ref(),
            name,
            |memory| memory.check_knowledge_write(&self.store, session_id),
            || match self.tool {
                WorkbenchTool::Note => execute_note(&self.store, session_id, arguments, now),
                WorkbenchTool::Hypothesis => {
                    execute_hypothesis(&self.store, session_id, arguments, now)
                }
            },
        );
        // Runde 5, Teil C: Live-Update nur nach erfolgreichem Schreiben.
        notify_change(self.notifier.as_ref(), session_id, &output);
        output
    }
}

impl ToolExecutor for WorkbenchExecutor {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        let session_id = context.session_id().as_str().to_owned();
        let arguments = call.arguments.clone();
        Box::pin(async move { Ok(self.run(&session_id, arguments)) })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteArgs {
    text: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HypothesisArgs {
    action: String,
    text: String,
}

/// Ruft `notifier` nach einem erfolgreichen Werkzeugaufruf mit dem
/// Sitzungs-Scope auf (Runde 5, Teil C); Fehler melden nichts.
fn notify_change(
    notifier: Option<&WorkbenchChangeNotifier>,
    session_id: &str,
    output: &ToolOutput,
) {
    let Some(notifier) = notifier else {
        return;
    };
    if matches!(output, ToolOutput::Error { .. }) {
        return;
    }
    let scope = WorkbenchScope::Session(session_id.to_owned());
    notifier(session_id, &scope.path_component());
}

/// Der Autor, unter dem das Modell in seine Sitzungs-Workbench schreibt.
fn model_author(session_id: &str) -> AgentId {
    AgentId::new(format!("model@{session_id}"))
}

/// Kern von `workbench.note` (testbar ohne Sandbox-Kontext).
fn execute_note(
    store: &KnowledgeStore,
    session_id: &str,
    arguments: serde_json::Value,
    now: jiff::Timestamp,
) -> ToolOutput {
    let args: NoteArgs = match parse_args(WORKBENCH_NOTE, &arguments) {
        Ok(args) => args,
        Err(out) => return out,
    };
    let scope = WorkbenchScope::Session(session_id.to_owned());
    match workbench::append_note(store, &scope, &model_author(session_id), &args.text, now) {
        Ok(()) => ToolOutput::json(serde_json::json!({
            "ok": true,
            "scope": scope.path_component(),
        })),
        Err(error) => ToolOutput::error(format!("{WORKBENCH_NOTE}: {error}")),
    }
}

/// Kern von `workbench.hypothesis` (testbar ohne Sandbox-Kontext).
fn execute_hypothesis(
    store: &KnowledgeStore,
    session_id: &str,
    arguments: serde_json::Value,
    now: jiff::Timestamp,
) -> ToolOutput {
    let args: HypothesisArgs = match parse_args(WORKBENCH_HYPOTHESIS, &arguments) {
        Ok(args) => args,
        Err(out) => return out,
    };
    let scope = WorkbenchScope::Session(session_id.to_owned());
    let author = model_author(session_id);
    let result = match args.action.as_str() {
        "add" => workbench::add_hypothesis(store, &scope, &author, &args.text, now).map(|number| {
            serde_json::json!({ "ok": true, "id": format!("#{number}"), "status": "testing" })
        }),
        "confirm" | "reject" => {
            let decided = if args.action == "confirm" {
                workbench::confirm(store, &scope, &author, &args.text, now)
            } else {
                workbench::reject(store, &scope, &author, &args.text, now)
            };
            decided.map(|hypothesis| {
                serde_json::json!({
                    "ok": true,
                    "text": hypothesis.text,
                    "status": hypothesis.status.label(),
                })
            })
        }
        other => {
            return ToolOutput::error(format!(
                "{WORKBENCH_HYPOTHESIS}: unbekannte action '{other}' (add, confirm, reject)"
            ));
        }
    };
    match result {
        Ok(value) => ToolOutput::json(value),
        Err(error) => ToolOutput::error(format!("{WORKBENCH_HYPOTHESIS}: {error}")),
    }
}

// --- Lesende Fläche -----------------------------------------------------------

/// Das rein lesende Werkzeug `workbench.show`.
///
/// # Rechteklasse
/// [`Permission::ReadWorkspace`]; liest nur harness-eigene Workbench-Dateien
/// des eigenen Scopes, nie angeheftete Dateien selbst. Darum für
/// `AUTO_APPROVED_TOOLS` geeignet.
#[derive(Debug, Clone)]
pub struct WorkbenchReadToolProvider {
    store: Arc<KnowledgeStore>,
    project: Option<WorkbenchScope>,
    memory: Option<ToolMemory>,
}

impl WorkbenchReadToolProvider {
    /// Baut den Provider; ohne [`Self::with_project`] kennt er nur die Sitzung.
    #[must_use]
    pub fn new(store: Arc<KnowledgeStore>) -> Self {
        Self {
            store,
            project: None,
            memory: None,
        }
    }

    /// Bindet das aufgelöste Projektgedächtnis der Sitzung; `None` ändert
    /// nichts.
    #[must_use]
    pub fn with_project_memory(mut self, memory: Option<ToolMemory>) -> Self {
        self.memory = memory;
        self
    }

    /// Legt das Projekt der Sitzung fest (z. B.
    /// `WorkbenchScope::project_for_path(<Projektwurzel>)`); nur ein
    /// [`WorkbenchScope::Project`] wird übernommen.
    #[must_use]
    pub fn with_project(mut self, project: Option<WorkbenchScope>) -> Self {
        self.project = project.filter(|scope| !scope.is_session());
        self
    }
}

// `workbench.show` liest nur (`ReadWorkspace`) und ist parallelsicher.
harw_tools::tool_provider! {
    impl for WorkbenchReadToolProvider as provider, parallel_safe: all {
        WORKBENCH_SHOW => {
            spec: show_spec(),
            permission: Permission::ReadWorkspace,
            executor: WorkbenchShowExecutor {
                store: Arc::clone(&provider.store),
                project: provider.project.clone(),
                memory: provider.memory.clone(),
            },
        },
    }
}

fn show_spec() -> ToolSpec {
    let mut props = BTreeMap::new();
    let mut scope = string_property(
        "\"session\": die Workbench DIESER Sitzung; \"project\": die Projekt-Workbench \
         des aktuellen Projekts (falls bekannt).",
    );
    scope.enum_values = Some(vec![
        serde_json::json!("session"),
        serde_json::json!("project"),
    ]);
    props.insert("scope".to_owned(), scope);
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(WORKBENCH_SHOW),
        description: "Liest die Workbench (nur lesend): angeheftete Dateien (Pfad + Begründung, \
             kein Dateiinhalt), Hypothesen mit Nummer #<n> und das Ende der Notizen. \
             Gekürzt auf 4 KiB. Nur die eigene Sitzung bzw. das eigene Projekt."
            .to_owned(),
        parameters: object_schema_all_required(props),
        strict: true,
    })
}

struct WorkbenchShowExecutor {
    store: Arc<KnowledgeStore>,
    project: Option<WorkbenchScope>,
    memory: Option<ToolMemory>,
}

impl WorkbenchShowExecutor {
    fn run(&self, session_id: &str, arguments: serde_json::Value) -> ToolOutput {
        guarded(
            self.memory.as_ref(),
            WORKBENCH_SHOW,
            |memory| memory.check_knowledge_read(&self.store),
            || execute_show(&self.store, session_id, self.project.as_ref(), arguments),
        )
    }
}

impl ToolExecutor for WorkbenchShowExecutor {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
    ) -> ToolExecutorFuture<'a> {
        let session_id = context.session_id().as_str().to_owned();
        let arguments = call.arguments.clone();
        Box::pin(async move { Ok(self.run(&session_id, arguments)) })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowArgs {
    scope: String,
}

/// Kern von `workbench.show` (testbar ohne Sandbox-Kontext).
fn execute_show(
    store: &KnowledgeStore,
    session_id: &str,
    project: Option<&WorkbenchScope>,
    arguments: serde_json::Value,
) -> ToolOutput {
    let args: ShowArgs = match parse_args(WORKBENCH_SHOW, &arguments) {
        Ok(args) => args,
        Err(out) => return out,
    };
    let scope = match args.scope.as_str() {
        "session" => WorkbenchScope::Session(session_id.to_owned()),
        "project" => match project {
            Some(project) => project.clone(),
            None => {
                return ToolOutput::error(format!(
                    "{WORKBENCH_SHOW}: für diese Sitzung ist kein Projekt bekannt"
                ));
            }
        },
        other => {
            return ToolOutput::error(format!(
                "{WORKBENCH_SHOW}: unbekannter scope '{other}' (session, project)"
            ));
        }
    };
    match workbench::load(store, &scope) {
        Ok(bench) => {
            let body = workbench::digest(
                &bench,
                DigestOptions {
                    max_bytes: WORKBENCH_SHOW_MAX_BYTES,
                    notes_lines: SHOW_NOTES_LINES,
                    include_decided: true,
                },
            );
            let scope_name = scope.path_component();
            if body.is_empty() {
                ToolOutput::text(format!("Workbench {scope_name} ist leer."))
            } else {
                ToolOutput::text(format!("Workbench {scope_name}\n{body}"))
            }
        }
        Err(error) => ToolOutput::error(format!("{WORKBENCH_SHOW}: {error}")),
    }
}

/// Kontextbeitrag „Werkbank": Pins und offene Hypothesen der Sitzung.
///
/// # Beschreibung
/// Liest je Turn den Sitzungs-Scope von
/// [`TurnInputContext::session_id`] und liefert höchstens ein Fragment
/// (Label [`WORKBENCH_CONTEXT_NAMESPACE`]), gedeckelt auf
/// [`WORKBENCH_CONTEXT_MAX_BYTES`]; Notizen bleiben draußen (die liest das
/// Modell bei Bedarf über `workbench.show`). Leerer Scope oder Lesefehler →
/// kein Fragment (Fehler nur als `tracing::debug`). Vertrauensklasse ist die
/// Vorgabe `TrustClass::Data`: Pins und Hypothesen sind Nutzer-/Modelltext.
#[derive(Debug, Clone)]
pub struct WorkbenchContextProvider {
    store: Arc<KnowledgeStore>,
    memory: Option<ToolMemory>,
    density_delivery: Option<Arc<WorkbenchDensityDeliveryTracker>>,
}

impl WorkbenchContextProvider {
    /// Baut den Provider über dem Speicher der Montage.
    #[must_use]
    pub fn new(store: Arc<KnowledgeStore>) -> Self {
        Self {
            store,
            memory: None,
            density_delivery: None,
        }
    }

    /// Bindet das aufgelöste Projektgedächtnis der Sitzung; `None` ändert
    /// nichts.
    #[must_use]
    pub fn with_project_memory(mut self, memory: Option<ToolMemory>) -> Self {
        self.memory = memory;
        self
    }

    /// Installed only by an explicitly selected original-session owner.
    /// The mailbox records the accepted context revision, not source access
    /// permission, raw Workbench content, or a model decision.
    pub fn with_density_delivery_tracker(mut self, tracker:Arc<WorkbenchDensityDeliveryTracker>)->Self {
        self.density_delivery=Some(tracker);
        self
    }

    /// Return only the guarded session projection identity. This stricter
    /// entry point always requires an explicitly bound project memory.
    pub fn checked_session_revision(
        &self, session: &harw_types::SessionId,
    ) -> Option<harw_types::ContentDigest> {
        let memory = self.memory.as_ref()?;
        memory.check_knowledge_read(&self.store).ok()?;
        let scope = WorkbenchScope::Session(session.as_str().to_owned());
        let snapshot = workbench::read_context_snapshot(&self.store, &scope).ok()?;
        memory.check_knowledge_read(&self.store).ok()?;
        Some(snapshot.revision())
    }

    /// Ob die Workbench der Sitzung jetzt gelesen werden darf.
    fn readable(&self) -> bool {
        let readable = self
            .memory
            .as_ref()
            .is_none_or(|memory| memory.check_knowledge_read(&self.store).is_ok());
        if !readable {
            tracing::debug!("workbench.context.project_memory_refused");
        }
        readable
    }
}

impl ContextProvider for WorkbenchContextProvider {
    fn declared_fragment_labels(&self) -> Option<&'static [&'static str]> {
        Some(&[WORKBENCH_CONTEXT_NAMESPACE])
    }

    fn contribute<'a>(&'a self, ctx: &'a TurnInputContext) -> ExtFuture<'a, Vec<ContextFragment>> {
        let session_id = ctx.session_id.as_str().to_owned();
        Box::pin(async move {
            if !self.readable() {
                return Vec::new();
            }
            workbench_context_fragment(&self.store, &session_id)
                .into_iter()
                .collect()
        })
    }

    fn context_outputs(&self) -> Option<&'static [ContextOutput]> {
        const OUTPUTS: &[ContextOutput] = &[ContextOutput::legacy(WORKBENCH_CONTEXT_NAMESPACE)];
        Some(OUTPUTS)
    }

    fn context_revision(&self, request: &ContextReadRequest<'_>) -> ContextSourceRevision {
        if !self.readable() {
            return ContextSourceRevision::Unavailable;
        }
        let scope = WorkbenchScope::Session(request.input.session_id.as_str().to_owned());
        match workbench::read_context_snapshot(&self.store, &scope) {
            Ok(snapshot) => ContextSourceRevision::Current(snapshot.revision()),
            Err(error) => {
                tracing::debug!(%error, "workbench.context.load_failed");
                ContextSourceRevision::Unavailable
            }
        }
    }

    fn observes_context_response(&self)->bool { self.density_delivery.as_ref().is_some_and(|tracker|tracker.is_active()) }

    fn begin_context_response(&self,session:&harw_types::SessionId,turn:&harw_types::TurnId,
        round:&harw_types::ItemId) {
        if let Some(tracker)=&self.density_delivery {
            tracker.begin(session,turn,round);
        }
    }

    fn observe_context_response(&self,request:&ContextReadRequest<'_>,round:&harw_types::ItemId,
        revision:harw_types::ContentDigest,admitted:&[ContextOutput]) {
        let Some(tracker)=&self.density_delivery else { return; };
        let Some(memory)=&self.memory else { return; };
        // Core already matched the unique actually selected output and
        // checked the source revision. Bind its witness to this exact
        // isolated project. The local worker must independently hold a
        // live ticket and verify the full strict source before consuming it.
        let Ok(project)=memory.native_workbench_origin(&self.store) else { return; };
        if !tracker.project_matches(&project) { return; }
        tracker.observe(&request.input.session_id,&request.input.turn_id,round,revision,admitted);
    }

    fn context_reusable_across_turns(&self) -> bool {
        true
    }

    fn independent_context_read(&self) -> bool {
        true
    }

    fn read_context<'a>(
        &'a self,
        request: &'a ContextReadRequest<'a>,
    ) -> ExtFuture<'a, ContextRead> {
        Box::pin(async move {
            if !self.readable() {
                return ContextRead::from_v1(None, ContextSourceRevision::Unavailable);
            }
            let scope = WorkbenchScope::Session(request.input.session_id.as_str().to_owned());
            let projection =
                workbench::read_context_snapshot(&self.store, &scope).and_then(|snapshot| {
                    let revision = ContextSourceRevision::Current(snapshot.revision());
                    let bench = snapshot.into_workbench(scope)?;
                    Ok((revision, bench))
                });
            match projection {
                Ok((revision, bench)) => {
                    let fragment = request
                        .wants(WORKBENCH_CONTEXT_NAMESPACE)
                        .then(|| render_workbench_context(&bench))
                        .flatten();
                    ContextRead::from_v1(fragment, revision)
                }
                Err(error) => {
                    tracing::debug!(%error, "workbench.context.load_failed");
                    ContextRead::from_v1(None, ContextSourceRevision::Unavailable)
                }
            }
        })
    }

    fn namespace(&self) -> &'static str {
        WORKBENCH_CONTEXT_NAMESPACE
    }
}

/// Kern von [`WorkbenchContextProvider`] (testbar ohne Laufzeit).
fn workbench_context_fragment(store: &KnowledgeStore, session_id: &str) -> Option<ContextFragment> {
    let scope = WorkbenchScope::Session(session_id.to_owned());
    let bench = match workbench::read_context_snapshot(store, &scope)
        .and_then(|snapshot|snapshot.into_workbench(scope)) {
        Ok(bench) => bench,
        Err(error) => {
            tracing::debug!(%error, "workbench.context.load_failed");
            return None;
        }
    };
    render_workbench_context(&bench)
}

fn render_workbench_context(bench: &Workbench) -> Option<ContextFragment> {
    const HEADER: &str = "Werkbank dieser Sitzung (workbench.show für Details):\n";
    let body = workbench::digest(
        bench,
        DigestOptions {
            max_bytes: WORKBENCH_CONTEXT_MAX_BYTES.saturating_sub(HEADER.len()),
            notes_lines: 0,
            include_decided: false,
        },
    );
    (!body.is_empty()).then(|| ContextFragment {
        label: WORKBENCH_CONTEXT_NAMESPACE.to_owned(),
        content: format!("{HEADER}{body}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_extension_api::contributors::ToolProvider;

    fn temporary_store(label: &str) -> TestResult<Arc<KnowledgeStore>> {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(ctx("system clock is after epoch"))?
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "harw-registry-workbench-{label}-{}-{nonce}",
            std::process::id()
        ));
        Ok(Arc::new(KnowledgeStore::new(&root)))
    }

    fn is_error(output: &ToolOutput) -> bool {
        matches!(output, ToolOutput::Error { .. })
    }

    /// Runde 5, Teil C: nur erfolgreiche Schreibvorgänge melden sich mit
    /// Sitzung und Scope; ohne Rückruf passiert nichts.
    #[test]
    fn change_notifier_fires_only_after_successful_writes() -> TestResult {
        let store = temporary_store("notify")?;
        let seen: Arc<std::sync::Mutex<Vec<(String, String)>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let notifier: WorkbenchChangeNotifier = Arc::new(move |session: &str, scope: &str| {
            if let Ok(mut seen) = sink.lock() {
                seen.push((session.to_owned(), scope.to_owned()));
            }
        });
        let provider = WorkbenchToolProvider::new(Arc::clone(&store))
            .with_change_notifier(Arc::clone(&notifier));
        assert!(format!("{provider:?}").contains("notifier: true"));

        let now = jiff::Timestamp::now();
        let ok = execute_note(
            &store,
            "s-7",
            serde_json::json!({"text": "Zwischenstand"}),
            now,
        );
        assert!(!is_error(&ok));
        notify_change(Some(&notifier), "s-7", &ok);
        let failed = execute_note(&store, "s-7", serde_json::json!({"nope": 1}), now);
        assert!(is_error(&failed));
        notify_change(Some(&notifier), "s-7", &failed);
        let added = execute_hypothesis(
            &store,
            "s-7",
            serde_json::json!({"action": "add", "text": "Cache ist schuld"}),
            now,
        );
        notify_change(Some(&notifier), "s-7", &added);
        notify_change(None, "s-7", &added);

        let scope = WorkbenchScope::Session("s-7".to_owned()).path_component();
        let seen = seen
            .lock()
            .map_err(|_| TestError::Unexpected("notifier lock poisoned".to_owned()))?
            .clone();
        assert_eq!(
            seen,
            vec![("s-7".to_owned(), scope.clone()), ("s-7".to_owned(), scope),]
        );
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn provider_lists_exactly_the_two_tools_with_executors() {
        let provider =
            WorkbenchToolProvider::new(Arc::new(KnowledgeStore::new(std::path::Path::new("/x"))));
        let names: Vec<String> = provider
            .tools()
            .iter()
            .map(|spec| {
                let ToolSpec::Function(function) = spec;
                function.name.as_str().to_owned()
            })
            .collect();
        assert_eq!(
            names,
            vec![WORKBENCH_NOTE.to_owned(), WORKBENCH_HYPOTHESIS.to_owned()]
        );
        for name in WorkbenchToolProvider::TOOL_NAMES {
            assert!(provider.executor(&ToolName::new(*name)).is_some(), "{name}");
        }
        assert!(provider.executor(&ToolName::new("workbench.pin")).is_none());
        assert!(!provider.parallel_safe(&ToolName::new(WORKBENCH_NOTE)));
    }

    #[test]
    fn every_tool_is_read_only_safe() {
        assert_eq!(
            WorkbenchToolProvider::TOOL_NAMES.len(),
            WorkbenchToolProvider::TOOL_PERMISSIONS.len()
        );
        for permission in WorkbenchToolProvider::TOOL_PERMISSIONS {
            assert_eq!(*permission, Some(Permission::ReadWorkspace));
        }
    }

    #[test]
    fn note_writes_into_the_calling_sessions_scope_only() -> TestResult {
        let store = temporary_store("note")?;
        let output = execute_note(
            &store,
            "s-1",
            serde_json::json!({ "text": "Zwischenstand" }),
            jiff::Timestamp::now(),
        );
        assert!(!is_error(&output), "{output:?}");
        let own = workbench::load(&store, &WorkbenchScope::Session("s-1".to_owned()))
            .map_err(ctx("load own scope"))?;
        assert!(own.notes.contains("Zwischenstand"));
        let other = workbench::load(&store, &WorkbenchScope::Session("s-2".to_owned()))
            .map_err(ctx("load other scope"))?;
        assert!(other.is_empty());
        Ok(())
    }

    #[test]
    fn note_rejects_unknown_fields_and_empty_text() -> TestResult {
        let store = temporary_store("note-invalid")?;
        let now = jiff::Timestamp::now();
        assert!(is_error(&execute_note(
            &store,
            "s-1",
            serde_json::json!({ "text": "x", "scope": "project:other" }),
            now
        )));
        assert!(is_error(&execute_note(
            &store,
            "s-1",
            serde_json::json!({ "text": "   " }),
            now
        )));
        Ok(())
    }

    fn show_text(output: ToolOutput) -> TestResult<String> {
        match output {
            ToolOutput::Text { content } => Ok(content),
            other => Err(TestError::Unexpected(format!("{other:?}"))),
        }
    }

    #[test]
    fn read_provider_lists_only_show_and_is_read_only() {
        let provider = WorkbenchReadToolProvider::new(Arc::new(KnowledgeStore::new(
            std::path::Path::new("/x"),
        )));
        let names: Vec<String> = provider
            .tools()
            .iter()
            .map(|spec| {
                let ToolSpec::Function(function) = spec;
                function.name.as_str().to_owned()
            })
            .collect();
        assert_eq!(names, vec![WORKBENCH_SHOW.to_owned()]);
        assert!(provider.executor(&ToolName::new(WORKBENCH_SHOW)).is_some());
        assert!(provider.executor(&ToolName::new(WORKBENCH_NOTE)).is_none());
        assert!(provider.parallel_safe(&ToolName::new(WORKBENCH_SHOW)));
        assert_eq!(
            WorkbenchReadToolProvider::TOOL_PERMISSIONS,
            &[Some(Permission::ReadWorkspace)]
        );
    }

    #[test]
    fn show_reads_only_the_callers_session_and_own_project() -> TestResult {
        let store = temporary_store("show")?;
        let now = jiff::Timestamp::now();
        let author = AgentId::new("operator");
        let own = WorkbenchScope::Session("s-1".to_owned());
        let foreign = WorkbenchScope::Session("s-2".to_owned());
        let project = WorkbenchScope::Project("harw".to_owned());
        workbench::pin(&store, &own, &author, "/abs/eigen.rs", "Einstieg", now)
            .map_err(ctx("pin"))?;
        workbench::add_hypothesis(&store, &own, &author, "Cache kalt", now)
            .map_err(ctx("hypothesis"))?;
        workbench::append_note(&store, &own, &author, "eigene Notiz", now).map_err(ctx("note"))?;
        workbench::append_note(&store, &foreign, &author, "fremd geheim", now)
            .map_err(ctx("foreign"))?;
        workbench::append_note(&store, &project, &author, "Projektnotiz", now)
            .map_err(ctx("project"))?;

        let text = show_text(execute_show(
            &store,
            "s-1",
            Some(&project),
            serde_json::json!({ "scope": "session" }),
        ))?;
        assert!(text.contains("/abs/eigen.rs — Einstieg"), "{text}");
        assert!(text.contains("#1 Cache kalt"), "{text}");
        assert!(text.contains("eigene Notiz"), "{text}");
        assert!(!text.contains("fremd geheim"), "{text}");

        let project_text = show_text(execute_show(
            &store,
            "s-1",
            Some(&project),
            serde_json::json!({ "scope": "project" }),
        ))?;
        assert!(project_text.contains("Projektnotiz"), "{project_text}");

        // Ohne Projekt, fremde Felder oder Scope-Werte: Fehler statt Fremdzugriff.
        for (project, args) in [
            (None, serde_json::json!({ "scope": "project" })),
            (
                Some(&project),
                serde_json::json!({ "scope": "session:s-2" }),
            ),
            (
                Some(&project),
                serde_json::json!({ "scope": "session", "session": "s-2" }),
            ),
        ] {
            assert!(is_error(&execute_show(&store, "s-1", project, args)));
        }
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn show_output_is_capped() -> TestResult {
        let store = temporary_store("show-cap")?;
        let now = jiff::Timestamp::now();
        let own = WorkbenchScope::Session("s-1".to_owned());
        for index in 0..40 {
            workbench::add_hypothesis(
                &store,
                &own,
                &AgentId::new("operator"),
                &format!("Hypothese {index} {}", "x".repeat(200)),
                now,
            )
            .map_err(ctx("hypothesis"))?;
        }
        let text = show_text(execute_show(
            &store,
            "s-1",
            None,
            serde_json::json!({ "scope": "session" }),
        ))?;
        assert!(
            text.len() <= WORKBENCH_SHOW_MAX_BYTES + 64,
            "{}",
            text.len()
        );
        assert!(text.ends_with("(gekürzt)"));
        let empty = show_text(execute_show(
            &store,
            "leer",
            None,
            serde_json::json!({ "scope": "session" }),
        ))?;
        assert!(empty.ends_with("ist leer."));
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn context_fragment_carries_pins_and_open_hypotheses_only() -> TestResult {
        let store = temporary_store("context")?;
        let now = jiff::Timestamp::now();
        let own = WorkbenchScope::Session("s-1".to_owned());
        let author = AgentId::new("operator");
        assert!(workbench_context_fragment(&store, "s-1").is_none());
        workbench::pin(&store, &own, &author, "/abs/k.rs", "", now).map_err(ctx("pin"))?;
        workbench::add_hypothesis(&store, &own, &author, "offen", now).map_err(ctx("h1"))?;
        workbench::add_hypothesis(&store, &own, &author, "verworfen", now).map_err(ctx("h2"))?;
        workbench::reject(&store, &own, &author, "#2", now).map_err(ctx("reject"))?;
        workbench::append_note(&store, &own, &author, "nicht im Kontext", now)
            .map_err(ctx("note"))?;
        let fragment =
            workbench_context_fragment(&store, "s-1").ok_or(TestError::Missing("fragment"))?;
        assert_eq!(fragment.label, WORKBENCH_CONTEXT_NAMESPACE);
        assert!(fragment.content.contains("/abs/k.rs"));
        assert!(fragment.content.contains("#1 offen"));
        assert!(!fragment.content.contains("verworfen"));
        assert!(!fragment.content.contains("nicht im Kontext"));
        assert!(fragment.content.len() <= WORKBENCH_CONTEXT_MAX_BYTES);
        assert!(workbench_context_fragment(&store, "s-2").is_none());
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[tokio::test]
    async fn versioned_context_detects_same_size_same_mtime_edits() -> TestResult {
        let store = temporary_store("context-revision")?;
        let input = TurnInputContext::default();
        let own = WorkbenchScope::Session(input.session_id.as_str().to_owned());
        let provider = WorkbenchContextProvider::new(Arc::clone(&store));
        let request = ContextReadRequest {
            input: &input,
            outputs: None,
            user_query: None,
        };
        let empty = provider.context_revision(&request);
        let author = AgentId::new("operator");
        let time = jiff::Timestamp::now();
        workbench::pin(&store, &own, &author, "/abs/one.rs", "", time).map_err(ctx("pin"))?;
        let base = store.workbench_dir(&own.path_component());
        let path = base.join("pinned/MANIFEST.md");

        let before = provider.read_context(&request).await;
        assert_ne!(before.revision, empty);
        assert!(
            before
                .fragments
                .iter()
                .any(|fragment| fragment.body.contains("/abs/one.rs"))
        );
        assert_eq!(before.revision, provider.context_revision(&request));
        let modified = std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .map_err(ctx("manifest mtime"))?;
        let raw = std::fs::read_to_string(&path).map_err(ctx("manifest bytes"))?;
        let edited = raw.replace("/abs/one.rs", "/abs/two.rs");
        assert_eq!(raw.len(), edited.len());
        std::fs::write(&path, &edited).map_err(ctx("edit manifest"))?;
        std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_times(std::fs::FileTimes::new().set_modified(modified)))
            .map_err(ctx("restore manifest mtime"))?;
        assert_eq!(
            std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .map_err(ctx("new mtime"))?,
            modified
        );

        let after = provider.read_context(&request).await;
        assert_eq!(after.revision, provider.context_revision(&request));
        assert_ne!(before.revision, after.revision);
        assert!(
            after
                .fragments
                .iter()
                .any(|fragment| fragment.body.contains("/abs/two.rs"))
        );
        assert!(
            !after
                .fragments
                .iter()
                .any(|fragment| fragment.body.contains("/abs/one.rs"))
        );

        // Notes are an on-demand dependency and cannot change this projection.
        workbench::append_note(&store, &own, &author, "private note", time).map_err(ctx("note"))?;
        assert_eq!(after.revision, provider.context_revision(&request));
        std::fs::remove_file(&path).map_err(ctx("remove manifest"))?;
        assert_eq!(empty, provider.context_revision(&request));
        assert!(provider.read_context(&request).await.fragments.is_empty());
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[tokio::test]
    async fn context_provider_reads_the_turns_session() -> TestResult {
        let store = temporary_store("context-provider")?;
        let session = harw_types::SessionId::new();
        let own = WorkbenchScope::Session(session.as_str().to_owned());
        workbench::add_hypothesis(
            &store,
            &own,
            &AgentId::new("operator"),
            "im Turn",
            jiff::Timestamp::now(),
        )
        .map_err(ctx("hypothesis"))?;
        let provider = WorkbenchContextProvider::new(Arc::clone(&store));
        assert_eq!(provider.namespace(), WORKBENCH_CONTEXT_NAMESPACE);
        let turn = TurnInputContext {
            session_id: session,
            turn_id: harw_types::TurnId::new(),
            metadata: serde_json::Value::Null,
        };
        let fragments = provider.contribute(&turn).await;
        assert_eq!(fragments.len(), 1);
        assert!(fragments[0].content.contains("im Turn"));
        let other = TurnInputContext {
            session_id: harw_types::SessionId::new(),
            turn_id: harw_types::TurnId::new(),
            metadata: serde_json::Value::Null,
        };
        assert!(provider.contribute(&other).await.is_empty());
        std::fs::remove_dir_all(store.root()).ok();
        Ok(())
    }

    #[test]
    fn hypothesis_add_confirm_and_refuse_a_second_decision() -> TestResult {
        let store = temporary_store("hypothesis")?;
        let now = jiff::Timestamp::now();
        let added = execute_hypothesis(
            &store,
            "s-1",
            serde_json::json!({ "action": "add", "text": "Cache kalt" }),
            now,
        );
        let ToolOutput::Json { content } = added else {
            return Err(TestError::Unexpected(format!(
                "add must succeed: {added:?}"
            )));
        };
        assert_eq!(content["id"], "#1");

        let confirmed = execute_hypothesis(
            &store,
            "s-1",
            serde_json::json!({ "action": "confirm", "text": "#1" }),
            now,
        );
        assert!(!is_error(&confirmed), "{confirmed:?}");
        let again = execute_hypothesis(
            &store,
            "s-1",
            serde_json::json!({ "action": "reject", "text": "Cache kalt" }),
            now,
        );
        assert!(is_error(&again));
        let unknown = execute_hypothesis(
            &store,
            "s-1",
            serde_json::json!({ "action": "maybe", "text": "x" }),
            now,
        );
        assert!(is_error(&unknown));
        Ok(())
    }

    #[test]
    fn project_memory_refuses_foreign_stores_and_released_knowledge() -> TestResult {
        use crate::memory_tools::fixture::{Reads, World, error_of, json_of, write_fact};
        let world = World::new()?;
        let source = world.isolate("garden", Reads::default(), true)?;
        let part = world.part_dir(&source)?;
        let own = Arc::new(KnowledgeStore::new(
            &harw_home::PartLayout::at(part.clone()).knowledge,
        ));
        let shared = Arc::new(world.shared_knowledge());
        let calls: Arc<std::sync::Mutex<usize>> = Arc::default();
        let note = |store: &Arc<KnowledgeStore>, memory: ToolMemory| {
            let calls = Arc::clone(&calls);
            WorkbenchExecutor {
                store: Arc::clone(store),
                tool: WorkbenchTool::Note,
                notifier: Some(Arc::new(move |_: &str, _: &str| {
                    if let Ok(mut calls) = calls.lock() {
                        *calls += 1;
                    }
                })),
                memory: Some(memory),
            }
            .run("s", serde_json::json!({"text": "Zwischenstand"}))
        };
        let count = || calls.lock().map(|calls| *calls).unwrap_or(usize::MAX);

        let garden = world.memory("garden")?;
        let session = harw_types::SessionId::from_str("s");
        let unbound = WorkbenchContextProvider::new(Arc::clone(&own));
        assert!(unbound.checked_session_revision(&session).is_none());
        let wrong = error_of(note(&shared, garden.clone()))?;
        assert!(wrong.contains("gehört nicht"), "{wrong}");
        assert_eq!(count(), 0);
        assert!(!is_error(&note(&own, garden.clone())));
        assert_eq!(count(), 1);
        for (store, refused) in [(&shared, true), (&own, false)] {
            let show = WorkbenchShowExecutor {
                store: Arc::clone(store),
                project: None,
                memory: Some(garden.clone()),
            };
            let shown = show.run("s", serde_json::json!({"scope": "session"}));
            assert_eq!(is_error(&shown), refused);
            let provider = WorkbenchContextProvider::new(Arc::clone(store))
                .with_project_memory(Some(garden.clone()));
            assert_eq!(provider.readable(), !refused);
            assert_eq!(provider.checked_session_revision(&session).is_some(), !refused);
        }

        write_fact(
            &part.join("memories"),
            harw_memory::FactScope::Project,
            None,
            "beet",
            "Apfel im Beet",
        )?;
        world.reader_of("shop", &source)?;
        let shop = world.memory("shop")?;
        assert!(!is_error(&note(&shared, shop.clone())));
        json_of(world.recall(
            "shop",
            shop.call("s", "t"),
            serde_json::json!({"query": "apfel"}),
        )?)?;
        let refused = error_of(note(&shared, shop))?;
        assert!(refused.contains("freigegebenen"), "{refused}");
        assert_eq!(count(), 2);
        Ok(())
    }
}
