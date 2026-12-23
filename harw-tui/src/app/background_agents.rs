//! Hintergrund-Agenten in der TUI (Runde 5, Teil K).
//!
//! # Verantwortungsbereich
//! Ein Orchestrator, den die UIA-Wurzel über `transfer_to_<orchestrator>`
//! startet, blockiert den Chat nicht mehr: der [`BackgroundLauncher`] koppelt
//! das bereits admittierte Kind ab (`ManagedAgentSpawner::detach_for_background`),
//! treibt es als eigene Tokio-Task über denselben Weg wie den synchronen Fall
//! (`ChildTurnDriver::drive_child` → `run_child_with_declared_budget`, seit
//! Runde 7 Teil A1 mit Budgetprüfung: dieselbe Sandbox, dasselbe
//! Budget, dieselbe Freigabekette, dieselbe Übergabe am Budget-Ende) und
//! gibt dem Eltern-Turn sofort `{child_id, status: "running", hint}` zurück.
//!
//! Ist das Kind fertig, legt die Task sein (wie im synchronen Rückgabeweg
//! gedeckeltes) Ergebnis als Benachrichtigung ab
//! (`ManagedAgentSpawner::finish_background_child`). Die Ereignisschleife
//! holt sie im Leerlauf ab ([`collect_finished`]):
//! Idle terminal results can trigger a model turn with typed Data. During a
//! busy turn, pending records are delivered at the next admitted boundary.
//! Producer records survive until their durable transcript item is observed.

//! # Freigaben im Leerlauf
//! Ein Hintergrund-Kind kann sudo- und Host-Permit-Fragen stellen, während
//! kein UIA-Turn läuft. [`poll_idle_prompts`] holt sie im Leerlauf ab und
//! öffnet dieselben Fenster wie während eines Turns;
//! [`route_idle_prompt_event`] leitet die Tasten dorthin. Fail-closed bleibt:
//! Esc/Ctrl+C lehnen ab, ein Fenster ohne Antwort läuft wie bisher in den
//! Zeitablauf (Ablehnung).
//!
//! # Grenzen
//! - Delegation is background-only (product rule): EVERY handoff of the TUI
//!   root (orchestrators and workers alike) is detached; there is no
//!   `background`/`wait` parameter and no synchronous path. If the start is
//!   not possible (no runtime, detach failure, no launcher), the tool call
//!   fails immediately with a detailed error result; it never blocks the turn.
//!   Completion arrives as a notice plus auto-turn; intermediate milestones
//!   arrive through `parent.message` (`agent_messages`).
//!   Scope: this covers the turn-loop `transfer_to_*` handoff only.
//!   `AgentToolAdapter::invoke`, fan-out and `delegate_wave` in
//!   `harw-core-bridge` still join the child inline (TODO(PL-90
//!   background-only)); see `docs/guides/background-agents.md`.
//! - Wie viele Orchestratoren gleichzeitig laufen, begrenzt der Spawner
//!   (`[agents] max_root_orchestrators`), nicht diese Datei.
//! - `/new`, `/resume` und Beenden brechen laufende Hintergrund-Kinder ab
//!   ([`cancel_all`]); `/quit` fragt vorher nach ([`confirm_quit`]).
//!
//! # Nebenläufigkeit
//! Die Launcher-Task läuft auf dem `current_thread`-Runtime der TUI; sie
//! berührt die `ChatApp` nie, nur das `Arc`-geteilte Register des Spawners.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};
use harw_core::background_children::{
    BackgroundChildren, BackgroundNotice, BackgroundRun, BackgroundStatus,
};
use harw_core::{
    AgentEvent, AgentEventHub, AgentSession, LiveEmitter, ManagedAgentSpawner, StateStore,
};
use harw_protocol::TurnEvent;
use harw_protocol::items::{ToolCallResult, TurnItem};
use harw_types::{SessionId, ToolCallId, TurnId, background_result::BackgroundResult};
use ratatui::text::Line;
use serde_json::json;
use tokio::sync::broadcast;

use super::{
    ChatApp, Role, apply_host_permit_decision, approval_dialog_key_is_armed,
    auto_grant_host_permit, open_host_permit_prompt,
};
use crate::agent_tree::AgentRow;
use crate::approval::ChildTurnDriver;
use crate::choice_dialog::ChoiceAction;
use crate::host_permit_dialog::HostPermitPromptReceiver;
use crate::tui_event::TuiEvent;

/// Zeitfenster, in dem ein zweites `/quit` trotz laufender Hintergrund-Agenten
/// beendet.
pub(crate) const QUIT_CONFIRM_WINDOW: Duration = Duration::from_secs(10);

/// Leerlauf-Takt, solange Hintergrund-Agenten laufen (Freigabe-Fragen
/// abholen, Fortschritt zeichnen).
pub(crate) const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Hint to the model in the immediate (one-time) start result.
const RUNNING_HINT: &str = "Started in the background. The result and intermediate states are \
     delivered to you automatically; do not wait or poll. Briefly tell the user the agent \
     started and end your turn. Cancel only on explicit request with agent.cancel {child_id}.";

/// Runde 7, Teil A7: Zusatz im sofortigen Werkzeugergebnis, wenn der
/// startende Turn während des Starts abgebrochen wurde (neue Nachricht,
/// Turn-Grenze, Esc) — der Start wurde trotzdem abgeschlossen.
pub(crate) const START_SURVIVED_NOTE: &str = "Der startende Turn wurde während des Starts \
     abgebrochen; der Hintergrund-Agent wurde trotzdem vollständig gestartet und läuft weiter. \
     Nicht erneut starten. Abbruch nur ausdrücklich mit agent.cancel {child_id}.";

/// Eine eingereihte Meldung an die UIA.
#[derive(Debug, Clone)]
struct QueuedNotice {
    record: BackgroundResult,
    local_delivery: bool,
    /// Ob die Meldung im Leerlauf einen eigenen Turn auslöst.
    auto_turn: bool,
}

/// TUI-seitiger Zustand der Hintergrund-Agenten (Feld `ChatApp::background`).
#[derive(Debug, Default)]
pub(crate) struct BackgroundUi {
    /// Eingereihte Meldungen, älteste zuerst.
    queued: VecDeque<QueuedNotice>,
    /// Erstes `/quit` bei laufenden Hintergrund-Agenten.
    quit_armed_at: Option<Instant>,
    /// Arming-Uhr eines im Leerlauf geöffneten Host-Permit-Fensters.
    host_permit_shown_at: Option<Instant>,
}

// ── Starter ───────────────────────────────────────────────────────────────────

/// Startet Orchestrator-Handoffs der TUI-Wurzel im Hintergrund.
///
/// # Beschreibung
/// Hängt am `ApprovalDriver` der TUI-Wurzel
/// (`ApprovalDriver::with_background`); jeder andere Einstieg hat keinen und
/// bleibt synchron.
pub(crate) struct BackgroundLauncher {
    root: SessionId,
    spawner: Arc<ManagedAgentSpawner>,
    store: Arc<dyn StateStore>,
    hub: Option<AgentEventHub>,
}

impl std::fmt::Debug for BackgroundLauncher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BackgroundLauncher")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl BackgroundLauncher {
    /// Baut den Starter.
    ///
    /// # Argumente
    /// - `root`: die UIA-Wurzelsitzung (nur ihre Handoffs laufen im Hintergrund).
    /// - `spawner`: derselbe Spawner, der die Kinder admittiert.
    /// - `store`: derselbe Store wie der synchrone Kind-Treiber.
    /// - `hub`: Agenten-Ereignisbus für den Fortschritt (`None` = ohne).
    pub(crate) fn new(
        root: SessionId,
        spawner: Arc<ManagedAgentSpawner>,
        store: Arc<dyn StateStore>,
        hub: Option<AgentEventHub>,
    ) -> Self {
        Self {
            root,
            spawner,
            store,
            hub,
        }
    }

    /// Starts an already admitted child in the background.
    ///
    /// # Returns
    /// Always a result, never a blocking fallback: a success result
    /// `{child_id, role, status: "running", hint}` when the child was
    /// detached and runs, otherwise a detailed ERROR result (no runtime,
    /// detach failure). The caller returns it to the model as the one-time
    /// outcome of the start; the final result arrives as a notice.
    pub(crate) fn try_launch(
        &self,
        session: &AgentSession,
        child: &SessionId,
        call_id: &ToolCallId,
        role: &str,
    ) -> ToolCallResult {
        let arguments = handoff_arguments(session, call_id);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(role, "tui.background.no_runtime");
            let message = format!(
                "Delegation is background-only, but no async runtime is available to run \
                 '{role}' in the background; the agent was not started."
            );
            // Release the admission; the child never ran.
            let _ = self.spawner.finish_background_child(
                child,
                BackgroundStatus::Failed,
                message.clone(),
            );
            return ToolCallResult::error(message);
        };
        let task = arguments.as_ref().and_then(|args| {
            ["task", "instructions", "objective", "question"]
                .iter()
                .find_map(|field| args.get(*field).and_then(serde_json::Value::as_str))
                .map(ToOwned::to_owned)
        });
        // Runde 7, Teil A7: ein Abbruch des startenden Turns während des
        // Starts (geerbter Grund am Token des Kindes) reißt den Start nicht
        // mehr mit — `detach_for_background` schließt ihn mit frischem Token
        // ab; die UIA bekommt dazu einen klaren Hinweis.
        let start_interrupted = self
            .spawner
            .child_cancel_token(child)
            .is_some_and(|token| token.is_cancelled());
        if let Err(error) = self.spawner.detach_for_background(child, task.as_deref()) {
            tracing::warn!(child = %child, error = %error.message, "tui.background.detach_failed");
            return ToolCallResult::error(format!(
                "Delegation is background-only, but '{role}' could not be started in the \
                 background: {}. There is no foreground fallback; the agent was not started \
                 by this call.",
                error.message
            ));
        }
        // Fortschritt wie im synchronen Fall an den Live-Kanal der Wurzel;
        // derselbe Kanal meldet am echten Ende `ChildCompleted` (der Kern
        // unterdrückt es beim Wiederaufnehmen des Eltern-Turns).
        let completion = session.current_turn().cloned().map(|turn_id| {
            let emitter = session.live_emitter();
            let _ =
                self.spawner
                    .attach_child_progress_sink(child, turn_id.clone(), emitter.clone());
            (turn_id, emitter)
        });
        let spawner = Arc::clone(&self.spawner);
        let store = Arc::clone(&self.store);
        let events = self.hub.as_ref().map(AgentEventHub::subscribe);
        let child_id = child.clone();
        runtime.spawn(drive_in_background(
            spawner, store, events, child_id, completion,
        ));
        tracing::info!(child = %child, role, start_interrupted, "tui.background.started");
        ToolCallResult::success(launch_result(child, role, start_interrupted))
    }
}

/// Das sofortige Werkzeugergebnis eines Hintergrund-Starts.
///
/// # Argumente
/// - `child`: das gestartete Kind.
/// - `role`: seine Rolle.
/// - `start_interrupted`: Runde 7, Teil A7 — der startende Turn wurde
///   während des Starts abgebrochen (dann mit [`START_SURVIVED_NOTE`]).
pub(crate) fn launch_result(
    child: &SessionId,
    role: &str,
    start_interrupted: bool,
) -> serde_json::Value {
    let mut value = json!({
        "child_id": child.as_str(),
        "role": role,
        "status": "running",
        "hint": RUNNING_HINT.replace("{child_id}", child.as_str()),
    });
    if start_interrupted && let Some(object) = value.as_object_mut() {
        object.insert(
            "note".to_owned(),
            json!(START_SURVIVED_NOTE.replace("{child_id}", child.as_str())),
        );
    }
    value
}

/// Die Argumente des Handoff-Aufrufs `call_id` aus dem Verlauf der Sitzung.
fn handoff_arguments(session: &AgentSession, call_id: &ToolCallId) -> Option<serde_json::Value> {
    session
        .history()
        .items()
        .iter()
        .rev()
        .find_map(|item| match item {
            TurnItem::ToolCall(call) if &call.call_id == call_id => Some(call.arguments.clone()),
            _ => None,
        })
}

/// Treibt ein abgekoppeltes Kind bis zum Ende und legt das Ergebnis ab.
async fn drive_in_background(
    spawner: Arc<ManagedAgentSpawner>,
    store: Arc<dyn StateStore>,
    mut events: Option<broadcast::Receiver<AgentEvent>>,
    child: SessionId,
    completion: Option<(TurnId, LiveEmitter)>,
) {
    let registry = Arc::clone(spawner.background_children());
    let outcome = {
        let drive = <ManagedAgentSpawner as ChildTurnDriver>::drive_child(
            spawner.as_ref(),
            &child,
            store.as_ref(),
        );
        tokio::pin!(drive);
        loop {
            tokio::select! {
                result = &mut drive => break result,
                event = next_event(&mut events) => match event {
                    Some(event) => registry.observe_event(&event),
                    None => events = None,
                },
            }
        }
    };
    let (status, text) = classify_outcome(outcome);
    let notice = spawner.finish_background_child(&child, status, text);
    if let (Some((turn_id, emitter)), Some(notice)) = (completion, notice) {
        emitter.emit(TurnEvent::ChildCompleted {
            turn_id,
            child: child.clone(),
            outcome: status.as_str().to_owned(),
            duration_ms: u64::try_from(notice.elapsed.as_millis()).unwrap_or(u64::MAX),
        });
    }
}

/// Nächstes Ereignis des Busses; ohne Bus (oder nach dessen Ende) nie fertig.
async fn next_event(events: &mut Option<broadcast::Receiver<AgentEvent>>) -> Option<AgentEvent> {
    let Some(receiver) = events.as_mut() else {
        return std::future::pending().await;
    };
    loop {
        match receiver.recv().await {
            Ok(event) => return Some(event),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::debug!(skipped, "tui.background.events_lagged");
            }
            Err(broadcast::error::RecvError::Closed) => return None,
        }
    }
}

/// Endzustand und Text eines Kind-Laufs.
///
/// # Beschreibung
/// Der Text ist bereits wie im synchronen Rückgabeweg gedeckelt
/// (`child_final_assistant_text`, Kürzungsmarke nennt `agent.result`).
pub(crate) fn classify_outcome(
    outcome: Result<ToolCallResult, harw_extension_api::AgentSpawnError>,
) -> (BackgroundStatus, String) {
    match outcome {
        Ok(ToolCallResult::Success { value }) => (
            BackgroundStatus::Completed,
            match value {
                serde_json::Value::String(text) => text,
                other => other.to_string(),
            },
        ),
        // Runde 5, Teil M: der Endbericht eines nicht regulär beendeten
        // Kindes trägt seinen Status in der ersten Zeile.
        Ok(ToolCallResult::Error { message }) => {
            let status = match harw_core::parse_child_end(&message).map(|header| header.status) {
                Some(harw_core::ChildEndStatus::Cancelled) => BackgroundStatus::Cancelled,
                Some(_) => BackgroundStatus::Failed,
                None if message.contains("was cancelled") => BackgroundStatus::Cancelled,
                None => BackgroundStatus::Failed,
            };
            (status, message)
        }
        Err(error) => (BackgroundStatus::Failed, error.message),
    }
}

/// Hängt den Starter an den Freigabetreiber der TUI-Wurzel (Montage in
/// `runtime_root.rs`); ohne Spawner bleibt der Treiber synchron.
pub(crate) fn attach_launcher(
    driver: crate::approval::ApprovalDriver,
    assembly: &Arc<harw_runtime::RuntimeAssembly>,
) -> crate::approval::ApprovalDriver {
    let Some(spawner) = assembly.spawner().cloned() else {
        return driver;
    };
    let launcher = BackgroundLauncher::new(
        assembly.root_session_id().clone(),
        spawner,
        Arc::clone(assembly.state_store()),
        Some(assembly.agent_events().clone()),
    );
    driver.with_background(Arc::new(launcher))
}

// ── Benachrichtigungen und Auto-Turn ──────────────────────────────────────────

/// Queue the exact producer record once for this active local session.
pub(crate) fn enqueue_background_notice(
    app: &mut ChatApp,
    record: BackgroundResult,
    auto_turn: bool,
) -> bool {
    remember_notice(app, record, auto_turn, true)
}

pub(crate) fn observe_background_notice(
    app: &mut ChatApp,
    record: BackgroundResult,
    auto_turn: bool,
) -> bool {
    remember_notice(app, record, auto_turn, false)
}

fn remember_notice(
    app: &mut ChatApp,
    record: BackgroundResult,
    auto_turn: bool,
    local_delivery: bool,
) -> bool {
    if !record.valid_for(app.session_id()) {
        return false;
    }
    if let Some(entry) = app
        .monitoring
        .background
        .queued
        .iter_mut()
        .find(|entry| entry.record.id() == record.id())
    {
        // A producer observation can become stale while waiting in the UI.
        // Retire that exact trigger without changing the historical record.
        if !local_delivery && !entry.local_delivery && !auto_turn && entry.record == record {
            entry.auto_turn = false;
        }
        return false;
    }
    app.monitoring.background.queued.push_back(QueuedNotice {
        record,
        auto_turn,
        local_delivery,
    });
    true
}

pub(crate) fn format_notice(notice: &BackgroundNotice) -> String {
    notice.model_text()
}

/// Observe completions without removing them from the spawner's inbox.
pub(crate) fn collect_finished(app: &mut ChatApp) -> bool {
    let Some(spawner) = app.managed_spawner().cloned() else {
        return false;
    };
    let mut any = false;
    for notice in spawner.background_children().peek_notices(app.session_id()) {
        let Some(record) = notice.record() else {
            continue;
        };
        if !observe_background_notice(app, record, true) {
            continue;
        }
        any = true;
        app.push_line(
            Role::System,
            format!(
                "Hintergrund-Agent {} ({}) {}.",
                notice.role,
                notice.child,
                notice.status.label_de()
            ),
        );
        super::export_capture::export_agent_event(
            app,
            crate::export::ExportAgentEntry {
                agent_id: notice.child.as_str().to_owned(),
                role: Some(notice.role.clone()),
                parent_id: Some(notice.parent.as_str().to_owned()),
                status: Some(notice.status.as_str().to_owned()),
                summary: Some(format_notice(&notice)),
            },
        );
    }
    any
}

/// Consume one idle trigger without removing its delivery. A failed
/// admission or write cannot cause this record to start another auto-turn.
pub(crate) fn take_auto_turn(app: &mut ChatApp) -> bool {
    let session = app.session_id().clone();
    app.monitoring
        .background
        .queued
        .retain(|entry| entry.record.recipient() == &session);
    let Some(trigger) = app
        .monitoring
        .background
        .queued
        .iter_mut()
        .find(|notice| notice.auto_turn)
    else {
        return false;
    };
    trigger.auto_turn = false;
    true
}

pub(crate) fn pending_notices(app: &ChatApp) -> Vec<BackgroundResult> {
    app.monitoring
        .background
        .queued
        .iter()
        .filter(|entry| entry.local_delivery && entry.record.recipient() == app.session_id())
        .map(|entry| entry.record.clone())
        .collect()
}

pub(crate) fn acknowledge_persisted(app: &mut ChatApp, history: &harw_core::ConversationHistory) {
    let session = app.session_id().clone();
    app.monitoring.background.queued.retain(|entry| {
        entry.record.recipient() == &session && !history.items().iter().any(|item| {
            matches!(
                item, TurnItem::BackgroundResult(saved) if saved.result.id() == entry.record.id()
                    && (!entry.local_delivery || saved.result == entry.record)
            )
        })
    });
}

/// Das Register des Spawners, um im Leerlauf auf neue Meldungen zu warten.
pub(crate) fn waker(app: &ChatApp) -> Option<Arc<BackgroundChildren>> {
    app.managed_spawner()
        .map(|spawner| Arc::clone(spawner.background_children()))
}

/// Wartet auf eine neue Meldung; ohne Register nie fertig.
pub(crate) async fn wait_for_notice(registry: Option<Arc<BackgroundChildren>>) {
    match registry {
        Some(registry) => registry.notified().await,
        None => std::future::pending().await,
    }
}

// ── Anzeige und Steuerung ─────────────────────────────────────────────────────

/// Laufende Hintergrund-Läufe der Wurzel.
pub(crate) fn running(app: &ChatApp) -> Vec<BackgroundRun> {
    app.managed_spawner()
        .map(|spawner| spawner.background_children().running_for(app.session_id()))
        .unwrap_or_default()
}

/// `true`, solange ein Hintergrund-Lauf der Wurzel läuft.
pub(crate) fn has_running(app: &ChatApp) -> bool {
    !running(app).is_empty()
}

/// Agenten-Segment der Statuszeile („2 Agenten aktiv · 1 im Hintergrund").
pub(crate) fn status_suffix(app: &ChatApp, active: usize) -> String {
    status_suffix_for(active, running(app).len())
}

/// Reine Form von [`status_suffix`].
pub(crate) fn status_suffix_for(active: usize, background: usize) -> String {
    match (active, background) {
        (0 | 1, 0) => String::new(),
        (0 | 1, n) => format!(" | {n} im Hintergrund"),
        (n, 0) => format!(" | {n} Agenten aktiv"),
        (n, b) => format!(" | {n} Agenten aktiv · {b} im Hintergrund"),
    }
}

/// Markiert laufende Hintergrund-Kinder in den Zeilen des Agentenbaums.
pub(crate) fn mark_rows(app: &ChatApp, rows: &mut [AgentRow]) {
    let running = running(app);
    if running.is_empty() {
        return;
    }
    for row in rows.iter_mut() {
        if running.iter().any(|run| run.child.as_str() == row.id) {
            row.status = BackgroundStatus::Running.label_de().to_owned();
        }
    }
}

/// Eine Zeile je Lauf für `/agent bg`.
fn run_line(run: &BackgroundRun) -> String {
    let route = run
        .model_route
        .as_deref()
        .map(|route| format!(" · {route}"))
        .unwrap_or_default();
    let mut line = format!(
        "  {} ({}){route} · {} · {} s · {} Werkzeugaufrufe · {} Tokens",
        run.role,
        run.child,
        run.status.label_de(),
        run.elapsed().as_secs(),
        run.progress.tool_calls,
        // Runde 7, Teil A4: einschließlich der laufenden Runde.
        run.progress.tokens_with_live()
    );
    if run.progress.rounds > 0 {
        line.push_str(&format!(" · {} Runden", run.progress.rounds));
    }
    if let Some(step) = &run.progress.last_step {
        line.push_str(&format!(" · {step}"));
    }
    line
}

/// `/agent bg` (Liste) und `/agent cancel <id>` (Abbruch).
pub(crate) fn apply_agents_command(app: &mut ChatApp, args: &str) {
    let args = args.trim();
    let Some(spawner) = app.managed_spawner().cloned() else {
        app.push_line(Role::System, "Keine Agenten-Laufzeit in dieser Sitzung.");
        return;
    };
    if let Some(id) = args.strip_prefix("cancel") {
        let id = id.trim();
        if id.is_empty() {
            app.push_line(Role::System, "Aufruf: /agent cancel <id>");
            return;
        }
        let message = match spawner.cancel_background_child(app.session_id(), id) {
            Ok(true) => format!("Abbruch des Hintergrund-Agenten {id} angefordert."),
            Ok(false) => format!("Der Hintergrund-Agent {id} läuft nicht mehr."),
            Err(error) => error.message,
        };
        tracing::info!(child = id, "tui.background.cancel_command");
        app.push_line(Role::System, message);
        return;
    }
    let runs = spawner.background_children().runs_for(app.session_id());
    if runs.is_empty() {
        app.push_line(Role::System, "Keine Hintergrund-Agenten in dieser Sitzung.");
        return;
    }
    let mut lines = vec![Line::from("Hintergrund-Agenten:")];
    lines.extend(runs.iter().map(|run| Line::from(run_line(run))));
    lines.push(Line::from("Abbrechen: /agent cancel <id>"));
    app.push_lines(lines);
}

/// Bricht alle laufenden Hintergrund-Kinder der Wurzel ab (`/new`,
/// `/resume`, Beenden) und protokolliert das.
///
/// # Returns
/// Anzahl der abgebrochenen Läufe.
pub(crate) fn cancel_all(
    spawner: Option<&Arc<ManagedAgentSpawner>>,
    root: &SessionId,
    reason: &str,
) -> usize {
    let Some(spawner) = spawner else {
        return 0;
    };
    let cancelled = spawner.cancel_all_background(root, reason);
    if !cancelled.is_empty() {
        tracing::info!(
            count = cancelled.len(),
            reason,
            "tui.background.cancelled_on_session_end"
        );
    }
    cancelled.len()
}

/// Entscheidet über `/quit`, solange Hintergrund-Agenten laufen.
///
/// # Beschreibung
/// Ohne laufende Hintergrund-Agenten wird sofort beendet. Sonst fragt das
/// erste `/quit` nach (Systemzeile); ein zweites `/quit` innerhalb von
/// [`QUIT_CONFIRM_WINDOW`] beendet trotzdem. Ein doppeltes Ctrl+C/Ctrl+D
/// (scharfgestellte `pending_quit`) beendet immer sofort.
///
/// # Returns
/// `true`, wenn beendet werden soll.
pub(crate) fn confirm_quit(app: &mut ChatApp) -> bool {
    let running = running(app);
    if running.is_empty() || app.session_ui.pending_quit.is_some() {
        return true;
    }
    if app
        .monitoring
        .background
        .quit_armed_at
        .is_some_and(|at| at.elapsed() <= QUIT_CONFIRM_WINDOW)
    {
        return true;
    }
    app.monitoring.background.quit_armed_at = Some(Instant::now());
    app.push_line(
        Role::System,
        format!(
            "{} Hintergrund-Agent(en) laufen noch und werden beim Beenden abgebrochen. \
             /quit erneut (oder Ctrl+C zweimal) beendet trotzdem.",
            running.len()
        ),
    );
    false
}

// ── Freigaben im Leerlauf ─────────────────────────────────────────────────────

/// Holt im Leerlauf wartende sudo- und Host-Permit-Fragen ab und öffnet
/// dieselben Fenster wie während eines Turns.
///
/// # Returns
/// `true`, wenn ein Fenster geöffnet wurde (neu zeichnen).
pub(crate) fn poll_idle_prompts(
    app: &mut ChatApp,
    host_permit_prompts: &mut HostPermitPromptReceiver,
) -> bool {
    let mut opened = false;
    if app.approval.sudo.is_listening()
        && let Some(prompt) = app.approval.sudo.try_recv()
    {
        opened |= crate::sudo_dialog::accept_prompt(app, Some(prompt));
    }
    if let Ok(prompt) = host_permit_prompts.try_recv() {
        tracing::info!(
            session = prompt.session(),
            worker = prompt.worker_definition(),
            "tui.host_permit.prompt_shown_idle"
        );
        // Full Access: Sitzungs-Lease ohne Dialog (die Systemzeile braucht
        // trotzdem ein Neuzeichnen).
        if let Some(prompt) = auto_grant_host_permit(app, prompt) {
            app.monitoring.background.host_permit_shown_at =
                Some(open_host_permit_prompt(app, prompt));
        }
        opened = true;
    }
    opened
}

/// Ob ein im Leerlauf offenes sudo-Fenster stehen bleiben darf (statt vom
/// Schleifenanfang abgelehnt zu werden): nur solange ein Hintergrund-Agent
/// läuft, der es gestellt haben kann.
pub(crate) fn keeps_idle_prompts(app: &ChatApp) -> bool {
    has_running(app)
}

/// Leitet ein Eingabeereignis im Leerlauf an ein offenes Freigabefenster.
///
/// # Returns
/// - `Ok(redraw)`: das Fenster hat das Ereignis verbraucht.
/// - `Err(event)`: kein Fenster offen (oder Zeichnen/Größe) — normal weiter.
pub(crate) fn route_idle_prompt_event(
    app: &mut ChatApp,
    event: TuiEvent,
) -> Result<bool, TuiEvent> {
    if matches!(event, TuiEvent::Draw | TuiEvent::Resize(..)) {
        return Err(event);
    }
    if app.approval.sudo.is_open() {
        return Ok(crate::sudo_dialog::route_event(app, event));
    }
    if app.approval.pending_host_permit.is_none() {
        return Err(event);
    }
    let TuiEvent::Key(key) = event else {
        // Pastes beantworten nie eine Freigabe; Maus bleibt beim Verlauf.
        return match event {
            TuiEvent::Paste(_) => Ok(false),
            other => Err(other),
        };
    };
    // Ctrl+C lehnt fail-safe sofort ab, unabhängig vom Arming-Delay.
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'C'))
    {
        if let Some(prompt) = app.approval.pending_host_permit.take() {
            prompt.deny();
        }
        app.approval.pending_host_permit_dialog = None;
        app.monitoring.background.host_permit_shown_at = None;
        app.push_line(Role::System, "Host-Ausführung abgelehnt.");
        return Ok(true);
    }
    let since_shown = app
        .monitoring
        .background
        .host_permit_shown_at
        .map_or(Duration::ZERO, |shown| shown.elapsed());
    if !approval_dialog_key_is_armed(key, since_shown) {
        return Ok(false);
    }
    let Some(dialog) = app.approval.pending_host_permit_dialog.as_mut() else {
        return Ok(false);
    };
    match dialog.handle_key(key) {
        ChoiceAction::Stay => Ok(true),
        ChoiceAction::Cancel => {
            if let Some(prompt) = app.approval.pending_host_permit.take() {
                prompt.deny();
            }
            app.approval.pending_host_permit_dialog = None;
            app.monitoring.background.host_permit_shown_at = None;
            app.push_line(Role::System, "Host-Ausführung abgelehnt.");
            Ok(true)
        }
        ChoiceAction::Chosen(index) => {
            if let Some(prompt) = app.approval.pending_host_permit.take() {
                apply_host_permit_decision(app, prompt, index);
                // Eine Host-Arbeitsphase kann Terminal-Modi berühren.
                app.viewport.needs_terminal_reassert = true;
            }
            app.approval.pending_host_permit_dialog = None;
            app.monitoring.background.host_permit_shown_at = None;
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests;
