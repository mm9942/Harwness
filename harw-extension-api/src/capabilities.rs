//! Capabilities — was eine Extension DARF.

use crate::target_offer::{SelectionRecord, TargetOrigin, UnsuitableTarget};
use harw_authority::{Permission, SandboxSpec};
use harw_catalog::AgentSuggestions;
use harw_context::ContextCeiling;
use harw_types::{SessionId, ToolCallId, WorkId};
use jiff::Timestamp;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;

pub type SpawnFuture<'a> =
    Pin<Box<dyn Future<Output = Result<SessionId, AgentSpawnError>> + Send + 'a>>;

/// Stable handle returned when an admitted child is submitted to Harw's job runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentJobHandle {
    /// Durable job identity. This is the primary lifecycle handle.
    pub work_id: WorkId,
    /// Agent session driven by the job.
    pub child: SessionId,
}

/// Future returned by [`AgentJobSubmitter`].
pub type AgentJobFuture<'a> =
    Pin<Box<dyn Future<Output = Result<AgentJobHandle, AgentSpawnError>> + Send + 'a>>;

/// Submits an already-admitted child into the durable job runtime.
///
/// The submit call is intentionally non-blocking with respect to the child:
/// success means the job has been durably admitted and its driver task has
/// been scheduled. Callers use the returned [`WorkId`] for status, result,
/// cancellation and waiting instead of holding the parent turn open.
pub trait AgentJobSubmitter: Send + Sync {
    /// Submit `child` as a durable agent job and return immediately after
    /// admission/scheduling.
    fn submit_child<'a>(
        &'a self,
        child: &'a SessionId,
        task: Option<&'a str>,
    ) -> AgentJobFuture<'a>;

    /// Opens the recovery gate of a submitter that was built closed.
    ///
    /// The host calls this once the session is published, so an abandoned
    /// build never touches durable work. The default is a no-op: submitters
    /// without a gate, including the adapter handed to children, ignore it.
    /// Repeated calls are harmless, and the call grants no authority.
    fn start_recovery(&self) {}
}

/// Handoff: Sub-Agent starten.
pub trait AgentSpawner: Send + Sync {
    /// Spawn a governed child with immutable parent-derived context.
    ///
    /// There is intentionally no context-free fallback: a spawner that does
    /// not receive this authority cannot prove that the child has inherited
    /// its parent's workspace and permissions. Implementations must validate
    /// the role and apply the sandbox before allocating a child session.
    fn spawn_child<'a>(
        &'a self,
        role: &'a str,
        input: SpawnInput,
        sandbox: SandboxSpec,
        suggestions: Option<AgentSuggestions>,
    ) -> SpawnFuture<'a>;

    /// The core calls this only after it has correlated a child result to the
    /// parent handoff. Managed spawners use it to release concurrency slots.
    /// A no-op default keeps isolated test/dummy spawners lightweight; it does
    /// not grant any authority.
    fn child_finished(&self, _child: &SessionId) {}

    /// Notify the spawner that a terminal child result has been durably written
    /// to the parent, including the result's completion timestamp. The core
    /// invokes this only after that durable write succeeds. Implementations
    /// must surface failures so the child lease is preserved for recovery.
    ///
    /// The default keeps legacy spawners compatible by delegating to
    /// [`Self::child_finished`] and reporting success.
    fn child_completed(
        &self,
        child: &SessionId,
        _completed_at: Timestamp,
    ) -> Result<(), AgentSpawnError> {
        self.child_finished(child);
        Ok(())
    }

    /// Sichtbare Delegationsziele für `parent_session_id` (Addendum F+G,
    /// Nachtrag F — Delegationsprojektion).
    ///
    /// # Description
    /// Namen registrierter Rollen, an die `parent_session_id` laut
    /// derselben zwei Prädikaten delegieren dürfte, die auch die echte
    /// Admission durchsetzt (`can_delegate_to` /
    /// `harw_core::delegation_visibility::visible_delegation_targets`). Ein
    /// Aufrufer (`harw-core/src/turn_loop.rs`) hängt daraus — nur wenn die
    /// Liste nicht leer ist — einen deterministischen Kontextblock an die
    /// Modellanfrage an.
    ///
    /// Der Default liefert immer eine leere Liste, damit bestehende
    /// [`AgentSpawner`]-Implementierungen (Tests, Dummy-Spawner) ohne
    /// Änderung weiter kompilieren; sie zeigen dann schlicht keine
    /// Delegationsziele an.
    ///
    /// # Arguments
    /// - `parent_session_id` (`&SessionId`): der delegieren wollende Agent.
    ///
    /// # Returns
    /// Exakte, sortierte registrierte Rollennamen; leer, wenn nichts
    /// sichtbar ist oder die Implementierung diese Projektion nicht anbietet.
    fn delegation_target_names(&self, _parent_session_id: &SessionId) -> Vec<String> {
        Vec::new()
    }

    /// Runde 5, Teil K: `true`, wenn `child` abgekoppelt im Hintergrund
    /// weiterläuft, obwohl sein Elternteil das Handoff-Ergebnis schon
    /// bekommen hat. Der Kern meldet dann **kein** `ChildCompleted` beim
    /// Wiederaufnehmen des Elternteils (das Kind ist nicht fertig); der
    /// Hintergrund-Treiber meldet es beim echten Ende. Der Default `false`
    /// lässt jede andere Implementierung unverändert.
    fn child_runs_in_background(&self, _child: &SessionId) -> bool {
        false
    }

    /// Runde 9, E3: die Rolle, mit der `caller` sein eigenes, bereits
    /// beendetes Kind `child_id` fortsetzen kann (`continue_from`). Der Kern
    /// macht daraus bei `agent.message` an ein beendetes Kind eine
    /// Fortsetzung mit der Nachricht als Auftrag. `None` für fremde,
    /// unbekannte, laufende oder nicht fortsetzbare Kinder; der Default
    /// `None` lässt jede andere Implementierung unverändert.
    fn resumable_child_role(&self, _caller: &SessionId, _child_id: &str) -> Option<String> {
        None
    }

    /// Snapshot of pending background results for the exact parent. The core
    /// acknowledges only the exact records it durably delivered.
    fn pending_background_notices(&self, _parent: &SessionId) -> Vec<PendingBackgroundNotice> {
        Vec::new()
    }

    fn acknowledge_background_notices(&self, _parent: &SessionId, _ids: &[harw_types::ItemId]) {}

    /// Zahl der noch laufenden Hintergrund-Kinder von `parent`. Default `0`.
    fn running_background_children(&self, _parent: &SessionId) -> usize {
        0
    }

    /// Bricht alle laufenden Hintergrund-Kinder von `parent` ab (z. B. wenn
    /// dessen Turn abgebrochen wird oder sein Budget endet, während er auf
    /// sie wartet). Liefert die Zahl angeforderter Abbrüche. Default `0`.
    fn cancel_background_children(&self, _parent: &SessionId, _reason: &str) -> usize {
        0
    }

    /// Plan R9, Teil C/E1: die sichtbaren Delegationsziele von
    /// `parent_session_id` samt Katalogdaten, gefiltert nach Plan-Modus.
    ///
    /// # Description
    /// Dieselbe Sichtbarkeit wie [`Self::delegation_target_names`], zusätzlich
    /// die Plan-Modus-Regel: im Plan-Modus bleiben nur lesende Ziele
    /// delegierbar; die übrigen sichtbaren Ziele stehen in
    /// [`DelegationTargets::withheld_by_plan_mode`] (nur für eine benannte
    /// Ablehnung, nie als Angebot). `plan_mode` ist der Modus, den der
    /// Aufrufer selbst kennt (die Sitzung der Wurzel); eine Implementierung
    /// darf zusätzlich einen geerbten Plan-Modus berücksichtigen.
    ///
    /// Der Default kennt weder Lese-Eigenschaft noch Katalogdaten: außerhalb
    /// des Plan-Modus liefert er die Namen aus
    /// [`Self::delegation_target_names`], im Plan-Modus kein Ziel (das
    /// Verhalten vor Plan R9).
    ///
    /// # Errors
    /// [`DelegationUnavailable`] mit benanntem Grund (Resttiefe 0, fehlender
    /// Spawn-Kontext) — nie ein Katalog-Orakel: der Grund betrifft allein den
    /// Aufrufer.
    fn delegation_targets(
        &self,
        parent_session_id: &SessionId,
        plan_mode: bool,
    ) -> Result<DelegationTargets, DelegationUnavailable> {
        let names = self.delegation_target_names(parent_session_id);
        let infos = names.into_iter().map(DelegationTargetInfo::named).collect();
        Ok(if plan_mode {
            DelegationTargets {
                targets: Vec::new(),
                plan_mode,
                withheld_by_plan_mode: infos,
                unsuitable: Vec::new(),
            }
        } else {
            DelegationTargets {
                targets: infos,
                plan_mode,
                withheld_by_plan_mode: Vec::new(),
                unsuitable: Vec::new(),
            }
        })
    }

    /// Plan R9, E1: der Aufrufer meldet seinen aktuellen Interaktionsmodus
    /// (`plan_mode = true` im Plan-Modus), damit eine Implementierung ihn an
    /// Kinder vererben kann, deren Elternteil sie sonst nicht beobachtet (die
    /// extern gefahrene Wurzelsitzung). Der Default ignoriert die Meldung.
    fn note_caller_mode(&self, _caller: &SessionId, _plan_mode: bool) {}

    /// Der Kern meldet **vor** dem Start, wie das Ziel der Übergabe
    /// `handoff_call_id` gewählt wurde.
    ///
    /// # Description
    /// Der Datensatz stammt aus [`crate::target_offer::select_target`], nie
    /// aus Modell-Argumenten; ein gleichnamiges Feld des Modells verwirft der
    /// Kern. Eine Implementierung schreibt ihn an den Start des Kindes und
    /// verwirft ihn, wenn die Admission scheitert oder eine andere Rolle
    /// nennt. Er verleiht keine Rechte. Der Default ignoriert die Meldung.
    fn note_selection(
        &self,
        _parent: &SessionId,
        _handoff_call_id: &ToolCallId,
        _record: SelectionRecord,
    ) {
    }

    /// Prüft die Bitte eines Aufrufers, einem laufenden Orchestrator ein
    /// befristetes Weitergaberecht zu geben, **bevor** jemand gefragt wird.
    ///
    /// # Description
    /// Eine Implementierung legt die geprüfte Bitte unter `caller` und
    /// `call_id` bereit und liefert den Fragetext für die Nutzerin. Gewährt
    /// ist damit noch nichts.
    ///
    /// # Errors
    /// Ein Grund für das Modell; dann wird keine Frage gestellt. Der Default
    /// lehnt immer ab.
    fn review_grant(
        &self,
        _caller: &SessionId,
        _call_id: &ToolCallId,
        _arguments: &serde_json::Value,
    ) -> Result<String, String> {
        Err("temporary rights are not available in this session".to_owned())
    }

    /// Der Kern meldet die Antwort auf die Frage zu genau diesem Aufruf. Nur
    /// er darf sie melden, nie ein Werkzeug. Der Default ignoriert sie.
    fn note_grant_answer(&self, _caller: &SessionId, _call_id: &ToolCallId, _answer: GrantAnswer) {}

    /// Hält fest, welches Recht `session` für einen Start fehlte, damit der
    /// Orchestrator es bei seiner Wurzel erbitten kann.
    ///
    /// # Returns
    /// Die Kennung des Vermerks; `None`, wenn keiner angelegt wurde. Der
    /// Default legt nie einen an.
    fn record_missing_rights(
        &self,
        _session: &SessionId,
        _call_id: Option<&ToolCallId>,
        _missing: MissingRights,
    ) -> Option<String> {
        None
    }

    /// Die befristeten Rechte und Bitten, die `session` sehen darf. Reine
    /// Anzeige; der Default ist leer.
    fn grant_view(&self, _session: &SessionId) -> GrantView {
        GrantView::default()
    }
}

/// Was einem Orchestrator fehlte, um ein Ziel (ganz) zu starten.
///
/// Reine Daten aus der Laufzeit. Ob `target` existiert, steht bewusst nicht
/// darin: ein unbekannter und ein verborgener Name sehen gleich aus.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MissingRights {
    /// Der angefragte Zielname.
    pub target: String,
    /// `true`, wenn das Ziel selbst nicht freigegeben ist.
    pub target_not_granted: bool,
    /// Werkzeuge, die der Orchestrator nicht weitergeben darf.
    pub tools: BTreeSet<String>,
    /// Rechte, die seine Sandbox nicht hält.
    pub permissions: BTreeSet<Permission>,
}

/// Der Stand eines [`RightRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightRequestState {
    /// Noch nicht entschieden.
    Open,
    /// Ein befristetes Recht wurde dazu gewährt.
    Granted,
    /// Abgelehnt.
    Refused,
    /// Ohne Antwort abgelaufen.
    Expired,
}

/// Ein Vermerk der Laufzeit über ein fehlendes Weitergaberecht.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RightRequest {
    /// Von der Laufzeit vergebene Kennung.
    pub id: String,
    /// Der Orchestrator, dem das Recht fehlte.
    pub session: SessionId,
    /// Seine Rolle.
    pub role: String,
    /// Der Übergabe-Aufruf, bei dem es zuletzt fehlte.
    pub call_id: Option<ToolCallId>,
    /// Das Kind, das ohne die Werkzeuge gestartet ist; `None` nach einer
    /// Ablehnung.
    pub child: Option<SessionId>,
    /// Was fehlte.
    pub missing: MissingRights,
    /// `true`, sobald der Orchestrator selbst darum gebeten hat.
    pub asked: bool,
    /// Der Stand.
    pub state: RightRequestState,
}

/// Ein befristetes Weitergaberecht in der Ansicht einer Sitzung.
///
/// `None` in `uses_left` und `seconds_left` heißt „bis dieser Lauf endet“ und
/// ist nicht dasselbe wie 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantSummary {
    /// Kennung, mit der sich das Recht zurücknehmen lässt.
    pub id: String,
    /// Der Orchestrator, der es weitergeben darf.
    pub receiver: SessionId,
    /// Seine Rolle.
    pub receiver_role: String,
    /// Weitergebbare Werkzeuge.
    pub tools: BTreeSet<String>,
    /// Zusätzliche Rechte für die Sandbox des Workers.
    pub permissions: BTreeSet<Permission>,
    /// Zusätzliche Netz-Hosts für die Sandbox des Workers.
    pub hosts: BTreeSet<String>,
    /// Worker, die erst dieses Recht freigibt.
    pub targets: BTreeSet<String>,
    /// Worker, für die es gilt; leer heißt jeder, den der Orchestrator
    /// starten darf.
    pub workers: BTreeSet<String>,
    /// Verbleibende Starts.
    pub uses_left: Option<u32>,
    /// Verbleibende Zeit in Sekunden.
    pub seconds_left: Option<u64>,
    /// `true` für eine Sitzung auf dem Weg zum Empfänger: sichtbar, für ihre
    /// eigenen Worker aber nicht nutzbar.
    pub in_transit: bool,
}

/// Was eine Sitzung von den befristeten Rechten sieht.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GrantView {
    /// Geltende Rechte.
    pub rights: Vec<GrantSummary>,
    /// Bitten: für die Wurzel die offenen darunter, für einen Orchestrator
    /// die eigenen samt Ausgang.
    pub requests: Vec<RightRequest>,
}

/// Die Antwort auf die Frage zu einem befristeten Recht.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantAnswer {
    /// Die Nutzerin hat genau diesem Aufruf zugestimmt.
    Approved,
    /// Sie hat abgelehnt.
    Rejected,
    /// Es kam keine Antwort.
    TimedOut,
}

/// Katalogdaten eines sichtbaren Delegationsziels (Plan R9, Teil C).
///
/// # Beschreibung
/// Reine Daten für `agents.catalog`, die Beschreibungen der
/// `transfer_to_*`-Werkzeuge und die Plan-Modus-Regel. Sie verleihen keine
/// Rechte; die Admission prüft jedes Ziel unabhängig davon.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DelegationTargetInfo {
    /// Exakter Spawn-Name.
    pub name: String,
    /// Organisationsrolle als Label (`worker`, `child-orchestrator`, …).
    pub role: String,
    /// Einzeilige Beschreibung, falls bekannt.
    pub description: Option<String>,
    /// Fest gebundene Skills der Definition.
    pub skills: Vec<String>,
    /// Einzeilige Rechte-Zusammenfassung (Profil, lesend/schreibend, Werkzeuge).
    pub profile_summary: String,
    /// `true`, wenn das Ziel weder schreibt noch Prozesse startet.
    pub read_only: bool,
    /// Token-Budget des Ziels, falls es eines trägt.
    pub budget_tokens: Option<u64>,
    /// `true` für einen benutzerdefinierten Agenten, `false` für eine
    /// eingebaute Rolle.
    pub custom: bool,
    /// Aufgabenarten, für die sich das Ziel anbietet (`[selection]`).
    pub task_kinds: Vec<String>,
    /// Stichwörter, die im Auftrag für dieses Ziel sprechen (`[selection]`).
    pub keywords: Vec<String>,
    /// `true` für die allgemeine Definition ihrer Rolle.
    pub generic: bool,
    /// Herkunft der Definition; unbekannt gilt als die am wenigsten
    /// vertraute ([`TargetOrigin::Run`]).
    pub origin: TargetOrigin,
    /// Werkzeuge, ohne die das Ziel nicht starten darf.
    pub required_tools: Vec<String>,
    /// Rechte, ohne die das Ziel nicht starten darf. Eine Anforderung, keine
    /// Gewährung.
    pub required_permissions: BTreeSet<Permission>,
}

impl DelegationTargetInfo {
    /// Ein Ziel, von dem nur der Name bekannt ist (lesend: unbekannt, also
    /// `false` — fail-closed für den Plan-Modus).
    #[must_use]
    pub fn named(name: String) -> Self {
        Self {
            name,
            ..Self::default()
        }
    }
}

/// Die sichtbaren Delegationsziele eines Aufrufers (Plan R9, Teil C/E1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DelegationTargets {
    /// Die delegierbaren Ziele, nach Name sortiert (Cache-stabil).
    pub targets: Vec<DelegationTargetInfo>,
    /// `true`, wenn der Aufrufer (selbst oder geerbt) im Plan-Modus ist.
    pub plan_mode: bool,
    /// Sichtbare Ziele, die allein der Plan-Modus zurückhält (schreibend oder
    /// ausführend), nach Name sortiert. Nur für die benannte Ablehnung.
    pub withheld_by_plan_mode: Vec<DelegationTargetInfo>,
    /// Freigegebene Ziele, die gerade nicht starten können (Grenze erreicht,
    /// Werkzeug oder Recht fehlt), mit Grund und nach Name sortiert. Ein Ziel
    /// ohne Freigabe steht hier nie.
    pub unsuitable: Vec<UnsuitableTarget>,
}

impl DelegationTargets {
    /// Die Namen der delegierbaren Ziele in Katalogreihenfolge.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.targets
            .iter()
            .map(|target| target.name.clone())
            .collect()
    }

    /// Das delegierbare Ziel `name`, falls vorhanden.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&DelegationTargetInfo> {
        self.targets.iter().find(|target| target.name == name)
    }

    /// `true`, wenn `name` sichtbar ist, aber allein der Plan-Modus es
    /// zurückhält.
    #[must_use]
    pub fn is_withheld_by_plan_mode(&self, name: &str) -> bool {
        self.withheld_by_plan_mode
            .iter()
            .any(|target| target.name == name)
    }

    /// Kompakte Top-k-Empfehlung: die admittierten Ziele, deren Rolle, Skills,
    /// Aufgabenarten oder Stichwörter die gewünschten Tags treffen, höchstens
    /// `k` (≤ `MAX_TARGET_OFFERS`). Trifft kein Ziel, ist sie leer. Reine
    /// Darstellungshilfe — ändert weder Sichtbarkeit noch Admission.
    ///
    /// # Beschreibung
    /// `targets` ist bereits die sichtbarkeitsgefilterte, admittierte Liste;
    /// deshalb sind `granted` und `model_ready` hier immer `true`. Die echte
    /// Modellbereitschaft kommt erst mit dem Capability-Snapshot.
    #[must_use]
    pub fn offers(&self, wanted_tags: &BTreeSet<String>, k: usize) -> Vec<String> {
        let allowed: BTreeSet<String> = self.names().into_iter().collect();
        let candidates: Vec<crate::target_offer::TargetCandidate> = self
            .targets
            .iter()
            .map(|target| crate::target_offer::TargetCandidate {
                id: target.name.clone(),
                capability_tags: target
                    .skills
                    .iter()
                    .chain(&target.task_kinds)
                    .chain(&target.keywords)
                    .cloned()
                    .chain(std::iter::once(target.role.clone()))
                    .map(|tag| tag.to_lowercase())
                    .collect(),
                model_ready: true,
                granted: true,
            })
            .collect();
        crate::target_offer::offer_targets(&allowed, &candidates, wanted_tags, k)
    }
}

/// Warum ein Aufrufer gerade gar nicht delegieren kann (Plan R9, Teil C).
///
/// # Beschreibung
/// Die Meldungen nennen nur den Zustand des Aufrufers selbst, nie ein Ziel.
#[derive(Debug, Clone, PartialEq, Eq, harw_macros::HarwError)]
pub enum DelegationUnavailable {
    /// Die Spawn-Tiefe des Aufrufers ist ausgeschöpft.
    #[msg("Restliche Spawn-Tiefe 0: du darfst keine weiteren Agenten starten")]
    DepthExhausted,
    /// Für den Aufrufer liegt kein vertrauenswürdiger Spawn-Kontext vor
    /// (interner Fehler: unbekannte Sitzung, fehlender Kontext, Sperre).
    #[msg("Kein Spawn-Kontext (interner Fehler): {detail}")]
    NoSpawnContext {
        /// Technisches Detail für Log und Meldung.
        detail: String,
    },
}

#[derive(Debug, Clone)]
pub struct SpawnInput {
    /// Trusted parent correlation established by the orchestrator. This is
    /// not model-generated child context and must be validated by a managed
    /// spawner before it creates a session.
    pub parent_session_id: SessionId,
    /// Exact parent handoff call that owns this child. It is established by
    /// the core before the spawner runs and enables zombie reconciliation to
    /// deliver an error to the correct pending handoff.
    pub handoff_call_id: ToolCallId,
    pub instructions: Option<String>,
    pub context: serde_json::Value,
    /// The context ceiling the child declares wanting, carried directly
    /// alongside the rest of this handoff — not layered on in a later,
    /// separate step.
    ///
    /// # Warum hier, nicht später
    /// A managed spawner (`harw_core::child_controller::ManagedAgentSpawner::admit`)
    /// cuts this field against the parent's own ceiling in the very same
    /// admission call that derives the child's sandbox from the parent's
    /// sandbox. If the cut happened one step later — a separate function a
    /// future caller could forget to invoke — there would be a window in
    /// which a child carries a context program whose ceiling nobody has
    /// enforced yet. That window is a silent authority gap, not a crash, and
    /// gaps like that stay undiscovered far longer than a panic would.
    ///
    /// # `None` vs. `Some`
    /// `None` means the child requests no ceiling of its own; it simply
    /// inherits whatever ceiling its parent already enforces, unchanged.
    /// This is always safe — inheriting the parent's already-cut ceiling can
    /// never widen anything. `Some(ceiling)` is a declared demand that the
    /// admitting spawner must verify is already fully contained within the
    /// parent's ceiling. A demand that is not contained must cause admission
    /// to fail closed with an error naming the exceeded aspect — it must
    /// never be silently narrowed to fit, because a silently pruned demand
    /// leaves the child running with less context than its own declaration
    /// promised, and nobody is told. That is the same failure mode as a
    /// silently dropped `must_include`.
    pub ceiling: Option<ContextCeiling>,
}

/// Consequence sentence appended to every fail-fast admission rejection.
pub const FAIL_FAST_CONSEQUENCE: &str = "No further delegation can be started right now. \
Running children report their results automatically when they finish; retry the delegation \
after a completion notification.";

/// Machine-readable reason why a delegation was not admitted.
///
/// Delegated work runs only in the background and never waits for a free
/// slot: an inadmissible call fails immediately with one of these kinds, and
/// the accompanying message explains the consequence in detail.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpawnRejectionKind {
    /// The parent already has as many active children as it may have.
    CapacityExhausted {
        /// Currently active children of the parent.
        active: usize,
        /// Maximum number of simultaneously active children.
        limit: usize,
        /// Bounded list of the children occupying the slots (`id (role)`).
        active_children: Vec<String>,
    },
    /// The requested delegation depth exceeds the maximum.
    DepthExceeded {
        /// Depth the new child would have.
        depth: usize,
        /// Maximum permitted depth.
        max: usize,
    },
    /// A per-parent orchestration limit (fan-out, total, ...) was reached.
    OrchestrationLimit {
        /// Name of the limit that was hit.
        limit_name: String,
        /// Current value of the counter.
        current: usize,
        /// Maximum permitted value.
        max: usize,
    },
    /// The child is not (or no longer) admitted.
    NotAdmitted,
    /// The child is already running.
    AlreadyRunning,
    /// Any other failure (configuration, validation, ...).
    #[default]
    Other,
}

/// A pending typed background result, owned by its producer until acknowledged.
pub type PendingBackgroundNotice = harw_types::background_result::BackgroundResult;

#[derive(Debug)]
pub struct AgentSpawnError {
    pub message: String,
    /// Typed reason. Call sites without a specific reason use
    /// `kind: Default::default()` (= [`SpawnRejectionKind::Other`]).
    pub kind: SpawnRejectionKind,
}

impl AgentSpawnError {
    /// Creates an error of kind [`SpawnRejectionKind::Other`].
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: SpawnRejectionKind::Other,
        }
    }

    /// Creates an error with an explicit typed rejection kind.
    pub fn with_kind(kind: SpawnRejectionKind, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind,
        }
    }
}

impl std::fmt::Display for AgentSpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "agent spawn failed: {}", self.message)
    }
}
impl std::error::Error for AgentSpawnError {}

/// Ein laufendes Kind hat eine Budget-Dimension erschöpft.
///
/// # Beschreibung
/// Laufzeitfehler eines bereits gestarteten Kindes — ausdrücklich **kein**
/// Spawn-Fehler: die Meldung beginnt deshalb nicht mit „agent spawn failed",
/// sondern bleibt beim maschinenlesbaren Format
/// `budget_exceeded: <dimension> (limit=<n>, used=<m>)`. Das Token-Budget
/// erzeugt diesen Fehler nicht mehr: dort liefert der Spawner ein
/// Teilergebnis mit `budget_exhausted = true` (siehe
/// `harw_core::child_controller::ChildRunResult`). Übrig bleiben Wanduhr und
/// Werkzeugaufrufe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildBudgetExhausted {
    /// Die erschöpfte Dimension (`"tokens"`, `"tool_calls"`, `"wall_time"`).
    pub dimension: String,
    /// Das Limit in der Einheit der Dimension.
    pub limit: u64,
    /// Der gemessene Verbrauch in derselben Einheit.
    pub used: u64,
}

impl std::fmt::Display for ChildBudgetExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "budget_exceeded: {} (limit={}, used={})",
            self.dimension, self.limit, self.used
        )
    }
}
impl std::error::Error for ChildBudgetExhausted {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct LegacySpawner {
        finished: AtomicUsize,
    }

    impl AgentSpawner for LegacySpawner {
        fn spawn_child<'a>(
            &'a self,
            _role: &'a str,
            _input: SpawnInput,
            _sandbox: SandboxSpec,
            _suggestions: Option<AgentSuggestions>,
        ) -> SpawnFuture<'a> {
            Box::pin(async { Ok(SessionId::new()) })
        }

        fn child_finished(&self, _child: &SessionId) {
            self.finished.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn legacy_spawner_default_child_completed_calls_child_finished() -> TestResult {
        let spawner = LegacySpawner {
            finished: AtomicUsize::new(0),
        };

        AgentSpawner::child_completed(&spawner, &SessionId::new(), Timestamp::now())
            .map_err(ctx("legacy completion hook should report success"))?;

        assert_eq!(spawner.finished.load(Ordering::SeqCst), 1);
        Ok(())
    }
}

#[cfg(test)]
mod delegation_offer_tests {
    use super::{DelegationTargetInfo, DelegationTargets};
    use crate::target_offer::MAX_TARGET_OFFERS;
    use std::collections::BTreeSet;

    fn tags(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn target(name: &str, role: &str, skills: &[&str]) -> DelegationTargetInfo {
        DelegationTargetInfo {
            name: name.to_owned(),
            role: role.to_owned(),
            skills: skills.iter().map(|skill| (*skill).to_owned()).collect(),
            ..DelegationTargetInfo::default()
        }
    }

    fn numbered_targets(count: usize) -> DelegationTargets {
        DelegationTargets {
            targets: (0..count)
                .map(|index| target(&format!("t{index:02}"), "worker", &[]))
                .collect(),
            ..DelegationTargets::default()
        }
    }

    #[test]
    fn offers_hold_only_tag_matches_and_never_exceed_eight() {
        let mut targets = numbered_targets(10);
        for index in [7_usize, 8, 9] {
            if let Some(entry) = targets.targets.get_mut(index) {
                entry.skills = vec!["Rust-Review".to_owned()];
            }
        }

        let offers = targets.offers(&tags(&["rust-review"]), 100);

        assert_eq!(
            offers,
            vec!["t07".to_owned(), "t08".to_owned(), "t09".to_owned()]
        );
        assert_eq!(
            targets.offers(&tags(&["worker"]), 100).len(),
            MAX_TARGET_OFFERS
        );
    }

    #[test]
    fn offers_match_task_kinds_and_keywords() {
        let mut targets = numbered_targets(3);
        if let Some(entry) = targets.targets.get_mut(1) {
            entry.task_kinds = vec!["Coding".to_owned()];
        }
        if let Some(entry) = targets.targets.get_mut(2) {
            entry.keywords = vec!["Refactoring".to_owned()];
        }

        assert_eq!(
            targets.offers(&tags(&["coding", "refactoring"]), 8),
            vec!["t01".to_owned(), "t02".to_owned()]
        );
    }

    #[test]
    fn offers_match_the_role_label_case_insensitively() {
        let targets = DelegationTargets {
            targets: vec![
                target("alpha", "worker", &[]),
                target("beta", "Child-Orchestrator", &[]),
            ],
            ..DelegationTargets::default()
        };

        assert_eq!(
            targets.offers(&tags(&["child-orchestrator"]), 1),
            vec!["beta".to_owned()]
        );
    }

    #[test]
    fn offers_subset_of_visible_names() {
        let mut targets = numbered_targets(6);
        targets.withheld_by_plan_mode = vec![target("hidden", "worker", &["rust-review"])];

        let visible: BTreeSet<String> = targets.names().into_iter().collect();
        let offers = targets.offers(&tags(&["rust-review", "worker"]), 4);

        assert_eq!(offers.len(), 4);
        assert!(offers.iter().all(|name| visible.contains(name)));
        assert!(!offers.iter().any(|name| name == "hidden"));
    }

    #[test]
    fn offers_without_a_match_are_empty() {
        let targets = DelegationTargets {
            targets: vec![
                target("zeta", "worker", &[]),
                target("alpha", "worker", &[]),
                target("mid", "worker", &[]),
            ],
            ..DelegationTargets::default()
        };

        assert!(targets.offers(&BTreeSet::new(), 8).is_empty());
        assert!(targets.offers(&tags(&["unrelated"]), 8).is_empty());
    }
}

#[cfg(test)]
mod delegation_display_tests {
    use super::DelegationUnavailable;

    #[test]
    fn display_texts_are_stable() {
        assert_eq!(
            DelegationUnavailable::DepthExhausted.to_string(),
            "Restliche Spawn-Tiefe 0: du darfst keine weiteren Agenten starten"
        );
        assert_eq!(
            DelegationUnavailable::NoSpawnContext {
                detail: "d".to_owned()
            }
            .to_string(),
            "Kein Spawn-Kontext (interner Fehler): d"
        );
    }
}

#[cfg(test)]
mod spawn_rejection_tests {
    use super::{AgentSpawnError, SpawnRejectionKind};

    #[test]
    fn new_defaults_to_other_and_keeps_the_display_prefix() {
        let error = AgentSpawnError::new("boom");
        assert_eq!(error.kind, SpawnRejectionKind::Other);
        assert_eq!(error.to_string(), "agent spawn failed: boom");
        assert_eq!(SpawnRejectionKind::default(), SpawnRejectionKind::Other);
    }

    #[test]
    fn with_kind_carries_the_typed_reason() {
        let error = AgentSpawnError::with_kind(
            SpawnRejectionKind::DepthExceeded { depth: 3, max: 2 },
            "too deep",
        );
        assert_eq!(
            error.kind,
            SpawnRejectionKind::DepthExceeded { depth: 3, max: 2 }
        );
        assert_eq!(error.message, "too deep");
    }

    #[test]
    fn every_kind_round_trips_through_json() -> Result<(), serde_json::Error> {
        let kinds = [
            SpawnRejectionKind::CapacityExhausted {
                active: 2,
                limit: 2,
                active_children: vec!["c1 (worker)".to_owned(), "c2 (worker)".to_owned()],
            },
            SpawnRejectionKind::DepthExceeded { depth: 5, max: 4 },
            SpawnRejectionKind::OrchestrationLimit {
                limit_name: "max_root_orchestrators".to_owned(),
                current: 1,
                max: 1,
            },
            SpawnRejectionKind::NotAdmitted,
            SpawnRejectionKind::AlreadyRunning,
            SpawnRejectionKind::Other,
        ];
        for kind in kinds {
            let json = serde_json::to_string(&kind)?;
            let back: SpawnRejectionKind = serde_json::from_str(&json)?;
            assert_eq!(back, kind, "{json}");
        }
        let json = serde_json::to_value(SpawnRejectionKind::DepthExceeded { depth: 5, max: 4 })?;
        assert_eq!(json["kind"], "depth_exceeded");
        Ok(())
    }
}
