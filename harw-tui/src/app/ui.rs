//! Client-side presentation state. Host authority, runtime handles and
//! terminal ownership stay at their existing boundaries in the composition root.
//! Only the handful of pre-existing integration fields cross the app module.

use super::*;

pub(crate) struct ConversationUi {
    /// Logischer Nachrichtenverlauf als typisierte Zellen, älteste zuerst.
    pub(super) cells: Vec<Box<dyn HistoryCell>>,
    pub(super) projection: history_projection::Projection,
    /// PL-97 R1: Darstellung der Reasoning-Zusammenfassungen (`[tui]
    /// reasoning`): `message` (ausgeklappter Markdown-Block, Vorgabe),
    /// `collapsed` (eingeklappt) oder `hidden` (keine Zelle, kein Live-Text).
    pub(super) reasoning_mode: ReasoningDisplayMode,
    /// `child_id` → Verlaufszelle eines Kindes, über den Turn hinaus, der es
    /// gestartet hat. Ein in den Hintergrund gegebener Orchestrator meldet
    /// seinen Fortschritt nur noch über den Agenten-Hub; ohne diese Zuordnung
    /// bliebe seine Zelle auf „läuft · 0 Tools · 0 Tok" stehen
    /// (Befund 2026-09-28, siehe [`ChatApp::sync_child_cell`]).
    pub(super) child_cells: HashMap<String, Arc<Mutex<SubAgentCell>>>,
    /// Live gestreamter Assistant-Text der laufenden Modell-Runde der Wurzel;
    /// transient unter dem Verlauf gezeichnet, geleert sobald die finale
    /// Nachricht als Zelle vorliegt.
    pub(super) live_stream: String,
    /// Live gestreamtes Reasoning der laufenden Runde (nur Vorschau).
    pub(super) live_reasoning: String,
    /// Hochformat-Fenster „Reasoning“: zeitlich geordneter Strom aller
    /// Agenten (Root und Kinder), je Zeile mit der Rolle davor.
    pub(crate) reasoning_feed: crate::mission::reasoning_feed::ReasoningFeed,
    /// Detailgrad, mit dem Werkzeugzellen gerendert werden (Plan Schritt 2
    /// „Verbosity"); gesetzt über [`ChatApp::with_verbose_tools`].
    pub(super) tool_verbosity: ToolVerbosity,
    /// Alle bisher angehängten Top-Level-Werkzeugzellen (einzeln oder
    /// gruppiert), in Ankunftsreihenfolge — Grundlage für Ctrl+O „letzte bzw.
    /// alle aufklappen" (Plan Schritt 2).
    pub(super) tool_cells: Vec<ToolCellHandle>,
    /// Die aktuell offene Lese-Gruppe aufeinanderfolgender `fs.*`-Aufrufe,
    /// sofern noch erweiterbar; `None` schließt implizit jede vorherige
    /// Gruppe (Plan Schritt 2 „Gruppierung").
    pub(super) open_tool_group: Option<Arc<Mutex<ToolGroupCell>>>,
    /// PL-97 M3: Aktivitäts-Reducer der Wurzel-Werkzeugzellen (entscheidet
    /// die Gruppierung, siehe [`activity_glue`]).
    pub(super) activity: activity_glue::ActivityGlue,
    /// Zuletzt als Zelle gezeigter Plan-Stand: der nächste
    /// `TurnEvent::PlanUpdated` desselben Plans rendert nur das Delta
    /// (R18 F4).
    pub(super) last_shown_plan: Option<harw_plan::Plan>,
    /// Runde 5, Teil I: Live-Blöcke der Kind-Agenten (Orchestratoren) unter
    /// ihrer Agent-Zeile; siehe [`crate::child_stream`].
    pub(super) child_stream: crate::child_stream::ChildStreamRegistry,
}

pub(super) struct InteractionUi {
    /// Editor-Zustand für die aktuelle Eingabezeile (Puffer, Cursor, History).
    pub(super) input: InputEditor,
    /// Persistente Eingabe-Historie; überdauert die Sitzung als Datei.
    pub(super) input_history: InputHistoryStore,
    /// Befehlsverzeichnis für das `/command`-Popup (Autocomplete-Anzeige).
    pub(super) command_registry: CommandRegistry,
    /// Geöffnetes `/command`-Popup oder `None` wenn geschlossen.
    pub(super) command_popup: Option<CommandPopup>,
    /// R10 Welle 3B: kanonische Namen der Befehle, die diese Sitzung
    /// (kompilierter Agent, [`crate::fixed_agent`]) weder im Popup, in der
    /// Vervollständigung noch beim Dispatch zeigt. Kleingeschrieben; leer für
    /// die normale, uneingeschränkte TUI. Siehe [`ChatApp::with_hidden_commands`].
    pub(super) hidden_commands: Vec<String>,
    /// Aktive Tastenbelegung (Standard oder aus der Keybindings-Datei, siehe
    /// [`ChatApp::set_key_bindings`]); gilt für Panels und Composer.
    pub(super) key_bindings: KeyBindings,
    /// Ein erstes Escape schließt nur Popup/History-Navigation; ein zweites
    /// Escape leert den Composer.
    pub(super) escape_armed: bool,
    /// Ctrl+O-Vormerkung: `true` unmittelbar nach einem Druck, der nur die
    /// letzte Werkzeugzelle umgeschaltet hat — ein erneuter Druck schaltet
    /// dann alle um (Plan Schritt 2).
    pub(super) ctrl_o_expand_last_armed: bool,
    /// Geöffnetes `@`-Erwähnungs-Popup oder `None`.
    pub(super) mention_popup: Option<MentionPopup>,
    /// `/image`: vorgemerkte Bilder für die nächste Nachricht.
    pub(super) images: crate::image_attach::ImageAttachments,
    /// Slash-Zeilen aus synchronen Pfaden ohne Ereigniskanal (z. B.
    /// Werkbank-Tasten), die [`run_loop`] im Leerlauf als
    /// [`HarwEvent::Command`] abschickt.
    pub(super) pending_commands: std::collections::VecDeque<String>,
    /// Zuletzt in dieser Sitzung tatsächlich gestartete `!`-Befehl (ohne
    /// führendes `!`), für `!!` (Plan Teil F: `!`-Modus wie in Claude Code).
    /// `None`, solange noch kein `!`-Befehl gelaufen ist. Wird nach jedem
    /// `!`/`!!`-Lauf mit einem [`ShellRunOutcome`] neu gesetzt — unabhängig
    /// vom Exit-Code, denn auch ein fehlgeschlagener Befehl bleibt
    /// wiederholbar.
    pub(super) last_shell_command: Option<String>,
}

pub(super) struct TurnUi {
    /// Eingabeereignisse, die während eines Turns ankamen und nach ihm erneut
    /// durch den normalen Editorpfad laufen. Dadurch bleibt der Composer auch
    /// bei Modellarbeit und Freigabefragen vollständig bedienbar.
    pub(super) deferred_input: std::collections::VecDeque<TuiEvent>,
    /// Bereits abgeschickte Benutzertexte. Ein laufender Turn darf nie
    /// abgebrochen oder vermischt werden; diese FIFO wird ausschließlich an
    /// Turn-Grenzen abgearbeitet.
    pub(super) pending_turns: std::collections::VecDeque<String>,
    /// Befehle und Datenabrufe, die während eines laufenden Turns nebenläufig
    /// laufen (Runde 4, Teil H; siehe [`busy_queue`]).
    pub(super) busy_jobs: BusyJobs,
    /// Runde 5, Teil L: `/btw`-Nebenfrage (Schnappschuss, laufender Auftrag;
    /// siehe [`btw`]).
    pub(super) btw: btw::BtwState,
    /// Kooperativer Abbruchgriff für den gerade laufenden Turn. `Ctrl+C`
    /// löst ihn auch dann aus, wenn kein Freigabe-Dialog sichtbar ist.
    pub(super) active_cancel: Option<CancelToken>,
    pub(super) provider_retry: Option<ModelRetryProgress>,
    /// Zeitpunkt, zu dem `Ctrl+C` zuletzt einen Abbruch angefordert hat,
    /// solange dieser noch aussteht. Rein transienter Statuszeilen-Hinweis
    /// (siehe [`render_viewport`]) — im Gegensatz zu `push_line` erzeugt das
    /// KEINE dauerhafte Verlaufszeile. Wird beim Start eines neuen Turns
    /// (`active_cancel` wird neu gesetzt) und beim Ende des laufenden Turns
    /// (`active_cancel = None`) wieder gelöscht.
    pub(super) cancel_requested_at: Option<Instant>,
    /// Zeitpunkt, zu dem `Ctrl+C` einen Turn abgebrochen hat, während die
    /// Eingabe-Warteschlange (`deferred_input`/`pending_turns`) nicht leer war
    /// (Runde 4: die Warteschlange bleibt erhalten und wird nach dem Abbruch
    /// ausgeliefert, statt verworfen zu werden). Rein transienter
    /// Statuszeilen-Hinweis (siehe [`render_viewport`]), analog zu
    /// `cancel_requested_at` — erzeugt KEINE dauerhafte Verlaufszeile. Wird an
    /// denselben Stellen wie `cancel_requested_at` zurückgesetzt (neuer Turn,
    /// Turn-Ende).
    pub(super) queue_kept_at: Option<Instant>,
    /// Runde 5, Teil O: Nachfrage vor einem Esc-Abbruch mit laufenden Kindern.
    pub(super) esc_confirm: turn_safety::EscConfirm,
}

pub(crate) struct ApprovalUi {
    /// Die aktuell offene Freigabefrage, die anstelle des Composers gezeichnet
    /// wird (Plan Schritt 3); `None` zeigt den normalen Composer.
    pub(super) pending_approval_dialog: Option<ApprovalDialog>,
    /// Die aktuell offene Host-Permit-Frage, die anstelle des Composers
    /// gezeichnet wird (Plan „UIA-Shell-Worker und Shell-Modus", Schritt 2);
    /// `None` zeigt den normalen Composer. Unabhängig von
    /// `pending_approval_dialog`: beide Fragearten können, streng
    /// nacheinander, während desselben Turns auftreten — `y`/`n` gehen immer
    /// zuerst an eine offene [`ApprovalDialog`]-Frage, erst danach an diese.
    pub(super) pending_host_permit: Option<HostPermitPrompt>,
    /// Der aus [`ApprovalUi::pending_host_permit`] gebaute Auswahldialog
    /// („Einmalig" / „Host-Arbeitsphase" / „Nein"); immer gemeinsam mit
    /// `pending_host_permit` gesetzt bzw. geleert.
    pub(super) pending_host_permit_dialog: Option<ChoiceDialog>,
    /// Runde 5, Teil B: eigenes sudo-Freigabefenster (`host.sudo_exec`) samt
    /// Fragekanal und Sitzungs-Merken des Passworts (siehe
    /// [`crate::sudo_dialog`]). Ein offenes Fenster fängt jede Eingabe ab.
    pub(crate) sudo: crate::sudo_dialog::SudoUi,
    /// Vorgemerktes Ziel des Shift+Tab-Zyklus, solange ein Turn läuft (Plan
    /// Schritt 5, AP W5-05: der Wechsel gilt erst an der nächsten Turn-Grenze).
    pub(super) pending_permission_stage: Option<PermissionCycleStage>,
    /// Runde 5, Teil O: Freigabe-Fragen von Kind-Agenten.
    pub(super) child_approvals: child_approvals::ChildApprovalUi,
}

pub(crate) struct MonitoringUi {
    /// Konsolidierte `parent.message {kind: "info"}`-Zwischenstände je
    /// Kind-Agent im 30s-Fenster (gespiegelt aus
    /// `PARENT_INFO_MIN_INTERVAL` in `harw-core::child_comms`):
    /// Kind-Name → (letzter Info-Text, Eingangszeitpunkt).
    pub(super) child_infos: std::collections::HashMap<String, (String, std::time::Instant)>,
    /// Zwei zuletzt eingetroffene Agentenmeldungen als reine Anzeigekopie.
    pub(super) recency: crate::recency::RecencySlots,
    /// Zustand des Live-Aktivitäts-Rankers: bestimmt die Reihenfolge der
    /// Kind-Statusmeldungen in der Statuszeile (`app/live_order_glue.rs`).
    /// Hinter einer `RefCell`, weil das Zeichnen nur `&ChatApp` hat.
    pub(super) live_order: RefCell<live_order_glue::LiveOrder>,
    /// PL-97 C5: Projektion der virtuellen Live-Zellen im Verlauf
    /// (`app/live_slots.rs`); hinter einer `RefCell`, weil das Zeichnen nur
    /// `&ChatApp` hat.
    pub(super) live_slots: RefCell<live_slots::LiveSlots>,
    /// PL-97 C2: presentation state of the Mission Control windows (Jobs and
    /// Finished/Failed selection and scroll, LIVE pin and ranking).
    pub(super) mission: crate::mission::MissionUi,
    /// TOML-gesteuertes Verhalten abgelaufener Kind-Statusmeldungen
    /// (nach dem 30s-Fenster): `[tui].status_expiry` — konsolidieren oder
    /// ausblenden. Default: konsolidieren.
    pub(super) status_expiry: harw_config::StatusExpiryMode,
    /// Read-only Step-/TODO-Anzeige (h22): Bibliothekszustand der
    /// `harw-step-list`; die Explorer-Ansicht rendert daraus nur Zeilen.
    /// `None`, solange keine Liste geladen/gesetzt wurde.
    pub(super) step_list: Option<harw_step_list::StepList>,
    /// Live-Zustand aller Agenten (Wurzel, Kinder, UIA-Worker) aus dem
    /// agenten-übergreifenden Bus; speist Agenten-Panel und Statuszeile.
    pub(super) agent_monitor: crate::agent_monitor::AgentMonitor,
    /// Abonnement auf [`harw_core::AgentEventHub`]; nicht-blockierend geleert
    /// bei jedem Spinner-Tick und jedem Turn-Event ([`ChatApp::drain_agent_events`]).
    pub(super) agent_rx: Option<tokio::sync::broadcast::Receiver<harw_core::AgentEvent>>,
    /// Runde 5, Teil C: Beobachtung der Dateien eines offenen Kanban-Boards
    /// ([`kanban_live::KanbanLiveWatch`]).
    pub(super) kanban_live: kanban_live::KanbanLiveWatch,
    /// Sichtbarkeit und Fokus der Seitenpanels.
    pub(super) panels: crate::panes::PanelState,
    /// Offene Detailansicht eines Agenten im Agenten-Panel (Enter);
    /// `None` = Listenansicht.
    pub(super) agent_detail: Option<AgentDetailState>,
    /// Explorer-Panel über den gesamten Projektbaum; beim ersten Einblenden
    /// angelegt und im Hintergrund indiziert.
    pub(super) explorer: Option<crate::explorer_panel::ExplorerPanel>,
    /// Append-only Orchestrierungsbeobachtungen, die beim Resume aus dem
    /// StateStore geladen wurden. Sie sind reine Anzeigehistorie und werden
    /// nie in den lebenden Controller zurückgespielt.
    pub(super) historic_agent_events: Vec<AgentOrchestrationEvent>,
    /// Runde 5, Teil P: Goal-Marke und Übergänge (`crate::goal_marker`).
    pub(super) goal_tracker: crate::goal_marker::GoalTracker,
    /// PL-97 D5: DoD-Marke der Statuszeile und Titelzusatz des
    /// Finished-/Failed-Fensters (gelesen über `/dod status`, siehe
    /// [`poll_dod_mark`]).
    pub(super) dod_mark: crate::dod_view::DodMarkFeed,
    /// Weckt [`run_loop`], wenn ein nebenläufiger DoD-Markenabruf fertig ist
    /// (gesetzt beim Start von [`run_loop`]).
    pub(super) dod_mark_waker: Option<FrameRequester>,
    /// Plan R9, Teil F: Takt der Jobs-Gruppe und Wahl im Beenden-Dialog.
    pub(super) jobs_ui: jobs_glue::JobsUi,
    pub(crate) work_driver_activity_filter: Option<crate::WorkDriverActivityFilter>,
    /// Werkbank-Panel (rechte Spalte, `F5`); lädt über
    /// [`WorkbenchPane::refresh_command`] (Sitzung oder Projekt), sobald sichtbar und veraltet.
    pub(super) workbench: WorkbenchPane,
    /// Runde 5, Teil K: Meldungen und Leerlauf-Zustand der Hintergrund-Agenten.
    pub(super) background: background_agents::BackgroundUi,
}

pub(crate) struct SessionUi {
    /// R10 Welle 3B: Titel-Überschreibung für die Statuszeile (Name und
    /// Kurz-Digest des kompilierten Agenten). `None` zeigt keinen
    /// zusätzlichen Titel. Siehe [`ChatApp::with_title_override`].
    pub(super) title_override: Option<String>,
    /// Memory of an isolated or locked project; None makes no statement.
    pub(super) memory_mark: Option<crate::status_line::MemoryMark>,
    /// R10 Welle 3B: erlaubte `/model switch`-Ziele (`provider`, `model`),
    /// wenn `Some` — ein Ziel außerhalb der Liste wird abgelehnt, statt
    /// dispatcht zu werden. `None` lässt `/model switch` uneingeschränkt.
    /// Siehe [`ChatApp::with_model_switch_allowlist`].
    pub(super) model_switch_allowlist: Option<Vec<(String, String)>>,
    /// Über die Session-Laufzeit aufsummierte Token-Nutzung (aus
    /// `SessionEvent::TurnCompleted`). Wird in der Statuszeile angezeigt.
    pub(super) total_usage: TokenUsage,
    /// Zuletzt beobachteter Interaktionsmodus der Session. Wird an der
    /// Turn-Grenze aus [`AgentSession::mode`] nachgezogen bzw. aus
    /// [`TurnEvent::ModeChanged`] übernommen und in der Statuszeile angezeigt.
    pub(super) active_mode: InteractionMode,
    /// Runde 5, Teil F: Plan-Fenster (`plan.exit`, `plan.enter`,
    /// `ask_user`), Plan-Fragekanal und geteilter Plan-Zustand (siehe
    /// [`crate::plan_dialog`], `app/plan_mode.rs`). Ein offenes Fenster fängt
    /// jede Eingabe ab.
    pub(crate) plan_ui: crate::plan_dialog::PlanUi,
    pub(super) plan_work_driver: plan_mode::PlanWorkDriverState,
    /// Interaktionsmodus, zu dem der Zyklus nach Verlassen der `Plan`-Stufe
    /// zurückkehrt (Plan Schritt 5).
    pub(super) mode_before_plan: Option<InteractionMode>,
    /// Vollflächiges Overlay (Session-Picker, `/export`-, Modell/Provider-,
    /// Effort-Auswahl), das den normalen Eingabe-/Popup-Pfad ersetzt (Plan
    /// Schritt 6/7, Welle 4a/7b).
    pub(super) overlay: Option<Overlay>,
    /// Gesprächsverlauf als quellcode-unabhängige Einträge für `/export`
    /// (Contract „Nachträgliche Entscheidungen", Slice E1); parallel zu
    /// `cells` aufgebaut, weil [`HistoryCell`] keinen Text-Accessor bietet.
    pub(super) export_entries: Vec<ExportEntry>,
    /// Anzeigetitel der Sitzung, sobald bekannt (Plan Schritt 7); `None` zeigt
    /// keinen Titel in der Statuszeile.
    pub(super) session_title: Option<String>,
    /// Kontext für die einmalige Titel-Job-Anstoßung nach dem ersten
    /// abgeschlossenen Turn (Plan Schritt 7); wird beim ersten Gebrauch über
    /// `take()` konsumiert.
    pub(super) title_job_context: Option<TitleJobContext>,
    /// Wurzelverzeichnis des Session-Stores (Transcripts und
    /// `.meta.json`-Sidecars), sofern der Composition-Root (`runtime_root.rs`)
    /// sie kennt — anders als [`SessionUi::title_job_context`]s
    /// `session_store_root` wird dieses Feld **unabhängig** davon gesetzt,
    /// ob `[session] title_generation` aktiv ist (Export-Datum bei Resume für
    /// jede Session). `None`, wenn `/resume` in diesem Lauf gar nicht
    /// konfiguriert ist. Genutzt von [`apply_session_store_started_at`].
    pub(super) session_store_root: Option<std::path::PathBuf>,
    /// Startzeit des aktuellen TUI-/Resume-Laufs für Exportmetadaten.
    pub(super) export_started_at: Option<String>,
    /// Zuletzt aus `SessionConfigured` bzw. der Laufzeit bekannte Modell-ID.
    pub(super) export_session_model: Option<String>,
    /// Bekannte, nicht-sensitive Erweiterungsmetadaten des Laufs.
    pub(super) export_meta_extensions: ExportMetaExtensions,
    /// Optionen/Format des letzten Marker-Exports, solange dessen Zielauswahl
    /// geöffnet ist.
    pub(super) pending_export_options: Option<ExportOptions>,
    pub(super) pending_export_format: ExportOutputFormat,
    /// „Scharfgestellter" Beenden-Hinweis (4c): ein erster Ctrl+C/Ctrl+D setzt
    /// dieses Feld; ein zweiter Druck derselben Taste innerhalb von
    /// [`QUIT_HINT_WINDOW`] beendet die Sitzung. Vormals eine lokale Variable
    /// in [`run_loop`] — jetzt ein `ChatApp`-Feld, damit auch der Busy-Pfad
    /// ([`handle_busy_event`]) dieselbe Scharfstellung lesen und setzen kann
    /// (Ctrl+C während eines laufenden Turns bricht zusätzlich ab, statt nur
    /// zu beenden).
    pub(super) pending_quit: Option<QuitArm>,
    /// Welle 4c: gesetzt von [`handle_busy_event`], wenn ein zweiter
    /// Ctrl+C-Druck während eines laufenden Turns innerhalb von
    /// [`QUIT_HINT_WINDOW`] eintrifft. [`run_loop`] prüft dieses Feld direkt
    /// nach jedem `run_turn_streaming(...)`-Rückkehrpunkt und beendet dann
    /// sofort — derselbe Ausgang wie [`HarwEvent::Quit`] im Idle-Pfad. Ein
    /// eigenes `bool`-Feld statt eines durchgereichten `harw_tx`, weil
    /// `handle_busy_event` selbst keinen Zugriff auf den Ereigniskanal hat
    /// (siehe Plan „Ctrl+C-Hard-Interrupt, UI-Teil", Punkt 6).
    pub(super) hard_quit_requested: bool,
    /// Ausstehende Datenabrufe, abgearbeitet am Anfang jeder
    /// [`run_loop`]-Runde (siehe [`DataFetch`]).
    pub(super) pending_fetches: Vec<DataFetch>,
    /// Generation der aktuell offenen generischen Ansicht
    /// ([`Overlay::View`]); wächst bei jedem Öffnen.
    pub(super) overlay_generation: u64,
}

pub(crate) struct ViewportRenderer {
    /// Scroll-Zustand der Chat-Ansicht (Offset, Auto-Follow).
    pub(super) scroll: ChatScroll,
    /// Letzte in `draw_viewport` berechnete Gesamtzeilenzahl der History
    /// (nach Wrapping bei aktueller Terminalbreite). Wird von `handle_key`
    /// gelesen, damit PageUp/PageDown/Home/End mit echten statt
    /// hartcodierten Werten arbeiten. `Cell` statt eines Feldes hinter `&mut`,
    /// weil `draw_viewport` nur `&ChatApp` erhält (Zeichnen soll den Zustand
    /// nicht mutieren müssen) — vor dem ersten Draw ist der Wert `0`.
    pub(super) last_history_total_lines: Cell<usize>,
    /// Letzte in `draw_viewport` gemessene sichtbare Zeilenzahl des
    /// History-Bereichs (`history_area.height`). Fallback vor dem ersten
    /// Draw ist `20`, passend zum früheren hartcodierten Platzhalterwert.
    pub(super) last_history_visible_rows: Cell<u16>,
    /// Flächen des letzten Frames (Agenten-Panel, Dialog, Plan) für das
    /// Maus-Routing ([`scroll_routing::route_scroll_input`]).
    pub(super) last_regions: Cell<scroll_routing::FrameRegions>,
    /// Fußzeile mit Agentenzahlen unter dem Composer. Standardmäßig aus: die
    /// zusätzliche Zeile verschiebt die zellgenauen Fensteranker (PL-97 C2/C3).
    pub(super) footer_counts_enabled: bool,
    /// Seitenverhältnis einer Terminalzelle (Breite/Höhe ×1000) für die
    /// quadratischen Agents/Jobs-Fenster; `0` = unbekannt (Vorgabe 500).
    /// Gesetzt von [`ChatApp::refresh_cell_aspect`].
    pub(crate) cell_aspect_permille: Cell<u16>,
    /// Feste Vorgabe aus `[harness.tui] cell_aspect` (schlägt die Messung).
    pub(super) cell_aspect_override: Option<u16>,
    /// Nächstes Bild zeichnet den ganzen Bildschirm neu (`Terminal::clear`
    /// vor `draw`): nach einer Größenänderung und auf `Ctrl+L`. ratatui
    /// schreibt sonst nur geänderte Zellen; zählt der Terminal-Emulator eine
    /// Zeichenbreite anders (tmux, Handy-Terminals), blieben Reste stehen und
    /// Zeilen vermischten sich (Befund 2026-09-28).
    pub(super) full_redraw: Cell<bool>,
    /// Vormerkung für [`TerminalGuard::reassert_terminal_modes`] (Register
    /// "CSI-Sicherheitsnetz und Paste-Platzhalter", Punkt 7): `true`, sobald
    /// ein Ereignis eingetreten ist, nach dem Raw-Mode/Alternate-Screen/Bracketed-Paste/
    /// Maus-Capture beschädigt zurückgekommen sein könnten (Ctrl+H beendet
    /// eine Host-Arbeitsphase, siehe [`ChatApp::end_host_mode`], oder ein
    /// `shell.exec`-Werkzeugaufruf endet, siehe `handle_turn_event`).
    /// Gesetzt an diesen beiden Stellen, weil dort kein `&mut TerminalGuard`
    /// zur Hand ist; von einem Aufrufer, der einen Guard besitzt, über
    /// [`ChatApp::take_needs_terminal_reassert`] konsumiert.
    pub(super) needs_terminal_reassert: bool,
}
