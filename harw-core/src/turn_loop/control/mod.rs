//! Turn control, cancellation and shared metering.

use super::*;

/// Grenzwerte eines einzelnen Turns (W4a A-LOOP).
///
/// # Description
/// Feldgleiche Kernfassung von `harw_runtime::TurnLimits`
/// (`harw-runtime/src/assembly.rs`): `harw-runtime` hängt an `harw-core`, der
/// Turn-Loop kann den Laufzeittyp deshalb nicht importieren. Die Laufzeit
/// überträgt ihre abgeleiteten Werte feldweise (Folgearbeit im Ledger
/// `W4a/A-LOOP.md`). Durchgesetzt wird in [`run_turn`] und den
/// `resume_*`-Einstiegen: vor jedem Modellaufruf und vor jeder
/// Werkzeugausführung.
///
/// # Concurrency
/// `Copy`-Datenhalter ohne innere Veränderlichkeit.
///
/// # Examples
/// ```rust
/// use harw_core::turn_loop::TurnLimits;
///
/// let limits = TurnLimits { max_model_rounds: 4, ..TurnLimits::unlimited() };
/// assert_eq!(limits.max_tool_calls, u32::MAX);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnLimits {
    /// Maximale Anzahl Modell-Runden eines Turns.
    pub max_model_rounds: u32,
    /// Maximale Anzahl Werkzeugaufrufe (inklusive Handoffs) eines Turns.
    pub max_tool_calls: u32,
    /// Maximale Gesamtzahl erzeugter Ausgabe-Tokens.
    pub max_output_tokens_total: u64,
    /// Maximale Wanduhrzeit eines Turns (monoton gemessen, ab Turn-Start).
    pub wall_time: Duration,
    /// Obergrenze eines einzelnen gerenderten Werkzeugergebnisses in Bytes;
    /// `usize::MAX` heißt „keine Kappung" und wird dem Provider nicht gemeldet.
    pub tool_result_max_bytes: usize,
}

impl TurnLimits {
    /// Returns limits that never trip (every field at its type maximum).
    ///
    /// # Returns
    /// A [`TurnLimits`] equal to [`TurnLimits::default`].
    #[must_use]
    pub const fn unlimited() -> Self {
        Self {
            max_model_rounds: u32::MAX,
            max_tool_calls: u32::MAX,
            max_output_tokens_total: u64::MAX,
            wall_time: Duration::MAX,
            tool_result_max_bytes: usize::MAX,
        }
    }

    // Provider-Hinweis für `ModelRequest::tool_result_max_bytes`; unbegrenzt ⇒ `None`.
    pub(super) fn tool_result_max_bytes_hint(&self) -> Option<usize> {
        (self.tool_result_max_bytes != usize::MAX).then_some(self.tool_result_max_bytes)
    }
}

impl Default for TurnLimits {
    fn default() -> Self {
        Self::unlimited()
    }
}

// Zähler eines Turns, geteilt zwischen allen Klonen eines `TurnControl`.
#[derive(Debug, Default)]
struct TurnMeter {
    started: Option<Instant>,
    model_rounds: u32,
    tool_calls: u32,
    usage: TokenUsage,
    /// Ob die Abschluss-Anweisung des Token-Budgets bereits ausgelöst wurde
    /// (nur für das einmalige Log; die Anweisung selbst bleibt danach aktiv).
    wrap_up_announced: bool,
    /// Konkreter Grund eines `CancelReason::Budget`-Endes (welche Grenze mit
    /// Wert und Verbrauch bzw. welcher Turn-Wächter); der erste gewinnt.
    /// Siehe [`TurnControl::stop_detail`].
    stop_detail: Option<String>,
    /// Sitzungsweites Werkzeug-Budget eines Kindes als `(limit, used_before)`
    /// (siehe [`TurnControl::with_tool_call_budget`]); `None` = keins.
    tool_call_budget: Option<(u32, u32)>,
    /// Werkzeugaufrufe, die wegen des Werkzeug-Budgets nicht ausgeführt,
    /// sondern mit [`TOOL_BUDGET_SKIP_PREFIX`] beantwortet wurden.
    tool_budget_skipped: u32,
}

/// Präfix des synthetischen Ergebnisses eines Werkzeugaufrufs, der wegen
/// eines erschöpften Werkzeug-Budgets nicht ausgeführt wurde.
pub const TOOL_BUDGET_SKIP_PREFIX: &str = "nicht ausgeführt: Werkzeug-Budget erschöpft";

/// Präfix des Ergebnisses eines Werkzeugaufrufs, den der [`ToolCallMeter`]
/// abgewiesen hat; danach folgt `": "` und der Grund des Meters.
pub const TOOL_CALL_REFUSED_PREFIX: &str = "nicht ausgeführt: Werkzeugaufruf abgewiesen";

/// Vorgabe-Schwelle (Prozent des Limits), ab der ein Turn mit
/// [`TurnTokenBudget`] die Abschluss-Anweisung
/// ([`TOKEN_BUDGET_WRAP_UP_INSTRUCTION`]) in jede weitere Anfrage legt.
pub const DEFAULT_TOKEN_BUDGET_WRAP_UP_PERCENT: u64 = 80;

/// Abschluss-Anweisung, sobald ein Token-Budget zu
/// [`TurnTokenBudget::wrap_up_percent`] verbraucht ist.
pub const TOKEN_BUDGET_WRAP_UP_INSTRUCTION: &str = "Dein Token-Budget für diesen Auftrag ist \
fast aufgebraucht. Beginne keine neuen Erkundungen und rufe nur noch Werkzeuge auf, wenn sie für \
den Abschluss unverzichtbar sind. Fasse jetzt zusammen, was du herausgefunden hast, und liefere \
dein Ergebnis im verlangten Format ab; offene Punkte nennst du ausdrücklich als offen.";

/// Token-Budget eines Turns, gemessen in **neuen** Tokens (Teil C).
///
/// # Beschreibung
/// Gezählt wird [`TokenUsage::fresh_tokens`] jeder Modellrunde: ungecachte
/// Eingabe plus Ausgabe. Ein erneut gesendeter, gecachter Verlauf zählt
/// damit nicht jede Runde erneut — das alte Maß
/// (`input_tokens + output_tokens` kumuliert) ließ ein Kind mit 60 000
/// Tokens Budget schon nach wenigen Runden bei „210 426 verbraucht"
/// scheitern. `used_before` trägt den Verbrauch früherer Turns derselben
/// Sitzung (das Budget gilt für die ganze Kindsitzung).
///
/// Geprüft wird vor **jeder** Modellrunde ([`TurnControl`]-Prüfpunkt):
/// - ab `wrap_up_percent` % legt der Turn die Abschluss-Anweisung
///   [`TOKEN_BUDGET_WRAP_UP_INSTRUCTION`] in jede weitere Anfrage;
/// - ab 100 % endet der Turn wie jede andere Grenze mit
///   `TurnOutcome::Cancelled { reason: CancelReason::Budget }`; der Aufrufer
///   (`ManagedAgentSpawner`) macht daraus ein Teilergebnis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnTokenBudget {
    /// Obergrenze der neuen Tokens (inklusive `used_before`).
    pub limit: u64,
    /// Bereits vor diesem Turn verbrauchte neue Tokens der Sitzung.
    pub used_before: u64,
    /// Schwelle der Abschluss-Anweisung in Prozent von `limit`.
    pub wrap_up_percent: u64,
}

impl TurnTokenBudget {
    /// Budget mit `limit`, Vorverbrauch `used_before` und der Vorgabe-Schwelle
    /// [`DEFAULT_TOKEN_BUDGET_WRAP_UP_PERCENT`].
    #[must_use]
    pub const fn new(limit: u64, used_before: u64) -> Self {
        Self {
            limit,
            used_before,
            wrap_up_percent: DEFAULT_TOKEN_BUDGET_WRAP_UP_PERCENT,
        }
    }

    /// Ersetzt die Schwelle der Abschluss-Anweisung (Prozent, auf 100 gekappt).
    #[must_use]
    pub const fn with_wrap_up_percent(mut self, percent: u64) -> Self {
        self.wrap_up_percent = if percent > 100 { 100 } else { percent };
        self
    }

    /// `true`, wenn `used` die Abschluss-Schwelle erreicht.
    #[must_use]
    pub fn wrap_up_reached(&self, used: u64) -> bool {
        u128::from(used) * 100 >= u128::from(self.limit) * u128::from(self.wrap_up_percent)
    }

    /// `true`, wenn `used` das Limit erreicht.
    #[must_use]
    pub const fn exhausted(&self, used: u64) -> bool {
        used >= self.limit
    }
}

/// Steuerblock eines Turns: Abbruch, Grenzwerte, Serveruhr und Zähler.
///
/// # Description
/// Ein `TurnControl` gehört zu **genau einem** Turn. Klone teilen denselben
/// [`CancelToken`]-Knoten und denselben Zähler; wer einen pausierten Turn mit
/// `resume_*` fortsetzt, übergibt deshalb einen Klon des Blocks, mit dem der
/// Turn gestartet wurde — nur dann zählen Runden, Aufrufe, Nutzung und
/// Wanduhr über die Pause hinweg weiter. Ein frischer Block setzt die Zähler
/// zurück.
///
/// Die Uhr liefert Zeitstempel für dauerhafte Freigaben (`issued_at`,
/// `ApprovalStore::resolve`) und Kind-Abschlüsse; die Wanduhrgrenze misst
/// dagegen monoton über [`Instant`].
///
/// # Concurrency
/// `Send + Sync`; der Zähler liegt hinter einem `Mutex`, der nie über einen
/// `.await` gehalten wird.
///
/// # Examples
/// ```rust
/// use harw_core::cancel::{CancelReason, CancelToken};
/// use harw_core::turn_loop::{TurnControl, TurnInput, TurnLimits};
///
/// let token = CancelToken::new();
/// let control = TurnControl::new()
///     .with_cancel(token.clone())
///     .with_limits(TurnLimits { max_model_rounds: 8, ..TurnLimits::unlimited() });
/// let input = TurnInput::user("hallo").with_control(control.clone());
/// token.cancel(CancelReason::User);
/// assert_eq!(input.control.cancel_token().reason(), Some(CancelReason::User));
/// ```
#[derive(Clone)]
pub struct TurnControl {
    cancel: CancelToken,
    personal_turn: Option<super::personal::PersonalTurn>,
    personal_data: Vec<harw_context::Fragment>,
    retry_progress: Option<crate::model::ModelRetryProgress>,
    limits: TurnLimits,
    clock: Arc<dyn Clock>,
    meter: Arc<Mutex<TurnMeter>>,
    token_budget: Option<TurnTokenBudget>,
    // Neue Tokens, die Kinder dieser Sitzung verbraucht haben (siehe
    // `Self::with_delegated_usage`); der Kind-Spawner schreibt den Zähler fort.
    delegated_usage: Option<Arc<std::sync::atomic::AtomicU64>>,
    // Bucht jeden Werkzeugaufruf vor seiner Ausführung (siehe
    // `crate::tool_call_meter`); Klone teilen denselben Meter.
    tool_call_meter: Option<Arc<dyn ToolCallMeter>>,
    // The host receives a signal only after the complete rewind frame is durable.
    history_replaced: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(super) work_turn: Option<Arc<super::work_turn::WorkTurn>>,
    work_audit: Option<harw_tools::executor::WorkAudit>,
    tool_suggestion_port: Option<Arc<super::capabilities::tool_suggestion::port::SuggestionPort>>,
    accepted_context_port: Option<Arc<super::accepted_context::AcceptedContextPort>>,
    rewind_media: Option<Arc<RewindMediaCheck>>,
    rewrite_replacement_id: Option<harw_types::ItemId>,
    // Only the trusted hosted driver sets source provenance; not model metadata.
    title_seed_human: Option<bool>,
    title_seed_pending: bool,
    // Local observation only: the exact freshly persisted user item for
    // this turn, never a historical message or a copied raw prompt.
    feedback_user: Option<(harw_types::TurnId, crate::turn_feedback::FeedbackAnchor)>,
    // PL-100 Phase 4 (B22): DoD-Taint dieses Turns (siehe
    // `crate::dod_taint`); Klone teilen denselben Zustand.
    dod_taint: crate::dod_taint::DodTaint,
}

/// Trusted hosted source check; never receives a client-supplied reference.
pub type RewindMediaCheck = dyn Fn(&harw_protocol::MediaRef) -> bool + Send + Sync;

impl std::fmt::Debug for TurnControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnControl")
            .field("cancel", &self.cancel)
            .field("limits", &self.limits)
            .field("token_budget", &self.token_budget)
            .field("tool_call_meter", &self.tool_call_meter.is_some())
            .field("dod_taint", &self.dod_taint)
            .finish_non_exhaustive()
    }
}

impl Default for TurnControl {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnControl {
    /// Dedicated context section for an explicitly admitted personal fact.
    pub const PERSONAL_RECALL_SECTION: &'static str = "personal.recall";

    /// Maximum bytes in one personal fact before context admission.
    pub const MAX_PERSONAL_RECALL_BYTES: usize = 4096;

    /// Separate data section for an explicitly disclosed persona projection.
    pub const PERSONAL_PERSONA_SECTION: &'static str = "personal.persona";

    /// Maximum bytes for all disclosed persona fields together.
    pub const MAX_PERSONAL_PERSONA_BYTES: usize = 4096;

    /// Shared data section for all further admitted personal context.
    pub const PERSONAL_DATA_SECTION: &'static str = "personal.data";

    /// Maximum bytes of one further personal data section.
    pub const MAX_PERSONAL_DATA_BYTES: usize = 4096;

    /// Maximum number of further personal data sections in one turn.
    pub const MAX_PERSONAL_DATA_SECTIONS: usize = 8;

    pub(super) fn rewind_media(&self) -> Option<Arc<RewindMediaCheck>> {
        self.rewind_media.clone()
    }

    pub(super) fn rewrite_replacement_id(&self) -> Option<harw_types::ItemId> {
        self.rewrite_replacement_id.clone()
    }

    pub(super) fn notify_history_replaced(&self) {
        if let Some(notify) = &self.history_replaced {
            notify();
        }
    }

    pub(super) fn title_seed_human(&self) -> Option<bool> {
        self.title_seed_human
    }

    pub(super) fn title_seed_pending(&self) -> bool {
        self.title_seed_pending
    }

    pub(super) fn set_title_seed_pending(&mut self, pending: bool) {
        self.title_seed_pending = pending;
    }

    pub(super) fn set_feedback_user(
        &mut self, user: Option<(harw_types::TurnId, crate::turn_feedback::FeedbackAnchor)>,
    ) {
        self.feedback_user = user;
    }

    pub(super) fn feedback_user(&self, turn: &harw_types::TurnId) -> Option<&crate::turn_feedback::FeedbackAnchor> {
        self.feedback_user.as_ref().and_then(|(owner, item)| (owner == turn).then_some(item))
    }

    pub(super) fn tool_call_meter(&self) -> Option<&Arc<dyn ToolCallMeter>> {
        self.tool_call_meter.as_ref()
    }

    /// Creates a control block with a fresh token, unlimited limits and the system clock.
    ///
    /// # Returns
    /// A new [`TurnControl`] whose counters are all zero.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cancel: CancelToken::new(),
            personal_turn: None,
            personal_data: Vec::new(),
            retry_progress: None,
            limits: TurnLimits::unlimited(),
            clock: Arc::new(SystemClock),
            meter: Arc::new(Mutex::new(TurnMeter::default())),
            token_budget: None,
            delegated_usage: None,
            tool_call_meter: None,
            history_replaced: None,
            work_turn: None,
            work_audit: None,
            tool_suggestion_port: None,
            accepted_context_port: None,
            rewind_media: None,
            rewrite_replacement_id: None,
            title_seed_human: None,
            title_seed_pending: false,
            feedback_user: None,
            dod_taint: crate::dod_taint::DodTaint::new(),
        }
    }

    /// Install a bounded, independently admitted local advisory owner for
    /// this turn. Clones retain the same one-slot mailbox and budget.
    #[must_use]
    pub fn with_tool_suggestion_port(mut self,port:Arc<super::capabilities::tool_suggestion::port::SuggestionPort>)->Self {
        self.tool_suggestion_port=Some(port);
        self
    }

    pub(crate) fn retire_tool_suggestion(&self) {
        if let Some(port) = &self.tool_suggestion_port {
            port.retire();
        }
    }

    pub(super) fn try_offer_tool_suggestion(&self,session:&AgentSession,tools:&[ToolSpec],round_number:u32) {
        if let Some(port)=self.tool_suggestion_port.as_ref() {
            let status=port.try_offer(session,tools,round_number,self.cancel_token());
            tracing::debug!(?status,"turn_loop.tool_suggestion_offer");
        }
    }

    /// Optional response observation mailbox for an independently admitted
    /// local host. The turn never awaits the receiver. No authority follows.
    #[must_use]
    pub fn with_accepted_context_port(mut self,port:Arc<super::accepted_context::AcceptedContextPort>)->Self {
        if let Some(previous)=&self.accepted_context_port
            && !Arc::ptr_eq(previous,&port) { previous.retire(); }
        self.accepted_context_port=Some(port);
        self
    }

    pub(crate) fn invalidate_accepted_context(&self) {
        if let Some(port)=&self.accepted_context_port { let _=port.invalidate(); }
    }

    pub(crate) fn retire_work_turn(&self) {
        if let Some(work)=&self.work_turn {work.retire();}
    }

    pub(crate) fn retire_captured_work_turn(&self) {
        if let Some(work)=&self.work_turn {work.retire_if_captured();}
    }

    pub(crate) fn retire_replaced_work_turn(&self,replacement:&Self) {
        if let Some(work)=&self.work_turn
            && (!Arc::ptr_eq(&self.meter,&replacement.meter)
                || replacement.work_turn.as_ref().is_none_or(|next|!Arc::ptr_eq(work,next))) {
            work.retire();
        }
    }

    pub(crate) fn retire_accepted_context(&self) {
        if let Some(port)=&self.accepted_context_port { port.retire(); }
    }
    /// Replacing the actual active control, rather than cloning it, must not
    /// leave an old response mailbox alive under the same TurnId.
    pub(crate) fn retire_replaced_accepted_context(&self,replacement:&Self) {
        if let Some(port)=&self.accepted_context_port
            && (!Arc::ptr_eq(&self.meter,&replacement.meter)
                || replacement.accepted_context_port.as_ref().is_none_or(|next|!Arc::ptr_eq(port,next))) {
            port.retire();
        }
    }

    pub(super) fn begin_accepted_context_round(&self,session:&AgentSession,handle:&crate::TurnHandle)->Option<u64> {
        self.accepted_context_port.as_ref()?.begin(session,handle,self.cancel_token())
    }

    pub(super) fn offer_accepted_context_round(&self,session:&AgentSession,handle:&crate::TurnHandle,
        round:&harw_types::ItemId,epoch:u64) {
        let started=std::time::Instant::now();
        if let Some(port)=&self.accepted_context_port
            && let Some(remaining)=self.native_work_remaining_wall() {
            let status=port.try_offer(session,handle,round,epoch,self.cancel_token(),started,remaining);
            tracing::debug!(?status,"turn_loop.accepted_context_offer");
        }
    }

    /// Attach local-only retry observation to this exact turn.
    #[must_use]
    pub fn with_retry_progress(mut self, progress: crate::model::ModelRetryProgress) -> Self {
        self.retry_progress = Some(progress);
        self
    }

    pub(super) fn retry_progress(&self) -> Option<crate::model::ModelRetryProgress> {
        self.retry_progress.clone()
    }

    /// Selects the foreground personal compose path for this exact UIA session.
    ///
    /// The caller must already have selected and authorized the personal
    /// conversation. The role section has to fit the session's current ceiling.
    /// Use [`Self::with_personal_message`] before starting a foreground turn.
    ///
    /// # Errors
    /// Returns an error when the session is not an eligible UIA root.
    pub fn with_personal_purpose(
        mut self,
        session: &AgentSession,
        purpose: super::PersonalTurnPurpose,
    ) -> CoreResult<Self> {
        self.personal_turn = Some(super::personal::PersonalTurn::select(session, purpose)?);
        self.personal_data.clear();
        Ok(self)
    }

    /// Binds an admitted personal message to its canonical transcript ID.
    ///
    /// The coordinator owns this identity binding. It must qualify the ID
    /// for the authenticated caller and the exact message before admission.
    ///
    /// # Errors
    /// Returns an error when the session is not an eligible UIA root.
    pub fn with_personal_message(
        mut self,
        session: &AgentSession,
        purpose: super::PersonalTurnPurpose,
        message_id: harw_types::ItemId,
    ) -> CoreResult<Self> {
        let mut personal = super::personal::PersonalTurn::select(session, purpose)?;
        personal.message_id = Some(message_id);
        self.personal_turn = Some(personal);
        self.personal_data.clear();
        Ok(self)
    }

    pub(super) fn personal_turn(&self) -> Option<&super::personal::PersonalTurn> {
        self.personal_turn.as_ref()
    }

    /// Supplies a fact already admitted by the trusted personal coordinator.
    /// The caller must enforce source, selector and processor grants, including
    /// revalidation before model dispatch. The ordinary turn has no recall slot.
    ///
    /// # Errors
    /// Rejects missing personal message admission or an invalid Data fragment.
    pub fn with_personal_recall(mut self, fragment: harw_context::Fragment) -> CoreResult<Self> {
        let personal = self.personal_turn.as_mut().ok_or_else(|| {
            CoreError::TurnRejected("personal recall requires a personal turn".to_owned())
        })?;
        if personal.message_id.is_none()
            || personal.recall.is_some()
            || fragment.label.as_str() != Self::PERSONAL_RECALL_SECTION
            || fragment.section.as_str() != Self::PERSONAL_RECALL_SECTION
            || fragment.trust != harw_context::TrustClass::Data
            || fragment.body.is_empty()
            || fragment.body.len() > Self::MAX_PERSONAL_RECALL_BYTES
            || fragment.digest != harw_types::ContentDigest::of(fragment.body.as_bytes())
        {
            return Err(CoreError::TurnRejected(
                "invalid personal recall fragment".to_owned(),
            ));
        }
        personal.recall = Some(fragment);
        Ok(self)
    }

    /// Attach the exact Data fragment already authorized by the personal
    /// coordinator. The caller must enforce separate disclosure consent before
    /// assembly, at HTTP dispatch and before delivering the response.
    ///
    /// # Errors
    /// Rejects unbound, duplicate or invalid persona fragments.
    pub fn with_personal_persona(mut self, fragment: harw_context::Fragment) -> CoreResult<Self> {
        let personal = self.personal_turn.as_mut().ok_or_else(|| {
            CoreError::TurnRejected("persona context requires a personal turn".to_owned())
        })?;
        if personal.message_id.is_none()
            || personal.persona.is_some()
            || fragment.label.as_str() != Self::PERSONAL_PERSONA_SECTION
            || fragment.section.as_str() != Self::PERSONAL_PERSONA_SECTION
            || fragment.trust != harw_context::TrustClass::Data
            || fragment.body.is_empty()
            || fragment.body.len() > Self::MAX_PERSONAL_PERSONA_BYTES
            || fragment.digest != harw_types::ContentDigest::of(fragment.body.as_bytes())
        {
            return Err(CoreError::TurnRejected(
                "invalid personal persona fragment".to_owned(),
            ));
        }
        personal.persona = Some(fragment);
        Ok(self)
    }

    /// Add one further Data fragment already authorized by the personal
    /// coordinator, labelled `personal.data.<name>`. The caller must check its
    /// source again before sending and before delivering the response.
    ///
    /// # Errors
    /// Rejects unbound, repeated, excess or invalid data fragments.
    pub fn with_personal_data(mut self, fragment: harw_context::Fragment) -> CoreResult<Self> {
        // Context assembly keeps one fragment per label and drops the others
        // silently, so a repeated label is refused here.
        if self
            .personal_turn
            .as_ref()
            .is_none_or(|personal| personal.message_id.is_none())
            || self.personal_data.len() >= Self::MAX_PERSONAL_DATA_SECTIONS
            || self
                .personal_data
                .iter()
                .any(|present| present.label == fragment.label)
            || !Self::is_personal_data(&fragment)
        {
            return Err(CoreError::TurnRejected(
                "invalid personal data fragment".to_owned(),
            ));
        }
        self.personal_data.push(fragment);
        Ok(self)
    }

    fn is_personal_data(fragment: &harw_context::Fragment) -> bool {
        fragment.section.as_str() == Self::PERSONAL_DATA_SECTION
            && fragment
                .label
                .as_str()
                .strip_prefix(Self::PERSONAL_DATA_SECTION)
                .and_then(|rest| rest.strip_prefix('.'))
                .is_some_and(|name| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
                })
            && fragment.trust == harw_context::TrustClass::Data
            && !fragment.body.is_empty()
            && fragment.body.len() <= Self::MAX_PERSONAL_DATA_BYTES
            && fragment.digest == harw_types::ContentDigest::of(fragment.body.as_bytes())
    }

    pub(super) fn personal_data(&self) -> &[harw_context::Fragment] {
        &self.personal_data
    }

    /// Name the assistant in this turn's role guidance. The trusted coordinator
    /// supplies the approved display name. No other persona text is accepted.
    ///
    /// # Errors
    /// Rejects unbound or repeated names and text that is not a display name.
    pub fn with_personal_name(mut self, name: &str) -> CoreResult<Self> {
        let personal = self.personal_turn.as_mut().ok_or_else(|| {
            CoreError::TurnRejected("a personal name requires a personal turn".to_owned())
        })?;
        if personal.message_id.is_none()
            || personal.name.is_some()
            || !harw_protocol::uia::is_safe_display_name(name)
        {
            return Err(CoreError::TurnRejected("invalid personal name".to_owned()));
        }
        personal.name = Some(name.to_owned());
        Ok(self)
    }

    /// Guidance for all purposes and the limit of this message. It grants
    /// nothing.
    ///
    /// # Errors
    /// Rejects unbound or repeated contexts.
    pub fn with_personal_context(
        mut self,
        context: super::PersonalTurnContext,
    ) -> CoreResult<Self> {
        let personal = self.personal_turn.as_mut().ok_or_else(|| {
            CoreError::TurnRejected("a personal context requires a personal turn".to_owned())
        })?;
        if personal.message_id.is_none() || personal.context.is_some() {
            return Err(CoreError::TurnRejected(
                "invalid personal context".to_owned(),
            ));
        }
        personal.context = Some(context);
        Ok(self)
    }

    /// Mark the origin of an actual hosted user input. The durable store still
    /// refuses legacy, imported, forked, and otherwise uninitialized sessions.
    #[must_use]
    pub fn with_hosted_title_source(mut self, human: bool) -> Self {
        self.title_seed_human = Some(human);
        self
    }

    /// Per-turn diagnostics for an authenticated hosted session.
    #[must_use]
    pub fn with_work_audit(mut self, audit: Option<harw_tools::executor::WorkAudit>) -> Self {
        self.work_audit = audit;
        self
    }

    pub(super) fn work_audit(&self) -> Option<harw_tools::executor::WorkAudit> {
        if self.personal_turn.is_some() {
            return None;
        }
        self.work_audit.clone()
    }

    /// Installs the hosted driver's post-commit notification for an exact history edit.
    #[must_use]
    pub fn with_history_replaced(mut self, notify: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.history_replaced = Some(notify);
        self
    }

    /// Uses the canonical replacement identity derived by the hosted driver.
    #[must_use]
    pub fn with_rewrite_replacement_id(mut self, id: Option<harw_types::ItemId>) -> Self {
        self.rewrite_replacement_id = id;
        self
    }

    /// Verifies target-owned stored prompt media before replacing history.
    #[must_use]
    pub fn with_rewind_media_check(mut self, check: Arc<RewindMediaCheck>) -> Self {
        self.rewind_media = Some(check);
        self
    }

    /// Der DoD-Taint dieses Turns (PL-100 Phase 4, Bedrohung B22).
    ///
    /// # Beschreibung
    /// Der Turn-Loop vermerkt darin jeden abgefertigten `dod.*`-Aufruf;
    /// `check_approval` liest ihn für die
    /// [`crate::policy::DodTaintPolicy`]. Eine Oberfläche, die den Block
    /// selbst gebaut hat, kann darüber den Grund einer Rückfrage anzeigen.
    ///
    /// # Returns
    /// Den geteilten [`crate::dod_taint::DodTaint`]; Klone dieses Blocks sehen
    /// denselben Zustand.
    #[must_use]
    pub fn dod_taint(&self) -> &crate::dod_taint::DodTaint {
        &self.dod_taint
    }

    /// Registriert den [`ToolCallMeter`], der jeden Werkzeugaufruf bucht und
    /// zulässt, bevor er ausgeführt wird.
    ///
    /// # Beschreibung
    /// Der Meter gilt für alle Ausführungswege des Turns (sequenziell,
    /// parallel und die Fortsetzung nach einer Rückfrage) und überlebt eine
    /// Pause mit dem Steuerblock. Den [`ToolCallPermit`] einer Zulassung
    /// hält der Turn-Loop, bis das Ergebnis des Aufrufs feststeht. Eine
    /// Abweisung beendet den Turn mit `CancelReason::Budget`; die
    /// Einzelheiten stehen in [`crate::tool_call_meter`].
    ///
    /// # Arguments
    /// - `meter` (`Arc<dyn ToolCallMeter>`): geteilter Meter des Aufrufers.
    #[must_use]
    pub fn with_tool_call_meter(mut self, meter: Arc<dyn ToolCallMeter>) -> Self {
        self.tool_call_meter = Some(meter);
        self
    }

    /// Setzt ein Token-Budget über neue, ungecachte Tokens
    /// ([`TurnTokenBudget`]), das vor jeder Modellrunde geprüft wird.
    ///
    /// # Arguments
    /// - `budget` (`TurnTokenBudget`): Limit, Vorverbrauch und
    ///   Abschluss-Schwelle.
    #[must_use]
    pub fn with_token_budget(mut self, budget: TurnTokenBudget) -> Self {
        self.token_budget = Some(budget);
        self
    }

    /// Zählt den Verbrauch der Kinder dieser Sitzung gegen ihr Token-Budget.
    ///
    /// # Beschreibung
    /// Ein Orchestrator mit [`TurnTokenBudget`] endet damit auch dann, wenn
    /// seine Kinder den Rest verbraucht haben. Der Kind-Spawner hält einen
    /// Klon des Zählers und erhöht ihn bei jeder Anrechnung; gelesen wird er
    /// vor jeder Modellrunde. [`Self::usage`] bleibt der eigene Verbrauch.
    /// Ohne Token-Budget hat der Zähler keine Wirkung.
    ///
    /// # Arguments
    /// - `delegated` (`Arc<AtomicU64>`): geteilter Zähler neuer Tokens.
    #[must_use]
    pub fn with_delegated_usage(mut self, delegated: Arc<std::sync::atomic::AtomicU64>) -> Self {
        self.delegated_usage = Some(delegated);
        self
    }

    // Bisher angerechnete Tokens der Kinder; `0` ohne Zähler.
    fn delegated_tokens(&self) -> u64 {
        self.delegated_usage.as_ref().map_or(0, |delegated| {
            delegated.load(std::sync::atomic::Ordering::Relaxed)
        })
    }

    /// Das gesetzte Token-Budget, falls vorhanden.
    #[must_use]
    pub fn token_budget(&self) -> Option<TurnTokenBudget> {
        self.token_budget
    }

    /// Neue Tokens dieses Turns; mit Token-Budget zuzüglich des
    /// Vorverbrauchs ([`TurnTokenBudget::used_before`]) und des Verbrauchs der
    /// Kinder ([`Self::with_delegated_usage`]).
    #[must_use]
    pub fn fresh_tokens_used(&self) -> u64 {
        let own = self.meter().usage.fresh_tokens();
        self.token_budget.map_or(own, |budget| {
            budget
                .used_before
                .saturating_add(own)
                .saturating_add(self.delegated_tokens())
        })
    }

    /// `true`, wenn ein gesetztes Token-Budget erschöpft ist.
    #[must_use]
    pub fn token_budget_exhausted(&self) -> bool {
        self.token_budget
            .is_some_and(|budget| budget.exhausted(self.fresh_tokens_used()))
    }

    /// `true`, sobald ein gesetztes Token-Budget die Abschluss-Schwelle
    /// erreicht hat; die erste Feststellung wird einmal geloggt.
    #[must_use]
    pub fn token_budget_wrap_up_due(&self) -> bool {
        let Some(budget) = self.token_budget else {
            return false;
        };
        let used = self.fresh_tokens_used();
        if !budget.wrap_up_reached(used) {
            return false;
        }
        let mut meter = self.meter();
        if !meter.wrap_up_announced {
            meter.wrap_up_announced = true;
            tracing::info!(
                limit = budget.limit,
                used,
                percent = budget.wrap_up_percent,
                "turn_loop.token_budget_wrap_up"
            );
        }
        true
    }

    /// Replaces the cancellation token (e.g. a child of the caller's token).
    ///
    /// # Arguments
    /// - `cancel` (`CancelToken`): token observed at every checkpoint.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Replaces the turn limits.
    ///
    /// # Arguments
    /// - `limits` (`TurnLimits`): enforced before model calls and tool executions.
    #[must_use]
    pub fn with_limits(mut self, limits: TurnLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Replaces the server clock used for approval and child timestamps.
    ///
    /// # Arguments
    /// - `clock` (`Arc<dyn Clock>`): shared clock; tests pass a fixed clock.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Returns the cancellation token observed by this turn.
    #[must_use]
    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }

    /// Returns the enforced limits.
    #[must_use]
    pub fn limits(&self) -> &TurnLimits {
        &self.limits
    }

    /// Returns the server clock.
    #[must_use]
    pub fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    /// Returns the token usage accumulated over all model rounds so far.
    ///
    /// # Concurrency
    /// Briefly locks the shared counter.
    #[must_use]
    pub fn usage(&self) -> TokenUsage {
        self.meter().usage.clone()
    }

    /// Returns the number of model rounds started so far.
    #[must_use]
    pub fn model_rounds(&self) -> u32 {
        self.meter().model_rounds
    }

    /// Returns the number of tool calls (including handoffs) dispatched so far.
    #[must_use]
    pub fn tool_calls(&self) -> u32 {
        self.meter().tool_calls
    }

    // Ein vergifteter Mutex hält nur Zähler: der letzte Stand bleibt gültig.
    fn meter(&self) -> MutexGuard<'_, TurnMeter> {
        self.meter.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // Startet die Wanduhr beim ersten Aufruf; weitere Aufrufe ändern nichts.
    pub(super) fn start(&self) {
        let mut meter = self.meter();
        if meter.started.is_none() {
            meter.started = Some(Instant::now());
        }
    }

    // Addiert die Nutzung einer Modellrunde.
    pub(super) fn record_usage(&self, usage: &TokenUsage) {
        self.meter().usage.add(usage);
    }

    // Zählt eine begonnene Modellrunde.
    pub(super) fn record_model_round(&self) {
        // The approved observation belongs only to its original completed
        // tool round, not to a subsequent model dispatch.
        self.retire_captured_work_turn();
        let mut meter = self.meter();
        meter.model_rounds = meter.model_rounds.saturating_add(1);
    }

    /// Setzt ein sitzungsweites Werkzeug-Budget (Kind-`max_tool_calls`):
    /// `limit` Aufrufe insgesamt, davon `used_before` vor diesem Turn.
    ///
    /// # Beschreibung
    /// Anders als [`TurnLimits::max_tool_calls`] (verwirft eine zu große
    /// Antwort ganz) wird eine Antwort mit mehr Aufrufen als dem Rest
    /// **vor** dem Dispatch geteilt: höchstens der Rest wird ausgeführt, die
    /// übrigen bekommen ein Ergebnis mit [`TOOL_BUDGET_SKIP_PREFIX`], und der
    /// Turn endet nach dieser Runde mit `CancelReason::Budget`. Der Zähler
    /// liegt im geteilten Meter, gilt also für alle Klone.
    #[must_use]
    pub fn with_tool_call_budget(self, limit: u32, used_before: u32) -> Self {
        self.meter().tool_call_budget = Some((limit, used_before));
        self
    }

    /// Snapshot of the two counters enforced by tool_checkpoint and
    /// split_over_tool_budget. No reservation or charge is made here.
    pub(super) fn remaining_tool_calls(&self) -> u32 {
        let meter = self.meter();
        let turn = self.limits.max_tool_calls.saturating_sub(meter.tool_calls);
        match meter.tool_call_budget {
            Some((limit, before)) => turn.min(limit.saturating_sub(before.saturating_add(meter.tool_calls))),
            None => turn,
        }
    }

    /// Anzahl der wegen des Werkzeug-Budgets nicht ausgeführten Aufrufe.
    #[must_use]
    pub fn tool_budget_skipped(&self) -> u32 {
        self.meter().tool_budget_skipped
    }

    // Teilt `calls` am Rest des Werkzeug-Budgets: behält die ersten
    // `rest` Aufrufe und liefert die übrigen samt Ergebnistext.
    pub(super) fn split_over_tool_budget(
        &self,
        calls: &mut Vec<ToolCall>,
    ) -> Option<(Vec<ToolCall>, String)> {
        let mut meter = self.meter();
        let (limit, used_before) = meter.tool_call_budget?;
        let used = used_before.saturating_add(meter.tool_calls);
        let rest = usize::try_from(limit.saturating_sub(used)).unwrap_or(usize::MAX);
        if calls.len() <= rest {
            return None;
        }
        let skipped = calls.split_off(rest);
        let count = u32::try_from(skipped.len()).unwrap_or(u32::MAX);
        meter.tool_budget_skipped = meter.tool_budget_skipped.saturating_add(count);
        let executed = used.saturating_add(u32::try_from(rest).unwrap_or(u32::MAX));
        meter.stop_detail.get_or_insert_with(|| {
            format!("Werkzeug-Budget erschöpft ({executed} von {limit} Aufrufen)")
        });
        tracing::warn!(
            limit,
            executed,
            skipped = count,
            "turn_loop.tool_budget_split"
        );
        Some((
            skipped,
            format!("{TOOL_BUDGET_SKIP_PREFIX} ({limit} von {limit})"),
        ))
    }

    // Zählt `count` ausgelöste Werkzeugaufrufe.
    pub(super) fn record_tool_calls(&self, count: usize) {
        let mut meter = self.meter();
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        meter.tool_calls = meter.tool_calls.saturating_add(count);
    }

    // `true`, wenn die Wanduhrgrenze erreicht ist.
    fn wall_time_exceeded(&self, meter: &TurnMeter) -> bool {
        meter
            .started
            .is_some_and(|started| started.elapsed() >= self.limits.wall_time)
    }

    // Read-only. Optional advice must never change the deterministic stop reason.
    pub(super) fn work_live(&self) -> bool {
        if self.personal_turn.is_some()
            || self.cancel.reason().is_some()
            || self.token_budget_exhausted()
        {
            return false;
        }
        let Ok(meter) = self.meter.try_lock() else {
            return false;
        };
        meter.started.is_some()
            && meter.stop_detail.is_none()
            && meter.model_rounds < self.limits.max_model_rounds
            && meter.usage.output_tokens < self.limits.max_output_tokens_total
            && !self.wall_time_exceeded(&meter)
    }

    /// Read the original hosted turn's remaining wall budget without
    /// stopping it or resetting its clock. A busy meter or stopped turn
    /// cannot reserve optional native model work.
    pub fn native_work_remaining_wall(&self)->Option<Duration> {
        if !self.work_live() { return None; }
        let remaining={
            let meter=self.meter.try_lock().ok()?;
            self.limits.wall_time.saturating_sub(meter.started?.elapsed())
        };
        (!remaining.is_zero() && self.work_live()).then_some(remaining)
    }

    // Prüfpunkt vor einem Modellaufruf: Abbruch, Runden, Ausgabe-Tokens, Wanduhr.
    pub(super) fn model_checkpoint(&self) -> Option<CancelReason> {
        if let Some(reason) = self.cancel.reason() {
            return Some(reason);
        }
        let mut meter = self.meter();
        let fresh_used = self.token_budget.map(|budget| {
            budget
                .used_before
                .saturating_add(meter.usage.fresh_tokens())
                .saturating_add(self.delegated_tokens())
        });
        let fresh_exhausted = self
            .token_budget
            .zip(fresh_used)
            .is_some_and(|(budget, used)| budget.exhausted(used));
        let detail = if meter.model_rounds >= self.limits.max_model_rounds {
            Some(format!(
                "Rundenlimit des Turns erreicht ({}/{} Modellrunden)",
                meter.model_rounds, self.limits.max_model_rounds
            ))
        } else if meter.usage.output_tokens >= self.limits.max_output_tokens_total {
            Some(format!(
                "Ausgabe-Token-Limit des Turns erreicht ({}/{} Tokens)",
                meter.usage.output_tokens, self.limits.max_output_tokens_total
            ))
        } else if fresh_exhausted {
            Some(format!(
                "{TOKEN_BUDGET_STOP_PREFIX} ({} von {} neuen Tokens; Cache-Lesungen zählen nicht)",
                fresh_used.unwrap_or(0),
                self.token_budget.map_or(0, |budget| budget.limit)
            ))
        } else if self.wall_time_exceeded(&meter) {
            Some(self.wall_time_detail())
        } else {
            None
        };
        if fresh_exhausted {
            tracing::warn!(
                limit = self.token_budget.map_or(0, |budget| budget.limit),
                "turn_loop.token_budget_exhausted"
            );
        }
        let detail = detail?;
        meter.stop_detail.get_or_insert(detail);
        Some(CancelReason::Budget)
    }

    // Prüfpunkt vor dem Auslösen von `count` Werkzeugaufrufen.
    pub(super) fn tool_checkpoint(&self, count: usize) -> Option<CancelReason> {
        if let Some(reason) = self.cancel.reason() {
            return Some(reason);
        }
        let mut meter = self.meter();
        let requested =
            u64::from(meter.tool_calls).saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
        let detail = if requested > u64::from(self.limits.max_tool_calls) {
            Some(format!(
                "Werkzeug-Limit des Turns erreicht ({requested}/{} Aufrufe)",
                self.limits.max_tool_calls
            ))
        } else if self.wall_time_exceeded(&meter) {
            Some(self.wall_time_detail())
        } else {
            None
        };
        let detail = detail?;
        meter.stop_detail.get_or_insert(detail);
        Some(CancelReason::Budget)
    }

    // Beschreibung eines Wanduhr-Endes mit Grenze.
    fn wall_time_detail(&self) -> String {
        format!(
            "Zeitlimit des Turns erreicht ({} s)",
            self.limits.wall_time.as_secs()
        )
    }

    /// Vermerkt den konkreten Grund eines `CancelReason::Budget`-Endes (z. B.
    /// einen Abbruch durch einen Turn-Wächter). Ein bereits vermerkter Grund
    /// bleibt stehen.
    pub(crate) fn note_stop_detail(&self, detail: impl Into<String>) {
        self.meter()
            .stop_detail
            .get_or_insert_with(|| detail.into());
    }

    /// Der konkrete Grund, aus dem dieser Turn mit `CancelReason::Budget`
    /// endete: welche Grenze (mit Wert und Verbrauch) oder welcher
    /// Turn-Wächter. `None`, solange kein solches Ende eintrat.
    ///
    /// # Concurrency
    /// Klone teilen den Zähler; der Aufrufer (z. B. der Kind-Spawner) liest
    /// den Grund über seinen eigenen Klon.
    #[must_use]
    pub fn stop_detail(&self) -> Option<String> {
        self.meter().stop_detail.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn output(output_tokens: u64) -> TokenUsage {
        TokenUsage {
            output_tokens,
            ..TokenUsage::default()
        }
    }

    fn personal_data(label: &str, body: &str) -> harw_context::Fragment {
        harw_context::Fragment {
            label: harw_context::FragmentLabel::try_new(label).expect("fixture label"),
            section: harw_context::SectionName::try_new(TurnControl::PERSONAL_DATA_SECTION)
                .expect("fixture section"),
            trust: harw_context::TrustClass::Data,
            stability: harw_context::Stability::Fresh,
            origin: harw_context::FragmentOrigin {
                provider: "fixture".to_owned(),
                namespace: "private".to_owned(),
                produced_at: jiff::Timestamp::UNIX_EPOCH,
            },
            digest: harw_types::ContentDigest::of(body.as_bytes()),
            body: body.to_owned(),
            cost: harw_lens_types::CostEstimate(1),
        }
    }

    #[test]
    fn personal_data_needs_an_admitted_message_and_an_exact_data_fragment() {
        let valid = personal_data("personal.data.working-context", "synthetic");
        assert!(TurnControl::is_personal_data(&valid));
        assert!(matches!(
            TurnControl::new().with_personal_data(valid.clone()),
            Err(CoreError::TurnRejected(_))
        ));

        let largest = "x".repeat(TurnControl::MAX_PERSONAL_DATA_BYTES);
        assert!(TurnControl::is_personal_data(&personal_data(
            "personal.data.setup",
            &largest
        )));
        let mut trusted = valid.clone();
        trusted.trust = harw_context::TrustClass::Instruction;
        let mut changed = valid.clone();
        changed.body.push('!');
        let mut elsewhere = valid;
        elsewhere.section =
            harw_context::SectionName::try_new("personal.role").expect("fixture section");
        for invalid in [
            trusted,
            changed,
            elsewhere,
            personal_data("personal.data", "synthetic"),
            personal_data("personal.data.", "synthetic"),
            personal_data("personal.data.Setup", "synthetic"),
            personal_data("personal.data.a.b", "synthetic"),
            personal_data("personal.persona", "synthetic"),
            personal_data("personal.data.setup", ""),
            personal_data("personal.data.setup", &format!("{largest}x")),
        ] {
            assert!(!TurnControl::is_personal_data(&invalid), "{invalid:?}");
        }
    }

    #[test]
    fn delegated_usage_reaches_the_wrap_up_and_the_stop_but_not_the_own_usage() {
        let delegated = Arc::new(AtomicU64::new(0));
        let control = TurnControl::new()
            .with_token_budget(TurnTokenBudget::new(1_000, 100))
            .with_delegated_usage(Arc::clone(&delegated));
        control.record_usage(&output(300));
        assert_eq!(control.fresh_tokens_used(), 400);
        assert!(!control.token_budget_wrap_up_due());

        delegated.store(400, Ordering::Relaxed);
        assert_eq!(control.fresh_tokens_used(), 800);
        assert!(control.token_budget_wrap_up_due(), "80 % samt Kindern");
        assert!(!control.token_budget_exhausted());
        assert_eq!(control.model_checkpoint(), None);

        delegated.store(600, Ordering::Relaxed);
        assert!(control.token_budget_exhausted());
        assert_eq!(control.model_checkpoint(), Some(CancelReason::Budget));
        let detail = control.stop_detail().unwrap_or_default();
        assert!(detail.starts_with(TOKEN_BUDGET_STOP_PREFIX), "{detail}");
        assert!(detail.contains("1000 von 1000"), "{detail}");
        assert_eq!(control.usage(), output(300), "nur der eigene Verbrauch");
    }

    #[test]
    fn delegated_usage_has_no_effect_without_a_token_budget() {
        let control = TurnControl::new().with_delegated_usage(Arc::new(AtomicU64::new(u64::MAX)));
        control.record_usage(&output(7));
        assert_eq!(control.fresh_tokens_used(), 7);
        assert!(!control.token_budget_wrap_up_due());
        assert!(!control.token_budget_exhausted());
        assert_eq!(control.model_checkpoint(), None);
    }

    #[test]
    fn delegated_usage_saturates() {
        let control = TurnControl::new()
            .with_token_budget(TurnTokenBudget::new(10, 1))
            .with_delegated_usage(Arc::new(AtomicU64::new(u64::MAX)));
        assert_eq!(control.fresh_tokens_used(), u64::MAX);
        assert_eq!(control.model_checkpoint(), Some(CancelReason::Budget));
    }
}
