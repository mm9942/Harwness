//! Live-Stream der Kind-Agenten im Hauptverlauf (Runde 5, Teil I).
//!
//! # Verantwortung
//! Startet die UIA einen Orchestrator als Kind (`root-orchestrator`, oder
//! einen Sub-Orchestrator wie `coding-orchestrator`), zeigt der Verlauf
//! dessen Werkzeugaufrufe, Reasoning und Assistententext **live** als
//! eingerückten Block direkt unter der Agent-Zeile ([`SubAgentCell`]) — mit
//! denselben Zellen und derselben Zusammenfassungs-/Gruppierungslogik wie
//! beim Wurzel-Agenten ([`ToolCell`], [`ToolGroupCell`],
//! [`ReasoningHistoryCell`], [`AssistantHistoryCell`]). Werkzeug- und
//! Reasoning-Zellen des Kindes sind per Ctrl+O aufklappbar: jede neue Zelle
//! wird als [`ChildCellHandle`] gemeldet und von `app.rs` in dieselbe
//! Ctrl+O-Liste gehängt wie die Zellen der Wurzel.
//!
//! Startet ein Orchestrator seinerseits Kinder, erscheinen sie im Block als
//! Zusammenfassungszeile ([`SubAgentCell`]). Ist ein solches Kind wieder ein
//! Orchestrator, bekommt es einen eigenen, weiter eingerückten Block
//! darunter (beliebige Tiefe bis [`MAX_DEPTH`]); Worker bleiben eine Zeile.
//!
//! # Welche Kinder streamen
//! [`ChildStreamMode`] (`[tui] child_stream`, umschaltbar per
//! `/agent stream <orchestrators|all|none>`):
//! - `orchestrators` (Vorgabe): nur Kinder, deren **Rollendefinition** die
//!   Organisationsrolle `root-orchestrator` oder `child-orchestrator` trägt
//!   ([`OrchestratorRoles`], gespeist aus den eingebauten und den lokalen
//!   Agentendefinitionen). Nur für Rollen ohne jede Definition greift die
//!   Namenskonvention `*-orchestrator` als Notbehelf.
//! - `all`: jedes Kind.
//! - `none`: kein Block; Kinder erscheinen nur als Zusammenfassungszeile.
//!
//! Ein Block entsteht beim Start des Kindes, wenn der Modus es zulässt. Das
//! Umschalten wirkt sofort auf die Darstellung bestehender Blöcke (`none`
//! blendet alle aus, `orchestrators` blendet Worker-Blöcke aus) und auf
//! neu startende Kinder.
//!
//! # Deckel
//! Ein Block hält höchstens `cap` Einträge (Vorgabe
//! [`DEFAULT_VISIBLE_ENTRIES`]); ältere fallen vorne heraus und werden als
//! „… n frühere Schritte“ gezählt. Lange Läufe lassen den Verlauf also nicht
//! endlos wachsen. Live-Deltas (Text, Reasoning) werden als Schwanz von
//! höchstens [`LIVE_MAX_CHARS`] Zeichen gehalten und mit höchstens
//! [`LIVE_MAX_LINES`] Zeilen gezeigt.
//!
//! Ausnahme `root-orchestrator` ([`uncapped_role`], Owner-Entscheidung
//! 2026-11-22): sein Block ist **ungedeckelt** und wächst im Chat mit —
//! alle Einträge, der ganze Live-Schwanz und der ganze Assistententext sind
//! sichtbar. Es bleiben nur Speichergrenzen ([`UNBOUNDED_MAX_ENTRIES`]
//! Einträge, [`UNBOUNDED_LIVE_MAX_BYTES`] Live-Text je Art,
//! [`ASSISTANT_MAX_BYTES`] je Text, [`BLOCK_TEXT_MAX_BYTES`] Text je Block); was darüber
//! hinausfällt, markiert der Block ehrlich als „ältere Einträge im
//! /agent-Detail“. Verschachtelte Blöcke (Sub-Orchestratoren) und alle
//! anderen Kinder behalten ihre kompakten Deckel.
//!
//! # Performance
//! Kein Neuaufbau des Verlaufs pro Ereignis: der Block ist **eine** geteilte
//! Verlaufszelle (`Arc<Mutex<ChildStreamBlock>>`), in die Ereignisse als
//! Deltas geschrieben werden (neuer Eintrag anhängen bzw. vorhandene
//! Werkzeugzelle fortschreiben). Weil der ungedeckelte Block mit dem Lauf
//! wächst, werden die teuren, unveränderlichen Teile zwischengespeichert:
//! das Markdown-Rendering jedes Assistententexts (Schlüssel Breite, Theme,
//! Modus, Sprache) und der umbrochene Live-Schwanz (verworfen bei jedem
//! Delta). Werkzeug-, Gruppen-, Reasoning- und Enkelzellen werden weiter
//! bei jedem Frame frisch gerendert, weil sie von außen (Ctrl+O, Abschluss)
//! bzw. zeitabhängig fortgeschrieben werden; so friert der Cache nichts ein.
//!
//! # Sicherheit
//! Gezeigt wird ausschließlich, was das Kind ohnehin als `TurnEvent` meldet.
//! Argumente, Ergebnisse, Reasoning und Text laufen durch dieselbe
//! Geheimnis-Redaction wie der Export ([`crate::export::redact_text`],
//! [`crate::export::redact_json_value`]) und beim Rendern durch
//! [`crate::sanitize`] (über die wiederverwendeten Zellen). Ein
//! sudo-Passwort taucht nie in Ereignissen auf.
//!
//! # Andere Prozesse
//! Läuft ein Kind in einem anderen Prozess, erreichen seine Turn-Ereignisse
//! den Agenten-Bus nicht; der Block bleibt leer (rendert keine Zeile) und
//! die Agent-Zeile zeigt wie bisher die Zusammenfassung. Kein Fehler.
//!
//! # Reihenfolge
//! Die Agent-Zeile entsteht über den Turn-Kanal der Wurzel, die Ereignisse
//! des Kindes kommen über den Agenten-Bus. Treffen Kind-Ereignisse vor der
//! Agent-Zeile ein, werden sie begrenzt vorgehalten
//! ([`PENDING_MAX_AGENTS`] × [`PENDING_MAX_EVENTS`]) und beim Anlegen des
//! Blocks nachgespielt. Frühe Assistant-/Reasoning-Deltas werden dabei je
//! Stream zusammengeführt, damit ein async gestarteter Agent sein sichtbares
//! `∴`-Reasoning nicht in der Spawn/Attach-Race verliert.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use harw_agent_dsl::roles::AgentRoleId;
use harw_extension_api::{ToolCall, ToolName};
use harw_protocol::events::TurnEvent;
use harw_protocol::items::{ContentPart, ToolCallResult, TurnItem};
use harw_types::{SessionId, ToolCallId};

use crate::export::{redact_json_value, redact_text};
use crate::history_cell::{
    AssistantHistoryCell, HistoryCell, ReasoningHistoryCell, SharedReasoningCell, SharedToolCell,
    SubAgentCell, SubAgentStatus, ToolCell, ToolGroupCell, ToolVerbosity, wrap_plain,
};
use crate::sanitize::sanitize_inline;
use crate::style;

// ─── Konstanten ──────────────────────────────────────────────────────────────

/// Vorgabe für die Zahl sichtbarer Einträge je Block (Deckel).
pub(crate) const DEFAULT_VISIBLE_ENTRIES: usize = 12;

/// Größte Verschachtelungstiefe eines Blocks (1 = Kind der Wurzel). Tiefere
/// Orchestratoren erscheinen nur noch als Zusammenfassungszeile.
pub(crate) const MAX_DEPTH: usize = 4;

/// Obergrenze (Zeichen) des vorgehaltenen Live-Schwanzes (Text/Reasoning).
pub(crate) const LIVE_MAX_CHARS: usize = 2000;

/// Maximale Zahl gezeigter Live-Zeilen je Art.
pub(crate) const LIVE_MAX_LINES: usize = 3;

/// Maximale Zahl gezeigter Zeilen eines Assistententexts im Block.
const ASSISTANT_MAX_LINES: usize = 12;

/// Speichergrenze eines ungedeckelten Blocks: höchstens so viele Einträge;
/// ältere fallen heraus und werden als „ältere Einträge im /agent-Detail“
/// gezählt.
pub(crate) const UNBOUNDED_MAX_ENTRIES: usize = 5000;

/// Speichergrenze (Bytes) je Live-Schwanz (Text bzw. Reasoning) eines
/// ungedeckelten Blocks; älterer Text fällt vorne heraus (Marke `…`).
/// Beim Überschreiten wird auf etwa drei Viertel gekürzt (Hysterese), damit
/// nicht jedes weitere Delta den ganzen Puffer verschiebt.
pub(crate) const UNBOUNDED_LIVE_MAX_BYTES: usize = 256 * 1024;

/// Speichergrenze (Bytes) eines einzelnen Assistententexts im Block; der
/// Rest steht im /agent-Detail (Marke `…`).
pub(crate) const ASSISTANT_MAX_BYTES: usize = 64 * 1024;

/// Speichergrenze (Bytes) aller Assistententexte eines Blocks zusammen;
/// darüber fallen die ältesten Einträge heraus (wie bei
/// [`UNBOUNDED_MAX_ENTRIES`] gezählt).
pub(crate) const BLOCK_TEXT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Höchstens so viele Agenten mit vorgehaltenen (noch nicht zuordenbaren)
/// Ereignissen.
pub(crate) const PENDING_MAX_AGENTS: usize = 16;

/// Höchstens so viele vorgehaltene Ereignisse je Agent.
pub(crate) const PENDING_MAX_EVENTS: usize = 128;

/// Höchstens so viele gemerkte Aufträge aus `ChildSpawned` (für `/agent`).
pub(crate) const SPAWN_TASKS_MAX: usize = 256;

/// Präfix jeder Blockzeile (eingerückt, dezenter Balken).
const BLOCK_PREFIX: &str = "  │ ";

/// Breite von [`BLOCK_PREFIX`] in Spalten.
const BLOCK_PREFIX_WIDTH: u16 = 4;

/// Ob der Live-Block eines direkten Kindes mit dieser Rolle ungedeckelt ist.
///
/// # Beschreibung
/// Gilt genau für `root-orchestrator` (Owner-Entscheidung 2026-11-22: der
/// Root-Orchestrator wächst im Chat vollständig mit). Dieselbe Regel nutzt
/// die virtuelle Live-Zelle im Chat (`app/live_slots.rs`), damit Block und
/// Live-Zelle nie unterschiedlich kürzen.
///
/// # Argumente
/// - `role` (`&str`): Rollenname aus `TurnEvent::ChildSpawned` bzw. dem
///   Agenten-Bus.
pub(crate) fn uncapped_role(role: &str) -> bool {
    role.trim() == harw_registry_defaults::profile::role_names::ROOT_ORCHESTRATOR
}

// ─── Modus ───────────────────────────────────────────────────────────────────

/// Welche Kind-Agenten live im Verlauf streamen (`[tui] child_stream`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ChildStreamMode {
    /// Nur Orchestrator-Kinder (Vorgabe).
    #[default]
    Orchestrators,
    /// Alle Kinder, auch Worker.
    All,
    /// Kein Live-Stream.
    Off,
}

impl ChildStreamMode {
    /// Liest einen Modus aus Nutzereingabe (`/agent stream <modus>`).
    ///
    /// # Rückgabe
    /// `Some(mode)` für `orchestrators`, `all` oder `none` (Groß-/
    /// Kleinschreibung egal; `off` gilt als `none`), sonst `None`.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "orchestrators" | "orchestrator" => Some(Self::Orchestrators),
            "all" => Some(Self::All),
            "none" | "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// Anzeigeform, identisch mit dem Konfigurationswert.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Orchestrators => "orchestrators",
            Self::All => "all",
            Self::Off => "none",
        }
    }

    /// Ob ein Kind mit dieser Einstufung in diesem Modus live streamt.
    ///
    /// # Argumente
    /// - `orchestrator` (`bool`): Rollendefinition ist ein Orchestrator.
    pub(crate) fn admits(self, orchestrator: bool) -> bool {
        match self {
            Self::Orchestrators => orchestrator,
            Self::All => true,
            Self::Off => false,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::Orchestrators => 0,
            Self::All => 1,
            Self::Off => 2,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::All,
            2 => Self::Off,
            _ => Self::Orchestrators,
        }
    }
}

impl From<harw_config::ChildStreamModeToml> for ChildStreamMode {
    fn from(value: harw_config::ChildStreamModeToml) -> Self {
        match value {
            harw_config::ChildStreamModeToml::Orchestrators => Self::Orchestrators,
            harw_config::ChildStreamModeToml::All => Self::All,
            harw_config::ChildStreamModeToml::Off => Self::Off,
        }
    }
}

/// Zwischen Register und allen Blöcken geteilter Modus: ein Umschalten per
/// `/agent stream` wirkt sofort auf die Darstellung jedes Blocks.
#[derive(Debug, Clone)]
struct SharedMode(Arc<AtomicU8>);

impl SharedMode {
    fn new(mode: ChildStreamMode) -> Self {
        Self(Arc::new(AtomicU8::new(mode.to_u8())))
    }

    fn get(&self) -> ChildStreamMode {
        ChildStreamMode::from_u8(self.0.load(Ordering::Relaxed))
    }

    fn set(&self, mode: ChildStreamMode) {
        self.0.store(mode.to_u8(), Ordering::Relaxed);
    }
}

// ─── Orchestrator-Erkennung ──────────────────────────────────────────────────

/// Einstufung von Rollennamen anhand ihrer Agentendefinition.
///
/// # Beschreibung
/// Ein Rollenname (Spezialisierung, z. B. `coding-orchestrator`) gilt als
/// Orchestrator, wenn seine Definition die Organisationsrolle
/// [`AgentRoleId::RootOrchestrator`] oder [`AgentRoleId::ChildOrchestrator`]
/// trägt. Künftige Sub-Orchestratoren werden so ohne Namensliste erkannt.
/// Nur ohne Laufzeit-Roster gilt für unbekannte Namen die alte
/// Konvention `*-orchestrator`.
#[derive(Debug, Clone, Default)]
pub(crate) struct OrchestratorRoles {
    /// Namen mit Orchestrator-Definition.
    orchestrators: HashSet<String>,
    /// Alle Namen mit irgendeiner Definition.
    known: HashSet<String>,
    /// Dieser Lauf kennt die tatsächlich registrierten Spawn-Namen.
    roster_bound: bool,
}

/// Einmal geparste eingebaute Definitionen.
static BUILTIN_ROLES: OnceLock<OrchestratorRoles> = OnceLock::new();

impl OrchestratorRoles {
    /// Einstufung aus den eingebauten Agentendefinitionen
    /// (`harw-registry-defaults/agents/**.toml`).
    ///
    /// # Beschreibung
    /// Parst jede eingebettete Definition einmal (Ergebnis zwischengespeichert)
    /// und merkt Dateiname und Spezialisierung. Eine nicht parsbare Datei wird
    /// übersprungen (die Registry meldet sie ohnehin).
    pub(crate) fn builtin() -> Self {
        BUILTIN_ROLES
            .get_or_init(|| {
                let mut roles = Self::default();
                for (name, source) in harw_registry_defaults::embedded_agents::builtin_agent_toml()
                {
                    let Ok(raw) = harw_agent_dsl::parse::parse_toml(source) else {
                        continue;
                    };
                    roles.insert(name, raw.role);
                    roles.insert(&raw.specialization, raw.role);
                }
                roles
            })
            .clone()
    }

    /// Dieselben Namen und IR-Rollen wie die Laufzeit. Übersprungene
    /// Definitionen dürfen die Anzeige eines registrierten Namens nie ändern.
    pub(crate) fn from_roster(roster: &harw_registry_defaults::AgentRoster) -> Self {
        let mut roles = Self {
            roster_bound: true,
            ..Self::default()
        };
        for entry in roster.entries() {
            roles.insert(&entry.name, entry.role);
        }
        roles
    }

    /// Trägt eine Definition ein (überschreibt eine frühere Einstufung).
    ///
    /// # Argumente
    /// - `name` (`&str`): Rollen-/Spezialisierungsname.
    /// - `role` ([`AgentRoleId`]): Organisationsrolle der Definition.
    pub(crate) fn insert(&mut self, name: &str, role: AgentRoleId) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        self.known.insert(name.to_owned());
        if matches!(
            role,
            AgentRoleId::RootOrchestrator | AgentRoleId::ChildOrchestrator
        ) {
            self.orchestrators.insert(name.to_owned());
        } else {
            self.orchestrators.remove(name);
        }
    }

    /// Ob der Rollenname eines Ereignisses ein Orchestrator ist.
    pub(crate) fn is_orchestrator(&self, role: &str) -> bool {
        let role = role.trim();
        if self.orchestrators.contains(role) {
            return true;
        }
        if self.roster_bound || self.known.contains(role) {
            return false;
        }
        // Notbehelf nur für Rollen ohne jede Definition.
        role.ends_with("-orchestrator")
    }
}

// ─── Handles für Ctrl+O ──────────────────────────────────────────────────────

/// Eine neu entstandene, aufklappbare Zelle eines Kind-Blocks; `app.rs`
/// hängt sie in seine Ctrl+O-Liste.
#[derive(Debug, Clone)]
pub(crate) enum ChildCellHandle {
    /// Einzelne Werkzeugzelle.
    Tool(SharedToolCell),
    /// Lese-Gruppe aufeinanderfolgender `fs.*`-Aufrufe.
    Group(Arc<Mutex<ToolGroupCell>>),
    /// Reasoning-Zelle.
    Reasoning(SharedReasoningCell),
}

// ─── Block ───────────────────────────────────────────────────────────────────

/// Ein Eintrag im Block eines Kindes.
#[derive(Debug)]
enum BlockEntry {
    /// Einzelne Werkzeugzelle.
    Tool(SharedToolCell),
    /// Lese-Gruppe.
    Group(Arc<Mutex<ToolGroupCell>>),
    /// Eingeklappte Reasoning-Zelle (`∴`).
    Reasoning(SharedReasoningCell),
    /// Assistententext (bereits redigiert, samt Render-Cache).
    Assistant(AssistantEntry),
    /// Fehlerhinweis des Kindes (bereits redigiert).
    Notice(String),
    /// Ein Enkel: Zusammenfassungszeile, bei Orchestratoren (bzw. `all`) mit
    /// eigenem, weiter eingerücktem Block.
    Child {
        summary: Arc<Mutex<SubAgentCell>>,
        block: Option<SharedChildBlock>,
    },
}

/// Assistententext eines Blocks mit zwischengespeicherter Darstellung.
///
/// # Beschreibung
/// Der Text ist nach dem Anlegen unveränderlich; nur Breite, Theme, Modus
/// und Sprache bestimmen die Zeilen. Deshalb wird das teure Markdown-
/// Rendering genau einmal je Schlüssel gemacht statt bei jedem Frame.
/// Veränderliche Einträge (Werkzeug-, Gruppen-, Reasoning- und Enkelzellen,
/// die von außen bzw. zeitabhängig fortgeschrieben werden) werden bewusst
/// **nicht** zwischengespeichert.
#[derive(Debug)]
struct AssistantEntry {
    /// Redigierter Text (höchstens [`ASSISTANT_MAX_BYTES`] plus Marke).
    text: String,
    /// Gerenderte Zeilen für (Breite, Theme, ungedeckelt, Sprache).
    cache: RenderCache<(u16, style::Theme, bool, harw_config::UiLanguage)>,
}

impl AssistantEntry {
    /// Legt den Eintrag an und kürzt überlangen Text vorne behaltend.
    fn new(mut text: String) -> Self {
        if text.len() > ASSISTANT_MAX_BYTES {
            let mut cut = ASSISTANT_MAX_BYTES;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            text.push_str("\n\n…");
        }
        Self {
            text,
            cache: RenderCache::default(),
        }
    }
}

/// Zwischenspeicher genau einer Darstellung, gültig für einen Schlüssel.
///
/// # Concurrency
/// Interner `Mutex`, weil `display_lines` nur `&self` bekommt; eine
/// vergiftete Sperre führt nur zum Neurendern (kein Panic).
#[derive(Debug)]
struct RenderCache<K> {
    slot: Mutex<Option<(K, Vec<Line<'static>>)>>,
}

impl<K> Default for RenderCache<K> {
    fn default() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }
}

impl<K: Copy + PartialEq> RenderCache<K> {
    /// Liefert die Zeilen für `key` aus dem Cache oder rendert sie neu.
    fn get_or_render<F>(&self, key: K, render: F) -> Vec<Line<'static>>
    where
        F: FnOnce() -> Vec<Line<'static>>,
    {
        if let Ok(slot) = self.slot.lock()
            && let Some((cached, lines)) = slot.as_ref()
            && *cached == key
        {
            return lines.clone();
        }
        let lines = render();
        if let Ok(mut slot) = self.slot.lock() {
            *slot = Some((key, lines.clone()));
        }
        lines
    }

    /// Verwirft die zwischengespeicherte Darstellung.
    fn clear(&mut self) {
        *self
            .slot
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Ob eine Darstellung zwischengespeichert ist.
    #[cfg(test)]
    fn is_filled(&self) -> bool {
        self.slot.lock().map(|slot| slot.is_some()).unwrap_or(false)
    }
}

/// Schlüssel der Live-Schwanz-Darstellung: innere Breite, Theme,
/// Zeilendeckel. Der Inhalt selbst invalidiert über [`RenderCache::clear`].
type LiveKey = (u16, style::Theme, Option<usize>);

/// Ergebnis der Anwendung eines Ereignisses auf einen Block.
#[derive(Debug, Default)]
struct ApplyOutcome {
    /// Neue, aufklappbare Zellen (Ctrl+O).
    handles: Vec<ChildCellHandle>,
    /// Neue verschachtelte Blöcke (Enkel), nach Session-Kennung.
    new_children: Vec<(String, SharedChildBlock)>,
}

/// Geteilter Live-Block eines Kindes.
pub(crate) type SharedChildBlock = Arc<Mutex<ChildStreamBlock>>;

/// Eingerückter Live-Block unter der Agent-Zeile eines Kindes.
///
/// # Beschreibung
/// Genau eine Instanz je Kind, als geteilte Verlaufszelle direkt hinter der
/// [`SubAgentCell`] eingehängt. Ereignisse des Kindes werden über
/// [`ChildStreamRegistry::apply`] als Deltas eingetragen; ohne Einträge
/// (oder bei abgeschaltetem Stream) rendert der Block keine Zeile.
#[derive(Debug)]
pub(crate) struct ChildStreamBlock {
    /// Session-Kennung des Kindes.
    child_id: String,
    /// Rollendefinition ist ein Orchestrator.
    orchestrator: bool,
    /// Verschachtelungstiefe (1 = Kind der Wurzel).
    depth: usize,
    /// Geteilter Modus (Darstellung wird bei jedem Rendern geprüft).
    mode: SharedMode,
    /// Sichtbare Einträge, älteste vorne.
    entries: VecDeque<BlockEntry>,
    /// Anzahl herausgefallener Einträge („… n frühere Schritte“).
    dropped: usize,
    /// Deckel: höchstens so viele Einträge (im ungedeckelten Modus gilt
    /// stattdessen [`UNBOUNDED_MAX_ENTRIES`]).
    cap: usize,
    /// Ungedeckelter Modus (`root-orchestrator`): keine Anzeige-Deckel, nur
    /// Speichergrenzen.
    unbounded: bool,
    /// Offene Lese-Gruppe, solange erweiterbar.
    open_group: Option<Arc<Mutex<ToolGroupCell>>>,
    /// Offene Werkzeugaufrufe (`call_id` → Zelle) bis zum Abschluss.
    pending_tools: HashMap<ToolCallId, SharedToolCell>,
    /// Laufende Enkel (`child_id` → Zusammenfassungszeile).
    children: HashMap<String, Arc<Mutex<SubAgentCell>>>,
    /// Live gestreamter Text der laufenden Runde (Schwanz).
    live_text: String,
    /// Live gestreamtes Reasoning der laufenden Runde (Schwanz).
    live_reasoning: String,
    /// Vom Live-Text fiel wegen der Speichergrenze vorne etwas heraus.
    live_text_trimmed: bool,
    /// Vom Live-Reasoning fiel wegen der Speichergrenze vorne etwas heraus.
    live_reasoning_trimmed: bool,
    /// Gerenderte Zeilen von `live_text` (bei jeder Änderung verworfen).
    live_text_cache: RenderCache<LiveKey>,
    /// Gerenderte Zeilen von `live_reasoning` (bei jeder Änderung verworfen).
    live_reasoning_cache: RenderCache<LiveKey>,
    /// Summe der Bytes aller gehaltenen Assistententexte.
    text_bytes: usize,
    /// Das Kind ist beendet; weitere Ereignisse werden ignoriert.
    finished: bool,
    /// Locale of this historical block after it finishes.
    language: harw_config::UiLanguage,
}

impl ChildStreamBlock {
    fn new(child_id: &str, orchestrator: bool, depth: usize, mode: SharedMode, cap: usize) -> Self {
        Self {
            child_id: child_id.to_owned(),
            orchestrator,
            depth,
            mode,
            entries: VecDeque::new(),
            dropped: 0,
            cap: cap.max(1),
            unbounded: false,
            open_group: None,
            pending_tools: HashMap::new(),
            children: HashMap::new(),
            live_text: String::new(),
            live_reasoning: String::new(),
            live_text_trimmed: false,
            live_reasoning_trimmed: false,
            live_text_cache: RenderCache::default(),
            live_reasoning_cache: RenderCache::default(),
            text_bytes: 0,
            finished: false,
            language: crate::i18n::current_language(),
        }
    }

    /// Session-Kennung des Kindes.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn child_id(&self) -> &str {
        &self.child_id
    }

    /// Zahl der aktuell gehaltenen Einträge.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Zahl der herausgefallenen Einträge.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn dropped(&self) -> usize {
        self.dropped
    }

    /// Schaltet den ungedeckelten Modus ein bzw. aus.
    ///
    /// # Beschreibung
    /// Ungedeckelt gelten weder der Eintrags-Deckel (`cap`, Vorgabe
    /// [`DEFAULT_VISIBLE_ENTRIES`]) noch [`LIVE_MAX_LINES`],
    /// [`LIVE_MAX_CHARS`] oder [`ASSISTANT_MAX_LINES`]; es bleiben die
    /// Speichergrenzen [`UNBOUNDED_MAX_ENTRIES`] und
    /// [`UNBOUNDED_LIVE_MAX_BYTES`]. Wirkt auf künftig angehängte Einträge
    /// bzw. Deltas und sofort auf die Darstellung; bereits herausgefallene
    /// Einträge kommen nicht zurück. Verschachtelte Blöcke erben den Modus
    /// nicht.
    pub(crate) fn set_unbounded(&mut self, unbounded: bool) {
        self.unbounded = unbounded;
    }

    /// Ob der Block ungedeckelt ist (siehe [`Self::set_unbounded`]).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_unbounded(&self) -> bool {
        self.unbounded
    }

    /// Wirksame Höchstzahl gehaltener Einträge.
    fn entry_limit(&self) -> usize {
        if self.unbounded {
            UNBOUNDED_MAX_ENTRIES
        } else {
            self.cap
        }
    }

    /// Hängt ein Live-Delta an `live_text` bzw. `live_reasoning` an und
    /// hält die (modusabhängige) Grenze ein.
    fn push_live(&mut self, reasoning: bool, text: &str) {
        let unbounded = self.unbounded;
        let (buffer, trimmed, cache) = if reasoning {
            (
                &mut self.live_reasoning,
                &mut self.live_reasoning_trimmed,
                &mut self.live_reasoning_cache,
            )
        } else {
            (
                &mut self.live_text,
                &mut self.live_text_trimmed,
                &mut self.live_text_cache,
            )
        };
        cache.clear();
        if unbounded {
            *trimmed |= push_tail_bytes(buffer, text, UNBOUNDED_LIVE_MAX_BYTES);
        } else {
            push_tail(buffer, text);
        }
    }

    /// Verwirft den Live-Text (samt Kürzungsmarke).
    fn clear_live_text(&mut self) {
        self.live_text.clear();
        self.live_text_trimmed = false;
        self.live_text_cache.clear();
    }

    /// Verwirft das Live-Reasoning (samt Kürzungsmarke).
    fn clear_live_reasoning(&mut self) {
        self.live_reasoning.clear();
        self.live_reasoning_trimmed = false;
        self.live_reasoning_cache.clear();
    }

    /// Ob der Block im aktuellen Modus sichtbar ist.
    fn is_streaming(&self) -> bool {
        self.mode.get().admits(self.orchestrator)
    }

    /// Hängt einen Eintrag an und hält den Deckel sowie
    /// [`BLOCK_TEXT_MAX_BYTES`] ein (der neueste Eintrag bleibt immer).
    fn push_entry(&mut self, entry: BlockEntry) {
        if let BlockEntry::Assistant(assistant) = &entry {
            self.text_bytes = self.text_bytes.saturating_add(assistant.text.len());
        }
        self.entries.push_back(entry);
        let limit = self.entry_limit();
        while self.entries.len() > limit
            || (self.text_bytes > BLOCK_TEXT_MAX_BYTES && self.entries.len() > 1)
        {
            let Some(old) = self.entries.pop_front() else {
                break;
            };
            self.dropped = self.dropped.saturating_add(1);
            if let BlockEntry::Assistant(assistant) = &old {
                self.text_bytes = self.text_bytes.saturating_sub(assistant.text.len());
            }
            let closes_open = match (&old, self.open_group.as_ref()) {
                (BlockEntry::Group(group), Some(open)) => Arc::ptr_eq(group, open),
                _ => false,
            };
            if closes_open {
                self.open_group = None;
            }
        }
    }

    /// Hängt eine Werkzeugzelle an bzw. gruppiert sie wie bei der Wurzel
    /// (`ChatApp::append_tool_cell`).
    fn append_tool(&mut self, tool_name: &str, cell: SharedToolCell, out: &mut ApplyOutcome) {
        if ToolGroupCell::accepts(tool_name) {
            if let Some(group) = self.open_group.clone() {
                if let Ok(mut guard) = group.lock() {
                    guard.push(cell);
                }
                return;
            }
            let group = Arc::new(Mutex::new(ToolGroupCell::new()));
            if let Ok(mut guard) = group.lock() {
                guard.push(cell);
            }
            out.handles.push(ChildCellHandle::Group(Arc::clone(&group)));
            self.push_entry(BlockEntry::Group(Arc::clone(&group)));
            self.open_group = Some(group);
        } else {
            self.open_group = None;
            out.handles.push(ChildCellHandle::Tool(Arc::clone(&cell)));
            self.push_entry(BlockEntry::Tool(cell));
        }
    }

    /// Schreibt die Zusammenfassungszeile eines laufenden Enkels fort.
    fn update_child<F>(&self, child_id: &str, update: F) -> bool
    where
        F: FnOnce(&mut SubAgentCell),
    {
        let Some(cell) = self.children.get(child_id) else {
            return false;
        };
        match cell.lock() {
            Ok(mut guard) => {
                update(&mut guard);
                true
            }
            Err(_) => false,
        }
    }

    /// Markiert das Kind als beendet (Live-Schwanz verworfen, offene
    /// Zuordnungen freigegeben).
    ///
    /// # Rückgabe
    /// `true`, wenn sich Sichtbares änderte (ein Live-Schwanz verschwand).
    fn finish(&mut self) -> bool {
        let had_live = !self.live_text.is_empty() || !self.live_reasoning.is_empty();
        tracing::debug!(child = %self.child_id, "tui.child_stream.finished");
        self.finished = true;
        self.clear_live_text();
        self.clear_live_reasoning();
        // Runde 5 (Integration I): noch laufende Werkzeugzellen des Kindes
        // nicht auf „läuft“ stehen lassen.
        let had_open_tools = !self.pending_tools.is_empty();
        for (_, cell) in self.pending_tools.drain() {
            if let Ok(mut guard) = cell.lock() {
                guard.mark_incomplete_with(crate::i18n::tr_for(
                    self.language,
                    "agents.incomplete",
                    "incomplete (agent ended)",
                ));
            }
        }
        self.children.clear();
        self.open_group = None;
        had_live || had_open_tools
    }

    /// Wendet ein Turn-Ereignis des Kindes als Delta an.
    ///
    /// # Rückgabe
    /// `true`, wenn sich Sichtbares geändert hat (Redraw nötig).
    fn apply(
        &mut self,
        event: &TurnEvent,
        roles: &OrchestratorRoles,
        out: &mut ApplyOutcome,
    ) -> bool {
        if self.finished {
            return false;
        }
        match event {
            TurnEvent::ToolCallRequested {
                call_id,
                tool_name,
                arguments,
                ..
            } => {
                self.clear_live_text();
                if self.pending_tools.contains_key(call_id) {
                    return false;
                }
                let call = ToolCall {
                    id: call_id.clone(),
                    name: ToolName::new(tool_name.clone()),
                    arguments: redact_json_value(arguments),
                };
                let cell: SharedToolCell = Arc::new(Mutex::new(ToolCell::started(&call)));
                self.pending_tools
                    .insert(call_id.clone(), Arc::clone(&cell));
                self.append_tool(tool_name, cell, out);
                true
            }
            TurnEvent::ToolCallCompleted {
                call_id,
                result,
                duration_ms,
                placement,
                ..
            } => {
                let Some(cell) = self.pending_tools.remove(call_id) else {
                    return false;
                };
                let redacted = redact_result(result);
                match cell.lock() {
                    Ok(mut guard) => {
                        // R18 D-D: Ort wie im Hauptverlauf zeigen.
                        guard.complete_at(&redacted, *duration_ms, placement.as_ref());
                        true
                    }
                    Err(_) => false,
                }
            }
            TurnEvent::ItemAdded {
                item: TurnItem::Reasoning(reasoning),
                ..
            } => {
                self.clear_live_reasoning();
                let summary = reasoning.summary_text.join(" ");
                if summary.trim().is_empty() {
                    return true;
                }
                self.open_group = None;
                let shared = ReasoningHistoryCell::new(redact_text(&summary)).into_shared();
                out.handles
                    .push(ChildCellHandle::Reasoning(Arc::clone(&shared)));
                self.push_entry(BlockEntry::Reasoning(shared));
                true
            }
            TurnEvent::ItemAdded {
                item: TurnItem::AssistantMessage(message),
                ..
            } => {
                self.clear_live_text();
                let text = visible_text(&message.content);
                if text.trim().is_empty() {
                    return true;
                }
                self.open_group = None;
                self.push_entry(BlockEntry::Assistant(AssistantEntry::new(redact_text(
                    &text,
                ))));
                true
            }
            TurnEvent::ItemAdded {
                item: TurnItem::BackgroundResult(item),
                ..
            } => {
                if !item.result.is_valid() {
                    return false;
                }
                self.open_group = None;
                self.push_entry(BlockEntry::Notice(redact_text(item.result.body())));
                true
            }
            TurnEvent::ItemAdded {
                item: TurnItem::Error(error),
                ..
            } => {
                self.open_group = None;
                self.push_entry(BlockEntry::Notice(format!(
                    "⚠ {}",
                    redact_text(&error.message)
                )));
                true
            }
            TurnEvent::AssistantDelta { text, .. } => {
                self.push_live(false, text);
                true
            }
            TurnEvent::ReasoningDelta { text, .. } => {
                self.push_live(true, text);
                true
            }
            TurnEvent::ChildSpawned {
                child,
                role,
                question,
                ..
            } => {
                self.open_group = None;
                let child_id = child.as_str().to_owned();
                if self.children.contains_key(&child_id) {
                    return false;
                }
                let summary = Arc::new(Mutex::new(SubAgentCell {
                    language: crate::i18n::current_language(),
                    child_id: child_id.clone(),
                    role: role.clone(),
                    question: question.as_deref().map(redact_text),
                    tool_calls: 0,
                    tokens: 0,
                    status: SubAgentStatus::Running,
                }));
                self.children.insert(child_id.clone(), Arc::clone(&summary));
                let orchestrator = roles.is_orchestrator(role);
                let block =
                    (self.depth < MAX_DEPTH && self.mode.get().admits(orchestrator)).then(|| {
                        Arc::new(Mutex::new(ChildStreamBlock::new(
                            &child_id,
                            orchestrator,
                            self.depth + 1,
                            self.mode.clone(),
                            self.cap,
                        )))
                    });
                if let Some(nested) = &block {
                    out.new_children.push((child_id, Arc::clone(nested)));
                }
                self.push_entry(BlockEntry::Child { summary, block });
                true
            }
            TurnEvent::ChildProgress {
                child,
                tool_calls,
                tokens,
                ..
            } => self.update_child(child.as_str(), |cell| {
                cell.apply_progress(*tool_calls, *tokens);
            }),
            TurnEvent::ChildCompleted {
                child,
                outcome,
                duration_ms,
                ..
            } => {
                let updated = self.update_child(child.as_str(), |cell| {
                    cell.apply_completion(outcome.clone(), *duration_ms);
                });
                self.children.remove(child.as_str());
                updated
            }
            TurnEvent::TurnCompleted { .. }
            | TurnEvent::TurnFailed { .. }
            | TurnEvent::TurnAborted { .. } => {
                let had_live = !self.live_text.is_empty() || !self.live_reasoning.is_empty();
                self.clear_live_text();
                self.clear_live_reasoning();
                had_live
            }
            _ => false,
        }
    }
}

impl HistoryCell for ChildStreamBlock {
    /// Rendert den Block eingerückt (`"  │ "`): ggf. „… n frühere Schritte“,
    /// dann die Einträge (Werkzeug-, Reasoning-, Text-, Enkelzeilen) und
    /// zuletzt den Live-Schwanz. Abgeschaltet oder leer: keine Zeile.
    fn display_lines(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        let language = if self.finished {
            self.language
        } else {
            crate::i18n::current_language()
        };
        crate::i18n::with_language(language, || self.display_lines_scoped(width, theme))
    }
}

impl ChildStreamBlock {
    fn display_lines_scoped(&self, width: u16, theme: style::Theme) -> Vec<Line<'static>> {
        if !self.is_streaming() {
            return Vec::new();
        }
        let inner = width.saturating_sub(BLOCK_PREFIX_WIDTH).max(1);
        let dim = style::dim_style(theme);
        let mut body: Vec<Line<'static>> = Vec::new();
        if self.dropped > 0 {
            let count = self.dropped.to_string();
            let marker = if self.unbounded {
                // Ehrlich: die Anzeige ist vollständig, nur die
                // Speichergrenze schnitt ab; der Rest steht im Agent-Detail.
                crate::i18n::tr_args(
                    "agents.older_in_detail",
                    "… {p0} older entries in /agent detail",
                    &[("p0", &count)],
                )
            } else {
                crate::i18n::tr_args("agents.earlier", "… {p0} earlier steps", &[("p0", &count)])
            };
            body.push(Line::from(Span::styled(marker, dim)));
        }
        for entry in &self.entries {
            body.extend(render_entry(entry, inner, theme, self.unbounded));
        }
        let live_limit = (!self.unbounded).then_some(LIVE_MAX_LINES);
        let live_key = (inner, theme, live_limit);
        if !self.live_reasoning.is_empty() {
            body.extend(self.live_reasoning_cache.get_or_render(live_key, || {
                live_lines(
                    &self.live_reasoning,
                    "∴ ",
                    self.live_reasoning_trimmed,
                    inner,
                    dim,
                    live_limit,
                )
            }));
        }
        if !self.live_text.is_empty() {
            body.extend(self.live_text_cache.get_or_render(live_key, || {
                live_lines(
                    &self.live_text,
                    "● ",
                    self.live_text_trimmed,
                    inner,
                    dim,
                    live_limit,
                )
            }));
        }
        body.into_iter()
            .map(|line| prefix_line(line, dim))
            .collect()
    }
}

/// Rendert einen Block-Eintrag in der inneren Breite.
///
/// # Argumente
/// - `unbounded`: Assistententext ungekürzt (ungedeckelter Block).
fn render_entry(
    entry: &BlockEntry,
    width: u16,
    theme: style::Theme,
    unbounded: bool,
) -> Vec<Line<'static>> {
    match entry {
        BlockEntry::Tool(cell) => match cell.lock() {
            Ok(guard) => guard.display_lines_with(width, theme, ToolVerbosity::Compact),
            Err(_) => poisoned(theme),
        },
        BlockEntry::Group(group) => match group.lock() {
            Ok(guard) => guard.display_lines_with(width, theme, ToolVerbosity::Compact),
            Err(_) => poisoned(theme),
        },
        BlockEntry::Reasoning(cell) => cell.display_lines(width, theme),
        BlockEntry::Assistant(entry) => entry.cache.get_or_render(
            (width, theme, unbounded, crate::i18n::current_language()),
            || render_assistant(&entry.text, width, theme, unbounded),
        ),
        BlockEntry::Notice(text) => wrap_plain(&sanitize_inline(text), width)
            .into_iter()
            .map(|line| line.style(style::warning_style(theme)))
            .collect(),
        BlockEntry::Child { summary, block } => {
            let mut lines = match summary.lock() {
                Ok(guard) => guard.display_lines(width, theme),
                Err(_) => poisoned(theme),
            };
            if let Some(block) = block {
                match block.lock() {
                    Ok(guard) => lines.extend(guard.display_lines(width, theme)),
                    Err(_) => lines.extend(poisoned(theme)),
                }
            }
            lines
        }
    }
}

/// Assistententext wie bei der Wurzel (`» `, Markdown), aber auf
/// [`ASSISTANT_MAX_LINES`] Zeilen gekürzt — außer im ungedeckelten Block
/// (`unbounded`), dort vollständig.
fn render_assistant(
    text: &str,
    width: u16,
    theme: style::Theme,
    unbounded: bool,
) -> Vec<Line<'static>> {
    let cell = AssistantHistoryCell {
        source: text.to_owned(),
    };
    let mut lines = cell.display_lines(width, theme);
    if !unbounded && lines.len() > ASSISTANT_MAX_LINES {
        let hidden = lines.len() - ASSISTANT_MAX_LINES;
        lines.truncate(ASSISTANT_MAX_LINES);
        lines.push(Line::from(Span::styled(
            crate::i18n::tr_args(
                "agents.hidden_lines",
                "  … ({hidden} more lines)",
                &[("hidden", &(hidden).to_string())],
            ),
            style::dim_style(theme),
        )));
    }
    lines
}

/// Letzte (bis zu) `max_lines` umbrochene Zeilen eines Live-Schwanzes.
///
/// # Argumente
/// - `trimmed`: vorne fiel Text heraus (Speichergrenze); der Schwanz beginnt
///   dann mit `…`.
/// - `max_lines`: `Some(n)` zeigt nur die letzten `n` Zeilen
///   ([`LIVE_MAX_LINES`] im kompakten Block), `None` alle.
fn live_lines(
    text: &str,
    marker: &str,
    trimmed: bool,
    width: u16,
    dim: Style,
    max_lines: Option<usize>,
) -> Vec<Line<'static>> {
    let sanitized = sanitize_inline(&redact_text(text));
    let sanitized = if trimmed {
        format!("… {}", sanitized.trim_start())
    } else {
        sanitized
    };
    let lead = marker.chars().count();
    let lead_width = u16::try_from(lead).unwrap_or(u16::MAX);
    let wrapped = wrap_plain(sanitized.trim(), width.saturating_sub(lead_width).max(1));
    let skip = max_lines.map_or(0, |max| wrapped.len().saturating_sub(max));
    wrapped
        .into_iter()
        .skip(skip)
        .enumerate()
        .map(|(index, line)| {
            let content: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            let prefix = if index == 0 {
                marker.to_owned()
            } else {
                " ".repeat(lead)
            };
            Line::styled(format!("{prefix}{content}"), dim)
        })
        .collect()
}

/// Setzt den Block-Präfix vor eine Zeile.
fn prefix_line(line: Line<'static>, dim: Style) -> Line<'static> {
    let mut spans = Vec::with_capacity(line.spans.len() + 1);
    spans.push(Span::styled(BLOCK_PREFIX, dim));
    spans.extend(line.spans);
    Line::from(spans).style(line.style)
}

/// Ersatzzeile für eine vergiftete Sperre (kein Panic).
fn poisoned(theme: style::Theme) -> Vec<Line<'static>> {
    vec![Line::from(Span::styled(
        crate::i18n::tr("agents.unreadable", "⚠ Cell unreadable (poisoned lock)").to_owned(),
        style::warning_style(theme),
    ))]
}

/// Hängt `text` an und kappt auf die letzten [`LIVE_MAX_CHARS`] Zeichen.
fn push_tail(buffer: &mut String, text: &str) {
    buffer.push_str(text);
    let count = buffer.chars().count();
    if count > LIVE_MAX_CHARS {
        *buffer = buffer.chars().skip(count - LIVE_MAX_CHARS).collect();
    }
}

/// Hängt `text` an und hält höchstens `max_bytes` Bytes.
///
/// # Beschreibung
/// Wird die Grenze überschritten, bleiben nur die letzten etwa drei Viertel
/// von `max_bytes` (geschnitten an einer Zeichengrenze). Die Hysterese
/// sorgt dafür, dass ein voller Puffer nicht bei jedem weiteren Delta
/// komplett verschoben wird (sonst O(Puffer) je Delta).
///
/// # Rückgabe
/// `true`, wenn dabei vorne Text herausfiel.
fn push_tail_bytes(buffer: &mut String, text: &str, max_bytes: usize) -> bool {
    buffer.push_str(text);
    if buffer.len() <= max_bytes {
        return false;
    }
    let keep = max_bytes - max_bytes / 4;
    let mut cut = buffer.len() - keep;
    while !buffer.is_char_boundary(cut) {
        cut += 1;
    }
    buffer.drain(..cut);
    true
}

/// Sichtbarer Text einer Assistentennachricht (Bilder als Platzhalter).
fn visible_text(content: &[ContentPart]) -> String {
    let mut visible = String::new();
    for part in content {
        match part {
            ContentPart::Text { text } => visible.push_str(text),
            ContentPart::ImageUrl { .. } | ContentPart::Media { .. } => {
                visible.push_str(crate::i18n::tr("agents.image", "[Image]"))
            }
        }
    }
    visible
}

/// Redigiert ein Werkzeugergebnis wie der Export (auch für die Spur der
/// Agenten-Detailansicht, `agent_monitor.rs`).
pub(crate) fn redact_result(result: &ToolCallResult) -> ToolCallResult {
    match result {
        ToolCallResult::Success { value } => ToolCallResult::success(redact_json_value(value)),
        ToolCallResult::Error { message } => ToolCallResult::error(redact_text(message)),
    }
}

/// Ereignisse, die sich lohnen, bis zum Anlegen des Blocks vorzuhalten.
///
/// Assistant-/Reasoning-Deltas sind ausdrücklich enthalten: seit Agenten
/// async als Jobs starten können, darf deren erster Stream vor der
/// `ChildSpawned`-Verarbeitung der TUI eintreffen. Reine Zähler-/Kontext-
/// Ereignisse bleiben draußen.
fn is_bufferable(event: &TurnEvent) -> bool {
    !matches!(
        event,
        TurnEvent::UsageUpdated { .. }
            | TurnEvent::ContextUpdated { .. }
            | TurnEvent::CompactionApplied { .. }
    )
}

/// Hängt ein Pending-Ereignis begrenzt an. Benachbarte Text-/Reasoning-Deltas
/// desselben Turns werden zusammengeführt, damit Streaming nicht die
/// strukturellen Ereignisse aus dem Pending-Ring verdrängt.
fn push_pending_event(events: &mut VecDeque<TurnEvent>, event: &TurnEvent) {
    match (events.back_mut(), event) {
        (
            Some(TurnEvent::AssistantDelta {
                turn_id: current_turn,
                text: current_text,
            }),
            TurnEvent::AssistantDelta { turn_id, text },
        ) if current_turn == turn_id => {
            push_tail(current_text, text);
            return;
        }
        (
            Some(TurnEvent::ReasoningDelta {
                turn_id: current_turn,
                text: current_text,
            }),
            TurnEvent::ReasoningDelta { turn_id, text },
        ) if current_turn == turn_id => {
            push_tail(current_text, text);
            return;
        }
        _ => {}
    }
    events.push_back(event.clone());
    while events.len() > PENDING_MAX_EVENTS {
        events.pop_front();
    }
}

// ─── Register ────────────────────────────────────────────────────────────────

/// Register aller Live-Blöcke einer [`crate::app::ChatApp`].
///
/// # Beschreibung
/// Ordnet Ereignisse des Agenten-Busses (`AgentEventKind::Turn`) über die
/// Absender-Session dem Block des Kindes zu. Blöcke direkter Kinder der
/// Wurzel legt [`Self::attach_root_child`] an (aufgerufen, sobald die
/// Agent-Zeile entsteht); Blöcke von Enkeln entstehen aus dem
/// `ChildSpawned`-Ereignis ihres Eltern-Blocks. Beim `ChildCompleted` eines
/// Kindes wird dessen Block abgeschlossen und aus der Zuordnung entfernt
/// (die Verlaufszelle bleibt bestehen).
#[derive(Debug)]
pub(crate) struct ChildStreamRegistry {
    /// Geteilter Modus.
    mode: SharedMode,
    /// Orchestrator-Einstufung.
    roles: OrchestratorRoles,
    /// Deckel je Block.
    cap: usize,
    /// Laufende Blöcke nach Session-Kennung.
    blocks: HashMap<String, SharedChildBlock>,
    /// Vorgehaltene Ereignisse noch nicht zuordenbarer Kinder (FIFO).
    pending: VecDeque<(String, VecDeque<TurnEvent>)>,
    /// Neue aufklappbare Zellen seit dem letzten [`Self::take_new_handles`].
    new_handles: Vec<ChildCellHandle>,
    /// Aufträge aus `ChildSpawned` (`child_id`, Auftrag), älteste vorne;
    /// gelesen von der Agentenbaum-Ansicht `/agent`.
    spawn_tasks: VecDeque<(String, String)>,
}

impl Default for ChildStreamRegistry {
    fn default() -> Self {
        Self::new(ChildStreamMode::default(), OrchestratorRoles::builtin())
    }
}

impl ChildStreamRegistry {
    /// Neues Register.
    ///
    /// # Argumente
    /// - `mode` ([`ChildStreamMode`]): Startmodus (`[tui] child_stream`).
    /// - `roles` ([`OrchestratorRoles`]): Orchestrator-Einstufung.
    pub(crate) fn new(mode: ChildStreamMode, roles: OrchestratorRoles) -> Self {
        Self {
            mode: SharedMode::new(mode),
            roles,
            cap: DEFAULT_VISIBLE_ENTRIES,
            blocks: HashMap::new(),
            pending: VecDeque::new(),
            new_handles: Vec::new(),
            spawn_tasks: VecDeque::new(),
        }
    }

    /// Setzt den Deckel (mindestens 1) für künftig angelegte Blöcke.
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn with_cap(mut self, cap: usize) -> Self {
        self.cap = cap.max(1);
        self
    }

    /// Aktueller Modus.
    pub(crate) fn mode(&self) -> ChildStreamMode {
        self.mode.get()
    }

    /// Schaltet den Modus für die Sitzung um (wirkt sofort auf alle Blöcke).
    pub(crate) fn set_mode(&mut self, mode: ChildStreamMode) {
        self.mode.set(mode);
        if mode == ChildStreamMode::Off {
            self.pending.clear();
        }
    }

    /// Zahl der laufenden (zuordenbaren) Blöcke.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Legt den Block eines direkten Kindes der Wurzel an.
    ///
    /// # Beschreibung
    /// Aufgerufen, sobald die Agent-Zeile des Kindes im Verlauf steht; der
    /// Aufrufer hängt den zurückgegebenen Block als geteilte Zelle direkt
    /// dahinter. Vorgehaltene Ereignisse des Kindes werden nachgespielt.
    ///
    /// Ist die Rolle `root-orchestrator` ([`uncapped_role`]), ist der Block
    /// ungedeckelt ([`ChildStreamBlock::set_unbounded`]) — schon bevor die
    /// vorgehaltenen Ereignisse nachgespielt werden, damit früh eingetroffene
    /// Schritte nicht am kompakten Deckel herausfallen.
    ///
    /// # Rückgabe
    /// `Some(block)`, wenn das Kind im aktuellen Modus streamt und noch
    /// keinen Block hat; sonst `None` (dann bleibt es bei der Agent-Zeile).
    pub(crate) fn attach_root_child(
        &mut self,
        child_id: &str,
        role: &str,
    ) -> Option<SharedChildBlock> {
        let orchestrator = self.roles.is_orchestrator(role);
        if !self.mode.get().admits(orchestrator) {
            self.drop_pending(child_id);
            return None;
        }
        if self.blocks.contains_key(child_id) {
            return None;
        }
        let mut fresh =
            ChildStreamBlock::new(child_id, orchestrator, 1, self.mode.clone(), self.cap);
        fresh.set_unbounded(uncapped_role(role));
        let block = Arc::new(Mutex::new(fresh));
        self.blocks.insert(child_id.to_owned(), Arc::clone(&block));
        self.flush_pending(child_id, &block);
        Some(block)
    }

    /// Wendet ein Turn-Ereignis des Agenten-Busses an.
    ///
    /// # Argumente
    /// - `agent` (`&SessionId`): Absender-Session.
    /// - `parent` (`Option<&SessionId>`): deren Eltern-Session (`None` = Wurzel).
    /// - `role` (`&str`): Rollenname des Absenders.
    /// - `event` (`&TurnEvent`): das Ereignis.
    ///
    /// # Rückgabe
    /// `true`, wenn sich ein sichtbarer Block geändert hat.
    pub(crate) fn apply(
        &mut self,
        agent: &SessionId,
        parent: Option<&SessionId>,
        role: &str,
        event: &TurnEvent,
    ) -> bool {
        let agent_id = agent.as_str();
        if let TurnEvent::ChildSpawned {
            child,
            question: Some(question),
            ..
        } = event
        {
            self.remember_task(child.as_str(), question);
        }
        let mut changed = match self.blocks.get(agent_id).cloned() {
            Some(block) => self.apply_to(&block, event),
            None => {
                if parent.is_some() {
                    self.buffer(agent_id, role, event);
                }
                false
            }
        };
        if let TurnEvent::ChildCompleted { child, .. } = event {
            if let Some(block) = self.blocks.remove(child.as_str())
                && let Ok(mut guard) = block.lock()
            {
                changed |= guard.finish();
            }
            self.drop_pending(child.as_str());
        }
        changed
    }

    /// Auftrag eines Kindes aus seinem `ChildSpawned`-Ereignis (bereits
    /// redigiert), falls noch gemerkt.
    pub(crate) fn task_for(&self, child_id: &str) -> Option<String> {
        self.spawn_tasks
            .iter()
            .rev()
            .find(|(id, _)| id == child_id)
            .map(|(_, task)| task.clone())
    }

    /// Merkt den Auftrag eines Kindes (begrenzt auf [`SPAWN_TASKS_MAX`]).
    pub(crate) fn remember_task(&mut self, child_id: &str, question: &str) {
        let question = question.trim();
        if question.is_empty() || self.task_for(child_id).is_some() {
            return;
        }
        self.spawn_tasks
            .push_back((child_id.to_owned(), redact_text(question)));
        while self.spawn_tasks.len() > SPAWN_TASKS_MAX {
            self.spawn_tasks.pop_front();
        }
    }

    /// Entnimmt die seit dem letzten Aufruf neu entstandenen, aufklappbaren
    /// Zellen (für die Ctrl+O-Liste von `app.rs`).
    pub(crate) fn take_new_handles(&mut self) -> Vec<ChildCellHandle> {
        std::mem::take(&mut self.new_handles)
    }

    /// Wendet ein Ereignis auf einen bekannten Block an und registriert
    /// dabei entstandene Enkel-Blöcke.
    fn apply_to(&mut self, block: &SharedChildBlock, event: &TurnEvent) -> bool {
        let mut out = ApplyOutcome::default();
        let changed = match block.lock() {
            Ok(mut guard) => guard.apply(event, &self.roles, &mut out),
            Err(_) => {
                tracing::error!("tui.child_stream.lock_poisoned");
                false
            }
        };
        self.new_handles.extend(out.handles);
        for (child_id, nested) in out.new_children {
            self.blocks.insert(child_id.clone(), Arc::clone(&nested));
            self.flush_pending(&child_id, &nested);
        }
        changed
    }

    /// Hält ein Ereignis eines (noch) unbekannten Kindes vor, sofern dessen
    /// Rolle im aktuellen Modus streamen würde.
    fn buffer(&mut self, agent_id: &str, role: &str, event: &TurnEvent) {
        if !is_bufferable(event) {
            return;
        }
        if !self.mode.get().admits(self.roles.is_orchestrator(role)) {
            return;
        }
        if let Some((_, events)) = self.pending.iter_mut().find(|(id, _)| id == agent_id) {
            push_pending_event(events, event);
            return;
        }
        let mut events = VecDeque::new();
        push_pending_event(&mut events, event);
        self.pending.push_back((agent_id.to_owned(), events));
        while self.pending.len() > PENDING_MAX_AGENTS {
            self.pending.pop_front();
        }
    }

    /// Spielt vorgehaltene Ereignisse in einen frisch angelegten Block nach.
    fn flush_pending(&mut self, child_id: &str, block: &SharedChildBlock) {
        let Some(position) = self.pending.iter().position(|(id, _)| id == child_id) else {
            return;
        };
        let Some((_, events)) = self.pending.remove(position) else {
            return;
        };
        for event in &events {
            self.apply_to(block, event);
        }
    }

    /// Verwirft vorgehaltene Ereignisse eines Kindes.
    fn drop_pending(&mut self, child_id: &str) {
        self.pending.retain(|(id, _)| id != child_id);
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult};
    use harw_protocol::items::{AssistantMessageItem, ReasoningItem};
    use harw_registry_defaults::profile::role_names;
    use harw_types::{ItemId, TurnId};
    use serde_json::json;

    const WIDTH: u16 = 120;

    fn text(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn render(block: &SharedChildBlock) -> TestResult<Vec<Line<'static>>> {
        let guard = block
            .lock()
            .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?;
        Ok(guard.display_lines(WIDTH, style::Theme::Dark))
    }

    fn tool_requested(call_id: &ToolCallId, name: &str, args: serde_json::Value) -> TurnEvent {
        TurnEvent::ToolCallRequested {
            turn_id: TurnId::new(),
            call_id: call_id.clone(),
            tool_name: name.to_owned(),
            arguments: args,
        }
    }

    fn tool_completed(call_id: &ToolCallId, result: ToolCallResult) -> TurnEvent {
        TurnEvent::ToolCallCompleted {
            turn_id: TurnId::new(),
            call_id: call_id.clone(),
            result,
            duration_ms: 7,
            placement: None,
        }
    }

    fn reasoning(summary: &str) -> TurnEvent {
        TurnEvent::ItemAdded {
            turn_id: TurnId::new(),
            item: TurnItem::Reasoning(ReasoningItem {
                id: ItemId::new(),
                summary_text: vec![summary.to_owned()],
                raw_content: Vec::new(),
            }),
        }
    }

    fn assistant(body: &str) -> TurnEvent {
        TurnEvent::ItemAdded {
            turn_id: TurnId::new(),
            item: TurnItem::AssistantMessage(AssistantMessageItem {
                id: ItemId::new(),
                content: vec![ContentPart::Text {
                    text: body.to_owned(),
                }],
                phase: None,
            }),
        }
    }

    fn spawned(child: &SessionId, role: &str) -> TurnEvent {
        TurnEvent::ChildSpawned {
            turn_id: TurnId::new(),
            child: child.clone(),
            role: role.to_owned(),
            question: Some("Teilauftrag".to_owned()),
        }
    }

    fn registry(mode: ChildStreamMode) -> ChildStreamRegistry {
        ChildStreamRegistry::new(mode, OrchestratorRoles::builtin())
    }

    /// Orchestrator-Erkennung über die Rollendefinition, nicht über eine
    /// feste Namensliste.
    #[test]
    fn orchestrators_are_recognised_by_definition() {
        let roles = OrchestratorRoles::builtin();
        assert!(roles.is_orchestrator(role_names::ROOT_ORCHESTRATOR));
        assert!(roles.is_orchestrator(role_names::CODING_ORCHESTRATOR));
        assert!(roles.is_orchestrator(role_names::RESEARCH_ORCHESTRATOR));
        assert!(!roles.is_orchestrator(role_names::EXPLORER));
        assert!(!roles.is_orchestrator(role_names::EXECUTOR));

        // Eine künftige Definition wird allein über ihre Rolle erkannt …
        let mut custom = OrchestratorRoles::default();
        custom.insert("review-lead", AgentRoleId::ChildOrchestrator);
        assert!(custom.is_orchestrator("review-lead"));
        // … und eine Definition schlägt die Namenskonvention.
        custom.insert("fake-orchestrator", AgentRoleId::Worker);
        assert!(!custom.is_orchestrator("fake-orchestrator"));
        // Nur ohne jede Definition greift der Notbehelf.
        assert!(custom.is_orchestrator("unknown-orchestrator"));
    }

    #[test]
    fn stream_roles_use_only_registered_roster_entries() -> TestResult {
        let builtin = harw_registry_defaults::embedded_agents::builtin_agent_irs(
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .map_err(|error| TestError::Unexpected(error.to_string()))?;
        let mut shadow = builtin
            .get(role_names::EXECUTOR)
            .ok_or(TestError::Missing("executor"))?
            .clone();
        shadow.specialization = role_names::CODING_ORCHESTRATOR.to_owned();
        let local = HashMap::from([("shadow".to_owned(), shadow)]);
        let roster = harw_registry_defaults::AgentRoster::build(
            &builtin,
            &local,
            &HashMap::new(),
        )
        .map_err(|error| TestError::Unexpected(error.to_string()))?;
        assert!(!roster.warnings().is_empty());
        let roles = OrchestratorRoles::from_roster(&roster);
        assert!(roles.is_orchestrator(role_names::CODING_ORCHESTRATOR));
        assert!(!roles.is_orchestrator(role_names::EXECUTOR));
        assert!(!roles.is_orchestrator("unregistered-orchestrator"));
        Ok(())
    }

    #[test]
    fn mode_parses_and_admits() {
        assert_eq!(ChildStreamMode::parse(" All "), Some(ChildStreamMode::All));
        assert_eq!(ChildStreamMode::parse("none"), Some(ChildStreamMode::Off));
        assert_eq!(
            ChildStreamMode::parse("orchestrators"),
            Some(ChildStreamMode::Orchestrators)
        );
        assert_eq!(ChildStreamMode::parse("workers"), None);
        assert!(ChildStreamMode::Orchestrators.admits(true));
        assert!(!ChildStreamMode::Orchestrators.admits(false));
        assert!(ChildStreamMode::All.admits(false));
        assert!(!ChildStreamMode::Off.admits(true));
        assert_eq!(
            ChildStreamMode::from(harw_config::ChildStreamModeToml::Off),
            ChildStreamMode::Off
        );
    }

    /// Werkzeug- und Reasoning-Ereignisse eines `root-orchestrator`-Kindes
    /// erzeugen eingerückte Zellen im Block; Ctrl+O-Handles entstehen.
    #[test]
    fn root_orchestrator_tool_and_reasoning_events_render_indented() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators);
        let root = SessionId::from_str("root-uia");
        let orch = SessionId::from_str("child-root-orchestrator-1");
        let block = reg
            .attach_root_child(orch.as_str(), role_names::ROOT_ORCHESTRATOR)
            .ok_or(TestError::Missing("Orchestrator-Block"))?;
        assert!(render(&block)?.is_empty(), "leerer Block rendert nichts");
        {
            let guard = block
                .lock()
                .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?;
            assert_eq!(guard.child_id(), orch.as_str());
        }

        let call = ToolCallId::new();
        assert!(reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &tool_requested(&call, "shell.exec", json!({"cmd": ["cargo", "--version"]}))
        ));
        assert!(reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &tool_completed(
                &call,
                ToolCallResult::success(
                    json!({"exit_code": 0, "stdout": "cargo 1.98.0", "stderr": ""})
                )
            )
        ));
        assert!(reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &reasoning("Ich zerlege den Auftrag in zwei Wellen.")
        ));
        assert!(reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &assistant("Welle 1 läuft.")
        ));

        let lines = render(&block)?;
        assert!(!lines.is_empty());
        for line in &lines {
            let first = line
                .spans
                .first()
                .map(|span| span.content.as_ref())
                .unwrap_or_default();
            assert_eq!(first, BLOCK_PREFIX, "jede Zeile ist eingerückt");
        }
        let rendered = text(&lines);
        assert!(rendered.contains("∴ "), "Reasoning mit ∴: {rendered}");
        assert!(rendered.contains("Welle 1 läuft."), "{rendered}");
        assert_eq!(reg.take_new_handles().len(), 2, "Werkzeug + Reasoning");
        Ok(())
    }

    /// Worker-Kinder der Wurzel bekommen im Vorgabemodus keinen Block, ihre
    /// Ereignisse erzeugen keine Zellen.
    #[test]
    fn worker_children_produce_no_cells() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators);
        let root = SessionId::from_str("root-uia");
        let worker = SessionId::from_str("child-explorer-1");
        assert!(
            reg.attach_root_child(worker.as_str(), role_names::EXPLORER)
                .is_none()
        );
        let call = ToolCallId::new();
        assert!(!reg.apply(
            &worker,
            Some(&root),
            role_names::EXPLORER,
            &tool_requested(&call, "fs.read", json!({"path": "a.rs"}))
        ));
        assert!(reg.take_new_handles().is_empty());
        assert_eq!(reg.block_count(), 0);
        Ok(())
    }

    /// `none` legt keinen Block an und blendet bestehende sofort aus; `all`
    /// streamt auch Worker.
    #[test]
    fn none_and_all_modes_take_effect() -> TestResult {
        let root = SessionId::from_str("root-uia");

        let mut off = registry(ChildStreamMode::Off);
        assert!(
            off.attach_root_child("child-orch", role_names::ROOT_ORCHESTRATOR)
                .is_none()
        );

        let mut all = registry(ChildStreamMode::All);
        let worker = SessionId::from_str("child-explorer-2");
        let block = all
            .attach_root_child(worker.as_str(), role_names::EXPLORER)
            .ok_or(TestError::Missing("Worker-Block bei all"))?;
        let call = ToolCallId::new();
        assert!(all.apply(
            &worker,
            Some(&root),
            role_names::EXPLORER,
            &tool_requested(&call, "fs.read", json!({"path": "a.rs"}))
        ));
        assert!(!render(&block)?.is_empty());

        // Umschalten auf `none` blendet den bestehenden Block sofort aus …
        all.set_mode(ChildStreamMode::Off);
        assert!(render(&block)?.is_empty());
        // … `orchestrators` lässt einen Worker-Block ausgeblendet …
        all.set_mode(ChildStreamMode::Orchestrators);
        assert!(render(&block)?.is_empty());
        // … und `all` zeigt ihn wieder.
        all.set_mode(ChildStreamMode::All);
        assert!(!render(&block)?.is_empty());
        Ok(())
    }

    /// Async-by-default kann das Kind bereits streamen, bevor die Wurzel-
    /// Oberfläche sein `ChildSpawned` verarbeitet. Das frühe Reasoning darf
    /// dabei nicht verschwinden; benachbarte Deltas werden bounded
    /// zusammengeführt und beim Attach sichtbar nachgespielt.
    #[test]
    fn reasoning_stream_before_attach_is_replayed() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators);
        let root = SessionId::from_str("root-uia");
        let orch = SessionId::from_str("child-async-orchestrator");
        let turn = TurnId::new();

        assert!(!reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &TurnEvent::ReasoningDelta {
                turn_id: turn.clone(),
                text: "Ich plane ".to_owned(),
            },
        ));
        assert!(!reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &TurnEvent::ReasoningDelta {
                turn_id: turn,
                text: "Welle 1".to_owned(),
            },
        ));

        let block = reg
            .attach_root_child(orch.as_str(), role_names::ROOT_ORCHESTRATOR)
            .ok_or(TestError::Missing("Orchestrator-Block"))?;
        let rendered = text(&render(&block)?);
        assert!(
            rendered.contains("∴ Ich plane Welle 1"),
            "frühes Reasoning muss nach Attach sichtbar sein: {rendered}"
        );
        Ok(())
    }
    /// Der Deckel hält die Zahl der Einträge; der Rest wird gezählt.
    #[test]
    fn cap_limits_visible_entries() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators).with_cap(3);
        let root = SessionId::from_str("root-uia");
        let orch = SessionId::from_str("child-orch-cap");
        let block = reg
            .attach_root_child(orch.as_str(), role_names::ROOT_ORCHESTRATOR)
            .ok_or(TestError::Missing("Block"))?;
        // root-orchestrator ist ungedeckelt; hier gilt der kompakte Deckel.
        block
            .lock()
            .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?
            .set_unbounded(false);
        for index in 0..10 {
            let call = ToolCallId::new();
            reg.apply(
                &orch,
                Some(&root),
                role_names::ROOT_ORCHESTRATOR,
                &tool_requested(&call, "shell.exec", json!({"cmd": ["echo", index]})),
            );
        }
        {
            let guard = block
                .lock()
                .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?;
            assert_eq!(guard.entry_count(), 3);
            assert_eq!(guard.dropped(), 7);
        }
        let rendered = text(&render(&block)?);
        assert!(rendered.contains("… 7 earlier steps"), "{rendered}");
        Ok(())
    }

    /// Legt einen `root-orchestrator`-Block an; `unbounded` schaltet den
    /// Modus danach explizit (`false` = kompakter Deckel).
    fn root_block(
        reg: &mut ChildStreamRegistry,
        unbounded: bool,
    ) -> TestResult<(SessionId, SessionId, SharedChildBlock)> {
        let root = SessionId::from_str("root-uia");
        let orch = SessionId::from_str("child-orch-unbounded");
        let block = reg
            .attach_root_child(orch.as_str(), role_names::ROOT_ORCHESTRATOR)
            .ok_or(TestError::Missing("Block"))?;
        block
            .lock()
            .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?
            .set_unbounded(unbounded);
        Ok((root, orch, block))
    }

    /// Füllt einen Block mit 40 Werkzeugen, 30 Textzeilen und langem
    /// Live-Reasoning.
    fn fill_block(reg: &mut ChildStreamRegistry, root: &SessionId, orch: &SessionId) {
        for index in 0..40 {
            let call = ToolCallId::new();
            reg.apply(
                orch,
                Some(root),
                role_names::ROOT_ORCHESTRATOR,
                &tool_requested(&call, "shell.exec", json!({"cmd": ["echo", index]})),
            );
        }
        let body = (0..30)
            .map(|index| format!("- zeile {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        reg.apply(
            orch,
            Some(root),
            role_names::ROOT_ORCHESTRATOR,
            &assistant(&body),
        );
        let words = (0..600)
            .map(|index| format!("wort{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        reg.apply(
            orch,
            Some(root),
            role_names::ROOT_ORCHESTRATOR,
            &TurnEvent::ReasoningDelta {
                turn_id: TurnId::new(),
                text: words,
            },
        );
    }

    /// Ein ungedeckelter Block zeigt alle Einträge, den ganzen Text und das
    /// ganze Live-Reasoning ohne Kürzungsmarke.
    #[test]
    fn unbounded_block_renders_everything() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators);
        let (root, orch, block) = root_block(&mut reg, true)?;
        fill_block(&mut reg, &root, &orch);
        {
            let guard = block
                .lock()
                .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?;
            assert!(guard.is_unbounded());
            assert_eq!(guard.entry_count(), 41, "40 Werkzeuge + Text");
            assert_eq!(guard.dropped(), 0);
        }
        let rendered = text(&render(&block)?);
        assert!(!rendered.contains("earlier steps"), "{rendered}");
        assert!(!rendered.contains("older entries"), "{rendered}");
        assert!(!rendered.contains("more lines)"), "{rendered}");
        assert!(rendered.contains("zeile 0"), "{rendered}");
        assert!(rendered.contains("zeile 29"), "{rendered}");
        assert!(rendered.contains("wort0 "), "{rendered}");
        assert!(rendered.contains("wort599"), "{rendered}");
        let live = rendered
            .lines()
            .filter(|line| line.contains("wort"))
            .count();
        assert!(live > LIVE_MAX_LINES, "Live-Reasoning vollständig: {live}");
        Ok(())
    }

    /// Ein normaler Block kürzt weiter auf Eintrags-, Live- und
    /// Textzeilen-Deckel.
    #[test]
    fn capped_block_still_truncates() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators);
        let (root, orch, block) = root_block(&mut reg, false)?;
        fill_block(&mut reg, &root, &orch);
        {
            let guard = block
                .lock()
                .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?;
            assert!(!guard.is_unbounded());
            assert_eq!(guard.entry_count(), DEFAULT_VISIBLE_ENTRIES);
            assert_eq!(guard.dropped(), 41 - DEFAULT_VISIBLE_ENTRIES);
        }
        let rendered = text(&render(&block)?);
        assert!(rendered.contains("earlier steps"), "{rendered}");
        assert!(rendered.contains("more lines)"), "{rendered}");
        assert!(!rendered.contains("zeile 29"), "{rendered}");
        let live = rendered
            .lines()
            .filter(|line| line.contains("wort"))
            .count();
        assert_eq!(live, LIVE_MAX_LINES, "{rendered}");
        Ok(())
    }

    /// Die Speichergrenzen gelten auch ungedeckelt und werden ehrlich
    /// markiert.
    #[test]
    fn unbounded_memory_bounds_are_marked() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators);
        let (_root, _orch, block) = root_block(&mut reg, true)?;
        let mut guard = block
            .lock()
            .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?;
        for index in 0..UNBOUNDED_MAX_ENTRIES + 3 {
            guard.push_entry(BlockEntry::Notice(format!("hinweis {index}")));
        }
        guard.push_live(true, &"x".repeat(UNBOUNDED_LIVE_MAX_BYTES + 10));
        assert_eq!(guard.entry_count(), UNBOUNDED_MAX_ENTRIES);
        assert_eq!(guard.dropped(), 3);
        assert!(guard.live_reasoning.len() <= UNBOUNDED_LIVE_MAX_BYTES);
        assert!(guard.live_reasoning.len() >= UNBOUNDED_LIVE_MAX_BYTES / 2);
        assert!(guard.live_reasoning_trimmed);
        let rendered = text(&guard.display_lines(WIDTH, style::Theme::Dark));
        assert!(
            rendered.contains("… 3 older entries in /agent detail"),
            "{}",
            rendered.lines().next().unwrap_or_default()
        );
        assert!(!rendered.contains("hinweis 2\n"), "ältester fiel heraus");
        assert!(rendered.contains(&format!("hinweis {}", UNBOUNDED_MAX_ENTRIES + 2)));
        assert!(rendered.contains("∴ …"), "Live-Kürzungsmarke");
        Ok(())
    }

    /// Der Render-Cache friert nichts ein: ein neues Ereignis, eine von
    /// außen geänderte Werkzeugzelle und eine andere Breite erscheinen
    /// sofort, während der Assistententext zwischengespeichert ist.
    #[test]
    fn cached_block_still_updates_after_event_and_tool_change() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators);
        let (root, orch, block) = root_block(&mut reg, true)?;
        let apply = |reg: &mut ChildStreamRegistry, event: &TurnEvent| {
            reg.apply(&orch, Some(&root), role_names::ROOT_ORCHESTRATOR, event)
        };
        let body = "erste antwort mit einigen woertern ".repeat(8);
        apply(&mut reg, &assistant(&body));
        let call = ToolCallId::new();
        apply(
            &mut reg,
            &tool_requested(&call, "shell.exec", json!({"cmd": ["ls"]})),
        );
        let cell = match reg.take_new_handles().pop() {
            Some(ChildCellHandle::Tool(cell)) => cell,
            other => {
                return Err(TestError::Unexpected(format!(
                    "Werkzeug-Handle erwartet: {other:?}"
                )));
            }
        };
        let first = render(&block)?;
        let again = render(&block)?;
        assert_eq!(text(&first), text(&again), "Cache liefert dieselben Zeilen");
        {
            let guard = block
                .lock()
                .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?;
            match guard.entries.front() {
                Some(BlockEntry::Assistant(entry)) => {
                    assert!(
                        entry.cache.is_filled(),
                        "Assistententext zwischengespeichert"
                    );
                }
                other => {
                    return Err(TestError::Unexpected(format!(
                        "Assistenteneintrag erwartet: {other:?}"
                    )));
                }
            }
        }

        apply(&mut reg, &reasoning("neuer gedanke"));
        let after_event = text(&render(&block)?);
        assert!(after_event.contains("neuer gedanke"), "{after_event}");

        let before_tool = after_event;
        cell.lock()
            .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?
            .complete_at(&ToolCallResult::error("verweigert"), 5, None);
        let after_tool = text(&render(&block)?);
        assert_ne!(before_tool, after_tool, "Werkzeugzelle frisch gerendert");

        apply(
            &mut reg,
            &TurnEvent::AssistantDelta {
                turn_id: TurnId::new(),
                text: "live eins".to_owned(),
            },
        );
        assert!(text(&render(&block)?).contains("● live eins"));
        apply(
            &mut reg,
            &TurnEvent::AssistantDelta {
                turn_id: TurnId::new(),
                text: " zwei".to_owned(),
            },
        );
        assert!(text(&render(&block)?).contains("● live eins zwei"));

        let guard = block
            .lock()
            .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?;
        let wide = guard.display_lines(WIDTH, style::Theme::Dark).len();
        let narrow = guard.display_lines(30, style::Theme::Dark).len();
        assert!(
            narrow > wide,
            "andere Breite rendert neu: {narrow} > {wide}"
        );
        Ok(())
    }

    /// Assistententexte sind je Eintrag und je Block in Bytes begrenzt;
    /// herausgefallene Einträge werden gezählt.
    #[test]
    fn assistant_text_memory_is_bounded() -> TestResult {
        let long = AssistantEntry::new("ä".repeat(ASSISTANT_MAX_BYTES));
        assert!(long.text.len() <= ASSISTANT_MAX_BYTES + "\n\n…".len());
        assert!(long.text.ends_with('…'));

        let mut reg = registry(ChildStreamMode::Orchestrators);
        let (_root, _orch, block) = root_block(&mut reg, true)?;
        let mut guard = block
            .lock()
            .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?;
        let per_block = BLOCK_TEXT_MAX_BYTES / ASSISTANT_MAX_BYTES;
        for _ in 0..per_block + 2 {
            guard.push_entry(BlockEntry::Assistant(AssistantEntry::new(
                "a".repeat(ASSISTANT_MAX_BYTES),
            )));
        }
        assert!(guard.text_bytes <= BLOCK_TEXT_MAX_BYTES);
        assert_eq!(guard.entry_count(), per_block);
        assert_eq!(guard.dropped(), 2);
        Ok(())
    }

    /// `push_tail_bytes` kürzt mit Hysterese auf etwa drei Viertel und
    /// schneidet nie mitten in einem Zeichen.
    #[test]
    fn tail_bytes_trim_with_hysteresis_at_char_boundary() {
        let mut buffer = String::new();
        assert!(!push_tail_bytes(&mut buffer, &"ö".repeat(50), 100));
        assert!(push_tail_bytes(&mut buffer, "ö", 100));
        assert!(buffer.len() <= 75, "{}", buffer.len());
        assert!(buffer.len() >= 74, "{}", buffer.len());
        assert!(buffer.chars().all(|c| c == 'ö'));
        let trimmed_len = buffer.len();
        assert!(!push_tail_bytes(&mut buffer, "öö", 100), "Hysterese");
        assert_eq!(buffer.len(), trimmed_len + 4);
    }

    /// Enkel-Worker erscheinen im Block nur als Zusammenfassungszeile; ihre
    /// eigenen Werkzeugaufrufe erzeugen keine Zellen.
    #[test]
    fn grandchild_workers_are_summarised() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators);
        let root = SessionId::from_str("root-uia");
        let orch = SessionId::from_str("child-orch-g");
        let worker = SessionId::from_str("grandchild-executor-1");
        let block = reg
            .attach_root_child(orch.as_str(), role_names::ROOT_ORCHESTRATOR)
            .ok_or(TestError::Missing("Block"))?;
        assert!(reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &spawned(&worker, role_names::EXECUTOR)
        ));
        assert!(reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &TurnEvent::ChildProgress {
                turn_id: TurnId::new(),
                child: worker.clone(),
                tool_calls: 4,
                tokens: 900,
            }
        ));
        let call = ToolCallId::new();
        assert!(!reg.apply(
            &worker,
            Some(&orch),
            role_names::EXECUTOR,
            &tool_requested(&call, "fs.write", json!({"path": "x.rs"}))
        ));
        let lines = render(&block)?;
        assert_eq!(lines.len(), 1, "genau eine Zusammenfassungszeile");
        let rendered = text(&lines);
        assert!(rendered.contains(role_names::EXECUTOR), "{rendered}");
        assert!(rendered.contains("4 tools · 900 tokens"), "{rendered}");
        assert_eq!(reg.take_new_handles().len(), 0);
        Ok(())
    }

    /// Verschachtelung root → Sub-Orchestrator → Worker: der Sub-Orchestrator
    /// bekommt einen eigenen, weiter eingerückten Live-Block; sein Worker
    /// bleibt eine Zusammenfassungszeile.
    #[test]
    fn nested_sub_orchestrator_gets_its_own_block() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators);
        let uia = SessionId::from_str("root-uia");
        let root_orch = SessionId::from_str("child-root-orch");
        let coding = SessionId::from_str("grandchild-coding-orch");
        let worker = SessionId::from_str("greatgrandchild-executor");
        let block = reg
            .attach_root_child(root_orch.as_str(), role_names::ROOT_ORCHESTRATOR)
            .ok_or(TestError::Missing("Block"))?;

        reg.apply(
            &root_orch,
            Some(&uia),
            role_names::ROOT_ORCHESTRATOR,
            &spawned(&coding, role_names::CODING_ORCHESTRATOR),
        );
        assert_eq!(reg.block_count(), 2, "Sub-Orchestrator-Block registriert");

        let call = ToolCallId::new();
        assert!(reg.apply(
            &coding,
            Some(&root_orch),
            role_names::CODING_ORCHESTRATOR,
            &tool_requested(&call, "shell.exec", json!({"cmd": ["git", "status"]}))
        ));
        assert!(reg.apply(
            &coding,
            Some(&root_orch),
            role_names::CODING_ORCHESTRATOR,
            &reasoning("Welle A an den executor.")
        ));
        reg.apply(
            &coding,
            Some(&root_orch),
            role_names::CODING_ORCHESTRATOR,
            &spawned(&worker, role_names::EXECUTOR),
        );
        assert_eq!(reg.block_count(), 2, "Worker bekommt keinen Block");
        let worker_call = ToolCallId::new();
        assert!(!reg.apply(
            &worker,
            Some(&coding),
            role_names::EXECUTOR,
            &tool_requested(&worker_call, "fs.write", json!({"path": "y.rs"}))
        ));

        let lines = render(&block)?;
        // Zeile 0: Agent-Zeile des Sub-Orchestrators (einfach eingerückt).
        // Danach seine Blockzeilen (doppelt eingerückt).
        let doubly = lines
            .iter()
            .filter(|line| {
                line.spans.len() >= 2
                    && line.spans[0].content.as_ref() == BLOCK_PREFIX
                    && line.spans[1].content.as_ref() == BLOCK_PREFIX
            })
            .count();
        assert!(doubly >= 3, "Werkzeug, Reasoning, Worker-Zeile: {doubly}");
        let rendered = text(&lines);
        assert!(
            rendered.contains(role_names::CODING_ORCHESTRATOR),
            "{rendered}"
        );
        assert!(rendered.contains("∴ "), "{rendered}");
        assert!(rendered.contains(role_names::EXECUTOR), "{rendered}");
        assert!(
            !rendered.contains("y.rs"),
            "Worker-Werkzeug bleibt verborgen"
        );
        assert_eq!(reg.take_new_handles().len(), 2);

        // Abschluss des Sub-Orchestrators entfernt dessen Zuordnung.
        reg.apply(
            &root_orch,
            Some(&uia),
            role_names::ROOT_ORCHESTRATOR,
            &TurnEvent::ChildCompleted {
                turn_id: TurnId::new(),
                child: coding.clone(),
                outcome: "completed".to_owned(),
                duration_ms: 10,
            },
        );
        assert_eq!(reg.block_count(), 1);
        Ok(())
    }

    /// Kein Neuaufbau: ein Abschluss schreibt dieselbe Werkzeugzelle fort,
    /// neue Ereignisse hängen nur an; vorhandene Einträge bleiben dieselben
    /// Instanzen.
    #[test]
    fn events_append_deltas_without_rebuild() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators);
        let root = SessionId::from_str("root-uia");
        let orch = SessionId::from_str("child-orch-delta");
        let block = reg
            .attach_root_child(orch.as_str(), role_names::ROOT_ORCHESTRATOR)
            .ok_or(TestError::Missing("Block"))?;
        let call = ToolCallId::new();
        reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &tool_requested(&call, "shell.exec", json!({"cmd": ["ls"]})),
        );
        let first = match reg.take_new_handles().pop() {
            Some(ChildCellHandle::Tool(cell)) => cell,
            other => {
                return Err(TestError::Unexpected(format!(
                    "Werkzeug-Handle erwartet: {other:?}"
                )));
            }
        };
        reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &tool_completed(&call, ToolCallResult::error("nicht erlaubt")),
        );
        reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &TurnEvent::AssistantDelta {
                turn_id: TurnId::new(),
                text: "Zwischen".to_owned(),
            },
        );
        reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &TurnEvent::AssistantDelta {
                turn_id: TurnId::new(),
                text: "stand".to_owned(),
            },
        );
        let guard = block
            .lock()
            .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?;
        assert_eq!(guard.entry_count(), 1, "Abschluss legt keinen Eintrag an");
        match guard.entries.front() {
            Some(BlockEntry::Tool(cell)) => {
                assert!(Arc::ptr_eq(cell, &first), "dieselbe Zellinstanz");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "Werkzeugeintrag erwartet: {other:?}"
                )));
            }
        }
        assert_eq!(guard.live_text, "Zwischenstand", "Deltas angehängt");
        let rendered = text(&guard.display_lines(WIDTH, style::Theme::Dark));
        assert!(rendered.contains("● Zwischenstand"), "{rendered}");
        Ok(())
    }

    /// Der Auftrag aus `ChildSpawned` bleibt für `/agent` abrufbar, auch für
    /// Kinder ohne Live-Block.
    #[test]
    fn spawn_task_is_remembered_for_agent_view() {
        let mut reg = registry(ChildStreamMode::Off);
        let root = SessionId::from_str("root-uia");
        let child = SessionId::from_str("child-explorer-t");
        reg.apply(
            &root,
            None,
            "assistant-ui",
            &spawned(&child, role_names::EXPLORER),
        );
        assert_eq!(reg.task_for(child.as_str()).as_deref(), Some("Teilauftrag"));
        assert_eq!(reg.task_for("unbekannt"), None);
    }

    /// Ereignisse, die vor der Agent-Zeile eintreffen, werden nachgespielt;
    /// Geheimnisse in Argumenten werden redigiert.
    #[test]
    fn early_events_are_replayed_and_secrets_redacted() -> TestResult {
        let mut reg = registry(ChildStreamMode::Orchestrators);
        let root = SessionId::from_str("root-uia");
        let orch = SessionId::from_str("child-orch-early");
        let call = ToolCallId::new();
        assert!(!reg.apply(
            &orch,
            Some(&root),
            role_names::ROOT_ORCHESTRATOR,
            &tool_requested(
                &call,
                "web.fetch",
                json!({"url": "https://example.test", "api_key": "sk-geheim-123"})
            )
        ));
        let block = reg
            .attach_root_child(orch.as_str(), role_names::ROOT_ORCHESTRATOR)
            .ok_or(TestError::Missing("Block"))?;
        let guard = block
            .lock()
            .map_err(|_| TestError::Unexpected("Sperre vergiftet".into()))?;
        assert_eq!(
            guard.entry_count(),
            1,
            "vorgehaltenes Ereignis nachgespielt"
        );
        let rendered = format!(
            "{:?}",
            guard.entries.front().ok_or(TestError::Missing("Eintrag"))?
        );
        assert!(!rendered.contains("sk-geheim-123"), "{rendered}");
        Ok(())
    }
    #[test]
    fn live_block_chrome_refreshes_and_finished_block_keeps_creation_locale() {
        use crate::i18n::{tr_args_for, with_language};
        use harw_config::UiLanguage;
        let mut block = with_language(UiLanguage::German, || {
            ChildStreamBlock::new("child", true, 1, SharedMode::new(ChildStreamMode::All), 2)
        });
        block.dropped = 7;
        for language in UiLanguage::ALL {
            let shown = with_language(language, || {
                text(&block.display_lines(WIDTH, style::Theme::Dark))
            });
            assert!(shown.contains(&tr_args_for(
                language,
                "agents.earlier",
                "… {p0} earlier steps",
                &[("p0", "7")]
            )));
        }
        block.finish();
        let expected = tr_args_for(
            UiLanguage::German,
            "agents.earlier",
            "… {p0} earlier steps",
            &[("p0", "7")],
        );
        for language in UiLanguage::ALL {
            let shown = with_language(language, || {
                text(&block.display_lines(WIDTH, style::Theme::Dark))
            });
            assert!(shown.contains(&expected));
            assert_eq!(block.dropped, 7);
        }
    }
}
