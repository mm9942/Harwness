//! `StateStore` — die Persistenz-Naht des Core.
//!
//! Analog zu codex' `StateDbHandle`: der Core kennt **nie** eine konkrete
//! Datenbank, sondern nur diesen Trait. v1 liefert eine in-memory-Impl und
//! einen dauerhaften Adapter über [`TranscriptStore`]; SQLite/S3 kommen später
//! als weitere Impls hinter derselben Schnittstelle.
//!
//! # Verantwortung (W4a/A-SESS)
//! - **Verlauf:** `save_turn`/`save_history`/`load_history`. Beide
//!   mitgelieferten Impls reparieren beim Laden offene Tool-Calls ohne
//!   Ergebnis ([`repair_open_tool_calls`], F-150): ein Absturz zwischen dem
//!   Persistieren eines `ToolCall` und seinem `ToolResult` macht eine Session
//!   sonst bei jedem Resume unbrauchbar, weil Provider einen solchen Verlauf
//!   ablehnen.
//! - **Sitzungszustand:** `save_session_state`/`load_session_state` tragen
//!   Modus, Token-Nutzung und Aktivierung ([`SessionStateSnapshot`], F-157).
//!   Beide Trait-Methoden haben Defaults (kein Zustand), damit bestehende
//!   Test-Impls weiter kompilieren.
//! - **Sequenzvergabe:** [`TranscriptStateStore`] hält je Session ein eigenes
//!   Schloss statt einer globalen Sperre über den fsync (F-159) und führt die
//!   blockierende Datei-I/O über `tokio::task::spawn_blocking` aus, sofern eine
//!   Tokio-Runtime läuft.
//!
//! # Nebenläufigkeit
//! Alle Typen sind `Send + Sync`. Parallele Schreibzugriffe auf **dieselbe**
//! Session serialisieren sich über deren Sequenz-Schloss (keine doppelt
//! vergebene Sequenznummer, kein Verschränken paralleler Turns innerhalb eines
//! Datensatzes); verschiedene Sessions schreiben parallel.
//!
//! # Fehler
//! [`StateStoreError`] — die Variantenmenge ist bewusst unverändert, weil
//! `turn_loop::state_store_error` sie erschöpfend abbildet.
//!
//! # Beispiel
//! ```rust,no_run
//! use harw_core::state_store::{InMemoryStateStore, StateStore};
//! use harw_types::SessionId;
//! # async fn demo() {
//! let store = InMemoryStateStore::new();
//! let history = store.load_history(&SessionId::new()).await;
//! # let _ = history;
//! # }
//! ```

use crate::activation::{SessionActivation, ToolProfile};
use crate::history::ConversationHistory;
use crate::mode::InteractionMode;
use harw_extension_api::ExtFuture;
use harw_protocol::AgentOrchestrationEvent;
use harw_protocol::items::{ResultTrust, ToolCallResult, ToolResultItem, TurnItem};
use harw_session_store::title_seed::{self, TitleSeedLocation};
use harw_session_store::{RecordKind, SessionPurpose, SessionStoreError, TranscriptStore};
use harw_tools::ToolName;
use harw_types::background_result::BackgroundSource;
use harw_types::{ContentDigest, ItemId, SessionId, ThreadRef, TokenUsage, ToolCallId, TurnId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Errors returned by a [`StateStore`] operation.
///
/// The trait deliberately owns this boundary instead of exposing a concrete
/// backend error.  In-memory storage currently only produces
/// [`StateStoreError::PoisonedMutex`]; durable implementations can preserve
/// their typed backend error through [`StateStoreError::SessionStore`].
#[derive(Debug)]
pub enum StateStoreError {
    /// The store's mutex was poisoned by a panic while it was locked.
    ///
    /// Also reported when the blocking I/O task of [`TranscriptStateStore`]
    /// panicked or was cancelled by a runtime shutdown: in both cases the
    /// per-session state may be inconsistent, exactly as with a poisoned lock.
    PoisonedMutex { operation: &'static str },

    /// A `harw-session-store` backend could not complete an operation.
    SessionStore(harw_session_store::SessionStoreError),

    /// The persisted transcript has exhausted the sequence-number space.
    SequenceExhausted { session: SessionId },
}

impl fmt::Display for StateStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PoisonedMutex { operation } => {
                write!(formatter, "state store mutex poisoned during {operation}")
            }
            Self::SessionStore(error) => write!(formatter, "session store error: {error}"),
            Self::SequenceExhausted { session } => {
                write!(
                    formatter,
                    "transcript sequence exhausted for session {}",
                    session.as_str()
                )
            }
        }
    }
}

impl std::error::Error for StateStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PoisonedMutex { .. } => None,
            Self::SessionStore(error) => Some(error),
            Self::SequenceExhausted { .. } => None,
        }
    }
}

impl From<harw_session_store::SessionStoreError> for StateStoreError {
    fn from(error: harw_session_store::SessionStoreError) -> Self {
        Self::SessionStore(error)
    }
}

/// Result type used by the state-store boundary.
pub type StateStoreResult<T> = Result<T, StateStoreError>;

fn lock_state<'a, T>(
    mutex: &'a Mutex<T>,
    operation: &'static str,
) -> StateStoreResult<MutexGuard<'a, T>> {
    mutex
        .lock()
        .map_err(|_| StateStoreError::PoisonedMutex { operation })
}

// ---------------------------------------------------------------------------
// Sitzungszustand (F-157)
// ---------------------------------------------------------------------------

/// Aktuelle Version des persistierten [`SessionStateSnapshot`].
pub const SESSION_STATE_VERSION: u32 = 1;

// Diskriminator im Payload eines `RecordKind::Lifecycle`-Datensatzes; andere
// Lifecycle-Schreiber (Gateway, Pairing) nutzen `{"event": …}` und werden
// dadurch nie als Sitzungszustand gelesen.
const SESSION_STATE_RECORD_KIND: &str = "core_session_state";

/// Persistierbare Form eines [`ToolProfile`].
///
/// # Description
/// `ToolProfile` selbst trägt kein `serde` (liegt außerhalb dieses Moduls);
/// diese Spiegelung hält die Wire-Form stabil (`snake_case`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistedToolProfile {
    /// Entspricht [`ToolProfile::Minimal`].
    Minimal,
    /// Entspricht [`ToolProfile::Coding`].
    Coding,
    /// Entspricht [`ToolProfile::Full`].
    Full,
}

impl From<ToolProfile> for PersistedToolProfile {
    fn from(profile: ToolProfile) -> Self {
        match profile {
            ToolProfile::Minimal => Self::Minimal,
            ToolProfile::Coding => Self::Coding,
            ToolProfile::Full => Self::Full,
        }
    }
}

impl From<PersistedToolProfile> for ToolProfile {
    fn from(profile: PersistedToolProfile) -> Self {
        match profile {
            PersistedToolProfile::Minimal => Self::Minimal,
            PersistedToolProfile::Coding => Self::Coding,
            PersistedToolProfile::Full => Self::Full,
        }
    }
}

/// Persistierbare Sicht auf eine [`SessionActivation`], abgetastet über eine
/// endliche Menge von Werkzeugnamen.
///
/// # Description
/// `SessionActivation` legt ihre Override-Mengen nicht offen. Der Snapshot
/// hält deshalb das Profil plus, für jeden abgetasteten Namen (in der Praxis:
/// jedes im Registry registrierte Werkzeug), ob er sichtbar war. Für jeden
/// abgetasteten Namen liefert [`Self::to_activation`] exakt dieselbe
/// Sichtbarkeit wie das Original; für nicht abgetastete Namen gilt das Profil.
///
/// **Nicht erfasst:** deaktivierte Instructions-/Context-Labels (nicht
/// aufzählbar über die öffentliche API; heute ohne Produktionsaufrufer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivationSnapshot {
    /// Grobprofil der Aktivierung.
    pub profile: PersistedToolProfile,
    /// Abgetastete Namen, die sichtbar waren.
    pub enabled_tools: BTreeSet<String>,
    /// Abgetastete Namen, die verborgen waren.
    pub disabled_tools: BTreeSet<String>,
}

impl ActivationSnapshot {
    /// Tastet `activation` über `tool_names` ab.
    ///
    /// # Arguments
    /// - `activation` (`&SessionActivation`): die abzubildende Aktivierung.
    /// - `tool_names` (`I: IntoIterator<Item = &str>`): die abzutastenden Namen.
    ///
    /// # Returns
    /// Den Snapshot; jeder Name landet in genau einer der beiden Mengen.
    ///
    /// # Concurrency
    /// Rein, allokiert nur den Snapshot.
    #[must_use]
    pub fn capture<'n, I>(activation: &SessionActivation, tool_names: I) -> Self
    where
        I: IntoIterator<Item = &'n str>,
    {
        let mut enabled_tools = BTreeSet::new();
        let mut disabled_tools = BTreeSet::new();
        for name in tool_names {
            if activation.is_tool_enabled(&ToolName::new(name)) {
                enabled_tools.insert(name.to_owned());
            } else {
                disabled_tools.insert(name.to_owned());
            }
        }
        Self {
            profile: activation.profile().into(),
            enabled_tools,
            disabled_tools,
        }
    }

    /// Baut die abgebildete [`SessionActivation`] wieder auf.
    ///
    /// # Description
    /// Profil plus explizite `enable_tool`/`disable_tool`-Overrides je
    /// abgetastetem Namen. Das Ergebnis ist **keine** Autorität für sich: ein
    /// Aufrufer schneidet es immer mit der aktuellen Basis
    /// (siehe `AgentSession::restore_state`).
    ///
    /// # Returns
    /// Eine frische `SessionActivation`.
    #[must_use]
    pub fn to_activation(&self) -> SessionActivation {
        let mut activation = SessionActivation::new(self.profile.into());
        for name in &self.enabled_tools {
            activation.enable_tool(ToolName::new(name.as_str()));
        }
        for name in &self.disabled_tools {
            activation.disable_tool(ToolName::new(name.as_str()));
        }
        activation
    }
}

/// Der über den Verlauf hinaus persistierte Zustand einer Session (F-157).
///
/// # Description
/// Wird von `AgentSession::state_snapshot` erzeugt und von
/// `AgentSession::restore_state` angewandt. Die Basis-Aktivierung wird beim
/// Laden **nie erweitert**: geladene Werte werden ausschließlich mit der
/// aktuellen Basis geschnitten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionStateSnapshot {
    /// Formatversion, aktuell [`SESSION_STATE_VERSION`].
    pub version: u32,
    /// Interaktionsmodus zum Zeitpunkt des Snapshots.
    pub mode: InteractionMode,
    /// Aufsummierte Token-Nutzung der Session.
    pub total_usage: TokenUsage,
    /// Digest der Agent-IR, unter der die Basis entstand (`None`: keine IR).
    pub executable_snapshot_id: Option<String>,
    /// Basis-Aktivierung (vor dem Modus-Schnitt).
    pub base_activation: ActivationSnapshot,
    /// Wirksame Aktivierung inklusive Laufzeit-Overrides.
    pub activation: ActivationSnapshot,
}

/// Eine einzelne Token-Nutzungsrunde (ein Turn), zur Persistenz über
/// [`StateStore::record_usage`].
///
/// # Description
/// Getrennt von [`SessionStateSnapshot::total_usage`] (dem laufenden
/// Akkumulator): dieser Typ trägt die Nutzung **einer** Runde samt
/// Provider/Modell/Cache-Strategie, für Auswertung pro Runde statt nur
/// kumuliert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRound {
    /// Fortlaufende Runden-Nummer innerhalb der Session.
    pub round: u32,
    /// ID des Providers, der diese Runde bediente (falls bekannt).
    pub provider_id: Option<String>,
    /// ID des Modells, das diese Runde bediente (falls bekannt).
    pub model_id: Option<String>,
    /// Token-Nutzung dieser Runde.
    pub usage: TokenUsage,
    /// Label der verwendeten Prompt-Cache-Strategie (falls bekannt).
    pub cache_strategy: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionStateRecord {
    kind: String,
    state: SessionStateSnapshot,
}

fn session_state_payload(state: &SessionStateSnapshot) -> StateStoreResult<serde_json::Value> {
    serde_json::to_value(SessionStateRecord {
        kind: SESSION_STATE_RECORD_KIND.to_owned(),
        state: state.clone(),
    })
    .map_err(|error| harw_session_store::SessionStoreError::from(error).into())
}

fn is_session_state_payload(payload: &serde_json::Value) -> bool {
    payload
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| kind == SESSION_STATE_RECORD_KIND)
}

fn decode_session_state(payload: serde_json::Value) -> StateStoreResult<SessionStateSnapshot> {
    serde_json::from_value::<SessionStateRecord>(payload)
        .map(|record| record.state)
        .map_err(|error| harw_session_store::SessionStoreError::from(error).into())
}

// ---------------------------------------------------------------------------
// Verlaufsersetzung im Append-only-Transkript (compaction-safe `save_history`)
// ---------------------------------------------------------------------------

// Diskriminator im Payload eines `RecordKind::Lifecycle`-Datensatzes, der eine
// Verlaufsersetzung markiert (siehe `TranscriptStateStore::save_history`
// unten). Ein eigenes Feld statt `"kind"`, damit `is_session_state_payload`
// diesen Marker nie fälschlich als Sitzungszustand liest.
const HISTORY_REPLACED_MARKER: &str = "history_replaced";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryReplacedRecord {
    marker: String,
    item_count: usize,
}

fn history_replaced_payload(item_count: usize) -> StateStoreResult<serde_json::Value> {
    serde_json::to_value(HistoryReplacedRecord {
        marker: HISTORY_REPLACED_MARKER.to_owned(),
        item_count,
    })
    .map_err(|error| harw_session_store::SessionStoreError::from(error).into())
}

// Diskriminator im Payload eines `RecordKind::Lifecycle`-Datensatzes, der ein
// Drift-Ereignis eines Turn-Wächters markiert (Addendum F+G).
const DRIFT_MARKER: &str = "drift";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DriftRecord {
    marker: String,
    kind: crate::guard::DriftKind,
    session_id: String,
    detail: String,
    tool_name: Option<String>,
    child_role: Option<String>,
}

fn drift_payload(event: &crate::guard::DriftEvent) -> StateStoreResult<serde_json::Value> {
    serde_json::to_value(DriftRecord {
        marker: DRIFT_MARKER.to_owned(),
        kind: event.kind,
        session_id: event.session_id.clone(),
        detail: event.detail.clone(),
        tool_name: event.tool_name.clone(),
        child_role: event.child_role.clone(),
    })
    .map_err(|error| harw_session_store::SessionStoreError::from(error).into())
}

// `true`, wenn beide Verläufe dieselben Items tragen (`TurnItem` hat kein
// `PartialEq`; Vergleich über die serialisierte Form). Ein
// Serialisierungsfehler gilt als Unterschied.
fn same_items(left: &[TurnItem], right: &[TurnItem]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            match (serde_json::to_value(left), serde_json::to_value(right)) {
                (Ok(left), Ok(right)) => left == right,
                _ => false,
            }
        })
}

// Liefert `item_count`, wenn `payload` ein `history_replaced`-Marker ist,
// sonst `None` (auch für den Sitzungszustand- und `{"event": …}`-Payload).
fn history_replaced_item_count(payload: &serde_json::Value) -> Option<usize> {
    let is_marker = payload
        .get("marker")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|marker| marker == HISTORY_REPLACED_MARKER);
    if !is_marker {
        return None;
    }
    payload
        .get("item_count")
        .and_then(serde_json::Value::as_u64)
        .map(|count| count as usize)
}

/// Erkennt einen versionierten Agenten-Lifecycle-Datensatz, ohne andere
/// `Lifecycle`-Payloads (Sitzungszustand, Verdichtung, Drift) zu dekodieren.
fn is_agent_orchestration_payload(payload: &serde_json::Value) -> bool {
    payload
        .get("marker")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|marker| marker == "agent_orchestration")
}

// ---------------------------------------------------------------------------
// Reparatur offener Tool-Calls (F-150)
// ---------------------------------------------------------------------------

/// Fehlertext des synthetischen Ergebnisses für einen unterbrochenen Tool-Call.
pub const INTERRUPTED_TOOL_CALL_MESSAGE: &str = "tool call was interrupted before its result \
was recorded; the harness did not observe whether it ran — verify the state before retrying";

fn synthetic_interrupted_result(call_id: ToolCallId) -> TurnItem {
    TurnItem::ToolResult(ToolResultItem {
        id: ItemId::from_str(format!("synthetic-result-{}", call_id.as_str())),
        call_id,
        result: ToolCallResult::error(INTERRUPTED_TOOL_CALL_MESSAGE),
        duration_ms: 0,
        trust: ResultTrust::Runtime,
    })
}

// Schließt die laufende Tool-Runde: je offenem Call ein synthetisches Ergebnis.
fn flush_synthetic_results(
    pending: &mut Vec<ToolCallId>,
    items: &mut Vec<TurnItem>,
    repaired: &mut Vec<ToolCallId>,
) {
    for call_id in pending.drain(..) {
        repaired.push(call_id.clone());
        items.push(synthetic_interrupted_result(call_id));
    }
}

/// Ergänzt jeden Tool-Call ohne Ergebnis um ein synthetisches Fehler-Ergebnis.
///
/// # Description
/// Ein Call gilt als offen, wenn **nirgends** im Verlauf ein `ToolResult` mit
/// seiner `call_id` steht (ein spätes, echtes Ergebnis wird also nie
/// dupliziert). Das synthetische Ergebnis (`ToolCallResult::Error`,
/// `ResultTrust::Runtime`, deterministische `ItemId`
/// `synthetic-result-<call_id>`) wird am Ende der Tool-Runde des Calls
/// eingefügt — unmittelbar vor dem ersten folgenden Item, das weder
/// `ToolCall` noch `ToolResult` ist, bzw. am Verlaufsende. Damit folgt es der
/// Gruppierung von `ConversationHistory::atomic_groups`.
///
/// Idempotent: ein zweiter Aufruf findet nichts mehr. Die Reparatur wird nicht
/// in das Append-only-Transkript zurückgeschrieben (die Position ließe sich
/// dort nicht herstellen); sie wird bei jedem Laden deterministisch wiederholt.
///
/// # Arguments
/// - `history` (`&mut ConversationHistory`): der zu reparierende Verlauf.
///
/// # Returns
/// Die `call_id`s der reparierten Calls in Verlaufsreihenfolge (leer, wenn
/// nichts offen war — dann wird nichts kopiert).
///
/// # Concurrency
/// Rein; verlangt exklusiven Zugriff auf den Verlauf.
pub fn repair_open_tool_calls(history: &mut ConversationHistory) -> Vec<ToolCallId> {
    let open: HashSet<ToolCallId> = {
        let answered: HashSet<&ToolCallId> = history
            .items()
            .iter()
            .filter_map(|item| match item {
                TurnItem::ToolResult(result) => Some(&result.call_id),
                _ => None,
            })
            .collect();
        history
            .items()
            .iter()
            .filter_map(|item| match item {
                TurnItem::ToolCall(call) if !answered.contains(&call.call_id) => {
                    Some(call.call_id.clone())
                }
                _ => None,
            })
            .collect()
    };
    if open.is_empty() {
        return Vec::new();
    }

    let mut repaired: Vec<ToolCallId> = Vec::new();
    let mut pending: Vec<ToolCallId> = Vec::new();
    let mut scheduled: HashSet<ToolCallId> = HashSet::new();
    let mut items = Vec::with_capacity(history.len().saturating_add(open.len()));
    for item in history.items() {
        match item {
            TurnItem::ToolCall(call) => {
                if open.contains(&call.call_id) && scheduled.insert(call.call_id.clone()) {
                    pending.push(call.call_id.clone());
                }
            }
            TurnItem::ToolResult(_) => {}
            _ => flush_synthetic_results(&mut pending, &mut items, &mut repaired),
        }
        items.push(item.clone());
    }
    flush_synthetic_results(&mut pending, &mut items, &mut repaired);

    tracing::warn!(
        repaired_tool_calls = repaired.len(),
        "history.repair_open_tool_calls"
    );
    *history = ConversationHistory::from_items(items);
    repaired
}

// ---------------------------------------------------------------------------
// Trait
// ---------------------------------------------------------------------------

/// Persistenz-Abstraktion für Session-Verläufe und Sitzungszustand.
///
/// Bewusst minimal: ein Turn-Item speichern, einen Verlauf laden, einen
/// Sitzungszustand speichern/laden. Alles Weitere (Cursor, Snapshots, Forks)
/// sind additive Methoden für später.
pub trait StateStore: Send + Sync {
    /// Persists one versioned orchestration observation using the same
    /// per-session sequence owner as turns and lifecycle markers.
    fn record_agent_orchestration<'a>(
        &'a self,
        sid: &'a SessionId,
        event: &'a AgentOrchestrationEvent,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        let _ = (sid, event);
        Box::pin(async { Ok(()) })
    }

    /// Lädt die append-only Orchestrierungsbeobachtungen einer Wurzelsitzung.
    ///
    /// Der Standard ist leer, damit bestehende Stores ohne Lifecycle-Archiv
    /// weiterhin gültig bleiben. Konsumenten behandeln einen leeren Verlauf
    /// als „keine historischen Kinder bekannt“, niemals als laufende Arbeit.
    fn load_agent_orchestration<'a>(
        &'a self,
        _sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<AgentOrchestrationEvent>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Declares `sid` as a runtime-internal session before its first write,
    /// so catalogs do not list its transcript as an ordinary conversation.
    ///
    /// # Description
    /// Default: no-op, for stores without a session catalog. A declaration
    /// lives only in this process and never relabels an existing transcript.
    ///
    /// # Errors
    /// Backend-specific, see [`StateStoreError`].
    fn declare_internal_session<'a>(
        &'a self,
        _sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Declares that `child` is cancelled only because the core of its hosted
    /// session is replaced, so its ending can record [`CORE_REPLACED_REASON`].
    ///
    /// # Description
    /// Default: no-op. A declaration lives only in this process and must be
    /// made before the cancellation is requested.
    ///
    /// # Errors
    /// Backend-specific, see [`StateStoreError`].
    fn declare_core_replaced(&self, _child: &SessionId) -> StateStoreResult<()> {
        Ok(())
    }

    /// Whether [`Self::declare_core_replaced`] was called for `child` here.
    fn core_replaced(&self, _child: &SessionId) -> bool {
        false
    }

    /// Persistiert ein einzelnes `TurnItem` für die gegebene Session.
    fn save_turn<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<()>>;

    fn save_background_result<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<bool>> {
        Box::pin(async move {
            validate_background_recipient(sid, item)?;
            if harw_protocol::e2ee::child_info::is_sealed_child_info_id(item.id()) {
                return Err(SessionStoreError::CorruptRecord {
                    detail: "sealed information requires a durable archive".into(),
                }
                .into());
            }
            self.save_turn(sid, item).await?;
            Ok(true)
        })
    }

    /// Host-only evidence admission; ordinary StateStore implementations do not track title inputs.
    fn begin_title_seed<'a>(
        &'a self,
        _sid: &'a SessionId,
        _turn: &'a TurnId,
        _human: bool,
        _preceding_users: usize,
    ) -> ExtFuture<'a, StateStoreResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    /// Existing journal item write, with exact byte location returned by its durable writer.
    fn save_title_seed_item<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<Option<TitleSeedLocation>>> {
        Box::pin(async move {
            self.save_turn(sid, item).await?;
            Ok(None)
        })
    }

    /// Bind the actual durable user item, or retire the index when its ID is unprovable.
    fn attach_title_seed_user<'a>(
        &'a self,
        _sid: &'a SessionId,
        _turn: &'a TurnId,
        _user: Option<TitleSeedLocation>,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// A terminal outcome comes from the runtime, not a streaming projection.
    fn finish_title_seed<'a>(
        &'a self,
        _sid: &'a SessionId,
        _turn: &'a TurnId,
        _completed: bool,
        _assistant: Option<TitleSeedLocation>,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Next sequence published by this process only after a completed sync.
    /// An unsupported or not-yet-observed journal has no trusted cursor.
    fn committed_fork_head(&self, _sid: &SessionId) -> StateStoreResult<Option<u64>> {
        Ok(None)
    }

    /// The next sequence of this process if every record from `seen` on is
    /// known to be its own bookkeeping, which changes nothing a core holds.
    ///
    /// `None` when that is not certain: another writer, an own record with
    /// conversation content, a failed write, or a journal not written here.
    fn own_head_since(&self, _sid: &SessionId, _seen: u64) -> StateStoreResult<Option<u64>> {
        Ok(None)
    }

    /// Actual configured archive journal location and thread mapping.
    /// No core state, provider, or model is opened by this query.
    fn archive_journal_binding(&self, _sid: &SessionId) -> Option<(std::path::PathBuf, ThreadRef)> {
        None
    }

    /// Confirm the exact historical child information item in a durable
    /// archive. In-memory history and stores without evidence cannot attest it.
    fn has_archived_child_info<'a>(
        &'a self,
        _parent: &'a SessionId,
        _child: &'a SessionId,
        _id: &'a ItemId,
        _expected_digest: ContentDigest,
    ) -> ExtFuture<'a, StateStoreResult<bool>> {
        Box::pin(async { Ok(false) })
    }

    /// Lädt den vollständigen Verlauf einer Session.
    ///
    /// Impls sollen offene Tool-Calls über [`repair_open_tool_calls`]
    /// reparieren; die mitgelieferten Impls tun das.
    fn load_history<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<ConversationHistory>>;

    /// Persistiert einen kompletten Verlauf und **ersetzt** den zuvor
    /// gespeicherten (z. B. nach `compact_session`): ein nachfolgendes
    /// `load_history` darf nur noch die hier übergebenen Items liefern, nie
    /// zusätzlich ältere.
    ///
    /// Default: schreibt jedes Item einzeln über `save_turn`. Für die
    /// in-memory-Impl ist das bereits ein echtes Ersetzen (die Map wird
    /// überschrieben). Ein reines Append-only-Backend (siehe
    /// [`TranscriptStateStore`]) MUSS diese Methode überschreiben, sonst
    /// akkumuliert `load_history` alte und neue Items statt zu ersetzen.
    fn save_history<'a>(
        &'a self,
        sid: &'a SessionId,
        history: &'a ConversationHistory,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            for item in history.items() {
                self.save_turn(sid, item).await?;
            }
            Ok(())
        })
    }

    /// Persists a rewrite after the runtime resolved its exact user-message
    /// rewind boundary. Durable stores can tag the existing transaction;
    /// other implementations retain their normal history-save semantics.
    fn save_history_with_rewind_boundary<'a>(
        &'a self,
        sid: &'a SessionId,
        history: &'a ConversationHistory,
        _target: Option<&'a str>,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.save_history(sid, history)
    }

    /// Persistiert den Sitzungszustand (Modus, Nutzung, Aktivierung).
    ///
    /// # Description
    /// Der zuletzt gespeicherte Zustand gewinnt beim Laden. Default: kein
    /// Zustandsspeicher — der Aufruf ist ein No-op, damit reine Verlaufs-Impls
    /// (Test-Doubles) unverändert gültig bleiben.
    ///
    /// # Errors
    /// Backend-spezifisch, siehe [`StateStoreError`].
    fn save_session_state<'a>(
        &'a self,
        _sid: &'a SessionId,
        _state: &'a SessionStateSnapshot,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Lädt den zuletzt gespeicherten Sitzungszustand.
    ///
    /// # Returns
    /// `Ok(None)`, wenn nie ein Zustand gespeichert wurde (Default-Impl: immer).
    ///
    /// # Errors
    /// Backend-spezifisch; ein nicht dekodierbarer jüngster Zustand ist ein
    /// [`StateStoreError::SessionStore`].
    fn load_session_state<'a>(
        &'a self,
        _sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Option<SessionStateSnapshot>>> {
        Box::pin(async { Ok(None) })
    }

    /// Persistiert eine einzelne Token-Nutzungsrunde ([`UsageRound`]).
    ///
    /// # Description
    /// Default: No-op, damit bestehende Test-Doubles ohne Nutzungs-Historie
    /// unverändert gültig bleiben.
    ///
    /// # Errors
    /// Backend-spezifisch, siehe [`StateStoreError`].
    fn record_usage<'a>(
        &'a self,
        sid: &'a SessionId,
        round: &'a UsageRound,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        let _ = (sid, round);
        Box::pin(async { Ok(()) })
    }

    /// Persistiert ein einzelnes Drift-Ereignis eines Turn-Wächters (Addendum
    /// F+G, siehe [`crate::guard::DriftEvent`]).
    ///
    /// # Description
    /// Default: No-op, damit bestehende Test-Doubles ohne Wächter-Historie
    /// unverändert gültig bleiben — analog zu [`Self::record_usage`].
    ///
    /// # Errors
    /// Backend-spezifisch, siehe [`StateStoreError`].
    fn record_drift<'a>(
        &'a self,
        sid: &'a SessionId,
        event: &'a crate::guard::DriftEvent,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        let _ = (sid, event);
        Box::pin(async { Ok(()) })
    }

    /// Persists one triggered skill delivery (PL-95 S3, `injection` event,
    /// see [`harw_session_store::InjectionRecord`]).
    ///
    /// # Description
    /// Default: no-op, so existing test doubles stay valid — like
    /// [`Self::record_drift`].
    ///
    /// # Errors
    /// Backend-specific, see [`StateStoreError`].
    fn record_skill_injection<'a>(
        &'a self,
        sid: &'a SessionId,
        record: &'a harw_session_store::InjectionRecord,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        let _ = (sid, record);
        Box::pin(async { Ok(()) })
    }

    /// Loads the triggered skill deliveries of a session in append order.
    ///
    /// # Description
    /// Default: empty (a store without an injection archive).
    ///
    /// # Errors
    /// Backend-specific, see [`StateStoreError`].
    fn load_skill_injections<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<harw_session_store::InjectionRecord>>> {
        let _ = sid;
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Loads the triggered skill deliveries of the session's current context
    /// epoch: those recorded after the last history replacement
    /// ([`Self::save_history`], written by every compaction), in append
    /// order. A resumed session rebuilds its injector state from them
    /// ([`crate::skill_injection::SkillInjector::restore`]).
    ///
    /// # Description
    /// Default: every record of [`Self::load_skill_injections`] (a store that
    /// does not track history replacements).
    ///
    /// # Errors
    /// Backend-specific, see [`StateStoreError`].
    fn load_active_skill_injections<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<harw_session_store::InjectionRecord>>> {
        self.load_skill_injections(sid)
    }
}

// ---------------------------------------------------------------------------
// TranscriptStateStore
// ---------------------------------------------------------------------------

/// Deterministically derives the transcript thread that owns a core session.
///
/// The mapper is a function pointer rather than a stateful closure: a durable
/// transcript must resolve the same [`SessionId`] to the same [`ThreadRef`]
/// after a process restart.
pub type SessionThreadMapper = fn(&SessionId) -> ThreadRef;

// Sequenz-Schloss einer Session. `None`: noch nicht aus dem Transkript
// wiederhergestellt.
#[derive(Debug, Default)]
struct SequenceSlot {
    next: Mutex<Option<u64>>,
    // Zero denotes unknown. A successful append always advances past zero.
    committed_next: AtomicU64,
    // Zero is unknown; otherwise one plus the capped count of observed user
    // records. This count never shrinks when the active model context compacts.
    title_users_plus_one: AtomicU64,
    // Set by `declare_internal_session`; read when the transcript is opened.
    declared_internal: AtomicBool,
    // Set by `declare_core_replaced` on the slot of a child agent.
    core_replaced: AtomicBool,
    // Proof of an unbroken run of own records up to the end of the file. Only
    // touched while `next` is held (lock order: `next`, then `own_run`).
    own_run: Mutex<Option<OwnRun>>,
}

/// Identity and length of a transcript file at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl FileStamp {
    fn of(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        Self {
            len: metadata.len(),
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
        }
    }
}

/// What a look at the transcript path showed. `Unknown` certifies nothing and
/// never fails a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileState {
    Unknown,
    Missing,
    Present(FileStamp),
}

impl FileState {
    fn read(store: &TranscriptStore, sid: &SessionId) -> Self {
        let Ok(path) = store.transcript_path(sid) else {
            return Self::Unknown;
        };
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => Self::Present(FileStamp::of(&metadata)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Missing,
            Ok(_) | Err(_) => Self::Unknown,
        }
    }

    // The stamp after a write of exactly `bytes`, or `None` if anything else
    // (a foreign append, a repaired tail, a replaced file) happened as well.
    fn grown_by(self, bytes: u64, after: Self) -> Option<FileStamp> {
        let Self::Present(after) = after else {
            return None;
        };
        let expected = match self {
            Self::Unknown => return None,
            Self::Missing => FileStamp {
                len: bytes,
                ..after
            },
            Self::Present(before) => FileStamp {
                len: before.len.checked_add(bytes)?,
                ..before
            },
        };
        (expected == after).then_some(after)
    }
}

/// Every record from `covered_from` up to the end of the file described by
/// `stamp` was written by this store and changes nothing a core holds.
#[derive(Debug, Clone, Copy)]
struct OwnRun {
    stamp: FileStamp,
    covered_from: u64,
}

/// State of the transcript directly before an own write.
#[derive(Debug, Clone, Copy)]
struct OwnWrite {
    before: FileState,
    // `covered_from` of the run that this write continues.
    run: Option<u64>,
    // The sequence was read from a file that did not change meanwhile.
    scan_clean: bool,
}

// Encoded length of the own records, `None` when it cannot be certified.
fn encoded_len<'a>(
    records: impl IntoIterator<Item = &'a harw_session_store::TranscriptRecord>,
) -> Option<u64> {
    records.into_iter().try_fold(0_u64, |sum, record| {
        let line = record.to_jsonl_line().ok()?;
        sum.checked_add(u64::try_from(line.len()).ok()?)
    })
}

impl SequenceSlot {
    // The run if it still ends at `state`; a broken one is dropped. A poisoned
    // lock counts as no run, so it never fails a write.
    fn current_run(&self, state: FileState) -> Option<u64> {
        let mut run = self.own_run.lock().ok()?;
        if run.is_some_and(|run| state != FileState::Present(run.stamp)) {
            *run = None;
        }
        run.map(|run| run.covered_from)
    }

    fn clear_run(&self) {
        if let Ok(mut run) = self.own_run.lock() {
            *run = None;
        }
    }

    // The sequence for the next own record. Without an unbroken own run the
    // cached one may already be taken by another process, so the file decides.
    fn begin_own_write(
        &self,
        store: &TranscriptStore,
        sid: &SessionId,
        thread: &ThreadRef,
        opening: OpeningPurpose,
        writer_next: &mut Option<u64>,
    ) -> StateStoreResult<(u64, OwnWrite)> {
        let state = FileState::read(store, sid);
        let run = self.current_run(state);
        let cached = *writer_next;
        if let (Some(run), Some(sequence)) = (run, cached) {
            let write = OwnWrite {
                before: state,
                run: Some(run),
                scan_clean: false,
            };
            return Ok((sequence, write));
        }
        self.clear_run();
        *writer_next = None;
        let rescan = || -> StateStoreResult<(u64, OwnWrite)> {
            if cached.is_some() {
                // The append cuts a torn foreign tail anyway, but the scan
                // refuses it.
                match store.repair_tail(sid) {
                    Ok(_) | Err(SessionStoreError::NotFound { .. }) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let scanned = FileState::read(store, sid);
            let sequence = recover_writer_sequence(store, sid, thread, opening)?;
            let before = FileState::read(store, sid);
            let write = OwnWrite {
                before,
                run: None,
                scan_clean: before != FileState::Unknown && before == scanned,
            };
            Ok((sequence, write))
        };
        let found = rescan();
        if let Some(cached) = cached {
            if found.is_err() {
                self.committed_next.store(0, Ordering::Release);
            }
            if !matches!(&found, Ok((sequence, _)) if *sequence == cached) {
                self.title_users_plus_one.store(0, Ordering::Release);
            }
        }
        found
    }

    // Records what a successful own write proves. `first..next` are its
    // sequences; `bookkeeping` is true only for a single lifecycle record.
    fn finish_own_write(
        &self,
        store: &TranscriptStore,
        sid: &SessionId,
        write: OwnWrite,
        own_bytes: Option<u64>,
        (first, next): (u64, u64),
        bookkeeping: bool,
    ) {
        let stamp = own_bytes
            .and_then(|bytes| write.before.grown_by(bytes, FileState::read(store, sid)));
        let covered_from = match write.run {
            _ if !bookkeeping => next,
            Some(covered_from) => covered_from,
            None if write.scan_clean => first,
            None => next,
        };
        if let Ok(mut run) = self.own_run.lock() {
            *run = stamp.map(|stamp| OwnRun {
                stamp,
                covered_from,
            });
        }
    }
}

/// How a session's transcript is labelled when this process first writes it.
#[derive(Debug, Clone, Copy)]
enum OpeningPurpose {
    /// Ordinary transcript without a purpose marker.
    Unmarked,
    /// The whole store was mounted for one purpose. Strict: an existing
    /// transcript without the matching marker is an error.
    Mounted(SessionPurpose),
    /// This one session was declared internal. Only a transcript without any
    /// record is marked; an existing one stays as it is and stays writable.
    DeclaredInternal,
}

/// Recorded reason of a child agent that ended only because the core of its
/// hosted session was replaced. Compared as a whole, never as a part of a text.
pub const CORE_REPLACED_REASON: &str =
    "the core of the hosted session was replaced while this agent ran";

const TITLE_USER_OBSERVATION_CAP: u64 = 4;

fn is_title_user_record(kind: RecordKind, payload: &serde_json::Value) -> bool {
    kind == RecordKind::Item
        && payload.get("type").and_then(serde_json::Value::as_str) == Some("user_message")
}

// Runs blocking file I/O off the async executor when a Tokio runtime is
// available (also valid on a `current_thread` runtime), inline otherwise.
async fn run_blocking<T, F>(operation: &'static str, work: F) -> StateStoreResult<T>
where
    F: FnOnce() -> StateStoreResult<T> + Send + 'static,
    T: Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle
            .spawn_blocking(work)
            .await
            .map_err(|_| StateStoreError::PoisonedMutex { operation })?,
        Err(_) => work(),
    }
}

fn recover_writer_sequence(
    store: &TranscriptStore,
    sid: &SessionId,
    thread: &ThreadRef,
    opening: OpeningPurpose,
) -> StateStoreResult<u64> {
    ensure_opening_purpose(store, sid, thread, opening)?;
    recovered_next_sequence(store, sid)
}

fn ensure_opening_purpose(
    store: &TranscriptStore,
    sid: &SessionId,
    thread: &ThreadRef,
    opening: OpeningPurpose,
) -> StateStoreResult<()> {
    match opening {
        OpeningPurpose::Unmarked => {}
        OpeningPurpose::Mounted(purpose) => {
            store.ensure_session_purpose(sid, thread, purpose)?;
        }
        OpeningPurpose::DeclaredInternal => {
            let untouched = match store.reader(sid) {
                Ok(mut reader) => reader.next().transpose()?.is_none(),
                Err(SessionStoreError::NotFound { .. }) => true,
                Err(error) => return Err(error.into()),
            };
            if untouched {
                store.ensure_session_purpose(sid, thread, SessionPurpose::Internal)?;
            }
        }
    }
    Ok(())
}

fn recovered_next_sequence(store: &TranscriptStore, sid: &SessionId) -> StateStoreResult<u64> {
    match store.reader(sid) {
        Ok(reader) => {
            let mut next_sequence = 0_u64;
            for record in reader {
                let record = record?;
                let candidate = record.sequence.checked_add(1).ok_or_else(|| {
                    StateStoreError::SequenceExhausted {
                        session: sid.clone(),
                    }
                })?;
                next_sequence = next_sequence.max(candidate);
            }
            Ok(next_sequence)
        }
        Err(harw_session_store::SessionStoreError::NotFound { .. }) => Ok(0),
        Err(error) => Err(error.into()),
    }
}

const MAX_CHILD_INFO_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

fn validate_background_recipient(session: &SessionId, item: &TurnItem) -> StateStoreResult<()> {
    if matches!(item, TurnItem::BackgroundResult(item) if !item.result.valid_for(session)) {
        return Err(SessionStoreError::CorruptRecord {
            detail: "background result does not match its recipient".into(),
        }
        .into());
    }
    Ok(())
}

fn scan_archived_child_info(
    records: impl Iterator<
        Item = harw_session_store::SessionStoreResult<harw_session_store::TranscriptRecord>,
    >,
    parent: &SessionId,
    thread: &ThreadRef,
    child: &SessionId,
    id: &ItemId,
    expected_digest: ContentDigest,
) -> StateStoreResult<(bool, u64)> {
    const MAX_RECORDS: usize = 100_000;
    let invalid = || SessionStoreError::CorruptRecord {
        detail: "invalid or over-limit child information archive".into(),
    };
    let mut matched = false;
    let mut next_sequence = 0;
    let mut total_items = 0;
    let mut replacement: Option<(usize, usize)> = None;
    for (position, record) in records.enumerate() {
        let record = record?;
        if position >= MAX_RECORDS
            || record.sequence != position as u64
            || &record.session_id != parent
            || &record.thread != thread
        {
            return Err(invalid().into());
        }
        next_sequence = record.sequence + 1;
        let marker = (record.kind == RecordKind::Lifecycle)
            .then(|| {
                record
                    .payload
                    .get("marker")
                    .and_then(serde_json::Value::as_str)
            })
            .flatten();
        match marker {
            Some("history_replace_started") => {
                let expected = record
                    .payload
                    .get("item_count")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|count| usize::try_from(count).ok())
                    .filter(|count| *count <= MAX_RECORDS)
                    .ok_or_else(invalid)?;
                if replacement.replace((total_items, expected)).is_some() {
                    return Err(invalid().into());
                }
            }
            Some(HISTORY_REPLACED_MARKER) => {
                let count = history_replaced_item_count(&record.payload).ok_or_else(invalid)?;
                let complete = match replacement.take() {
                    Some((before, expected)) => count == expected && total_items - before == count,
                    None => count <= total_items,
                };
                if !complete {
                    return Err(invalid().into());
                }
            }
            _ if record.kind == RecordKind::Item => {
                total_items += 1;
                let item: TurnItem =
                    serde_json::from_value(record.payload).map_err(SessionStoreError::from)?;
                if item.id() == id {
                    let exact = matches!(item, TurnItem::BackgroundResult(item)
                        if item.result.valid_for(parent)
                            && item.result.digest() == expected_digest
                            && matches!(item.result.source(), BackgroundSource::ChildMessage {
                                child: source, question: false,
                            } if source == child));
                    if !exact {
                        return Err(invalid().into());
                    }
                    matched = true;
                }
            }
            _ if replacement.is_some() => return Err(invalid().into()),
            _ => {}
        }
    }
    if replacement.is_some() {
        return Err(invalid().into());
    }
    Ok((matched, next_sequence))
}

/// Durable [`StateStore`] backed by a [`TranscriptStore`].
///
/// A caller supplies both the transcript store and the deterministic
/// session-to-thread mapper. Sequence state is recovered from the persisted
/// transcript on first write for each session, then guarded **per session**
/// together with the durable append: concurrent saves for one session can
/// never reuse a sequence number, while different sessions never wait on each
/// other's fsync (F-159). Items are stored as [`RecordKind::Item`], session
/// state as [`RecordKind::Lifecycle`] with a `core_session_state` payload.
pub struct TranscriptStateStore {
    transcript_store: Arc<TranscriptStore>,
    thread_for_session: SessionThreadMapper,
    creation_purpose: Option<SessionPurpose>,
    sessions: Mutex<HashMap<String, Arc<SequenceSlot>>>,
}

impl TranscriptStateStore {
    /// Creates a durable adapter.
    ///
    /// `transcript_store` supplies the durable JSONL backend. `thread_for_session`
    /// must be deterministic across restarts for every session it may receive.
    #[must_use]
    pub fn new(transcript_store: TranscriptStore, thread_for_session: SessionThreadMapper) -> Self {
        Self {
            transcript_store: Arc::new(transcript_store),
            thread_for_session,
            creation_purpose: None,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Use only for stores mounted by a trusted runtime producer, never for user content.
    #[must_use]
    pub fn with_creation_purpose(mut self, purpose: SessionPurpose) -> Self {
        self.creation_purpose = Some(purpose);
        self
    }

    // Holt (oder legt an) das Sequenz-Schloss einer Session. Die globale Map
    // ist nur für diesen Nachschlag gesperrt, nie über I/O.
    fn session_slot(&self, sid: &SessionId) -> StateStoreResult<Arc<SequenceSlot>> {
        let mut sessions = lock_state(&self.sessions, "transcript_save_turn")?;
        Ok(Arc::clone(
            sessions.entry(sid.as_str().to_owned()).or_default(),
        ))
    }

    // A per-session declaration wins over the purpose of the mounted store.
    fn opening_purpose(&self, slot: &SequenceSlot) -> OpeningPurpose {
        if slot.declared_internal.load(Ordering::Acquire) {
            OpeningPurpose::DeclaredInternal
        } else {
            self.creation_purpose
                .map_or(OpeningPurpose::Unmarked, OpeningPurpose::Mounted)
        }
    }

    async fn append_record(
        &self,
        sid: &SessionId,
        kind: RecordKind,
        payload: serde_json::Value,
    ) -> StateStoreResult<()> {
        self.append_record_inner(sid, kind, payload, false)
            .await
            .map(|_| ())
    }

    async fn append_record_inner(
        &self,
        sid: &SessionId,
        kind: RecordKind,
        payload: serde_json::Value,
        capture: bool,
    ) -> StateStoreResult<Option<TitleSeedLocation>> {
        let slot = self.session_slot(sid)?;
        let store = Arc::clone(&self.transcript_store);
        let thread = (self.thread_for_session)(sid);
        let opening = self.opening_purpose(&slot);
        let sid = sid.clone();
        run_blocking("transcript_save_turn", move || {
            let mut writer_next = lock_state(&slot.next, "transcript_save_turn")?;
            let (sequence, write) =
                slot.begin_own_write(&store, &sid, &thread, opening, &mut writer_next)?;
            let next =
                sequence
                    .checked_add(1)
                    .ok_or_else(|| StateStoreError::SequenceExhausted {
                        session: sid.clone(),
                    })?;
            let record = harw_session_store::TranscriptRecord::new(
                sid,
                thread,
                sequence,
                jiff::Timestamp::now(),
                kind,
                payload,
            );
            let is_user = is_title_user_record(record.kind, &record.payload);
            let own_bytes = encoded_len([&record]);
            let location = match if capture {
                store.append_title_item(&record)
            } else {
                store.append(&record).map(|()| None)
            } {
                Ok(location) => location,
                Err(error) => {
                    slot.committed_next.store(0, Ordering::Release);
                    // An append can fail after reaching disk. Rehydrate before reusing a
                    // sequence or certifying any count.
                    *writer_next = None;
                    slot.clear_run();
                    slot.title_users_plus_one.store(0, Ordering::Release);
                    return Err(error.into());
                }
            };
            if is_user {
                let count = slot.title_users_plus_one.load(Ordering::Relaxed);
                if count != 0 {
                    slot.title_users_plus_one.store(
                        (count + 1).min(TITLE_USER_OBSERVATION_CAP + 1),
                        Ordering::Release,
                    );
                }
            }
            *writer_next = Some(next);
            slot.committed_next.store(next, Ordering::Release);
            slot.finish_own_write(
                &store,
                &record.session_id,
                write,
                own_bytes,
                (sequence, next),
                record.kind == RecordKind::Lifecycle,
            );
            Ok(location)
        })
        .await
    }
}

impl StateStore for TranscriptStateStore {
    fn declare_internal_session<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            self.session_slot(sid)?
                .declared_internal
                .store(true, Ordering::Release);
            Ok(())
        })
    }

    fn declare_core_replaced(&self, child: &SessionId) -> StateStoreResult<()> {
        self.session_slot(child)?
            .core_replaced
            .store(true, Ordering::Release);
        Ok(())
    }

    fn core_replaced(&self, child: &SessionId) -> bool {
        lock_state(&self.sessions, "transcript_core_replaced").is_ok_and(|sessions| {
            sessions
                .get(child.as_str())
                .is_some_and(|slot| slot.core_replaced.load(Ordering::Acquire))
        })
    }

    fn has_archived_child_info<'a>(
        &'a self,
        parent: &'a SessionId,
        child: &'a SessionId,
        id: &'a ItemId,
        expected_digest: ContentDigest,
    ) -> ExtFuture<'a, StateStoreResult<bool>> {
        if !harw_protocol::e2ee::child_info::is_sealed_child_info_id(id) {
            return Box::pin(async { Ok(false) });
        }
        let store = Arc::clone(&self.transcript_store);
        let thread = (self.thread_for_session)(parent);
        let (parent, child, id) = (parent.clone(), child.clone(), id.clone());
        Box::pin(run_blocking("transcript_archived_child_info", move || {
            let mut reader = match store.snapshot_reader(&parent, MAX_CHILD_INFO_ARCHIVE_BYTES) {
                Ok(reader) => reader,
                Err(SessionStoreError::NotFound { .. }) => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            let (matched, _) = scan_archived_child_info(
                &mut reader,
                &parent,
                &thread,
                &child,
                &id,
                expected_digest,
            )?;
            if !matched {
                return Ok(false);
            }
            if !store.confirm_snapshot_durable(&parent, &reader)? {
                return Err(SessionStoreError::LockContended { session: parent }.into());
            }
            Ok(true)
        }))
    }

    fn begin_title_seed<'a>(
        &'a self,
        sid: &'a SessionId,
        turn: &'a TurnId,
        human: bool,
        preceding_users: usize,
    ) -> ExtFuture<'a, StateStoreResult<bool>> {
        let store = Arc::clone(&self.transcript_store);
        let thread = (self.thread_for_session)(sid);
        Box::pin(async move {
            let slot = self.session_slot(sid)?;
            let (sid, turn) = (sid.clone(), turn.clone());
            run_blocking("title_seed_begin", move || {
                if human {
                    let _writer = lock_state(&slot.next, "title_seed_begin")?;
                    let durable_users = slot
                        .title_users_plus_one
                        .load(Ordering::Acquire)
                        .checked_sub(1)
                        .and_then(|count| usize::try_from(count).ok());
                    Ok(title_seed::begin_title_seed(
                        store.root(),
                        &sid,
                        &thread,
                        &turn,
                        preceding_users,
                        durable_users,
                    )?)
                } else {
                    title_seed::invalidate_title_seed(store.root(), &sid)?;
                    Ok(false)
                }
            })
            .await
        })
    }

    fn save_title_seed_item<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<Option<TitleSeedLocation>>> {
        Box::pin(async move {
            validate_background_recipient(sid, item)?;
            if harw_protocol::e2ee::child_info::is_sealed_child_info_id(item.id()) {
                self.save_turn(sid, item).await?;
                return Ok(None);
            }
            let payload =
                serde_json::to_value(item).map_err(harw_session_store::SessionStoreError::from)?;
            self.append_record_inner(sid, RecordKind::Item, payload, true)
                .await
        })
    }

    fn attach_title_seed_user<'a>(
        &'a self,
        sid: &'a SessionId,
        turn: &'a TurnId,
        user: Option<TitleSeedLocation>,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        let store = Arc::clone(&self.transcript_store);
        let (sid, turn) = (sid.clone(), turn.clone());
        Box::pin(async move {
            run_blocking("title_seed_user", move || {
                Ok(title_seed::attach_title_user(
                    store.root(),
                    &sid,
                    &turn,
                    user,
                )?)
            })
            .await
        })
    }

    fn finish_title_seed<'a>(
        &'a self,
        sid: &'a SessionId,
        turn: &'a TurnId,
        completed: bool,
        assistant: Option<TitleSeedLocation>,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        let store = Arc::clone(&self.transcript_store);
        let (sid, turn) = (sid.clone(), turn.clone());
        Box::pin(async move {
            run_blocking("title_seed_finish", move || {
                Ok(title_seed::finish_title_seed(
                    store.root(),
                    &sid,
                    &turn,
                    completed,
                    assistant,
                )?)
            })
            .await
        })
    }

    fn archive_journal_binding(&self, sid: &SessionId) -> Option<(std::path::PathBuf, ThreadRef)> {
        Some((
            self.transcript_store.root().to_path_buf(),
            (self.thread_for_session)(sid),
        ))
    }

    fn committed_fork_head(&self, sid: &SessionId) -> StateStoreResult<Option<u64>> {
        let head = lock_state(&self.sessions, "transcript_fork_cursor")?
            .get(sid.as_str())
            .map(|slot| slot.committed_next.load(Ordering::Acquire));
        Ok(head.filter(|head| *head != 0))
    }

    fn own_head_since(&self, sid: &SessionId, seen: u64) -> StateStoreResult<Option<u64>> {
        let slot = lock_state(&self.sessions, "transcript_own_head")?
            .get(sid.as_str())
            .map(Arc::clone);
        let Some(slot) = slot else {
            return Ok(None);
        };
        // Waits at most for own file work on a blocking thread, never for a
        // turn; otherwise an own record in flight would look foreign.
        let writer_next = lock_state(&slot.next, "transcript_own_head")?;
        let run = *lock_state(&slot.own_run, "transcript_own_head")?;
        let (Some(next), Some(run)) = (*writer_next, run) else {
            return Ok(None);
        };
        let unbroken = run.covered_from <= seen
            && seen <= next
            && FileState::read(&self.transcript_store, sid) == FileState::Present(run.stamp);
        Ok(unbroken.then_some(next))
    }

    fn record_skill_injection<'a>(
        &'a self,
        sid: &'a SessionId,
        record: &'a harw_session_store::InjectionRecord,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            let payload = record.to_payload()?;
            self.append_record(sid, RecordKind::Lifecycle, payload)
                .await
        })
    }

    fn load_skill_injections<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<harw_session_store::InjectionRecord>>> {
        Box::pin(async move {
            let store = Arc::clone(&self.transcript_store);
            let thread = (self.thread_for_session)(sid);
            let sid = sid.clone();
            run_blocking("transcript_load_skill_injections", move || {
                let reader = match store.reader(&sid) {
                    Ok(reader) => reader,
                    Err(harw_session_store::SessionStoreError::NotFound { .. }) => {
                        return Ok(Vec::new());
                    }
                    Err(error) => return Err(error.into()),
                };
                let mut records = Vec::new();
                for record in reader {
                    let record = record?;
                    if record.kind != RecordKind::Lifecycle || record.thread != thread {
                        continue;
                    }
                    if let Some(injection) =
                        harw_session_store::InjectionRecord::from_payload(&record.payload)
                    {
                        records.push(injection);
                    }
                }
                Ok(records)
            })
            .await
        })
    }

    fn load_active_skill_injections<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<harw_session_store::InjectionRecord>>> {
        Box::pin(async move {
            let store = Arc::clone(&self.transcript_store);
            let thread = (self.thread_for_session)(sid);
            let sid = sid.clone();
            run_blocking("transcript_load_active_skill_injections", move || {
                let reader = match store.reader(&sid) {
                    Ok(reader) => reader,
                    Err(harw_session_store::SessionStoreError::NotFound { .. }) => {
                        return Ok(Vec::new());
                    }
                    Err(error) => return Err(error.into()),
                };
                let mut records = Vec::new();
                // Roh-Payloads der Items wie in `load_history`, um eine echte
                // Ersetzung von einem unveränderten Neuschreiben zu trennen.
                let mut items: Vec<serde_json::Value> = Vec::new();
                for record in reader {
                    let record = record?;
                    if record.thread != thread {
                        continue;
                    }
                    if record.kind == RecordKind::Item {
                        items.push(record.payload);
                        continue;
                    }
                    if record.kind != RecordKind::Lifecycle {
                        continue;
                    }
                    if let Some(item_count) = history_replaced_item_count(&record.payload) {
                        // `save_history` hängt den neuen Verlauf direkt vor
                        // den Marker. Nur eine echte Ersetzung (Verdichtung,
                        // Rewind) beginnt eine neue Kontext-Epoche; schreibt
                        // `save_history` den Verlauf unverändert neu (z. B.
                        // eine No-op-Verdichtung), behält der Live-Injektor
                        // seine Auszüge — dann auch die Wiederaufnahme.
                        let keep_from = items.len().saturating_sub(item_count);
                        if items[..keep_from] != items[keep_from..] {
                            records.clear();
                        }
                        items.drain(..keep_from);
                    } else if let Some(injection) =
                        harw_session_store::InjectionRecord::from_payload(&record.payload)
                    {
                        records.push(injection);
                    }
                }
                Ok(records)
            })
            .await
        })
    }

    fn record_agent_orchestration<'a>(
        &'a self,
        sid: &'a SessionId,
        event: &'a AgentOrchestrationEvent,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            let mut payload =
                serde_json::to_value(event).map_err(harw_session_store::SessionStoreError::from)?;
            if let serde_json::Value::Object(object) = &mut payload {
                object.insert("marker".into(), serde_json::json!("agent_orchestration"));
            }
            self.append_record(sid, RecordKind::Lifecycle, payload)
                .await
        })
    }

    fn load_agent_orchestration<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<AgentOrchestrationEvent>>> {
        Box::pin(async move {
            let store = Arc::clone(&self.transcript_store);
            let thread = (self.thread_for_session)(sid);
            let sid = sid.clone();
            run_blocking("transcript_load_agent_orchestration", move || {
                let reader = match store.reader(&sid) {
                    Ok(reader) => reader,
                    Err(harw_session_store::SessionStoreError::NotFound { .. }) => {
                        return Ok(Vec::new());
                    }
                    Err(error) => return Err(error.into()),
                };
                let mut events = Vec::new();
                for record in reader {
                    let record = record?;
                    if record.kind != RecordKind::Lifecycle
                        || record.thread != thread
                        || !is_agent_orchestration_payload(&record.payload)
                    {
                        continue;
                    }
                    events.push(
                        serde_json::from_value(record.payload)
                            .map_err(harw_session_store::SessionStoreError::from)?,
                    );
                }
                Ok(events)
            })
            .await
        })
    }
    fn save_turn<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move { self.save_background_result(sid, item).await.map(|_| ()) })
    }

    fn save_background_result<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<bool>> {
        Box::pin(async move {
            validate_background_recipient(sid, item)?;
            let payload = serde_json::to_value(item).map_err(SessionStoreError::from)?;
            if !harw_protocol::e2ee::child_info::is_sealed_child_info_id(item.id()) {
                self.append_record(sid, RecordKind::Item, payload).await?;
                return Ok(true);
            }
            let TurnItem::BackgroundResult(info) = item else {
                return Err(SessionStoreError::CorruptRecord {
                    detail: "sealed information ID used by an unrelated item".into(),
                }
                .into());
            };
            let BackgroundSource::ChildMessage {
                child,
                question: false,
            } = info.result.source()
            else {
                return Err(SessionStoreError::CorruptRecord {
                    detail: "sealed information ID used by an unrelated producer".into(),
                }
                .into());
            };
            let slot = self.session_slot(sid)?;
            let archive = Arc::clone(&self.transcript_store);
            let thread = (self.thread_for_session)(sid);
            let opening = self.opening_purpose(&slot);
            let (sid, child, id, digest) = (
                sid.clone(),
                child.clone(),
                info.result.id().clone(),
                info.result.digest(),
            );
            run_blocking("transcript_append_child_info_once", move || {
                let mut writer_next = lock_state(&slot.next, "transcript_append_child_info_once")?;
                if writer_next.is_none() {
                    ensure_opening_purpose(&archive, &sid, &thread, opening)?;
                }
                let mut snapshot = match archive.snapshot_reader(&sid, MAX_CHILD_INFO_ARCHIVE_BYTES)
                {
                    Ok(snapshot) => Some(snapshot),
                    Err(SessionStoreError::NotFound { .. }) => None,
                    Err(error) => return Err(error.into()),
                };
                let (matched, sequence) = match snapshot.as_mut() {
                    Some(snapshot) => {
                        scan_archived_child_info(snapshot, &sid, &thread, &child, &id, digest)?
                    }
                    None => (false, 0),
                };
                if matched {
                    let snapshot =
                        snapshot
                            .as_ref()
                            .ok_or_else(|| SessionStoreError::CorruptRecord {
                                detail: "sealed information proof has no archive snapshot".into(),
                            })?;
                    if !archive.confirm_snapshot_durable(&sid, snapshot)? {
                        return Err(SessionStoreError::LockContended { session: sid }.into());
                    }
                    if *writer_next != Some(sequence) {
                        slot.title_users_plus_one.store(0, Ordering::Release);
                    }
                    *writer_next = Some(sequence);
                    slot.committed_next.store(sequence, Ordering::Release);
                    // Nothing was written: a run survives only an untouched file.
                    slot.current_run(FileState::read(&archive, &sid));
                    return Ok(false);
                }
                let next =
                    sequence
                        .checked_add(1)
                        .ok_or_else(|| StateStoreError::SequenceExhausted {
                            session: sid.clone(),
                        })?;
                let record = harw_session_store::TranscriptRecord::new(
                    sid,
                    thread,
                    sequence,
                    jiff::Timestamp::now(),
                    RecordKind::Item,
                    payload,
                );
                // The snapshot scan above replaces the cached sequence, so only
                // the state directly before the fenced append matters here.
                let write = OwnWrite {
                    before: FileState::read(&archive, &record.session_id),
                    run: None,
                    scan_clean: false,
                };
                let own_bytes = encoded_len([&record]);
                if let Err(error) = archive.append_after_snapshot(&record, snapshot.as_ref()) {
                    *writer_next = None;
                    slot.clear_run();
                    slot.committed_next.store(0, Ordering::Release);
                    slot.title_users_plus_one.store(0, Ordering::Release);
                    return Err(error.into());
                }
                if *writer_next != Some(sequence) {
                    slot.title_users_plus_one.store(0, Ordering::Release);
                }
                *writer_next = Some(next);
                slot.committed_next.store(next, Ordering::Release);
                slot.finish_own_write(
                    &archive,
                    &record.session_id,
                    write,
                    own_bytes,
                    (sequence, next),
                    false,
                );
                Ok(true)
            })
            .await
        })
    }

    fn save_history<'a>(
        &'a self,
        sid: &'a SessionId,
        history: &'a ConversationHistory,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.save_history_with_rewind_boundary(sid, history, None)
    }

    /// Appends a framed replacement under one journal writer fence. Old
    /// readers ignore the begin marker and retain the existing commit rule.
    fn save_history_with_rewind_boundary<'a>(
        &'a self,
        sid: &'a SessionId,
        history: &'a ConversationHistory,
        target: Option<&'a str>,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            let slot = self.session_slot(sid)?;
            let store = Arc::clone(&self.transcript_store);
            let thread = (self.thread_for_session)(sid);
            let opening = self.opening_purpose(&slot);
            let sid = sid.clone();
            let item_count = history.items().len();
            let mut payloads = Vec::with_capacity(item_count.saturating_add(2));
            let mut start = serde_json::json!({
                "marker": "history_replace_started",
                "item_count": item_count,
            });
            if let Some(target) = target {
                start["rewind_target_item_id"] = serde_json::json!(target);
            }
            payloads.push((RecordKind::Lifecycle, start));
            for item in history.items() {
                validate_background_recipient(&sid, item)?;
                let payload = serde_json::to_value(item)
                    .map_err(harw_session_store::SessionStoreError::from)?;
                payloads.push((RecordKind::Item, payload));
            }
            payloads.push((RecordKind::Lifecycle, history_replaced_payload(item_count)?));
            let is_rewind = target.is_some();
            run_blocking("transcript_save_history", move || {
                if is_rewind {
                    // A user-requested rewind is not an ordinary send: if the old source
                    // cannot be revoked, abort the rewrite rather than leave valid-looking
                    // old byte offsets available for publication after the edit.
                    title_seed::invalidate_title_seed(store.root(), &sid)?;
                }
                let mut writer_next = lock_state(&slot.next, "transcript_save_history")?;
                let (first, write) =
                    slot.begin_own_write(&store, &sid, &thread, opening, &mut writer_next)?;
                let mut sequence = first;
                let mut records = Vec::with_capacity(payloads.len());
                for (kind, payload) in payloads {
                    records.push(harw_session_store::TranscriptRecord::new(
                        sid.clone(),
                        thread.clone(),
                        sequence,
                        jiff::Timestamp::now(),
                        kind,
                        payload,
                    ));
                    sequence = sequence.checked_add(1).ok_or_else(|| {
                        StateStoreError::SequenceExhausted {
                            session: sid.clone(),
                        }
                    })?;
                }
                let own_bytes = encoded_len(&records);
                if let Err(error) = store.append_group(&records) {
                    // A failed write can leave a durable start marker.
                    *writer_next = None;
                    slot.clear_run();
                    slot.committed_next.store(0, Ordering::Release);
                    return Err(error.into());
                }
                *writer_next = Some(sequence);
                slot.committed_next.store(sequence, Ordering::Release);
                slot.finish_own_write(
                    &store,
                    &sid,
                    write,
                    own_bytes,
                    (first, sequence),
                    false,
                );
                Ok(())
            })
            .await
        })
    }

    fn load_history<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<ConversationHistory>> {
        Box::pin(async move {
            let store = Arc::clone(&self.transcript_store);
            let thread = (self.thread_for_session)(sid);
            let slot = self.session_slot(sid).ok();
            let sid = sid.clone();
            let mut history = run_blocking("transcript_load_history", move || {
                // Reuse this canonical hydration pass; the title API itself never scans a journal.
                // If the optional observation cannot be safely published, do not make history
                // loading wait or fail because of its index.
                let writer = slot.as_ref().and_then(|slot| slot.next.try_lock().ok());
                let reader = match store.reader(&sid) {
                    Ok(reader) => reader,
                    Err(harw_session_store::SessionStoreError::NotFound { .. }) => {
                        if let Some(slot) = slot.as_ref().filter(|_| writer.is_some()) {
                            slot.title_users_plus_one.store(1, Ordering::Release);
                        }
                        return Ok(ConversationHistory::new());
                    }
                    Err(error) => return Err(error.into()),
                };
                let mut items = Vec::new();
                let mut title_users = 0;
                for record in reader {
                    let record = record?;
                    if record.thread != thread {
                        continue;
                    }
                    if record.kind == RecordKind::Item {
                        // A rewrite can copy old rows; on an ambiguous restart this may
                        // over-count and safely disable titles, but never overlook a gap.
                        if title_users < TITLE_USER_OBSERVATION_CAP
                            && is_title_user_record(record.kind, &record.payload)
                        {
                            title_users += 1;
                        }
                        items.push(
                            serde_json::from_value(record.payload)
                                .map_err(harw_session_store::SessionStoreError::from)?,
                        );
                    } else if record.kind == RecordKind::Lifecycle
                        && let Some(item_count) = history_replaced_item_count(&record.payload)
                    {
                        let keep_from = items.len().saturating_sub(item_count);
                        items.drain(..keep_from);
                    }
                }
                if let Some(slot) = slot.as_ref().filter(|_| writer.is_some()) {
                    slot.title_users_plus_one
                        .store(title_users + 1, Ordering::Release);
                }
                Ok(ConversationHistory::from_items(items))
            })
            .await?;
            repair_open_tool_calls(&mut history);
            Ok(history)
        })
    }

    fn save_session_state<'a>(
        &'a self,
        sid: &'a SessionId,
        state: &'a SessionStateSnapshot,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            let payload = session_state_payload(state)?;
            self.append_record(sid, RecordKind::Lifecycle, payload)
                .await
        })
    }

    fn load_session_state<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Option<SessionStateSnapshot>>> {
        Box::pin(async move {
            let store = Arc::clone(&self.transcript_store);
            let thread = (self.thread_for_session)(sid);
            let sid = sid.clone();
            run_blocking("transcript_load_session_state", move || {
                let reader = match store.reader(&sid) {
                    Ok(reader) => reader,
                    Err(harw_session_store::SessionStoreError::NotFound { .. }) => {
                        return Ok(None);
                    }
                    Err(error) => return Err(error.into()),
                };
                let mut latest: Option<serde_json::Value> = None;
                for record in reader {
                    let record = record?;
                    if record.kind == RecordKind::Lifecycle
                        && record.thread == thread
                        && is_session_state_payload(&record.payload)
                    {
                        latest = Some(record.payload);
                    }
                }
                latest.map(decode_session_state).transpose()
            })
            .await
        })
    }

    fn record_usage<'a>(
        &'a self,
        sid: &'a SessionId,
        round: &'a UsageRound,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            let payload =
                serde_json::to_value(round).map_err(harw_session_store::SessionStoreError::from)?;
            self.append_record(sid, RecordKind::Turn, payload).await?;

            // Best-effort: die Sidecar-Metadaten sind eine Ableitung für den
            // Resume-Picker, kein Teil der Wahrheit. Ein Fehler hier darf die
            // Runde nicht ungültig machen — sie ist im Transkript oben bereits
            // durabel gespeichert.
            let store = Arc::clone(&self.transcript_store);
            let sid_owned = sid.clone();
            let usage = round.usage.clone();
            let meta_result = run_blocking("transcript_usage_meta", move || {
                harw_session_store::meta::add_usage_round(store.root(), &sid_owned, &usage)
                    .map(|_meta| ())
                    .map_err(StateStoreError::from)
            })
            .await;
            if let Err(error) = meta_result {
                tracing::warn!(session = %sid, error = %error, "state_store.usage_meta_failed");
            }

            Ok(())
        })
    }

    /// Schreibt einen `RecordKind::Lifecycle`-Datensatz mit
    /// `{"marker": "drift", ...event}` und aktualisiert danach best-effort
    /// die Sidecar-Metadaten (`harw_session_store::meta::add_drift_event`) —
    /// dasselbe Muster wie [`Self::record_usage`]: ein Metadaten-Fehler
    /// macht das bereits durabel gespeicherte Ereignis nicht ungültig.
    fn record_drift<'a>(
        &'a self,
        sid: &'a SessionId,
        event: &'a crate::guard::DriftEvent,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            let payload = drift_payload(event)?;
            self.append_record(sid, RecordKind::Lifecycle, payload)
                .await?;

            let store = Arc::clone(&self.transcript_store);
            let sid_owned = sid.clone();
            let kind = event.kind.key();
            let meta_result = run_blocking("transcript_drift_meta", move || {
                harw_session_store::meta::add_drift_event(store.root(), &sid_owned, kind)
                    .map(|_meta| ())
                    .map_err(StateStoreError::from)
            })
            .await;
            if let Err(error) = meta_result {
                tracing::warn!(session = %sid, error = %error, "state_store.drift_meta_failed");
            }

            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// InMemoryStateStore
// ---------------------------------------------------------------------------

/// Default-Impl: hält alle Verläufe in einer `Mutex`-geschützten Map.
///
/// `Send + Sync` über `std::sync::Mutex` — kein `tokio::Mutex` nötig, da die
/// kritischen Abschnitte synchron und kurz sind (keine `.await` im Lock).
#[derive(Debug, Default)]
pub struct InMemoryStateStore {
    inner: Mutex<HashMap<String, Vec<TurnItem>>>,
    states: Mutex<HashMap<String, SessionStateSnapshot>>,
    orchestration: Mutex<HashMap<String, Vec<AgentOrchestrationEvent>>>,
    injections: Mutex<HashMap<String, Vec<harw_session_store::InjectionRecord>>>,
    /// Per session: number of injection records written before the last
    /// [`StateStore::save_history`] (start of the current context epoch).
    injection_epochs: Mutex<HashMap<String, usize>>,
}

impl InMemoryStateStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Anzahl der Sessions mit gespeichertem Verlauf.
    ///
    /// Liefert `0`, wenn der interne Mutex vergiftet ist (R087: keine Panik) —
    /// siehe [`Self::try_session_count`] für die fehlbare Variante mit
    /// Fehlerdetails.
    #[must_use]
    pub fn session_count(&self) -> usize {
        self.try_session_count().unwrap_or(0)
    }

    /// Fallible variant of [`Self::session_count`].
    pub fn try_session_count(&self) -> StateStoreResult<usize> {
        lock_state(&self.inner, "session_count").map(|map| map.len())
    }

    /// Anzahl gespeicherter Items für eine Session (Test-/Diagnose-Hilfe).
    ///
    /// Liefert `0`, wenn der interne Mutex vergiftet ist (R087: keine Panik) —
    /// siehe [`Self::try_turn_count`] für die fehlbare Variante mit
    /// Fehlerdetails.
    #[must_use]
    pub fn turn_count(&self, sid: &SessionId) -> usize {
        self.try_turn_count(sid).unwrap_or(0)
    }

    /// Fallible variant of [`Self::turn_count`].
    pub fn try_turn_count(&self, sid: &SessionId) -> StateStoreResult<usize> {
        lock_state(&self.inner, "turn_count").map(|map| map.get(sid.as_str()).map_or(0, Vec::len))
    }
}

impl StateStore for InMemoryStateStore {
    fn record_skill_injection<'a>(
        &'a self,
        sid: &'a SessionId,
        record: &'a harw_session_store::InjectionRecord,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            lock_state(&self.injections, "record_skill_injection")?
                .entry(sid.as_str().to_owned())
                .or_default()
                .push(record.clone());
            Ok(())
        })
    }

    fn load_skill_injections<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<harw_session_store::InjectionRecord>>> {
        Box::pin(async move {
            Ok(lock_state(&self.injections, "load_skill_injections")?
                .get(sid.as_str())
                .cloned()
                .unwrap_or_default())
        })
    }

    fn record_agent_orchestration<'a>(
        &'a self,
        sid: &'a SessionId,
        event: &'a AgentOrchestrationEvent,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            lock_state(&self.orchestration, "record_agent_orchestration")?
                .entry(sid.as_str().to_owned())
                .or_default()
                .push(event.clone());
            Ok(())
        })
    }

    fn load_active_skill_injections<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<harw_session_store::InjectionRecord>>> {
        Box::pin(async move {
            let start = lock_state(&self.injection_epochs, "load_active_skill_injections")?
                .get(sid.as_str())
                .copied()
                .unwrap_or_default();
            Ok(
                lock_state(&self.injections, "load_active_skill_injections")?
                    .get(sid.as_str())
                    .map(|records| records.get(start..).unwrap_or_default().to_vec())
                    .unwrap_or_default(),
            )
        })
    }

    fn load_agent_orchestration<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Vec<AgentOrchestrationEvent>>> {
        Box::pin(async move {
            Ok(lock_state(&self.orchestration, "load_agent_orchestration")?
                .get(sid.as_str())
                .cloned()
                .unwrap_or_default())
        })
    }
    fn save_turn<'a>(
        &'a self,
        sid: &'a SessionId,
        item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            let mut map = lock_state(&self.inner, "save_turn")?;
            map.entry(sid.as_str().to_owned())
                .or_default()
                .push(item.clone());
            Ok(())
        })
    }

    fn save_history<'a>(
        &'a self,
        sid: &'a SessionId,
        history: &'a ConversationHistory,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            let mut map = lock_state(&self.inner, "save_history")?;
            let previous = map.insert(sid.as_str().to_owned(), history.items().to_vec());
            drop(map);
            // Wie der `history_replaced`-Marker des Transkript-Stores: nur
            // eine echte Verlaufsersetzung beginnt eine neue Injektions-Epoche,
            // ein unverändertes Neuschreiben nicht.
            if previous.is_some_and(|previous| same_items(&previous, history.items())) {
                return Ok(());
            }
            let written = lock_state(&self.injections, "save_history")?
                .get(sid.as_str())
                .map_or(0, Vec::len);
            lock_state(&self.injection_epochs, "save_history")?
                .insert(sid.as_str().to_owned(), written);
            Ok(())
        })
    }

    fn load_history<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<ConversationHistory>> {
        Box::pin(async move {
            let items = lock_state(&self.inner, "load_history")?
                .get(sid.as_str())
                .cloned()
                .unwrap_or_default();
            let mut history = ConversationHistory::from_items(items);
            repair_open_tool_calls(&mut history);
            Ok(history)
        })
    }

    fn save_session_state<'a>(
        &'a self,
        sid: &'a SessionId,
        state: &'a SessionStateSnapshot,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            lock_state(&self.states, "save_session_state")?
                .insert(sid.as_str().to_owned(), state.clone());
            Ok(())
        })
    }

    fn load_session_state<'a>(
        &'a self,
        sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<Option<SessionStateSnapshot>>> {
        Box::pin(async move {
            Ok(lock_state(&self.states, "load_session_state")?
                .get(sid.as_str())
                .cloned())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn session() -> SessionId {
        SessionId::from_str("state-store-test")
    }

    fn transcript_thread(sid: &SessionId) -> ThreadRef {
        ThreadRef::from_str(format!("core-session:{}", sid.as_str()))
    }

    fn error_item(message: &str) -> TurnItem {
        TurnItem::Error(harw_protocol::items::ErrorItem {
            id: harw_types::ItemId::new(),
            message: message.to_owned(),
            retryable: false,
        })
    }

    #[tokio::test]
    async fn child_information_receipt_uses_committed_archive_after_reopen_and_compaction()
    -> TestResult {
        use harw_protocol::{e2ee::child_info::SealedChildInfo, items::BackgroundResultItem};
        use harw_session_store::TranscriptRecord;
        use harw_types::background_result::BackgroundResult;

        let directory = tempfile::tempdir().map_err(ctx("transcript dir"))?;
        let archive = || TranscriptStore::new(directory.path());
        let parent = SessionId::new();
        let child = SessionId::new();
        let info = SealedChildInfo::new([7; 16], "a result from the child")
            .map_err(|_| TestError::Missing("sealed child information"))?;
        let id = info
            .delivery_id(&child, &parent)
            .map_err(|_| TestError::Missing("sealed information identity"))?;
        let result = BackgroundResult::capture_with_id(
            id,
            parent.clone(),
            BackgroundSource::ChildMessage {
                child: child.clone(),
                question: false,
            },
            info.text().to_owned(),
        )
        .ok_or(TestError::Missing("child information result"))?;
        let item = TurnItem::BackgroundResult(BackgroundResultItem {
            turn: TurnId::new(),
            result: result.clone(),
        });
        let store = TranscriptStateStore::new(archive(), transcript_thread);
        assert!(
            !store
                .has_archived_child_info(&parent, &child, result.id(), result.digest())
                .await?
        );
        assert!(store.save_background_result(&parent, &item).await?);
        store
            .save_history(&parent, &ConversationHistory::new())
            .await?;
        drop(store);

        let reopened = TranscriptStateStore::new(archive(), transcript_thread);
        assert!(reopened.load_history(&parent).await?.items().is_empty());
        assert!(
            reopened
                .has_archived_child_info(&parent, &child, result.id(), result.digest())
                .await?
        );
        assert!(
            reopened
                .has_archived_child_info(
                    &parent,
                    &child,
                    result.id(),
                    ContentDigest::of(b"wrong result"),
                )
                .await
                .is_err()
        );

        let retry = TurnItem::BackgroundResult(BackgroundResultItem {
            turn: TurnId::new(),
            result: result.clone(),
        });
        let sequence_before_retry = recovered_next_sequence(&archive(), &parent)?;
        assert!(!reopened.save_background_result(&parent, &retry).await?);
        assert!(reopened.load_history(&parent).await?.items().is_empty());
        let changed = BackgroundResult::capture_with_id(
            result.id().clone(),
            parent.clone(),
            result.source().clone(),
            "replacement text".to_owned(),
        )
        .ok_or(TestError::Missing("conflicting child information"))?;
        let changed = TurnItem::BackgroundResult(BackgroundResultItem {
            turn: TurnId::new(),
            result: changed,
        });
        assert!(
            reopened
                .save_background_result(&parent, &changed)
                .await
                .is_err()
        );
        assert_eq!(
            recovered_next_sequence(&archive(), &parent)?,
            sequence_before_retry
        );

        let archive = archive();
        let sequence = recovered_next_sequence(&archive, &parent)?;
        let thread = transcript_thread(&parent);
        archive.append_group(&[
            TranscriptRecord::new(
                parent.clone(),
                thread.clone(),
                sequence,
                jiff::Timestamp::now(),
                RecordKind::Lifecycle,
                serde_json::json!({"marker": "history_replace_started", "item_count": 1}),
            ),
            TranscriptRecord::new(
                parent.clone(),
                thread,
                sequence + 1,
                jiff::Timestamp::now(),
                RecordKind::Item,
                serde_json::to_value(&item)?,
            ),
        ])?;
        assert!(
            reopened
                .has_archived_child_info(&parent, &child, result.id(), result.digest())
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn in_memory_store_round_trips_history() -> TestResult {
        let store = InMemoryStateStore::new();
        let mut history = ConversationHistory::new();
        history.push_user_text("hello");

        store.save_history(&session(), &history).await?;

        assert_eq!(store.session_count(), 1);
        assert_eq!(store.turn_count(&session()), 1);
        let loaded = store.load_history(&session()).await?;
        assert_eq!(
            serde_json::to_value(loaded.items())?,
            serde_json::to_value(history.items())?
        );
        Ok(())
    }

    fn injection(skill: &str) -> harw_session_store::InjectionRecord {
        harw_session_store::InjectionRecord {
            skill: skill.to_owned(),
            section: None,
            trigger_kind: "keyword".to_owned(),
            trigger_key: skill.to_owned(),
            bytes: 10,
            turn_id: "turn-1".to_owned(),
            trust: "instruction".to_owned(),
            sha256: "ab".repeat(32),
            text: Some(format!("# Skill: {skill}")),
        }
    }

    /// PL-97 H7: the active injection records are those after the last
    /// history replacement, in both stores; the full archive stays complete.
    #[tokio::test]
    async fn active_skill_injections_start_after_the_last_history_replacement() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let durable =
            TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        let memory = InMemoryStateStore::new();
        let stores: [&dyn StateStore; 2] = [&durable, &memory];
        let sid = session();
        for store in stores {
            assert!(store.load_active_skill_injections(&sid).await?.is_empty());
            store
                .record_skill_injection(&sid, &injection("old"))
                .await?;
            let mut history = ConversationHistory::new();
            history.push_user_text("hello");
            store.save_history(&sid, &history).await?;
            assert!(store.load_active_skill_injections(&sid).await?.is_empty());
            store
                .record_skill_injection(&sid, &injection("new"))
                .await?;
            let active = store.load_active_skill_injections(&sid).await?;
            assert_eq!(active, vec![injection("new")]);
            assert_eq!(store.load_skill_injections(&sid).await?.len(), 2);
        }
        Ok(())
    }

    /// PL-97 H7 review: `save_history` with an unchanged history (e.g. the
    /// turn-start hard compact persisting a no-op outcome) keeps the live
    /// injector's excerpts, so it must not open a new context epoch; a real
    /// replacement still does.
    #[tokio::test]
    async fn an_unchanged_save_history_keeps_the_active_skill_injections() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let durable =
            TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        let memory = InMemoryStateStore::new();
        let stores: [&dyn StateStore; 2] = [&durable, &memory];
        let sid = session();
        for store in stores {
            let mut history = ConversationHistory::new();
            history.push_user_text("why does the borrow checker complain?");
            store.save_history(&sid, &history).await?;
            store
                .record_skill_injection(&sid, &injection("borrow"))
                .await?;
            // Appended turns, then the same history rewritten unchanged.
            history.push_assistant_text("ok", None);
            if let Some(item) = history.items().last() {
                store.save_turn(&sid, item).await?;
            }
            store.save_history(&sid, &history).await?;
            assert_eq!(
                store.load_active_skill_injections(&sid).await?,
                vec![injection("borrow")],
                "an unchanged history keeps the epoch"
            );
            let mut compacted = ConversationHistory::new();
            compacted.push_user_text("summary");
            store.save_history(&sid, &compacted).await?;
            assert!(
                store.load_active_skill_injections(&sid).await?.is_empty(),
                "a real replacement opens a new epoch"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn transcript_store_round_trips_items_with_deterministic_thread_mapping() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let store = TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        let item = error_item("durable failure");

        store.save_turn(&session(), &item).await?;

        let loaded = store.load_history(&session()).await?;
        assert_eq!(
            serde_json::to_value(loaded.items())?,
            serde_json::json!([item])
        );
        let records = TranscriptStore::new(temp.path())
            .reader(&session())?
            .collect::<harw_session_store::SessionStoreResult<Vec<_>>>()?;
        assert_eq!(records[0].thread, transcript_thread(&session()));
        assert_eq!(records[0].sequence, 0);
        Ok(())
    }

    #[tokio::test]
    async fn transcript_store_save_history_replaces_after_compaction() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let sid = session();
        let store = TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);

        store.save_turn(&sid, &error_item("pre-compact 1")).await?;
        store.save_turn(&sid, &error_item("pre-compact 2")).await?;
        store.save_turn(&sid, &error_item("pre-compact 3")).await?;

        let compacted_item = error_item("compacted summary");
        let compacted = ConversationHistory::from_items(vec![compacted_item.clone()]);
        store.save_history(&sid, &compacted).await?;

        let loaded = store.load_history(&sid).await?;
        assert_eq!(
            serde_json::to_value(loaded.items())?,
            serde_json::json!([compacted_item]),
            "load_history must return exactly the compacted item, not old + new"
        );
        Ok(())
    }

    #[tokio::test]
    async fn transcript_store_save_history_marker_keeps_later_appended_items() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let sid = session();
        let store = TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);

        store.save_turn(&sid, &error_item("pre-compact 1")).await?;
        store.save_turn(&sid, &error_item("pre-compact 2")).await?;
        store.save_turn(&sid, &error_item("pre-compact 3")).await?;

        let compacted_item = error_item("compacted summary");
        let compacted = ConversationHistory::from_items(vec![compacted_item.clone()]);
        store.save_history(&sid, &compacted).await?;

        let new_item = error_item("post-compact turn");
        store.save_turn(&sid, &new_item).await?;

        let loaded = store.load_history(&sid).await?;
        assert_eq!(
            serde_json::to_value(loaded.items())?,
            serde_json::json!([compacted_item, new_item]),
            "items appended after the history_replaced marker must accumulate normally"
        );
        Ok(())
    }

    #[tokio::test]
    async fn transcript_store_load_session_state_unaffected_by_history_replaced_marker()
    -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let sid = session();
        let store = TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);

        store.save_turn(&sid, &error_item("pre-compact")).await?;
        store
            .save_session_state(&sid, &snapshot(InteractionMode::Plan, 2))
            .await?;
        let compacted = ConversationHistory::from_items(vec![error_item("compacted summary")]);
        store.save_history(&sid, &compacted).await?;

        let loaded_state = store.load_session_state(&sid).await?;
        assert_eq!(
            loaded_state,
            Some(snapshot(InteractionMode::Plan, 2)),
            "the history_replaced marker must never be mistaken for a session-state snapshot"
        );
        Ok(())
    }

    #[tokio::test]
    async fn fork_cursor_is_published_only_by_successful_process_local_writes() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let sid = session();
        let writer =
            TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        assert_eq!(writer.committed_fork_head(&sid)?, None);
        writer.save_turn(&sid, &error_item("one")).await?;
        assert_eq!(writer.committed_fork_head(&sid)?, Some(1));

        let reopened =
            TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        assert_eq!(reopened.load_history(&sid).await?.items().len(), 1);
        assert_eq!(
            reopened.committed_fork_head(&sid)?,
            None,
            "raw replay proves no writer horizon"
        );

        let updated = ConversationHistory::from_items(vec![error_item("replacement")]);
        writer.save_history(&sid, &updated).await?;
        assert_eq!(
            writer.committed_fork_head(&sid)?,
            Some(4),
            "start/item/commit all fsynced"
        );
        Ok(())
    }

    // One more store on the same directory, like another process.
    fn store_at(root: &std::path::Path) -> TranscriptStateStore {
        TranscriptStateStore::new(TranscriptStore::new(root), transcript_thread)
    }

    async fn bookkeeping(store: &TranscriptStateStore, sid: &SessionId) -> TestResult {
        store
            .save_session_state(sid, &snapshot(InteractionMode::Work, 3))
            .await?;
        Ok(())
    }

    fn sequences(root: &std::path::Path, sid: &SessionId) -> Result<Vec<u64>, TestError> {
        Ok(TranscriptStore::new(root)
            .reader(sid)?
            .map(|record| record.map(|record| record.sequence))
            .collect::<harw_session_store::SessionStoreResult<Vec<_>>>()?)
    }

    #[tokio::test]
    async fn own_bookkeeping_after_a_turn_is_recognised() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let sid = session();
        let store = store_at(temp.path());
        assert_eq!(store.own_head_since(&sid, 0)?, None, "nothing written yet");
        store.save_turn(&sid, &error_item("turn")).await?;
        assert_eq!(store.own_head_since(&sid, 1)?, Some(1));
        for next in 2..5 {
            bookkeeping(&store, &sid).await?;
            assert_eq!(store.own_head_since(&sid, 1)?, Some(next));
        }
        assert_eq!(store.own_head_since(&sid, 0)?, None, "the item came later");
        assert_eq!(store.own_head_since(&sid, 5)?, None, "past the end");

        // Conversation content is never skipped, only a later cursor is good.
        store.save_turn(&sid, &error_item("outside")).await?;
        assert_eq!(store.own_head_since(&sid, 4)?, None);
        assert_eq!(store.own_head_since(&sid, 5)?, Some(5));
        let history = ConversationHistory::from_items(vec![error_item("short")]);
        store.save_history(&sid, &history).await?;
        assert_eq!(store.own_head_since(&sid, 5)?, None);
        assert_eq!(store.own_head_since(&sid, 8)?, Some(8));
        bookkeeping(&store, &sid).await?;
        assert_eq!(store.own_head_since(&sid, 8)?, Some(9));
        Ok(())
    }

    #[tokio::test]
    async fn a_record_of_another_writer_is_never_taken_for_an_own_one() -> TestResult {
        for (before, after) in [(0, 1), (0, 3), (1, 0), (3, 0), (1, 1)] {
            let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
            let sid = session();
            let store = store_at(temp.path());
            store.save_turn(&sid, &error_item("turn")).await?;
            let foreign = store_at(temp.path());
            for _ in 0..before {
                bookkeeping(&foreign, &sid).await?;
            }
            bookkeeping(&store, &sid).await?;
            for _ in 0..after {
                bookkeeping(&foreign, &sid).await?;
            }
            assert_eq!(store.own_head_since(&sid, 1)?, None, "{before}/{after}");

            // The next own record continues after the foreign ones.
            let taken = sequences(temp.path(), &sid)?;
            bookkeeping(&store, &sid).await?;
            let now = sequences(temp.path(), &sid)?;
            assert!(now.last().is_some_and(|last| !taken.contains(last)));
            assert_eq!(store.own_head_since(&sid, 1)?, None, "{before}/{after}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_first_own_record_after_a_restart_starts_a_run() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let sid = session();
        let earlier = store_at(temp.path());
        earlier.save_turn(&sid, &error_item("before")).await?;
        earlier.save_turn(&sid, &error_item("restart")).await?;
        drop(earlier);

        let store = store_at(temp.path());
        assert_eq!(store.own_head_since(&sid, 2)?, None, "nothing written here");
        bookkeeping(&store, &sid).await?;
        assert_eq!(store.own_head_since(&sid, 2)?, Some(3));
        assert_eq!(store.own_head_since(&sid, 1)?, None, "below the run");
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_own_write_ends_the_proof() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let sid = session();
        let store = store_at(temp.path());
        store.save_turn(&sid, &error_item("turn")).await?;
        bookkeeping(&store, &sid).await?;

        // A folder at the lock path refuses every writer.
        let lock = TranscriptStore::new(temp.path())
            .transcript_path(&sid)?
            .with_extension("jsonl.lock");
        std::fs::remove_file(&lock)?;
        std::fs::create_dir(&lock)?;
        assert!(bookkeeping(&store, &sid).await.is_err());
        assert_eq!(store.own_head_since(&sid, 1)?, None);
        std::fs::remove_dir(&lock)?;

        bookkeeping(&store_at(temp.path()), &sid).await?;
        assert_eq!(store.own_head_since(&sid, 1)?, None);
        // Now committed cursor and file head agree again, the proof does not.
        bookkeeping(&store, &sid).await?;
        assert_eq!(store.committed_fork_head(&sid)?, Some(4));
        assert_eq!(store.own_head_since(&sid, 1)?, None);
        assert_eq!(store.own_head_since(&sid, 3)?, Some(4));
        Ok(())
    }

    #[tokio::test]
    async fn an_own_write_still_heals_a_torn_foreign_tail() -> TestResult {
        use std::io::Write as _;

        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let sid = session();
        let store = store_at(temp.path());
        store.save_turn(&sid, &error_item("turn")).await?;
        std::fs::OpenOptions::new()
            .append(true)
            .open(TranscriptStore::new(temp.path()).transcript_path(&sid)?)?
            .write_all(b"{\"torn")?;
        assert_eq!(store.own_head_since(&sid, 1)?, None);
        bookkeeping(&store, &sid).await?;
        assert_eq!(sequences(temp.path(), &sid)?, [0, 1]);
        assert_eq!(store.own_head_since(&sid, 1)?, Some(2));
        Ok(())
    }

    #[test]
    fn a_replaced_core_is_declared_per_child() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let store = store_at(temp.path());
        let child = SessionId::from_str("replaced-child");
        assert!(!store.core_replaced(&child));
        store.declare_core_replaced(&child)?;
        assert!(store.core_replaced(&child));
        assert!(!store.core_replaced(&session()));

        let other = InMemoryStateStore::new();
        other.declare_core_replaced(&child)?;
        assert!(!other.core_replaced(&child), "the default knows nothing");
        Ok(())
    }

    #[tokio::test]
    async fn transcript_store_recovers_sequence_and_serializes_concurrent_saves() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let initial =
            TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        initial
            .save_turn(&session(), &error_item("before restart"))
            .await?;

        let recovered =
            TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        let first = error_item("first concurrent save");
        let second = error_item("second concurrent save");
        let session_id = session();
        let (first_result, second_result) = tokio::join!(
            recovered.save_turn(&session_id, &first),
            recovered.save_turn(&session_id, &second),
        );
        first_result?;
        second_result?;

        let sequences = TranscriptStore::new(temp.path())
            .reader(&session())?
            .collect::<harw_session_store::SessionStoreResult<Vec<_>>>()?
            .into_iter()
            .map(|record| record.sequence)
            .collect::<Vec<_>>();
        assert_eq!(sequences, vec![0, 1, 2]);
        Ok(())
    }

    #[tokio::test]
    async fn a_declared_session_opens_with_the_internal_marker_and_reloads() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let disk = TranscriptStore::new(temp.path());
        let store = TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        let turn_first = SessionId::from_str("declared-turn");
        let history_first = SessionId::from_str("declared-history");
        let ordinary = SessionId::from_str("undeclared");
        let item = error_item("child result");

        store.declare_internal_session(&turn_first).await?;
        store.declare_internal_session(&history_first).await?;
        assert!(
            !disk.transcript_path(&turn_first)?.exists(),
            "declaring writes nothing"
        );
        store.save_turn(&turn_first, &item).await?;
        store
            .save_history(
                &history_first,
                &ConversationHistory::from_items(vec![item.clone()]),
            )
            .await?;
        store.save_turn(&ordinary, &item).await?;

        for sid in [&turn_first, &history_first] {
            assert_eq!(disk.session_purpose(sid)?, Some(SessionPurpose::Internal));
            assert_eq!(
                disk.catalog_session_purpose(sid)?,
                Some(SessionPurpose::Internal)
            );
            let sequences = disk
                .reader(sid)?
                .map(|record| record.map(|record| record.sequence))
                .collect::<harw_session_store::SessionStoreResult<Vec<_>>>()?;
            assert_eq!(
                sequences,
                (0..u64::try_from(sequences.len()).map_err(ctx("record count"))?)
                    .collect::<Vec<_>>()
            );
            let reopened =
                TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
            assert_eq!(
                serde_json::to_value(reopened.load_history(sid).await?.items())?,
                serde_json::json!([item])
            );
        }
        assert_eq!(disk.catalog_session_purpose(&ordinary)?, None);
        assert_eq!(disk.reader(&ordinary)?.count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_declaration_never_relabels_or_blocks_an_existing_transcript() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let sid = session();
        TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread)
            .save_turn(&sid, &error_item("ordinary opening"))
            .await?;

        let store = TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        store.declare_internal_session(&sid).await?;
        store.save_turn(&sid, &error_item("later write")).await?;

        let disk = TranscriptStore::new(temp.path());
        assert_eq!(disk.catalog_session_purpose(&sid)?, None);
        assert_eq!(store.load_history(&sid).await?.items().len(), 2);

        // A mounted purpose keeps its strict check.
        drop(store);
        let mounted =
            TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread)
                .with_creation_purpose(SessionPurpose::Dream);
        assert!(
            mounted
                .save_turn(&sid, &error_item("must not append"))
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn transcript_store_rejects_sequence_exhaustion_during_recovery() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let sid = session();
        let record = harw_session_store::TranscriptRecord::new(
            sid.clone(),
            transcript_thread(&sid),
            u64::MAX,
            jiff::Timestamp::now(),
            RecordKind::Item,
            serde_json::to_value(error_item("sequence exhaustion fixture"))?,
        );
        TranscriptStore::new(temp.path()).append(&record)?;

        let store = TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        let Err(error) = store.save_turn(&sid, &error_item("must not append")).await else {
            return Err(TestError::Unexpected(
                "sequence exhaustion must be rejected".to_owned(),
            ));
        };

        assert!(matches!(
            error,
            StateStoreError::SequenceExhausted { session } if session.as_str() == sid.as_str()
        ));
        Ok(())
    }

    #[tokio::test]
    async fn poisoned_mutex_is_reported_by_store_operations() -> TestResult {
        let store = InMemoryStateStore::new();
        std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                // Absichtliche Panik in einem gescopten Thread: einziger Weg,
                // den Mutex kontrolliert zu vergiften, um die
                // Poison-Behandlung der Store-Operationen unten zu prüfen.
                // Die Panik wird über `handle.join()` gefangen und nie in
                // diesen Test-Thread propagiert (R087-Ausnahme: bewusst
                // getestete Panik als Vergiftungsmechanismus, siehe Bericht).
                let _guard = store.inner.lock().unwrap();
                panic!("poison test");
            });
            assert!(handle.join().is_err());
        });

        let Err(error) = store
            .save_turn(
                &session(),
                &TurnItem::Error(harw_protocol::items::ErrorItem {
                    id: harw_types::ItemId::new(),
                    message: "failure".to_owned(),
                    retryable: false,
                }),
            )
            .await
        else {
            return Err(TestError::Unexpected(
                "save_turn must report the poisoned mutex".to_owned(),
            ));
        };
        assert!(matches!(
            error,
            StateStoreError::PoisonedMutex {
                operation: "save_turn"
            }
        ));
        let Err(count_error) = store.try_session_count() else {
            return Err(TestError::Unexpected(
                "try_session_count must report the poisoned mutex".to_owned(),
            ));
        };
        assert!(matches!(
            count_error,
            StateStoreError::PoisonedMutex {
                operation: "session_count"
            }
        ));
        Ok(())
    }

    #[tokio::test]
    async fn poisoned_transcript_sequence_mutex_is_reported() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let store = TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                // Siehe Kommentar in `poisoned_mutex_is_reported_by_store_operations`:
                // dieselbe absichtliche Vergiftungs-Panik, kontrolliert gefangen.
                let _guard = store.sessions.lock().unwrap();
                panic!("poison test");
            });
            assert!(handle.join().is_err());
        });

        let Err(error) = store
            .save_turn(&session(), &error_item("poisoned durable state"))
            .await
        else {
            return Err(TestError::Unexpected(
                "save_turn must report the poisoned transcript sequence mutex".to_owned(),
            ));
        };
        assert!(matches!(
            error,
            StateStoreError::PoisonedMutex {
                operation: "transcript_save_turn"
            }
        ));
        Ok(())
    }

    #[test]
    fn backend_failure_has_a_typed_error_boundary() {
        let error = StateStoreError::from(harw_session_store::SessionStoreError::NotFound {
            session: session(),
        });
        assert!(error.to_string().contains("no transcript found"));
        assert!(std::error::Error::source(&error).is_some());
    }

    fn tool_call(call_id: &str) -> TurnItem {
        TurnItem::ToolCall(harw_protocol::items::ToolCallItem {
            id: ItemId::new(),
            call_id: ToolCallId::from_str(call_id),
            tool_name: "fs.read".to_owned(),
            arguments: serde_json::json!({}),
        })
    }

    fn tool_result(call_id: &str) -> TurnItem {
        TurnItem::ToolResult(ToolResultItem {
            id: ItemId::new(),
            call_id: ToolCallId::from_str(call_id),
            result: ToolCallResult::success(serde_json::json!("ok")),
            duration_ms: 1,
            trust: ResultTrust::Untrusted,
        })
    }

    fn user_item(text: &str) -> TurnItem {
        let mut history = ConversationHistory::new();
        history.push_user_text(text);
        history.items()[0].clone()
    }

    fn kinds(history: &ConversationHistory) -> Vec<String> {
        history
            .items()
            .iter()
            .map(|item| match item {
                TurnItem::ToolCall(call) => format!("call:{}", call.call_id.as_str()),
                TurnItem::ToolResult(result) => format!("result:{}", result.call_id.as_str()),
                TurnItem::UserMessage(_) => "user".to_owned(),
                _ => "other".to_owned(),
            })
            .collect()
    }

    #[test]
    fn test_repair_open_tool_calls_inserts_runtime_error_at_end_of_round() -> TestResult {
        let mut history = ConversationHistory::from_items(vec![
            tool_call("a"),
            tool_call("b"),
            tool_result("b"),
            user_item("next"),
        ]);

        let repaired = repair_open_tool_calls(&mut history);

        assert_eq!(repaired, vec![ToolCallId::from_str("a")]);
        assert_eq!(
            kinds(&history),
            vec!["call:a", "call:b", "result:b", "result:a", "user"]
        );
        let TurnItem::ToolResult(synthetic) = &history.items()[3] else {
            return Err(TestError::Unexpected(
                "synthetic result expected at index 3".to_owned(),
            ));
        };
        assert_eq!(synthetic.trust, ResultTrust::Runtime);
        assert_eq!(
            synthetic.result,
            ToolCallResult::error(INTERRUPTED_TOOL_CALL_MESSAGE)
        );
        assert_eq!(synthetic.id.as_str(), "synthetic-result-a");
        Ok(())
    }

    #[test]
    fn test_repair_open_tool_calls_is_idempotent_and_keeps_answered_history() {
        let mut history = ConversationHistory::from_items(vec![tool_call("a")]);
        assert_eq!(repair_open_tool_calls(&mut history).len(), 1);
        assert_eq!(kinds(&history), vec!["call:a", "result:a"]);

        assert!(repair_open_tool_calls(&mut history).is_empty());
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn test_repair_open_tool_calls_never_duplicates_a_late_result() {
        let mut history = ConversationHistory::from_items(vec![
            tool_call("a"),
            user_item("interleaved"),
            tool_result("a"),
        ]);

        assert!(repair_open_tool_calls(&mut history).is_empty());
        assert_eq!(history.len(), 3);
    }

    #[tokio::test]
    async fn test_load_history_repairs_open_calls_in_both_stores() -> TestResult {
        let sid = session();
        let memory = InMemoryStateStore::new();
        let persisted = ConversationHistory::from_items(vec![user_item("q"), tool_call("open")]);
        memory.save_history(&sid, &persisted).await?;
        let loaded = memory.load_history(&sid).await?;
        assert_eq!(kinds(&loaded), vec!["user", "call:open", "result:open"]);

        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let durable =
            TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        durable.save_history(&sid, &persisted).await?;
        let loaded = durable.load_history(&sid).await?;
        assert_eq!(kinds(&loaded), vec!["user", "call:open", "result:open"]);
        Ok(())
    }

    fn snapshot(mode: InteractionMode, input_tokens: u64) -> SessionStateSnapshot {
        let mut activation = SessionActivation::new(ToolProfile::Full);
        activation.disable_tool(ToolName::new("fs.write"));
        let names = ["fs.read", "fs.write"];
        SessionStateSnapshot {
            version: SESSION_STATE_VERSION,
            mode,
            total_usage: TokenUsage {
                cache_separate: false,
                input_tokens,
                output_tokens: 2,
                reasoning_tokens: None,
                cached_tokens: None,
                cache_write_tokens: None,
            },
            executable_snapshot_id: None,
            base_activation: ActivationSnapshot::capture(
                &SessionActivation::default(),
                names.iter().copied(),
            ),
            activation: ActivationSnapshot::capture(&activation, names.iter().copied()),
        }
    }

    #[tokio::test]
    async fn test_transcript_session_state_latest_wins_and_ignores_foreign_lifecycle() -> TestResult
    {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let sid = session();
        let store = TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        assert_eq!(store.load_session_state(&sid).await?, None);

        store
            .save_session_state(&sid, &snapshot(InteractionMode::Plan, 1))
            .await?;
        store.save_turn(&sid, &error_item("between")).await?;
        store
            .save_session_state(&sid, &snapshot(InteractionMode::Explore, 7))
            .await?;
        store
            .append_record(
                &sid,
                RecordKind::Lifecycle,
                serde_json::json!({ "event": "opened" }),
            )
            .await?;

        let restarted =
            TranscriptStateStore::new(TranscriptStore::new(temp.path()), transcript_thread);
        let loaded = restarted.load_session_state(&sid).await?;
        assert_eq!(loaded, Some(snapshot(InteractionMode::Explore, 7)));
        let history = restarted.load_history(&sid).await?;
        assert_eq!(
            history.len(),
            1,
            "state records never leak into the history"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_in_memory_session_state_round_trips() -> TestResult {
        let store = InMemoryStateStore::new();
        let sid = session();
        store
            .save_session_state(&sid, &snapshot(InteractionMode::Work, 3))
            .await?;
        assert_eq!(
            store.load_session_state(&sid).await?,
            Some(snapshot(InteractionMode::Work, 3))
        );
        Ok(())
    }

    #[test]
    fn test_activation_snapshot_round_trip_preserves_probed_visibility() {
        let mut activation = SessionActivation::new(ToolProfile::Minimal);
        activation.enable_tool(ToolName::new("fs.read"));
        let captured =
            ActivationSnapshot::capture(&activation, ["fs.read", "fs.write"].iter().copied());

        let restored = captured.to_activation();

        assert_eq!(restored.profile(), ToolProfile::Minimal);
        assert!(restored.is_tool_enabled(&ToolName::new("fs.read")));
        assert!(!restored.is_tool_enabled(&ToolName::new("fs.write")));
        assert!(!restored.is_tool_enabled(&ToolName::new("unprobed")));
    }

    #[tokio::test]
    async fn test_transcript_store_parallel_sessions_get_independent_sequences() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let store = Arc::new(TranscriptStateStore::new(
            TranscriptStore::new(temp.path()),
            transcript_thread,
        ));
        let mut handles = Vec::new();
        for session_index in 0..2 {
            for item_index in 0..5 {
                let store = Arc::clone(&store);
                handles.push(tokio::spawn(async move {
                    let sid = SessionId::from_str(format!("parallel-{session_index}"));
                    store
                        .save_turn(&sid, &error_item(&format!("item {item_index}")))
                        .await
                }));
            }
        }
        for handle in handles {
            handle
                .await
                .map_err(ctx("spawned save_turn task does not panic"))??;
        }

        for session_index in 0..2 {
            let mut sequences = TranscriptStore::new(temp.path())
                .reader(&SessionId::from_str(format!("parallel-{session_index}")))?
                .collect::<harw_session_store::SessionStoreResult<Vec<_>>>()?
                .into_iter()
                .map(|record| record.sequence)
                .collect::<Vec<_>>();
            sequences.sort_unstable();
            assert_eq!(sequences, (0..5).collect::<Vec<u64>>());
        }
        Ok(())
    }
}
