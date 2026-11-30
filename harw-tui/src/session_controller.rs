//! TUI-side implementation of the `SessionController` service.
//!
//! # Verantwortungsbereich
//! Ops mutieren Session-Zustand via [`SessionController::set_*`]. Die TUI hält einen
//! `Arc<TuiSessionController>` und legt ihn in jede `OpContext.services`. Zwischen
//! Turns wird [`TuiSessionController::apply_to_session`] aufgerufen, um ausstehende
//! Mutationen auf die lebende [`AgentSession`] anzuwenden.
//!
//! # Schlüsseltypen
//! - [`TuiSessionController`] — konkrete [`SessionController`]-Implementierung für die TUI
//! - [`SharedTuiSessionController`] — `Arc<TuiSessionController>` für die ServiceMap
//!
//! # Nebenläufigkeit
//! [`TuiSessionController`] ist `Send + Sync` via `Mutex<Inner>`. Arc-geklonte Handles
//! teilen denselben Zustand über Thread-Grenzen hinweg sicher.
//!
//! # Fehlertypen
//! [`harw_operations::SessionControlError`] — insbesondere `Disconnected` bei vergiftetem Mutex.
//!
//! # Spec
//! harw-tui Design §session_controller — TUI-seitige Implementierung.
//!
//! # Beispiel
//! ```rust,no_run
//! use harw_tui::session_controller::TuiSessionController;
//! use harw_operations::SessionController;
//! use harw_types::ReasoningEffort;
//!
//! let ctrl = TuiSessionController::new();
//! ctrl.set_reasoning_effort(Some(ReasoningEffort::High)).unwrap();
//! let snap = ctrl.snapshot();
//! assert_eq!(snap.reasoning_effort, Some(ReasoningEffort::High));
//! ```

use std::sync::{Arc, Mutex};

use harw_agent_dsl::roles::AgentRoleId;
use harw_core::{AgentSession, InteractionMode};
use harw_operations::session_control::{ContextUsageSnapshot, LastCompaction, UiaSelection};
use harw_operations::{SessionControlError, SessionControlSnapshot, SessionController};
use harw_types::{ModelId, ProviderId, ReasoningEffort};

// ── Inner ────────────────────────────────────────────────────────────────────

/// Interner, lock-geschützter Zustand des [`TuiSessionController`].
///
/// # Beschreibung
/// Hält die ausstehenden Session-Mutationen sowie zwei Generationszähler, über
/// die [`TuiSessionController::apply_to_session`] effizient entscheiden kann,
/// ob es etwas zu drainieren gibt.
///
/// # Spec
/// harw-tui Design §session_controller — Inner-Zustand.
#[derive(Debug, Default)]
struct Inner {
    /// Ausstehender Reasoning-Effort; `None` = Provider-Default.
    reasoning_effort: Option<ReasoningEffort>,
    /// Aktiv gewählte Modell-ID (in Controller gespeichert; wird bei
    /// einem späteren Provider-Routing-Wave effektiv).
    active_model: Option<String>,
    /// Aktiv gewählter Provider (in Controller gespeichert; wie `active_model`).
    active_provider: Option<String>,
    /// UIA-Provider-/Modell-Paar. `None` bedeutet, dass noch keine UIA-Auswahl
    /// initialisiert wurde; dann bleibt für die Root-Session der generische
    /// Live-State wirksam.
    uia_selection: Option<UiaSelection>,
    /// Ausstehender Interaktionsmodus; `None` = nie einer angefordert, die
    /// Session behält ihren eigenen (`InteractionMode::Chat` als Default).
    ///
    /// Hier **typisiert** gespeichert, obwohl der Trait `&str` spricht: der
    /// Trait liegt in `harw-operations` unterhalb von `harw-core`, die TUI
    /// hingegen kennt die Laufzeit. Der Name wird genau einmal geparst — in
    /// [`SessionController::request_mode`] — und ein unbekannter Modus stirbt
    /// dort, nicht erst beim Anwenden.
    interaction_mode: Option<InteractionMode>,
    /// Mutations-Generation: wird bei jedem Setter-Aufruf inkrementiert.
    generation: u64,
    /// Letzte erfolgreich auf eine Session angewendete Generation.
    applied_generation: u64,
    /// Runde 5, Teil H: `true`, sobald seit dem letzten Apply der
    /// Reasoning-Effort gesetzt wurde. Nur dann überschreibt
    /// [`TuiSessionController::apply_to_session`] den Effort der Session.
    effort_dirty: bool,
    /// Runde 5, Teil H: `true`, sobald seit dem letzten Apply Modell,
    /// Provider oder die UIA-Auswahl gesetzt wurden. Nur dann überschreibt
    /// [`TuiSessionController::apply_to_session`] Modell und Provider der
    /// Session — ein bloßer Moduswechsel (`/mode`, Shift+Tab) darf Modell und
    /// Provider nicht auf „nicht gesetzt“ zurückstellen (sonst wechselt die
    /// Route auf den Katalog-Standard, ein kleineres Fenster merkt eine
    /// Notfall-Verdichtung vor und fremde Zugangsdaten schlagen fehl).
    route_dirty: bool,
}

// ── Ergebnis des geprüften Apply ─────────────────────────────────────────────

/// Eine Route (Provider/Modell), die der Wächter von
/// [`TuiSessionController::apply_to_session_checked`] abgelehnt hat.
///
/// # Beschreibung
/// Trägt, was der Controller in die Session schreiben wollte, und den Grund
/// der Ablehnung — genug für eine sichtbare Meldung an die Nutzerin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedRoute {
    /// Abgelehnter Provider (`None`: keiner gewählt).
    pub provider: Option<String>,
    /// Abgelehntes Modell (`None`: keines gewählt).
    pub model: Option<String>,
    /// Begründung des Wächters (Klartext, ohne Geheimnisse).
    pub reason: String,
}

/// Ergebnis von [`TuiSessionController::apply_to_session_checked`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// `true`, wenn die Session verändert wurde (wie die Rückgabe von
    /// [`TuiSessionController::apply_to_session`]); eine allein abgelehnte
    /// Route verändert sie nicht.
    pub applied: bool,
    /// Die vom Wächter abgelehnte Route, falls eine anstand.
    pub rejected_route: Option<RejectedRoute>,
}

// ── TuiSessionController ─────────────────────────────────────────────────────

/// Konkrete [`SessionController`]-Implementierung für den TUI-Laufzeit-Pfad.
///
/// # Beschreibung
/// Alle Setter schreiben in ein `Mutex<Inner>` und erhöhen einen Generationszähler.
/// [`Self::apply_to_session`] prüft vor dem Drain, ob die Generationen auseinanderlaufen,
/// und ist damit ein No-op wenn keine Mutation ansteht.
///
/// [`Self::apply_to_session`] überträgt `reasoning_effort`, `active_model` und
/// `active_provider` vollständig auf die [`AgentSession`] am Turn-Boundary.
///
/// # Nebenläufigkeit
/// `Send + Sync` — intern via `std::sync::Mutex` geschützt. `Arc::clone` eines
/// Handles teilt denselben Zustand ohne Kopie der Innenwerte.
///
/// # Fehlertypen
/// Setter geben [`SessionControlError::Disconnected`] zurück, wenn der Mutex
/// vergiftet ist (Panic in einem anderen Thread).
///
/// # Spec
/// harw-tui Design §session_controller — TuiSessionController.
///
/// # Beispiel
/// ```rust,no_run
/// use harw_tui::session_controller::TuiSessionController;
/// use harw_operations::SessionController;
/// use harw_types::ReasoningEffort;
///
/// let ctrl = TuiSessionController::new();
/// ctrl.set_reasoning_effort(Some(ReasoningEffort::Medium)).unwrap();
/// assert_eq!(ctrl.snapshot().reasoning_effort, Some(ReasoningEffort::Medium));
/// ```
pub struct TuiSessionController {
    inner: Mutex<Inner>,
    /// Zuletzt beobachtete Kontextfenster-Auslastung der Root-Session.
    ///
    /// Bewusst getrennt von `inner`: reine Lese-Anzeige für `/status` und
    /// `/usage`, erhöht keinen Generationszähler und löst keinen Apply aus.
    context_usage: SharedContextUsage,
    request_diagnostics: Mutex<Option<harw_types::RequestDiagnostics>>,
}

/// Geteilter Halter der Kontextfenster-Momentaufnahme der Root-Session.
///
/// # Beschreibung
/// Wird von der TUI beim Verarbeiten von `TurnEvent::ContextUpdated` /
/// `TurnEvent::CompactionApplied` beschrieben und über
/// [`SessionController::context_usage`] gelesen.
pub type SharedContextUsage = Arc<Mutex<Option<ContextUsageSnapshot>>>;

impl TuiSessionController {
    /// Erzeugt einen neuen `TuiSessionController` mit leerem Zustand.
    ///
    /// # Rückgabe
    /// Ein neuer [`TuiSessionController`]; alle Snapshot-Felder `None`.
    ///
    /// # Beispiel
    /// ```rust,no_run
    /// use harw_tui::session_controller::TuiSessionController;
    /// let ctrl = TuiSessionController::new();
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            context_usage: Arc::new(Mutex::new(None)),
            request_diagnostics: Mutex::new(None),
        }
    }

    /// Initialisiert den UIA-State für den nächsten Apply an der
    /// UIA-Root-Session. Generische `active_*`-Werte bleiben unberührt.
    pub fn initialize_uia_selection(
        &self,
        selection: UiaSelection,
    ) -> Result<(), SessionControlError> {
        self.set_uia_selection(selection)
    }

    /// Erzeugt einen Controller mit bereits initialisiertem UIA-State.
    #[must_use]
    pub fn with_uia_selection(selection: UiaSelection) -> Self {
        let controller = Self::new();
        // Ein frisch erzeugter Controller kann diesen Mutex nicht vergiften.
        let _ = controller.initialize_uia_selection(selection);
        controller
    }

    /// Erzeugt einen Controller, der mit einem Snapshot vorbelegt ist (für Tests).
    ///
    /// # Argumente
    /// - `snap` ([`SessionControlSnapshot`]): Initialzustand; Generationszähler
    ///   bleiben auf 0, so dass kein automatischer Apply ausgelöst wird.
    ///
    /// # Rückgabe
    /// Ein vorbelegt neuer [`TuiSessionController`].
    ///
    /// # Spec
    /// harw-tui Design §session_controller — with_snapshot.
    #[must_use]
    pub fn with_snapshot(snap: SessionControlSnapshot) -> Self {
        let inner = Inner {
            reasoning_effort: snap.reasoning_effort,
            active_model: snap.active_model,
            active_provider: snap.active_provider,
            uia_selection: (!snap.uia_selection.is_empty()).then_some(snap.uia_selection),
            // Ein unbekannter Modusname im Snapshot wird verworfen statt zu
            // raten — `parse` ist die einzige Stelle, die Namen anerkennt.
            interaction_mode: snap
                .interaction_mode
                .as_deref()
                .and_then(InteractionMode::parse),
            generation: 0,
            applied_generation: 0,
            // Ein Snapshot ist ein vollständiger Zustand: beim nächsten Apply
            // gilt er für alle Felder (auch ein `None` löscht).
            effort_dirty: true,
            route_dirty: true,
        };
        Self {
            inner: Mutex::new(inner),
            context_usage: Arc::new(Mutex::new(None)),
            request_diagnostics: Mutex::new(None),
        }
    }

    /// Draint ausstehende Mutationen und wendet sie auf `session` an.
    ///
    /// # Beschreibung
    /// Prüft, ob `generation > applied_generation`. Bei Gleichheit ist dies ein
    /// billiger No-op (kein Lock-Contention). Andernfalls werden die ausstehenden
    /// Werte auf die [`AgentSession`] geschrieben und `applied_generation` nachgezogen.
    ///
    /// Angewendet werden: `reasoning_effort`, `active_model`, `active_provider`
    /// und der [`InteractionMode`]. Die `Option<String>`-Speicherung im Controller
    /// wird bei der Anwendung in [`ModelId`] / [`ProviderId`] konvertiert.
    ///
    /// Der Modus wird nur gesetzt, wenn überhaupt einer angefordert wurde — sonst
    /// würde jeder `/model`-Wechsel die Session ungefragt auf den Default-Modus
    /// zurückstellen. Zusätzlich wird [`AgentSession::set_mode`] nur aufgerufen,
    /// wenn der angeforderte Modus vom aktuellen (`session.mode()`) abweicht:
    /// [`AgentSession::set_mode`] schneidet Tool-Aktivierung und Sandbox-Obergrenze
    /// neu aus der Basis (W2A-01), und dieser Schnitt darf nicht bei jedem
    /// `/effort`- oder `/model`-Wechsel wiederholt werden, wenn sich der Modus
    /// dabei gar nicht ändert — sonst würden zur Laufzeit über `activation_mut()`
    /// vorgenommene Overrides bei jedem Controller-Apply verworfen, obwohl kein
    /// Moduswechsel angefordert wurde. Der Aufruf gehört weiterhin zwingend an
    /// die Turn-Grenze und nicht in einen laufenden Turn.
    ///
    /// `/mode <gleicher Modus>` (Befund `w2d1/Z2d1-tui.md` T5): Fordert der
    /// Nutzer denselben Modus an, in dem die Session bereits ist, setzt
    /// [`SessionController::request_mode`] zwar `inner.interaction_mode`, aber
    /// der Vergleich `session.mode() != mode` oben bleibt `false` — `set_mode`
    /// wird nicht aufgerufen. Das ist absichtlich ein No-op sowohl für die
    /// Tool-Aktivierung (kein erneuter Schnitt aus der Basis, W2A-01) als auch
    /// für zur Laufzeit gesetzte Overrides (`activation_mut()`-Änderungen
    /// seit dem letzten Moduswechsel bleiben erhalten). Effort/Modell/Provider
    /// werden davon unabhängig trotzdem übernommen, falls mitgesendet.
    ///
    /// # Argumente
    /// - `session` (`&mut AgentSession`): die lebende Session, auf die mutiert wird.
    ///
    /// # Rückgabe
    /// `true` wenn die Session modifiziert wurde (Effort, Modell, Provider wurden
    /// stets geschrieben, sobald eine Mutation anstand; der Modus zusätzlich nur
    /// bei tatsächlichem Wechsel), `false` wenn keine Mutation anstand.
    ///
    /// # Nebenläufigkeit
    /// Darf nur zwischen Turns aufgerufen werden (vom Renderer-Thread), nicht
    /// während ein Turn läuft.
    ///
    /// # Spec
    /// harw-tui Design §session_controller — apply_to_session; W2A-01
    /// (`AgentSession::set_mode` schneidet ab jetzt immer von der Basis).
    pub fn apply_to_session(&self, session: &mut AgentSession) -> bool {
        self.apply_to_session_checked(session, |_, _| Ok(()))
            .applied
    }

    /// Wie [`Self::apply_to_session`], prüft aber die Route **vor** dem
    /// Schreiben in die Session.
    ///
    /// # Beschreibung
    /// Steht eine Modell-/Provider-Route an, ruft diese Methode `route_guard`
    /// mit genau der Route auf, die in die Session geschrieben würde
    /// (`provider`, `model`; bei einer UIA-Wurzel mit gesetzter UIA-Auswahl
    /// diese als Ganzes, sonst die generische Auswahl) — bevor die
    /// [`AgentSession`] verändert wird. Liefert der Wächter `Err(grund)` (z. B.
    /// weil das Modell laut Provider-Lebenszyklus abgeschaltet ist), bleibt die
    /// Session auf ihrer bisherigen Route und der Controller wird auf diese
    /// Route zurückgesetzt: die abgelehnte Wahl steht weder im
    /// [`SessionController::snapshot`] noch wird sie an jeder Turn-Grenze
    /// erneut versucht. Reasoning-Effort und Modus werden unabhängig davon
    /// angewendet. Die abgelehnte Route steht im Ergebnis
    /// ([`ApplyOutcome::rejected_route`]), damit der Aufrufer sie melden kann.
    ///
    /// # Argumente
    /// - `session` (`&mut AgentSession`): die lebende Session.
    /// - `route_guard` (`FnOnce(Option<&str>, Option<&str>) -> Result<(), String>`):
    ///   bekommt `(provider, model)` und wird höchstens einmal aufgerufen,
    ///   nur bei ausstehender Route. Er läuft unter dem Controller-Lock und
    ///   darf deshalb nicht auf diesen Controller zugreifen.
    ///
    /// # Rückgabe
    /// [`ApplyOutcome`]: `applied` ist `true`, wenn die Session verändert
    /// wurde; allein eine abgelehnte Route gilt nicht als Veränderung.
    ///
    /// # Nebenläufigkeit
    /// Wie [`Self::apply_to_session`]: nur zwischen Turns aufrufen.
    pub fn apply_to_session_checked(
        &self,
        session: &mut AgentSession,
        route_guard: impl FnOnce(Option<&str>, Option<&str>) -> Result<(), String>,
    ) -> ApplyOutcome {
        let Ok(mut inner) = self.inner.lock() else {
            return ApplyOutcome::default();
        };
        if inner.generation == inner.applied_generation {
            return ApplyOutcome::default();
        }
        // Verändert ein anderes Feld als die Route die Session? Nur dann gilt
        // ein Apply mit abgelehnter Route noch als „angewendet“.
        let mut changed_besides_route = false;
        let mut rejected_route = None;
        // Runde 5, Teil H: nur tatsächlich gesetzte Felder übertragen — wie
        // beim Modus unten. Sonst setzte jeder Moduswechsel Effort, Modell und
        // Provider der Session auf „nicht gesetzt“ zurück.
        if inner.effort_dirty {
            session.set_reasoning_effort(inner.reasoning_effort);
            changed_besides_route = true;
        }
        if inner.route_dirty {
            let selection = if is_uia_root_session(session) {
                inner.uia_selection.as_ref()
            } else {
                None
            };
            // Runde 5 (Integration G): eine UIA-Auswahl gilt als Ganzes. Nie
            // achsenweise mit der generischen Route mischen — sonst trägt ein
            // `/uia-provider switch` ohne Modell das Modell eines anderen
            // Providers weiter (Provider/Modell-Mismatch).
            let (model, provider, from_uia) = match selection {
                Some(selection)
                    if selection.model().is_some() || selection.provider().is_some() =>
                {
                    (
                        selection.model().map(str::to_owned),
                        selection.provider().map(str::to_owned),
                        true,
                    )
                }
                _ => (
                    inner.active_model.clone(),
                    inner.active_provider.clone(),
                    false,
                ),
            };
            match route_guard(provider.as_deref(), model.as_deref()) {
                Ok(()) => {
                    session.set_active_model(model.map(ModelId::from));
                    session.set_active_provider(provider.map(ProviderId::from));
                }
                Err(reason) => {
                    // Die Session behält ihre Route; der Controller folgt ihr,
                    // damit die abgelehnte Wahl nirgends stehen bleibt.
                    let kept_provider = session.active_provider().map(|id| id.as_str().to_owned());
                    let kept_model = session.active_model().map(|id| id.as_str().to_owned());
                    if from_uia {
                        inner.uia_selection = Some(UiaSelection::new(kept_provider, kept_model));
                    } else {
                        inner.active_provider = kept_provider;
                        inner.active_model = kept_model;
                    }
                    rejected_route = Some(RejectedRoute {
                        provider,
                        model,
                        reason,
                    });
                }
            }
        }
        if let Some(mode) = inner.interaction_mode
            && session.mode() != mode
        {
            session.set_mode(mode);
            changed_besides_route = true;
        }
        inner.applied_generation = inner.generation;
        inner.effort_dirty = false;
        inner.route_dirty = false;
        ApplyOutcome {
            applied: rejected_route.is_none() || changed_besides_route,
            rejected_route,
        }
    }
}

impl TuiSessionController {
    /// Liefert einen geteilten Handle auf die Kontextfenster-Momentaufnahme.
    ///
    /// # Rückgabe
    /// [`SharedContextUsage`] — `Arc`-Klon desselben Halters, den
    /// [`SessionController::context_usage`] liest.
    #[must_use]
    pub fn context_usage_handle(&self) -> SharedContextUsage {
        Arc::clone(&self.context_usage)
    }

    /// Übernimmt die Werte eines `TurnEvent::ContextUpdated` der Root-Session.
    ///
    /// # Beschreibung
    /// Überschreibt die numerischen Felder; eine bereits gemerkte
    /// `last_compaction` bleibt erhalten. Ein vergifteter Mutex wird
    /// stillschweigend ignoriert (reine Anzeige).
    ///
    /// # Argumente
    /// - `used_tokens` (`u64`): Belegte Tokens des Kontextfensters.
    /// - `window_tokens` (`u64`): Größe des Kontextfensters.
    /// - `estimated_next_tokens` (`Option<u64>`): Schätzung der nächsten Anfrage.
    /// - `threshold_tokens` (`Option<u64>`): Schwelle der nächsten Kompaktierung.
    /// - `reserve_tokens` (`Option<u64>`): Reserve für die Modellausgabe.
    pub fn record_context_updated(
        &self,
        used_tokens: u64,
        window_tokens: u64,
        estimated_next_tokens: Option<u64>,
        threshold_tokens: Option<u64>,
        reserve_tokens: Option<u64>,
    ) {
        if let Ok(mut guard) = self.context_usage.lock() {
            let snapshot = guard.get_or_insert_with(ContextUsageSnapshot::default);
            snapshot.used_tokens = used_tokens;
            snapshot.window_tokens = window_tokens;
            snapshot.estimated_next_tokens = estimated_next_tokens;
            snapshot.threshold_tokens = threshold_tokens;
            snapshot.reserve_tokens = reserve_tokens;
        }
    }

    /// Store the latest completed root request; an older sender without
    /// diagnostics clears the projection rather than showing stale metrics.
    pub fn record_request_diagnostics(&self, diagnostics: Option<harw_types::RequestDiagnostics>) {
        if let Ok(mut snapshot) = self.request_diagnostics.lock() {
            *snapshot = diagnostics;
        }
    }

    /// Merkt eine angewandte Kompaktierung der Root-Session
    /// (`TurnEvent::CompactionApplied`) als `last_compaction`.
    ///
    /// # Argumente
    /// - `compaction` ([`LastCompaction`]): Kopie der Ereignisfelder.
    pub fn record_compaction(&self, compaction: LastCompaction) {
        if let Ok(mut guard) = self.context_usage.lock() {
            guard
                .get_or_insert_with(ContextUsageSnapshot::default)
                .last_compaction = Some(compaction);
        }
    }
}

impl Default for TuiSessionController {
    /// Erstellt einen leeren `TuiSessionController` (delegiert an [`Self::new`]).
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for TuiSessionController {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.inner.lock() {
            Ok(inner) => formatter
                .debug_struct("TuiSessionController")
                .field("reasoning_effort", &inner.reasoning_effort)
                .field("active_model", &inner.active_model)
                .field("active_provider", &inner.active_provider)
                .field("uia_selection", &inner.uia_selection)
                .field("generation", &inner.generation)
                .field("applied_generation", &inner.applied_generation)
                .finish(),
            Err(_) => formatter
                .debug_struct("TuiSessionController")
                .field("inner", &"<poisoned>")
                .finish(),
        }
    }
}

impl SessionController for TuiSessionController {
    /// Setzt den gewünschten Reasoning-Effort-Level.
    ///
    /// # Argumente
    /// - `effort` (`Option<ReasoningEffort>`): Neuer Level; `None` = Provider-Default.
    ///
    /// # Fehler
    /// - [`SessionControlError::Disconnected`]: Interner Mutex vergiftet.
    ///
    /// # Spec
    /// harw-tui Design §session_controller — set_reasoning_effort.
    fn set_reasoning_effort(
        &self,
        effort: Option<ReasoningEffort>,
    ) -> Result<(), SessionControlError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| SessionControlError::Disconnected)?;
        inner.reasoning_effort = effort;
        inner.effort_dirty = true;
        inner.generation = inner.generation.saturating_add(1);
        Ok(())
    }

    /// Wechselt die aktiv gespeicherte Modell-ID.
    ///
    /// # Argumente
    /// - `model_id` (`String`): Die gewünschte Modell-ID.
    ///
    /// # Fehler
    /// - [`SessionControlError::Disconnected`]: Interner Mutex vergiftet.
    ///
    /// # Spec
    /// harw-tui Design §session_controller — set_active_model.
    fn set_active_model(&self, model_id: String) -> Result<(), SessionControlError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| SessionControlError::Disconnected)?;
        inner.active_model = Some(model_id);
        inner.route_dirty = true;
        inner.generation = inner.generation.saturating_add(1);
        Ok(())
    }

    /// Wechselt die aktiv gespeicherte Provider-ID.
    ///
    /// # Argumente
    /// - `provider_id` (`String`): Die gewünschte Provider-ID.
    ///
    /// # Fehler
    /// - [`SessionControlError::Disconnected`]: Interner Mutex vergiftet.
    ///
    /// # Spec
    /// harw-tui Design §session_controller — set_active_provider.
    fn set_active_provider(&self, provider_id: String) -> Result<(), SessionControlError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| SessionControlError::Disconnected)?;
        inner.active_provider = Some(provider_id);
        inner.route_dirty = true;
        inner.generation = inner.generation.saturating_add(1);
        Ok(())
    }

    /// Setzt Provider und Modell der UIA-Auswahl gemeinsam.
    fn set_uia_selection(&self, selection: UiaSelection) -> Result<(), SessionControlError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| SessionControlError::Disconnected)?;
        inner.uia_selection = Some(selection);
        inner.route_dirty = true;
        inner.generation = inner.generation.saturating_add(1);
        Ok(())
    }

    /// Setzt nur den Provider der UIA-Auswahl.
    fn set_uia_provider(&self, provider_id: String) -> Result<(), SessionControlError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| SessionControlError::Disconnected)?;
        let selection = inner.uia_selection.get_or_insert_with(UiaSelection::empty);
        selection.provider = Some(provider_id);
        inner.route_dirty = true;
        inner.generation = inner.generation.saturating_add(1);
        Ok(())
    }

    /// Setzt nur das Modell der UIA-Auswahl.
    fn set_uia_model(&self, model_id: String) -> Result<(), SessionControlError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| SessionControlError::Disconnected)?;
        let selection = inner.uia_selection.get_or_insert_with(UiaSelection::empty);
        selection.model = Some(model_id);
        inner.route_dirty = true;
        inner.generation = inner.generation.saturating_add(1);
        Ok(())
    }

    /// Liefert die UIA-Auswahl als lockfreie Kopie.
    fn uia_selection(&self) -> UiaSelection {
        self.inner
            .lock()
            .map(|inner| inner.uia_selection.clone().unwrap_or_default())
            .unwrap_or_default()
    }

    /// Merkt den angeforderten Interaktionsmodus für die nächste Turn-Grenze vor.
    ///
    /// # Beschreibung
    /// Überschreibt den fail-closed Trait-Default: die TUI **führt** einen Modus.
    /// Der Name wird hier — und nur hier — mit [`InteractionMode::parse`] geprüft;
    /// ein unbekannter Name wird abgewiesen, statt still auf den Default zu
    /// fallen. Angewandt wird der Modus von [`Self::apply_to_session`] am
    /// Turn-Boundary, weil ein laufender Turn seine Tool-Menge und
    /// Sandbox-Obergrenze nicht unter sich wechseln darf.
    ///
    /// # Argumente
    /// - `mode` (`&str`): Kanonischer Modusname (`chat`, `plan`, `explore`, `work`).
    ///
    /// # Fehler
    /// - [`SessionControlError::ModeUnsupported`]: Name ist kein bekannter Modus.
    /// - [`SessionControlError::Disconnected`]: Interner Mutex vergiftet.
    fn request_mode(&self, mode: &str) -> Result<(), SessionControlError> {
        let parsed = InteractionMode::parse(mode)
            .ok_or_else(|| SessionControlError::ModeUnsupported(mode.to_owned()))?;
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| SessionControlError::Disconnected)?;
        inner.interaction_mode = Some(parsed);
        inner.generation = inner.generation.saturating_add(1);
        Ok(())
    }

    /// Gibt eine Momentaufnahme des aktuellen Controller-Zustands zurück.
    ///
    /// # Rückgabe
    /// [`SessionControlSnapshot`] — geklonter Zustand; bei vergiftetem Mutex
    /// ein leerer Snapshot.
    ///
    /// # Spec
    /// harw-tui Design §session_controller — snapshot.
    fn snapshot(&self) -> SessionControlSnapshot {
        match self.inner.lock() {
            Ok(inner) => SessionControlSnapshot {
                reasoning_effort: inner.reasoning_effort,
                active_model: inner.active_model.clone(),
                active_provider: inner.active_provider.clone(),
                uia_selection: inner.uia_selection.clone().unwrap_or_default(),
                interaction_mode: inner.interaction_mode.map(|mode| mode.as_str().to_owned()),
            },
            Err(_) => SessionControlSnapshot::empty(),
        }
    }

    /// Liefert die zuletzt beobachtete Kontextfenster-Auslastung der
    /// Root-Session; `None`, solange nichts beobachtet wurde oder der Mutex
    /// vergiftet ist.
    fn context_usage(&self) -> Option<ContextUsageSnapshot> {
        self.context_usage
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn request_diagnostics(&self) -> Option<harw_types::RequestDiagnostics> {
        self.request_diagnostics
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }
}

// ── SharedTuiSessionController ────────────────────────────────────────────────

/// Bequemer Alias für die ServiceMap-Registration eines [`TuiSessionController`].
///
/// # Beschreibung
/// Ermöglicht nahtloses `.insert(controller.clone())` in eine [`harw_operations::ServiceMap`]
/// ohne expliziten Upcast — der Upcast auf `Arc<dyn SessionController>` geschieht
/// in [`build_services`][crate::command_exec] via `as SharedSessionController`.
///
/// # Spec
/// harw-tui Design §session_controller — SharedTuiSessionController.
pub type SharedTuiSessionController = Arc<TuiSessionController>;

/// Eine Session ist UIA-Root genau dann, wenn sie keine Eltern-Session hat und
/// ihr vertrauenswürdiger Spawn-Kontext die Organisationsrolle `UserInterface`
/// trägt. Die Prüfung nutzt absichtlich keine globalen Defaults und behandelt
/// Child-/Worker-Sessions niemals als UIA-Root.
fn is_uia_root_session(session: &AgentSession) -> bool {
    is_uia_root_identity(
        session.parent_session_id().is_none(),
        session
            .spawn_context()
            .map(|context| context.organizational_role),
    )
}

fn is_uia_root_identity(has_no_parent: bool, role: Option<AgentRoleId>) -> bool {
    has_no_parent && role == Some(AgentRoleId::UserInterface)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use harw_extension_api::ExtensionRegistryBuilder;
    use harw_types::AgentRole;
    use tokio::sync::mpsc;

    /// Baut eine minimale [`AgentSession`]-Fixture für Tests.
    fn test_session() -> AgentSession {
        let (event_tx, _rx) = mpsc::unbounded_channel();
        AgentSession::new(
            AgentRole::Assistant,
            None,
            ExtensionRegistryBuilder::default().build(),
            event_tx,
        )
    }

    // ── 1. Neuer Controller hat leeren Snapshot ───────────────────────────────

    #[test]
    fn test_new_controller_snapshot_is_empty() {
        let ctrl = TuiSessionController::new();
        let snap = ctrl.snapshot();
        assert!(
            snap.reasoning_effort.is_none(),
            "reasoning_effort must be None on a fresh controller"
        );
        assert!(
            snap.active_model.is_none(),
            "active_model must be None on a fresh controller"
        );
        assert!(
            snap.active_provider.is_none(),
            "active_provider must be None on a fresh controller"
        );
    }

    // ── 2. set_reasoning_effort aktualisiert den Snapshot ────────────────────

    #[test]
    fn test_set_reasoning_effort_updates_snapshot() -> TestResult {
        let ctrl = TuiSessionController::new();
        ctrl.set_reasoning_effort(Some(ReasoningEffort::High))
            .map_err(ctx("set_reasoning_effort should succeed"))?;
        let snap = ctrl.snapshot();
        assert_eq!(
            snap.reasoning_effort,
            Some(ReasoningEffort::High),
            "snapshot must reflect the set reasoning effort"
        );
        Ok(())
    }

    // ── 3. set_active_model aktualisiert den Snapshot ────────────────────────

    #[test]
    fn test_set_active_model_updates_snapshot() -> TestResult {
        let ctrl = TuiSessionController::new();
        ctrl.set_active_model("claude-opus-4".to_owned())
            .map_err(ctx("set_active_model should succeed"))?;
        let snap = ctrl.snapshot();
        assert_eq!(
            snap.active_model.as_deref(),
            Some("claude-opus-4"),
            "snapshot must reflect the set model id"
        );
        Ok(())
    }

    // ── 4. set_active_provider aktualisiert den Snapshot ─────────────────────

    #[test]
    fn test_set_active_provider_updates_snapshot() -> TestResult {
        let ctrl = TuiSessionController::new();
        ctrl.set_active_provider("anthropic".to_owned())
            .map_err(ctx("set_active_provider should succeed"))?;
        let snap = ctrl.snapshot();
        assert_eq!(
            snap.active_provider.as_deref(),
            Some("anthropic"),
            "snapshot must reflect the set provider id"
        );
        Ok(())
    }

    #[test]
    fn test_uia_selection_is_separate_and_prioritized_only_for_uia_root() -> TestResult {
        let ctrl = TuiSessionController::new();
        ctrl.set_active_model("generic-model".to_owned())
            .map_err(ctx("generic model setter should succeed"))?;
        ctrl.set_uia_selection(UiaSelection::new(
            Some("uia-provider".to_owned()),
            Some("uia-model".to_owned()),
        ))
        .map_err(ctx("UIA selection setter should succeed"))?;

        let snap = ctrl.snapshot();
        assert_eq!(snap.active_model.as_deref(), Some("generic-model"));
        assert_eq!(snap.uia_selection.model(), Some("uia-model"));
        assert!(is_uia_root_identity(true, Some(AgentRoleId::UserInterface)));
        Ok(())
    }

    #[test]
    fn test_uia_selection_is_not_applied_to_child_sessions() -> TestResult {
        let ctrl = TuiSessionController::new();
        ctrl.set_active_model("generic-model".to_owned())
            .map_err(ctx("generic model setter should succeed"))?;
        ctrl.set_uia_selection(UiaSelection::new(
            Some("uia-provider".to_owned()),
            Some("uia-model".to_owned()),
        ))
        .map_err(ctx("UIA selection setter should succeed"))?;

        let (event_tx, _rx) = mpsc::unbounded_channel();
        let mut child = AgentSession::new(
            AgentRole::Assistant,
            Some(harw_types::SessionId::new()),
            ExtensionRegistryBuilder::default().build(),
            event_tx,
        );
        ctrl.apply_to_session(&mut child);
        assert_eq!(child.active_model(), Some(&ModelId::from("generic-model")));
        assert!(!is_uia_root_identity(
            false,
            Some(AgentRoleId::UserInterface)
        ));
        Ok(())
    }

    // ── 5. apply_to_session überträgt reasoning_effort auf AgentSession ──────

    #[test]
    fn test_apply_to_session_moves_reasoning_effort_to_agent_session() -> TestResult {
        let ctrl = TuiSessionController::new();
        ctrl.set_reasoning_effort(Some(ReasoningEffort::Medium))
            .map_err(ctx("set_reasoning_effort should succeed"))?;

        let mut session = test_session();
        assert_eq!(
            session.reasoning_effort(),
            None,
            "session must start with no reasoning effort"
        );

        let modified = ctrl.apply_to_session(&mut session);
        assert!(
            modified,
            "apply_to_session must return true when mutations are pending"
        );
        assert_eq!(
            session.reasoning_effort(),
            Some(ReasoningEffort::Medium),
            "session must reflect the applied reasoning effort"
        );
        Ok(())
    }

    // ── 6. apply_to_session ist No-op wenn keine Mutation ansteht ────────────

    #[test]
    fn test_apply_to_session_no_op_when_no_mutation() {
        let ctrl = TuiSessionController::new();
        let mut session = test_session();

        // Erster Apply — ohne jede Mutation.
        let modified = ctrl.apply_to_session(&mut session);
        assert!(
            !modified,
            "apply_to_session must return false when no mutations are pending"
        );
        assert_eq!(
            session.reasoning_effort(),
            None,
            "session must not be mutated when no mutations are pending"
        );
    }

    // ── 7. Zweiter Apply nach Apply ist No-op (generation == applied_generation) ──

    #[test]
    fn test_apply_to_session_second_apply_is_noop_after_drain() -> TestResult {
        let ctrl = TuiSessionController::new();
        ctrl.set_reasoning_effort(Some(ReasoningEffort::Low))
            .map_err(ctx("set should succeed"))?;

        let mut session = test_session();
        let first = ctrl.apply_to_session(&mut session);
        assert!(first, "first apply must be effective");

        // Session auf High setzen — um zu prüfen, dass der zweite Apply sie nicht
        // wieder auf Low zurücksetzt.
        session.set_reasoning_effort(Some(ReasoningEffort::High));

        let second = ctrl.apply_to_session(&mut session);
        assert!(
            !second,
            "second apply without new mutations must be a no-op"
        );
        assert_eq!(
            session.reasoning_effort(),
            Some(ReasoningEffort::High),
            "session must not be overwritten by a no-op apply"
        );
        Ok(())
    }

    // ── 8. with_snapshot vorbelegt Zustand korrekt ───────────────────────────

    #[test]
    fn test_with_snapshot_preseeds_state() {
        let snap = SessionControlSnapshot {
            reasoning_effort: Some(ReasoningEffort::Minimal),
            active_model: Some("test-model".to_owned()),
            active_provider: Some("test-provider".to_owned()),
            uia_selection: UiaSelection::empty(),
            interaction_mode: Some("explore".to_owned()),
        };
        let ctrl = TuiSessionController::with_snapshot(snap.clone());
        assert_eq!(
            ctrl.snapshot(),
            snap,
            "with_snapshot must produce a controller whose snapshot matches the input"
        );
    }

    // ── 9. Arc-Clone teilt denselben Zustand ─────────────────────────────────

    #[test]
    fn test_arc_clone_shares_state() -> TestResult {
        let ctrl = Arc::new(TuiSessionController::new());
        let ctrl2 = Arc::clone(&ctrl);

        ctrl.set_active_model("shared-model".to_owned())
            .map_err(ctx("set_active_model should succeed"))?;

        let snap = ctrl2.snapshot();
        assert_eq!(
            snap.active_model.as_deref(),
            Some("shared-model"),
            "Arc clone must observe mutations made via the original handle"
        );
        Ok(())
    }

    // ── 10. set_reasoning_effort None löscht gesetzten Wert ──────────────────

    #[test]
    fn test_set_reasoning_effort_none_clears_previous_value() -> TestResult {
        let ctrl = TuiSessionController::new();
        ctrl.set_reasoning_effort(Some(ReasoningEffort::High))
            .map_err(ctx("initial set should succeed"))?;
        ctrl.set_reasoning_effort(None)
            .map_err(ctx("clearing effort should succeed"))?;
        assert_eq!(
            ctrl.snapshot().reasoning_effort,
            None,
            "snapshot must be None after clearing the reasoning effort"
        );
        Ok(())
    }

    // ── 11. apply_to_session propagates active_model to AgentSession ──────────

    #[test]
    fn apply_to_session_propagates_active_model() -> TestResult {
        let ctrl = TuiSessionController::new();
        ctrl.set_active_model("claude-opus-4".to_owned())
            .map_err(ctx("set_active_model should succeed"))?;

        let mut session = test_session();
        assert!(
            session.active_model().is_none(),
            "session must start with no active_model"
        );

        let modified = ctrl.apply_to_session(&mut session);
        assert!(
            modified,
            "apply_to_session must return true when mutations are pending"
        );
        assert_eq!(
            session.active_model(),
            Some(&ModelId::from("claude-opus-4")),
            "session.active_model must equal the model set on the controller"
        );
        Ok(())
    }

    // ── 12. apply_to_session propagates active_provider to AgentSession ───────

    #[test]
    fn apply_to_session_propagates_active_provider() -> TestResult {
        let ctrl = TuiSessionController::new();
        ctrl.set_active_provider("anthropic".to_owned())
            .map_err(ctx("set_active_provider should succeed"))?;

        let mut session = test_session();
        assert!(
            session.active_provider().is_none(),
            "session must start with no active_provider"
        );

        let modified = ctrl.apply_to_session(&mut session);
        assert!(
            modified,
            "apply_to_session must return true when mutations are pending"
        );
        assert_eq!(
            session.active_provider(),
            Some(&ProviderId::from("anthropic")),
            "session.active_provider must equal the provider set on the controller"
        );
        Ok(())
    }

    // ── 13. apply_to_session clears active_model when set to None ────────────

    #[test]
    fn apply_to_session_clears_active_model_when_set_to_none() -> TestResult {
        let ctrl = TuiSessionController::new();

        // Prime the session with a model via the controller.
        ctrl.set_active_model("claude-opus-4".to_owned())
            .map_err(ctx("initial set_active_model should succeed"))?;
        let mut session = test_session();
        ctrl.apply_to_session(&mut session);
        assert_eq!(
            session.active_model(),
            Some(&ModelId::from("claude-opus-4")),
            "precondition: session must have the initial model after first apply"
        );

        // Simulate clearing the model, then a second set to push the generation forward.
        // The controller has no "set_active_model_none" API, so we set a different model
        // and then mutate the inner state via with_snapshot round-trip.
        // Instead: set any value then manually call apply on a fresh controller seeded
        // with active_model = None via with_snapshot.
        let snap_none = SessionControlSnapshot {
            reasoning_effort: None,
            active_model: None,
            active_provider: None,
            uia_selection: UiaSelection::empty(),
            interaction_mode: None,
        };
        let ctrl2 = TuiSessionController::with_snapshot(snap_none);
        // with_snapshot initialises both counters to 0, so apply_to_session sees no
        // pending mutation.  We need to trigger a generation bump via any setter.
        ctrl2.set_reasoning_effort(None).map_err(ctx(
            "set_reasoning_effort(None) should succeed to bump generation",
        ))?;

        let modified = ctrl2.apply_to_session(&mut session);
        assert!(modified, "apply must return true after setter call");
        assert!(
            session.active_model().is_none(),
            "session.active_model must be None after applying a None snapshot"
        );
        Ok(())
    }

    // ── Runde 5, Teil H: ein Moduswechsel lässt Modell, Provider und Effort
    //    der Session unangetastet ─────────────────────────────────────────────

    #[test]
    fn apply_after_a_mode_change_keeps_model_provider_and_effort() -> TestResult {
        let mut session = test_session();
        session.set_active_model(Some(ModelId::from("claude-opus-5-5")));
        session.set_active_provider(Some(ProviderId::from("anthropic")));
        session.set_reasoning_effort(Some(ReasoningEffort::High));

        let ctrl = TuiSessionController::new();
        ctrl.request_mode("work")
            .map_err(ctx("work must be a known mode"))?;
        assert!(ctrl.apply_to_session(&mut session), "mode change applies");

        assert_eq!(session.mode(), InteractionMode::Work);
        assert_eq!(
            session.active_model(),
            Some(&ModelId::from("claude-opus-5-5")),
            "a mode change must not reset the model"
        );
        assert_eq!(
            session.active_provider(),
            Some(&ProviderId::from("anthropic")),
            "a mode change must not reset the provider"
        );
        assert_eq!(session.reasoning_effort(), Some(ReasoningEffort::High));
        Ok(())
    }

    #[test]
    fn apply_after_an_effort_change_keeps_the_model() -> TestResult {
        let mut session = test_session();
        session.set_active_model(Some(ModelId::from("claude-opus-5-5")));
        let ctrl = TuiSessionController::new();
        ctrl.set_reasoning_effort(Some(ReasoningEffort::Low))
            .map_err(ctx("set effort"))?;
        assert!(ctrl.apply_to_session(&mut session));
        assert_eq!(session.reasoning_effort(), Some(ReasoningEffort::Low));
        assert_eq!(
            session.active_model(),
            Some(&ModelId::from("claude-opus-5-5")),
            "an effort change must not reset the model"
        );
        Ok(())
    }

    // ── 14. apply_to_session mit unverändertem Modus lässt die Aktivierung
    //        unangetastet (W2A-01: set_mode schneidet immer von der Basis) ────

    #[test]
    fn test_apply_to_session_same_mode_does_not_reset_activation() -> TestResult {
        use harw_tools::ToolName;

        let mut session = test_session();
        assert_eq!(
            session.mode(),
            InteractionMode::Chat,
            "precondition: fresh session starts in Chat mode"
        );

        // Aktivierung manuell einschränken — simuliert einen zur Laufzeit über
        // `activation_mut()` gesetzten Override, der bei einem unnötigen
        // `set_mode`-Aufruf verloren ginge.
        session
            .activation_mut()
            .disable_tool(ToolName::new("shell.exec"));
        assert!(
            !session
                .activation()
                .is_tool_enabled(&ToolName::new("shell.exec")),
            "precondition: tool override must be in effect before apply"
        );

        let ctrl = TuiSessionController::new();
        ctrl.request_mode("chat")
            .map_err(ctx("chat must be a known mode"))?;

        let modified = ctrl.apply_to_session(&mut session);
        assert!(
            modified,
            "apply_to_session must still report true: a mutation was pending"
        );
        assert_eq!(
            session.mode(),
            InteractionMode::Chat,
            "mode must remain Chat (no change requested)"
        );
        assert!(
            !session
                .activation()
                .is_tool_enabled(&ToolName::new("shell.exec")),
            "requesting the session's current mode must not re-cut activation \
             from the base and must not undo the manual restriction"
        );
        Ok(())
    }

    // ── 15. apply_to_session mit geändertem Modus wendet den Modus an ────────

    #[test]
    fn test_apply_to_session_changed_mode_applies_mode() -> TestResult {
        let mut session = test_session();
        assert_eq!(
            session.mode(),
            InteractionMode::Chat,
            "precondition: fresh session starts in Chat mode"
        );

        let ctrl = TuiSessionController::new();
        ctrl.request_mode("explore")
            .map_err(ctx("explore must be a known mode"))?;

        let modified = ctrl.apply_to_session(&mut session);
        assert!(
            modified,
            "apply_to_session must return true when a mode change is pending"
        );
        assert_eq!(
            session.mode(),
            InteractionMode::Explore,
            "an actual mode change must still be applied via set_mode"
        );
        Ok(())
    }

    // ── 16. Route-Wächter: abgelehnte Route bleibt ohne Wirkung ──────────────

    /// Lehnt der Wächter die ausstehende Route ab, bleibt die Session auf ihrer
    /// Route, der Controller folgt ihr zurück, ein gleichzeitig ausstehender
    /// Effort wird trotzdem angewendet und die Ablehnung steht im Ergebnis.
    #[test]
    fn test_apply_to_session_checked_rejected_route_keeps_session_and_restores_controller()
    -> TestResult {
        let ctrl = TuiSessionController::new();
        let mut session = test_session();
        ctrl.set_active_provider("openai".to_owned())
            .map_err(ctx("seed provider"))?;
        ctrl.set_active_model("gpt-5".to_owned())
            .map_err(ctx("seed model"))?;
        assert!(ctrl.apply_to_session(&mut session));

        ctrl.set_active_provider("mistral".to_owned())
            .map_err(ctx("retired provider"))?;
        ctrl.set_active_model("mistral-ocr-4-0".to_owned())
            .map_err(ctx("retired model"))?;
        ctrl.set_reasoning_effort(Some(ReasoningEffort::High))
            .map_err(ctx("effort"))?;

        let mut guarded = None;
        let outcome = ctrl.apply_to_session_checked(&mut session, |provider, model| {
            guarded = Some((provider.map(str::to_owned), model.map(str::to_owned)));
            Err("retired".to_owned())
        });

        assert_eq!(
            guarded,
            Some((
                Some("mistral".to_owned()),
                Some("mistral-ocr-4-0".to_owned())
            )),
            "the guard sees exactly the route that would be written"
        );
        assert!(outcome.applied, "the pending effort is still applied");
        assert_eq!(
            outcome.rejected_route,
            Some(RejectedRoute {
                provider: Some("mistral".to_owned()),
                model: Some("mistral-ocr-4-0".to_owned()),
                reason: "retired".to_owned(),
            })
        );
        assert_eq!(session.reasoning_effort(), Some(ReasoningEffort::High));
        assert_eq!(
            session.active_model(),
            Some(&ModelId::from("gpt-5")),
            "the session keeps its previous model"
        );
        assert_eq!(
            session.active_provider(),
            Some(&ProviderId::from("openai")),
            "the session keeps its previous provider"
        );
        let snap = ctrl.snapshot();
        assert_eq!(snap.active_model.as_deref(), Some("gpt-5"));
        assert_eq!(snap.active_provider.as_deref(), Some("openai"));
        assert!(
            !ctrl.apply_to_session(&mut session),
            "the rejected route is dropped, nothing is retried at the next boundary"
        );
        Ok(())
    }

    /// Eine allein abgelehnte Route gilt nicht als Veränderung der Session
    /// (`applied == false`); ohne ausstehende Route wird der Wächter nie
    /// gefragt.
    #[test]
    fn test_apply_to_session_checked_only_rejected_route_is_not_applied() -> TestResult {
        let ctrl = TuiSessionController::new();
        let mut session = test_session();
        ctrl.set_active_model("mistral-ocr-4-0".to_owned())
            .map_err(ctx("retired model"))?;

        let outcome = ctrl.apply_to_session_checked(&mut session, |_, _| Err("retired".to_owned()));
        assert!(!outcome.applied);
        assert!(outcome.rejected_route.is_some());
        assert!(session.active_model().is_none());
        assert!(ctrl.snapshot().active_model.is_none());

        let untouched = ctrl.apply_to_session_checked(&mut session, |_, _| {
            Err("never asked without a pending route".to_owned())
        });
        assert_eq!(untouched, ApplyOutcome::default());
        Ok(())
    }

    /// Bei einer UIA-Wurzel gilt die UIA-Auswahl als Ganzes: wird sie
    /// abgelehnt, folgt die UIA-Auswahl des Controllers der Session zurück und
    /// die generische Auswahl bleibt unberührt.
    #[test]
    fn test_apply_to_session_checked_rejected_uia_selection_restores_the_uia_selection()
    -> TestResult {
        use harw_authority::{
            Permission, PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
        };
        use harw_core::SpawnContext;
        use harw_types::{ApprovalActor, TenantId, WorkspaceId};

        let dir = tempfile::tempdir().map_err(ctx("temp workspace root"))?;
        std::fs::create_dir_all(dir.path().join("workspace")).map_err(ctx("workspace dir"))?;
        let registry = WorkspaceRegistry::build(
            dir.path(),
            [WorkspaceRegistration {
                tenant: TenantId::from_str("tui-controller-test"),
                workspace: WorkspaceId::from_str("workspace"),
                root: std::path::PathBuf::from("workspace"),
            }],
        )
        .map_err(ctx("workspace registry"))?;
        let binding = registry
            .resolve(
                &TenantId::from_str("tui-controller-test"),
                &WorkspaceId::from_str("workspace"),
            )
            .map_err(ctx("workspace binding"))?;
        let sandbox = SandboxSpec::from_resolved(
            binding,
            PermissionSet::from_policy([Permission::ReadWorkspace]),
        );
        let (event_tx, _rx) = mpsc::unbounded_channel();
        let mut session = AgentSession::new(
            AgentRole::Assistant,
            None,
            ExtensionRegistryBuilder::default().build(),
            event_tx,
        )
        .with_spawn_context(SpawnContext {
            sandbox,
            suggestions: None,
            capability_snapshot: None,
            approval_actor: Some(ApprovalActor::Operator {
                id: "tui-controller-test".to_owned(),
            }),
            organizational_role: AgentRoleId::UserInterface,
            allowed_child_orchestrators: Vec::new(),
            trace: None,
            ceiling: None,
        });
        assert!(is_uia_root_session(&session), "precondition: UIA root");

        let ctrl = TuiSessionController::with_uia_selection(UiaSelection::new(
            Some("openai".to_owned()),
            Some("gpt-5".to_owned()),
        ));
        assert!(ctrl.apply_to_session(&mut session));
        assert_eq!(session.active_model(), Some(&ModelId::from("gpt-5")));

        ctrl.set_uia_selection(UiaSelection::new(
            Some("mistral".to_owned()),
            Some("mistral-ocr-4-0".to_owned()),
        ))
        .map_err(ctx("retired UIA selection"))?;
        let outcome = ctrl.apply_to_session_checked(&mut session, |_, _| Err("retired".to_owned()));

        assert!(!outcome.applied);
        assert!(outcome.rejected_route.is_some());
        assert_eq!(session.active_model(), Some(&ModelId::from("gpt-5")));
        assert_eq!(session.active_provider(), Some(&ProviderId::from("openai")));
        assert_eq!(
            ctrl.uia_selection(),
            UiaSelection::new(Some("openai".to_owned()), Some("gpt-5".to_owned())),
            "the UIA selection follows the session back"
        );
        assert!(
            ctrl.snapshot().active_model.is_none(),
            "the generic selection is untouched"
        );
        Ok(())
    }
}
