//! Round request assembly, budgeting and compaction.

use super::*;
use harw_extension_api::{GrantSummary, GrantView, InstructionsProvider, RightRequest};
use harw_instructions::WorkflowInstructionsProvider;

/// Prüft die [`crate::auto_compact::AutoCompactPolicy`] der Session und
/// verdichtet bei Bedarf die Historie an einer sicheren Grenze.
///
/// # Description
/// No-op, wenn die Session keine Policy gesetzt hat
/// ([`AgentSession::auto_compact`] liefert `None` — der Default für jede
/// Session, die sich nicht explizit für Auto-Compaction entscheidet).
///
/// Die Belegung, gegen die die Policy entscheidet, ist die Schätzung des
/// **nächsten** Requests: [`harw_types::TokenUsage::prompt_tokens`] der
/// letzten Runde (bei OpenAI-Semantik genau `input_tokens`, bei Anthropic
/// (`cache_separate`) ungecachter Input + Cache-Read + Cache-Write — sonst
/// würde ein fast vollständig gecachter Prompt die Schwelle nie erreichen)
/// plus deren `output_tokens` (die Antwort steht jetzt im Verlauf) plus
/// `appended_tokens` (seitdem angehängte Tool-Ergebnisse, siehe
/// [`appended_tokens_since`]).
///
/// Hysterese: auch bei fälliger Policy wird nur verdichtet, wenn
/// [`crate::auto_compact::AutoCompactPolicy::worth_compacting`] gegenüber dem
/// Ergebnis der letzten Verdichtung (`last_compaction_tokens_after`) zustimmt
/// — sonst verdichtete jede Runde einen Verlauf, der sich nicht weiter
/// verkleinern lässt. Die Verdichtung selbst läuft über
/// [`run_budget_compaction`] (Ziel:
/// [`crate::auto_compact::AutoCompactPolicy::regular_target_tokens`]); ein
/// No-op wird weder persistiert noch gemeldet.
///
/// # Arguments
/// - `session` (`&mut AgentSession`): deren Historie ggf. ersetzt wird.
/// - `model` (`&dyn ModelProvider`): für den optionalen
///   Zusammenfassungs-Aufruf.
/// - `store` (`&dyn StateStore`): Ziel der Persistenz nach erfolgreichem
///   Compact.
/// - `last_round_usage` (`&harw_types::TokenUsage`): Nutzung der zuletzt
///   abgeschlossenen Modell-Runde.
/// - `appended_tokens` (`u64`): geschätzte Tokens der seit dieser Runde
///   angehängten Items.
/// - `task_completed` (`bool`): `true`, wenn der gerade beendete Abschnitt
///   einen Plan-Schritt abgeschlossen hat (siehe
///   [`turn_completed_a_plan_step`]).
/// - `last_compaction_tokens_after` (`&mut Option<u64>`): Ergebnis der
///   letzten Verdichtung dieses `drive_turn`-Aufrufs; wird nach einer
///   Verdichtung (auch einem No-op) fortgeschrieben.
///
/// # Concurrency
/// `async`; führt höchstens einen Modellaufruf aus (Zusammenfassung) und
/// einen Store-Aufruf. Fehler beider Seiten werden nur geloggt — ein
/// Compact-Fehlschlag darf den Turn nie abbrechen. Ein Abbruch des Turns
/// beendet die Verdichtung sofort und lässt die Historie unverändert (siehe
/// [`run_budget_compaction`]).
pub(super) async fn maybe_compact(
    session: &mut AgentSession,
    model: &dyn ModelProvider,
    store: &dyn StateStore,
    last_round_usage: &harw_types::TokenUsage,
    appended_tokens: u64,
    task_completed: bool,
    last_compaction_tokens_after: &mut Option<u64>,
) {
    if session
        .active_turn_control()
        .is_some_and(|control| control.personal_turn().is_some())
    {
        return;
    }
    let Some(policy) = session.auto_compact().copied() else {
        return;
    };

    let tokens_used = last_round_usage
        .prompt_tokens()
        .saturating_add(last_round_usage.output_tokens)
        .saturating_add(appended_tokens);
    let decision = policy.decide(tokens_used, task_completed);
    if !decision.should_compact() {
        return;
    }
    if !policy.worth_compacting(tokens_used, *last_compaction_tokens_after) {
        tracing::debug!(
            tokens_used,
            last_compaction_tokens_after = ?*last_compaction_tokens_after,
            "turn_loop.auto_compact_skipped_hysteresis",
        );
        return;
    }

    let target = policy.regular_target_tokens();
    if let Some(outcome) = run_budget_compaction(session, model, store, target, 0, decision).await {
        *last_compaction_tokens_after = Some(outcome.tokens_after);
    }
}

/// Ziel der Notfall-Verdichtung vor dem Senden, in Prozent von
/// `Fenster − Output-Reserve`.
pub(super) const EMERGENCY_PREFLIGHT_TARGET_PERCENT: u64 = 60;

/// Ziel der Notfall-Verdichtung nach einer vom Provider gemeldeten
/// Kontextüberschreitung, in Prozent von `Fenster − Output-Reserve`.
pub(super) const EMERGENCY_RECOVERY_TARGET_PERCENT: u64 = 50;

/// Rückfall-Ausgabelimit, wenn weder Session noch Fenster eines liefern
/// (entspricht `context_budget::output_reserve_tokens` ohne Konfiguration).
pub(super) const FALLBACK_OUTPUT_RESERVE_TOKENS: u64 = 16_384;

/// Fenster-Kennzahlen einer Modellrunde (Welle 3), einmal je Runde aus der
/// Session gelesen.
#[derive(Debug, Clone, Copy)]
pub(super) struct RoundBudget {
    /// Kontextfenster des aktiven Modells laut Auto-Compact-Policy; 0, wenn
    /// die Session keine Policy trägt (dann greifen keine Fenster-Wächter).
    pub(super) window_tokens: u64,
    /// Für die Antwort freizuhaltende Tokens.
    pub(super) reserve_tokens: u64,
    /// Effektive Compact-Schwelle der Policy, sofern vorhanden.
    pub(super) threshold_tokens: Option<u64>,
}

impl RoundBudget {
    /// Liest Fenster, Reserve und Schwelle aus der Session.
    ///
    /// # Description
    /// Die Reserve kommt bevorzugt aus der Policy
    /// (`AutoCompactPolicy::output_reserve_tokens`, dieselbe Zahl, mit der
    /// `must_compact_before_send` rechnet); ist dort keine gesetzt, wird sie
    /// über [`crate::context_budget::output_reserve_tokens`] aus Fenster und
    /// [`AgentSession::max_output_tokens`] abgeleitet. Ohne Fenster gilt das
    /// konfigurierte Ausgabelimit bzw. [`FALLBACK_OUTPUT_RESERVE_TOKENS`].
    pub(super) fn of(session: &AgentSession) -> Self {
        match session.auto_compact() {
            Some(policy) if policy.context_window_tokens() > 0 => {
                let window_tokens = policy.context_window_tokens();
                let reserve_tokens = match policy.output_reserve_tokens() {
                    0 => crate::context_budget::output_reserve_tokens(
                        window_tokens,
                        session.max_output_tokens(),
                        None,
                        false,
                    ),
                    reserve => reserve,
                };
                Self {
                    window_tokens,
                    reserve_tokens,
                    threshold_tokens: Some(policy.effective_compact_threshold_tokens()),
                }
            }
            _ => Self {
                window_tokens: 0,
                reserve_tokens: session
                    .max_output_tokens()
                    .unwrap_or(FALLBACK_OUTPUT_RESERVE_TOKENS),
                threshold_tokens: None,
            },
        }
    }

    /// `true`, wenn ein Request mit `estimated_tokens` zusammen mit der
    /// Reserve das bekannte Fenster sprengt (ohne Fenster nie).
    pub(super) fn overflows(&self, estimated_tokens: u64) -> bool {
        self.window_tokens > 0
            && estimated_tokens.saturating_add(self.reserve_tokens) > self.window_tokens
    }

    /// Ziel-Token-Zahl einer Notfall-Verdichtung: `percent` % von
    /// `Fenster − Reserve`.
    pub(super) fn emergency_target(&self, percent: u64) -> u64 {
        self.window_tokens
            .saturating_sub(self.reserve_tokens)
            .saturating_mul(percent)
            / 100
    }

    /// Ziel-Token-Zahl der Notfall-Verdichtung nach einer vom Provider
    /// gemeldeten Kontextüberschreitung: höchstens die Hälfte der Schätzung
    /// des gescheiterten Requests (sonst ändert die Wiederholung nichts) und
    /// bei bekanntem Fenster höchstens
    /// [`EMERGENCY_RECOVERY_TARGET_PERCENT`] % von `Fenster − Reserve`.
    pub(super) fn recovery_target(&self, estimated_tokens: u64) -> u64 {
        let half = estimated_tokens / 2;
        if self.window_tokens > 0 {
            self.emergency_target(EMERGENCY_RECOVERY_TARGET_PERCENT)
                .min(half)
        } else {
            half
        }
    }

    /// Verdoppeltes Ausgabelimit für die Wiederholung nach `MaxTokens` mit
    /// Tool-Calls: `min(2 × current, 2 × Reserve)` und bei bekanntem Fenster
    /// höchstens dessen Hälfte.
    pub(super) fn raised_output_limit(&self, current: u64) -> u64 {
        let mut raised = current
            .saturating_mul(2)
            .min(self.reserve_tokens.saturating_mul(2));
        if self.window_tokens > 0 {
            raised = raised.min(self.window_tokens / 2);
        }
        raised
    }
}

mod inspector;

pub(super) struct RoundContext {
    pub(super) registered_tools: Option<harw_types::ContentDigest>,
    tool_capacity: Option<(TurnControl, u32)>,
    revisions: retrieval::ContextRevisions,
    admitted_cost: Option<harw_types::AdmittedContextCost>,
    skill_labels: Vec<String>,
    gathered_facts: Option<Vec<crate::context_ledger_hook::FragmentFacts>>,
    selected_facts: Option<Vec<crate::context_ledger_hook::FragmentFacts>>,
    omitted_facts: Option<Vec<crate::context_ledger_hook::OmittedFragment>>,
}

impl RoundContext {
    /// Final revision check and ledger record right before the model call.
    ///
    /// A stale attempt fails before any ledger entry is written. The caller
    /// decides whether to assemble the round again (see
    /// [`is_stale_context_rejection`]).
    pub(super) fn before_dispatch(
        self,
        session: &AgentSession,
        input: &TurnInputContext,
        request: &ModelRequest,
    ) -> CoreResult<Option<retrieval::ContextAttempt>> {
        let attempt = self.revisions.into_attempt(
            session, input, self.gathered_facts.as_deref(), self.selected_facts.as_deref(),
        );
        if attempt
            .as_ref()
            .is_some_and(|attempt| !attempt.is_current())
            || self.tool_capacity.as_ref().is_some_and(|(meter, expected)| {
                meter.remaining_tool_calls() != *expected
            })
            || self.registered_tools.is_some_and(|expected| {
                super::capabilities::registered_tool_revision(session).ok() != Some(expected)
            })
        {
            return Err(CoreError::TurnRejected(retrieval::STALE_CONTEXT.to_owned()));
        }
        // The final revision check can itself cancel the turn. The caller
        // turns that into a cancelled round, so nothing was offered.
        if request
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.reason().is_some())
        {
            return Ok(attempt);
        }
        if let (Some(ledger), Some(facts)) =
            (session.context_ledger(), self.gathered_facts.as_deref())
        {
            crate::context_ledger_hook::record_turn(
                ledger.as_ref(),
                session.id().as_str(),
                input.turn_id.as_str(),
                facts,
                &request.context_assembly,
                self.selected_facts.as_deref(),
                self.omitted_facts.as_deref(),
            );
        }
        Ok(attempt)
    }
}

/// Whether `error` is the stale-context rejection of
/// [`RoundContext::before_dispatch`]. Nothing was sent or recorded then, so
/// the caller may assemble the round again.
pub(super) fn is_stale_context_rejection(error: &CoreError) -> bool {
    matches!(error, CoreError::TurnRejected(reason) if reason == retrieval::STALE_CONTEXT)
}

/// Baut den Model-Request einer Runde: Context, Instructions, Tools,
/// Delegationsziele, Kontextmontage und alle Request-Optionen.
///
/// # Description
/// Ausgelagert, damit der Pre-flight-Wächter und die Wiederholungen nach
/// einer Notfall-Verdichtung den Request über exakt denselben Weg neu bauen
/// können. `continuation` hängt die Fortsetzungsanweisung nach einem
/// abgeschnittenen Text an; `max_output_override` ersetzt für genau diese
/// Runde [`AgentSession::max_output_tokens`] (Wiederholung mit verdoppeltem
/// Limit).
///
/// PL-95 S3: die getriggerten Skill-Auszüge der Sitzung
/// ([`crate::skill_injection::SkillInjector`]) share the main assembly's
/// admission and budget; selected excerpts render after the stable prefix
/// (see [`prepare_skill_injection`]). Festgehalten
/// (`injection`-Ereignis) werden sie erst, wenn das Modell den Request
/// beantwortet hat ([`record_skill_injections`] in `drive_turn`).
///
/// # Errors
/// Fehler von [`collect_tools`] und der Kontextmontage
/// ([`ModelRequest::with_context_program`]).
pub(super) async fn assemble_round_request(
    session: &AgentSession,
    ctx: &TurnInputContext,
    control: &TurnControl,
    turn_id: &harw_types::TurnId,
    total_usage: &harw_types::TokenUsage,
    continuation: Option<&str>,
    max_output_override: Option<u64>,
) -> CoreResult<Option<(ModelRequest, RoundContext)>> {
    let personal = control.personal_turn();
    let retrieval::Gathered {
        mut fragments,
        revisions,
    } = if let Some(personal) = personal {
        personal.check_session(session)?;
        let mut fragments = vec![personal.role_fragment()?];
        if let Some(recall) = personal.recall.as_ref() {
            if !session
                .activation()
                .is_context_enabled(recall.label.as_str())
            {
                return Err(CoreError::TurnRejected(
                    "personal recall context is disabled".to_owned(),
                ));
            }
            fragments.push(recall.clone());
        }
        if let Some(persona) = personal.persona.as_ref() {
            if !session
                .activation()
                .is_context_enabled(persona.label.as_str())
            {
                return Err(CoreError::TurnRejected(
                    "personal persona context is disabled".to_owned(),
                ));
            }
            fragments.push(persona.clone());
        }
        for data in control.personal_data() {
            // The shared section can be disabled as a whole or by one label.
            if !session
                .activation()
                .is_context_enabled(TurnControl::PERSONAL_DATA_SECTION)
                || !session.activation().is_context_enabled(data.label.as_str())
            {
                return Err(CoreError::TurnRejected(
                    "personal data context is disabled".to_owned(),
                ));
            }
            fragments.push(data.clone());
        }
        retrieval::Gathered {
            fragments,
            revisions: retrieval::ContextRevisions::default(),
        }
    } else {
        tokio::select! {
            biased;
            _ = control.cancel_token().cancelled() => return Ok(None),
            gathered = retrieval::gather(session, ctx, Some(control.cancel_token())) => match gathered {
                Some(gathered) => gathered,
                None => return Ok(None),
            },
        }
    };
    if let Some(instruction) = continuation {
        match continuation_fragment(instruction) {
            Some(fragment) => fragments.push(fragment),
            None => {
                tracing::warn!("turn_loop.continuation_fragment_unavailable");
            }
        }
    }
    // Teil C: ab der Abschluss-Schwelle des Token-Budgets bekommt jede
    // weitere Anfrage die Anweisung, jetzt zusammenzufassen — damit beim
    // harten Limit eine verwertbare letzte Antwort als Teilergebnis vorliegt.
    if control.token_budget_wrap_up_due() {
        match instruction_fragment(
            "budget.wrap_up",
            "turn_loop.token_budget",
            TOKEN_BUDGET_WRAP_UP_INSTRUCTION,
        ) {
            Some(fragment) => fragments.push(fragment),
            None => tracing::warn!("turn_loop.wrap_up_fragment_unavailable"),
        }
    }
    // PL-95 S3: getriggerte Skill-Auszüge dieser Runde (aus den seit der
    // letzten Runde angehängten Verlaufs-Items).
    // A final answer can still be produced after the last admitted call.
    // Avoid offering ordinary schemas or generated handoffs on that round.
    let remaining = control.remaining_tool_calls();
    let offer_tools = personal.is_none() && remaining > 0;
    let (skill_fragments, mut tools, projection, registered_tools) = if !offer_tools {
        (Vec::new(), Vec::new(), None, None)
    } else {
        let skills = prepare_skill_injection(session)
            .map(|round| round.fragments)
            .unwrap_or_default();
        let (tools, projection, revision) = super::discovery::prepare_model_catalog(session)?;
        (skills, tools, projection, Some(revision))
    };
    let mut workflow_delegation_available = false;

    // Nachtrag F (Delegationsprojektion): EIN deterministischer
    // Kontextblock, NACH den Tools angehängt (stabiler Teil — die Liste
    // ändert sich selten, sortiert vom Spawner geliefert). Leer ⇒ nichts.
    // Dieselben Ziele werden zusätzlich als echte Werkzeugdefinitionen
    // `transfer_to_<role>` angeboten — erst damit kann das Modell den
    // Handoff tatsächlich aufrufen (siehe `append_handoff_tools`).
    //
    // Plan R9, Teil C/E1: der Spawner liefert die Ziele samt Katalogdaten,
    // bereits nach Plan-Modus gefiltert (nur lesende Ziele). Der eigene
    // Modus wird vorher gemeldet, damit Kinder einer extern gefahrenen
    // Wurzel ihn erben. Ein benannter Grund ohne Ziele (Resttiefe 0, kein
    // Spawn-Kontext) lässt die Anfrage ohne Delegationswerkzeuge.
    if offer_tools
        && let Some(spawner) = session.registry().spawner()
    {
        let plan_mode = session.mode() == crate::mode::InteractionMode::Plan;
        spawner.note_caller_mode(session.id(), plan_mode);
        match session_delegation_targets(session, plan_mode)
            .unwrap_or_else(|| Ok(harw_extension_api::DelegationTargets::default()))
        {
            Ok(delegation) => {
                append_handoff_tools(session, &mut tools, &delegation.targets);
                let names = delegation.names();
                workflow_delegation_available = !names.is_empty();
                restrict_delegate_wave_roles(&mut tools, &names);
                let via_delegate_tool =
                    tools.iter().any(|spec| spec.name() == AGENTS_DELEGATE_TOOL);
                let catalog = tools.iter().any(|spec| spec.name() == AGENTS_CATALOG_TOOL);
                // Kompakte Top-k-Empfehlung für große Ziellisten: Wunsch-Tags
                // aus der jüngsten User-Nachricht; reine Darstellung, das
                // Werkzeugschema und die Admission bleiben unberührt.
                let wanted = wanted_tags(session.history().last_user_text().unwrap_or_default());
                let offered = delegation.offers(
                    &wanted,
                    crate::delegation_visibility::DELEGATE_TOOL_THRESHOLD,
                );
                if let Some(fragment) =
                    delegation_targets_fragment(&names, via_delegate_tool, catalog, &offered)
                {
                    fragments.push(fragment);
                }
            }
            Err(error) => {
                tracing::debug!(reason = %error, "turn_loop.delegation_targets_unavailable");
            }
        }
        // Befristete Rechte und offene Bitten, jede Runde neu aus der Laufzeit
        // gelesen: die Verdichtung kann sie nicht verlieren.
        if let Some(fragment) = delegation_rights_fragment(
            &spawner.grant_view(session.id()),
            session.parent_session_id().is_none(),
        ) {
            fragments.push(fragment);
        }
    }

    if let Some(projection) = &projection {
        tools.retain(|spec| projection.allows_current(session, spec));
        if let Some(fragment) = instruction_fragment(
            "tool.discovery.v1",
            "turn_loop.tool_discovery",
            concat!(
                "Use tool.discover to find available tools by name. Batch independent lookups ",
                "in one call with a queries array. Use the callable schemas from discovery ",
                "directly in the next model round. Continue a result page with its query and ",
                "cursor. Use tool.describe for an exact name whose schema is still missing. ",
                "Proceed with the task once a suitable tool is ready. Access and approval ",
                "checks apply to every tool call."
            ),
        ) {
            fragments.push(fragment);
        }
    }

    // Generated tools have no registered executor. Require exactly the
    // advertised name on the live assignment, including the current mode.
    // Never substitute a generic delegation menu for a named edge.
    for required in session.required_tools().filter(|_| offer_tools) {
        let name = ToolName::new(required);
        if crate::child_approval::is_generated_delegation_tool(&name)
            && (tools.iter().filter(|spec| spec.name() == required).count() != 1
                || !super::generated_delegation_tool_available(session, &name))
        {
            return Err(CoreError::TurnRejected(format!(
                "missing live delegation edge {required}"
            )));
        }
    }

    // Recompute after live admission on every round. Revealed schemas remain
    // callable in tools without changing baseline or workflow instructions.
    let tool_names = super::discovery::instruction_names(&tools, projection.as_ref());
    drop(projection);
    let mut selected = if personal.is_some() {
        super::InstructionAssembly {
            loaded: super::personal::PersonalTurn::baseline(),
            ..Default::default()
        }
    } else {
        load_instructions_inner(session, Some(&tool_names)).await
    };

    // Guidance is static text and grants no authority.
    if personal.is_none() && session.activation().is_instructions_enabled("workflow") {
        let names: Vec<&str> = tool_names
            .iter()
            .copied()
            .filter(|name| *name != "delegate_wave" || workflow_delegation_available)
            .collect();
        let workflow = WorkflowInstructionsProvider::new(
            &names,
            session.mode() == crate::mode::InteractionMode::Plan,
        );
        if let Some(id) = workflow.fragment_id(0)
            && session.activation().is_instructions_enabled(id)
        {
            selected.admit(id, None);
            selected
                .loaded
                .fragments
                .extend(workflow.load().await.fragments);
        }
    }
    selected.check()?;
    let instructions = selected.loaded;

    // A granted ceiling governs both ordinary context and the skill suffix.
    // The default program does not enlarge that ceiling.
    let program = session.context_program();
    let ceiling = session
        .spawn_context()
        .and_then(|spawn_context| spawn_context.ceiling.as_ref());

    let max_output_tokens = max_output_override
        .or(session.max_output_tokens())
        .map(|tokens| u32::try_from(tokens).unwrap_or(u32::MAX));

    // Kontext-Ledger: die Fakten der gesammelten Fragmente festhalten, bevor
    // die Montage sie verbraucht (nur wenn ein Ledger registriert ist).
    let ledger_facts = (session.context_ledger().is_some() || revisions.has_response_observers()).then(|| {
        let mut facts = crate::context_ledger_hook::snapshot(&fragments);
        facts.extend(crate::context_ledger_hook::snapshot(&skill_fragments));
        facts
    });

    // 4. Model-Call (provider-neutral).
    let assembled = ModelRequest::with_context_program_parts(
        instructions,
        fragments,
        &skill_fragments,
        session.history().for_model(session),
        tools,
        session.context_budget(),
        program,
        ceiling,
    )?;
    if let Some(personal) = personal {
        let labels = &assembled.request.context_assembly.included_fragment_labels;
        super::personal::PersonalTurn::check_assembled_role(labels)?;
        if personal.recall.is_some()
            && !labels
                .iter()
                .any(|label| label == TurnControl::PERSONAL_RECALL_SECTION)
        {
            return Err(CoreError::TurnRejected(
                "personal recall did not fit the admitted context".to_owned(),
            ));
        }
        if personal.persona.is_some()
            && (!labels
                .iter()
                .any(|label| label == TurnControl::PERSONAL_PERSONA_SECTION)
                || assembled.request.data_block.is_none())
        {
            return Err(CoreError::TurnRejected(
                "personal persona did not fit the admitted data context".to_owned(),
            ));
        }
        let data = control.personal_data();
        if !data.is_empty()
            && (assembled.request.data_block.is_none()
                || data
                    .iter()
                    .any(|row| !labels.iter().any(|label| label == row.label.as_str())))
        {
            return Err(CoreError::TurnRejected(
                "personal data did not fit the admitted data context".to_owned(),
            ));
        }
    }
    let request = assembled
        .request
        .with_reasoning_effort(session.reasoning_effort())
        .with_model_id(session.active_model().cloned())
        .with_provider_id(session.active_provider().cloned())
        .with_tool_result_max_bytes(control.limits().tool_result_max_bytes_hint())
        .with_max_output_tokens(max_output_tokens)
        .with_cancel_token(control.cancel_token().clone())
        .with_identity(request_identity(session));
    // Reconcile only exact selected skill excerpts, not another provider
    // with an identically named fragment.
    let mut skill_labels = assembled.included_skill_labels;
    if personal.is_none()
        && let Some(injector) = session.skill_injector()
    {
        for label in injector.reconcile(&skill_labels) {
            tracing::debug!(%label, "skills.triggered.omitted");
        }
    }
    // Bound skills are already part of trusted instructions. They count
    // for the inspector but never enter the triggered-delivery ledger.
    skill_labels.extend(selected.bound_skills);
    let round_context = RoundContext {
        registered_tools,
        tool_capacity: personal.is_none().then(|| (control.clone(), remaining)),
        revisions,
        admitted_cost: assembled.admitted_cost,
        skill_labels,
        gathered_facts: ledger_facts,
        selected_facts: assembled.selected_facts,
        omitted_facts: assembled.omitted_facts,
    };
    let request = match stream_sink_for_round(session, turn_id, total_usage) {
        Some(sink) => request.with_stream_sink(sink),
        None => request,
    };
    Ok(Some((request, round_context)))
}

/// Höchstlänge (Zeichen) eines Namens im Block der befristeten Rechte.
const RIGHT_NAME_MAX_CHARS: usize = 128;

/// Baut den Block der befristeten Weitergaberechte und offenen Bitten, oder
/// `None`, wenn es nichts zu zeigen gibt.
///
/// # Description
/// Reine Anzeige, nie eine Berechtigung. Die Vertrauensklasse ist `Data`, weil
/// ein erbetenes Ziel ein Name ist, den ein Modell geschrieben hat; jeder Name
/// steht escapt in genau einer Zeile. Die Sektion ist die der
/// Delegationsziele: eine eigene fiele unter jeder Kontextdecke weg.
///
/// # Arguments
/// - `view` (`&GrantView`): was die Sitzung sehen darf.
/// - `root` (`bool`): `true` für die Wurzel, die Rechte gibt; sonst der
///   Orchestrator, der sie nur an seine Worker weitergeben kann.
pub(super) fn delegation_rights_fragment(
    view: &GrantView,
    root: bool,
) -> Option<harw_context::Fragment> {
    let open: Vec<&RightRequest> = view
        .requests
        .iter()
        .filter(|request| request.state == RightRequestState::Open)
        .collect();
    if view.rights.is_empty() && open.is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    if !view.rights.is_empty() {
        lines.push(if root {
            "Temporary rights you gave (display only):".to_owned()
        } else {
            "Temporary rights for workers you start (display only; you cannot call these tools \
             yourself):"
                .to_owned()
        });
        lines.extend(view.rights.iter().map(|right| right_line(right, root)));
    }
    if !open.is_empty() {
        lines.push(if root {
            "Open requests for a right:".to_owned()
        } else {
            "Your open requests for a right:".to_owned()
        });
        lines.extend(open.into_iter().map(|request| request_line(request, root)));
    }
    let body = lines.join("\n");
    let label = harw_context::FragmentLabel::try_new("delegation.rights").ok()?;
    let section =
        harw_context::SectionName::try_new(harw_context::ceiling::DELEGATION_TARGETS_SECTION)
            .ok()?;
    Some(harw_context::Fragment {
        label,
        section,
        trust: harw_context::TrustClass::Data,
        stability: harw_context::Stability::Fresh,
        origin: harw_context::FragmentOrigin {
            provider: "turn_loop.delegation_rights".to_owned(),
            namespace: "core".to_owned(),
            produced_at: jiff::Timestamp::now(),
        },
        cost: harw_lens_types::CostEstimate(body.len() as u32),
        digest: harw_types::ContentDigest::of(body.as_bytes()),
        body,
    })
}

/// Eine Zeile je Recht. Ohne Grenze steht dort „until the run ends“, nie 0.
fn right_line(right: &GrantSummary, root: bool) -> String {
    let mut parts = Vec::new();
    if !right.tools.is_empty() {
        parts.push(format!("tools: {}", shown_names(&right.tools)));
    }
    if !right.permissions.is_empty() {
        parts.push(format!(
            "permissions: {}",
            shown_permissions(&right.permissions)
        ));
    }
    if !right.hosts.is_empty() {
        parts.push(format!("hosts: {}", shown_names(&right.hosts)));
    }
    if !right.targets.is_empty() {
        parts.push(format!(
            "newly allowed workers: {}",
            shown_names(&right.targets)
        ));
    }
    parts.push(if right.workers.is_empty() {
        "for: no verified workers".to_owned()
    } else {
        format!("for: {}", shown_names(&right.workers))
    });
    parts.push(right.uses_left.map_or_else(
        || "starts left: any number until the run ends".to_owned(),
        |uses| format!("starts left: {uses}"),
    ));
    // Volle Minuten, aufgerundet: der Block ändert sich selten und zeigt für
    // ein geltendes Recht nie 0.
    parts.push(right.seconds_left.map_or_else(
        || "time left: until the run ends".to_owned(),
        |seconds| format!("time left: {} min", seconds.div_ceil(60).max(1)),
    ));
    let holder = if root || right.in_transit {
        format!(
            " of {} ({})",
            shown_name(&right.receiver_role),
            shown_name(right.receiver.as_str())
        )
    } else {
        String::new()
    };
    let transit = if right.in_transit {
        " [passes through you; not usable for your own workers]"
    } else {
        ""
    };
    format!(
        "- right {}{holder}{transit}: {}",
        shown_name(&right.id),
        parts.join("; ")
    )
}

/// Eine Zeile je offener Bitte; die Wurzel sieht zusätzlich, von wem sie kommt.
fn request_line(request: &RightRequest, root: bool) -> String {
    let mut parts = vec![format!("worker: {}", shown_name(&request.missing.target))];
    if request.missing.target_not_granted {
        parts.push("this worker is not granted".to_owned());
    }
    if !request.missing.tools.is_empty() {
        parts.push(format!(
            "missing tools: {}",
            shown_names(&request.missing.tools)
        ));
    }
    if !request.missing.permissions.is_empty() {
        parts.push(format!(
            "missing permissions: {}",
            shown_permissions(&request.missing.permissions)
        ));
    }
    parts.push(format!(
        "asked for: {}",
        if request.asked { "yes" } else { "no" }
    ));
    let sender = if root {
        format!(
            " from {} ({})",
            shown_name(&request.role),
            shown_name(request.session.as_str())
        )
    } else {
        String::new()
    };
    format!(
        "- request {}{sender}: {}",
        shown_name(&request.id),
        parts.join("; ")
    )
}

/// `name`, einzeilig escapt und gekürzt.
fn shown_name(name: &str) -> String {
    harw_untrusted_text::escape_line(name, RIGHT_NAME_MAX_CHARS)
}

fn shown_names(names: &BTreeSet<String>) -> String {
    names
        .iter()
        .map(|name| shown_name(name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Die Rechte in ihrer Schreibweise aus Konfiguration und `missing_rights`.
fn shown_permissions(permissions: &BTreeSet<harw_authority::Permission>) -> String {
    permissions
        .iter()
        .map(|permission| {
            serde_json::to_value(permission)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("{permission:?}"))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Bereitet die getriggerten Skill-Auszüge einer Runde vor (PL-95 S3).
///
/// # Description
/// `None`, wenn die Sitzung keinen [`crate::skill_injection::SkillInjector`]
/// trägt oder die Sektion `skills.triggered` nicht zustellen kann
/// (Aktivierung aus, keine Kontext-Decke, Decke ohne die Sektion) —
/// fail-closed: dann wird gar nicht erst ausgewählt, und noch aktive Auszüge
/// verlassen den Kontext. Ein Fragment, dessen Label die Aktivierung
/// abschaltet, verwirft schon der Injektor; es belegt weder Dedupe noch
/// Sitzungsbudget.
pub(super) fn prepare_skill_injection(
    session: &AgentSession,
) -> Option<crate::skill_injection::RoundInjection> {
    let injector = session.skill_injector()?;
    let activation = session.activation();
    let section = harw_catalog::FRAGMENT_SECTION;
    let deliverable = activation.is_context_enabled(section)
        && session.context_program().is_none_or(|program| {
            !crate::context_budget::parsed_selectors(program.exclude(), "exclude")
                .iter()
                .any(|selector| selector.matches(section))
        })
        && session
            .spawn_context()
            .and_then(|spawn_context| spawn_context.ceiling.as_ref())
            .is_some_and(|ceiling| {
                harw_context::SectionName::try_new(section)
                    .is_ok_and(|section| ceiling.sections.contains(&section))
            });
    if !deliverable {
        for label in injector.reconcile(&[]) {
            tracing::debug!(%label, "skills.triggered.undeliverable");
        }
        return None;
    }
    let window_tokens = RoundBudget::of(session).window_tokens;
    let round = injector.prepare_round_with(session.history(), window_tokens, |fragment| {
        activation.is_context_enabled(fragment.label.as_str())
    });
    for delivered in &round.delivered {
        tracing::debug!(
            skill = %delivered.skill,
            section = delivered.section.as_deref().unwrap_or(""),
            kind = delivered.kind.as_str(),
            key = %delivered.key,
            bytes = delivered.bytes,
            "skills.triggered.selected"
        );
    }
    for dropped in &round.dropped {
        tracing::debug!(
            skill = %dropped.skill,
            section = dropped.section.as_deref().unwrap_or(""),
            reason = %dropped.reason,
            "skills.triggered.dropped"
        );
    }
    for skill in &round.suppressed {
        tracing::debug!(%skill, "skills.triggered.imported_suppressed");
    }
    for label in &round.withheld {
        tracing::debug!(%label, "skills.triggered.withheld");
    }
    for label in &round.evicted {
        tracing::debug!(%label, "skills.triggered.evicted");
    }
    Some(round)
}

/// Hält jede Skill-Lieferung des eben beantworteten Requests als
/// `injection`-Ereignis fest (PL-95 S3), genau einmal je Lieferung.
///
/// Die Antwort macht jeden noch unbeantworteten aktiven Auszug zur
/// Lieferung ([`crate::skill_injection::SkillInjector::mark_answered`], mit
/// `turn_id` als Herkunft). Bestätigt ist eine Lieferung erst, wenn ihr
/// Ereignis dauerhaft angehängt ist
/// ([`crate::skill_injection::SkillInjector::pending_deliveries`], danach
/// [`crate::skill_injection::SkillInjector::confirm_recorded`]). Ein
/// Store-Fehler wird nur geloggt — die Messung darf den Turn nie abbrechen —
/// und die Lieferung bleibt offen: die nächste beantwortete Runde hängt sie
/// erneut an, mit der `turn_id` der ersten Antwort (PR #154).
pub(super) async fn record_skill_injections(
    session: &AgentSession,
    store: &dyn StateStore,
    turn_id: &harw_types::TurnId,
) {
    let Some(injector) = session.skill_injector() else {
        return;
    };
    injector.mark_answered(turn_id.as_str());
    for pending in injector.pending_deliveries() {
        let delivered = &pending.delivery;
        let record = pending.to_record();
        if let Err(error) = store.record_skill_injection(session.id(), &record).await {
            // Offen lassen: die nächste beantwortete Runde versucht es erneut.
            tracing::warn!(%error, skill = %delivered.skill, "turn_loop.skill_injection_record_failed");
            continue;
        }
        injector.confirm_recorded(&pending);
        tracing::info!(
            skill = %delivered.skill,
            section = delivered.section.as_deref().unwrap_or(""),
            kind = delivered.kind.as_str(),
            key = %delivered.key,
            bytes = delivered.bytes,
            "skills.triggered.injected"
        );
    }
}

/// Setzt den Skill-Injektor der Sitzung nach einer echten Verdichtung zurück
/// (PL-95 S3): gelieferte Auszüge dürfen erneut kommen, das Sitzungsbudget
/// beginnt neu.
pub(super) fn reset_skill_injection_after_compaction(session: &AgentSession) {
    if let Some(injector) = session.skill_injector() {
        injector.reset_after_compaction();
    }
}

/// Übernimmt vor einer Modellrunde die Grenzen des Modells, das der Provider
/// für diese Session anspricht ([`ModelProvider::active_model_limits`]).
/// Unbekannte Grenzen lassen die Session unverändert.
pub(super) fn apply_active_model_limits(session: &mut AgentSession, model: &dyn ModelProvider) {
    if let Some(limits) = model.active_model_limits(session.id()) {
        session.apply_model_limits(limits);
    }
}

/// Abbruch-Token des laufenden Turns; ohne Steuerblock einer, der nie feuert.
fn active_cancel_token(session: &AgentSession) -> CancelToken {
    session
        .active_turn_control()
        .map(|control| control.cancel_token().clone())
        .unwrap_or_default()
}

/// Verdichtet die Historie auf ein Token-Ziel
/// ([`crate::compaction::compact_for_budget_cancellable`]) und persistiert das
/// Ergebnis.
///
/// # Description
/// Gemeinsamer Weg für die reguläre Auto-Verdichtung ([`maybe_compact`]),
/// den Pre-flight-Wächter und die Wiederholung nach einer
/// Kontextüberschreitung. Nach einem erfolgreichen Lauf ist eine per
/// Modellwechsel vorgemerkte Verdichtung erledigt
/// ([`AgentSession::set_pending_compaction`]`(false)`). Ein No-op
/// (`outcome.no_op`) wird nicht persistiert.
///
/// Die Verdichtung läuft gegen den Abbruch-Token des aktiven Turns: Ein
/// Abbruch lässt Historie und Vormerkung unverändert, der Aufrufer endet über
/// seinen nächsten Abbruch-Prüfpunkt. Das Speichern wird nie abgebrochen.
///
/// # Returns
/// `Some(outcome)` nach einem erfolgreichen Lauf (auch No-op), `None`, wenn
/// die Verdichtung abgebrochen wurde oder scheiterte (nur geloggt — ein
/// Compact-Fehlschlag bricht den Turn nie ab; der Aufrufer entscheidet, ob er
/// ohne Verdichtung weitermacht).
///
/// `overhead_tokens` ist der Nicht-Historien-Anteil des zuletzt gebauten
/// Requests (System-Prompt, Fragmente, Werkzeugschemata; Teil C): das Ziel
/// gilt dann für den ganzen Request, nicht nur für die Historie. Die
/// reguläre Auto-Verdichtung übergibt `0` (ihr Ziel ist ein Historienziel).
pub(super) async fn run_budget_compaction(
    session: &mut AgentSession,
    model: &dyn ModelProvider,
    store: &dyn StateStore,
    target_tokens: u64,
    overhead_tokens: u64,
    reason: crate::auto_compact::CompactDecision,
) -> Option<crate::compaction::CompactionOutcome> {
    let cancel = active_cancel_token(session);
    match crate::compaction::compact_for_budget_cancellable(
        session,
        model,
        target_tokens,
        overhead_tokens,
        Some(reason),
        &cancel,
    )
    .await
    {
        Ok(outcome) => {
            session.set_pending_compaction(false);
            if outcome.no_op {
                tracing::info!(
                    target_tokens,
                    reason = ?reason,
                    tokens_before = outcome.tokens_before,
                    "turn_loop.compaction_no_op",
                );
                return Some(outcome);
            }
            tracing::info!(
                target_tokens,
                reason = ?reason,
                tokens_before = outcome.tokens_before,
                tokens_after = outcome.tokens_after,
                summarized = outcome.summarized,
                elided_results = outcome.elided_results,
                "turn_loop.compaction_applied",
            );
            reset_skill_injection_after_compaction(session);
            if let Err(error) = store.save_history(session.id(), session.history()).await {
                tracing::warn!(%error, "turn_loop.compaction_save_history_failed");
            }
            Some(outcome)
        }
        Err(CoreError::Model(crate::model::ModelError::Cancelled)) => {
            tracing::debug!(reason = ?reason, "turn_loop.compaction_cancelled");
            None
        }
        Err(error) => {
            tracing::warn!(%error, reason = ?reason, "turn_loop.compaction_failed");
            None
        }
    }
}

/// Verdichtet die Historie einer ruhenden Session sofort (manuelle
/// Verdichtung) und speichert das Ergebnis.
///
/// # Description
/// Startet keinen Turn und erzeugt oder wiederholt nie eine Nutzernachricht.
/// Eine leere Historie wird zuerst aus `store` geladen, dann gelten die vom
/// Provider gemeldeten Modellgrenzen. Das Ziel ist
/// `min(regular_target_tokens, Tokens vorher / 2)`; ohne Policy treten 30 %
/// von [`crate::compaction::DEFAULT_SUMMARY_WINDOW_TOKENS`] an die Stelle des
/// regulären Ziels. Ist die Historie nicht größer als eine Zusammenfassung
/// werden dürfte, bleibt es bei einem No-op ohne Modellaufruf.
///
/// `CompactionApplied` und der [`crate::compaction::CompactionObserver`]
/// (der eine Übergabedatei schreiben darf) folgen erst nach dem Speichern.
///
/// # Arguments
/// - `session` (`&mut AgentSession`): `Idle` oder `Failed` (wird wie bei
///   einer neuen Nachricht zurückgeholt).
/// - `model` (`&dyn ModelProvider`): für den optionalen
///   Zusammenfassungs-Aufruf.
/// - `store` (`&dyn StateStore`): Quelle und Ziel der Historie.
/// - `cancel` (`CancelToken`): bricht nur die Verdichtung ab, nie das
///   Speichern.
///
/// # Returns
/// Das [`crate::compaction::CompactionOutcome`]; bei `no_op` wurde weder
/// gespeichert noch ein Event gesendet.
///
/// # Errors
/// - [`CoreError::TurnRejected`]: ein Turn läuft, eine Freigabe ist offen
///   oder ein Kind wird erwartet.
/// - [`crate::model::ModelError::Cancelled`] (als [`CoreError::Model`]):
///   abgebrochen, die Historie ist unverändert.
/// - Store-Fehler beim Laden oder Speichern. Scheitert das Speichern, trägt
///   die Session wieder die alte Historie.
pub async fn compact_session_now(
    session: &mut AgentSession,
    model: &dyn ModelProvider,
    store: &dyn StateStore,
    cancel: CancelToken,
) -> CoreResult<crate::compaction::CompactionOutcome> {
    use crate::compaction::{
        CompactionBudget, DEFAULT_SUMMARY_WINDOW_TOKENS, announce_compaction,
        compact_for_budget_unannounced, estimate_history_tokens, or_cancelled,
        summary_output_tokens,
    };
    use crate::session::SessionState;

    match session.state() {
        SessionState::Idle => {}
        SessionState::Failed(_) => {
            session.recover()?;
        }
        SessionState::Running
        | SessionState::WaitingForApproval
        | SessionState::WaitingForChild => {
            return Err(CoreError::TurnRejected(
                "compaction requires an idle session".to_owned(),
            ));
        }
    }
    if session.history().is_empty() {
        let history = store
            .load_history(session.id())
            .await
            .map_err(|error| state_store_error(error, "history load"))?;
        session.hydrate_history(history);
        session.restore_skill_injector_from_store(store).await;
    }
    let limits = model.active_model_limits(session.id());
    if let Some(limits) = limits {
        session.apply_model_limits(limits);
    }

    let tokens_before = estimate_history_tokens(session.history(), session.token_calibration());
    let (regular_target, summary_window) = match session.auto_compact() {
        Some(policy) if policy.context_window_tokens() > 0 => (
            policy.regular_target_tokens(),
            policy.context_window_tokens(),
        ),
        _ => (
            DEFAULT_SUMMARY_WINDOW_TOKENS * 30 / 100,
            limits
                .map(|limits| limits.window_tokens)
                .filter(|window| *window > 0)
                .unwrap_or(DEFAULT_SUMMARY_WINDOW_TOKENS),
        ),
    };
    // Eine winzige Historie könnte durch ihre Zusammenfassung wachsen: das
    // Ziel ist dann schon erreicht, der No-op-Pfad antwortet ohne Modell.
    let target = if tokens_before <= u64::from(summary_output_tokens(summary_window)) {
        tokens_before
    } else {
        regular_target.min(tokens_before / 2)
    };
    let budget = CompactionBudget::new(target).with_summary_window_tokens(Some(summary_window));

    let previous = session.history().clone();
    let items_before = previous.len();
    let outcome = or_cancelled(
        &cancel,
        compact_for_budget_unannounced(session, model, &budget, None),
    )
    .await?;
    if outcome.no_op {
        return Ok(outcome);
    }
    if let Err(error) = store.save_history(session.id(), session.history()).await {
        *session.history_mut() = previous;
        return Err(state_store_error(error, "compaction save"));
    }
    reset_skill_injection_after_compaction(session);
    session.set_pending_compaction(false);
    announce_compaction(session, &outcome, items_before);
    Ok(outcome)
}

/// Schätzt die Tokens der seit `mark` angehängten Verlaufs-Items, die in der
/// Nutzung der letzten Modellrunde noch nicht enthalten sind.
///
/// # Description
/// Assistant-Text und Tool-Calls ab `mark` stammen aus der Antwort selbst
/// und sind über `output_tokens` bereits gezählt; Reasoning geht nie an das
/// Modell. Gezählt werden alle übrigen Items (vor allem Tool-Ergebnisse) über
/// ihre JSON-Größe, umgerechnet mit der kalibrierten Bytes/Token-Rate der
/// Session.
pub(super) fn appended_tokens_since(session: &AgentSession, mark: usize) -> u64 {
    let bytes = session
        .history()
        .items()
        .iter()
        .skip(mark)
        .filter(|item| {
            !matches!(
                item,
                TurnItem::AssistantMessage(_) | TurnItem::ToolCall(_) | TurnItem::Reasoning(_)
            )
        })
        .map(|item| serde_json::to_vec(item).map_or(0, |encoded| encoded.len()))
        .fold(0_u64, |total, len| {
            total.saturating_add(u64::try_from(len).unwrap_or(u64::MAX))
        });
    session.token_calibration().bytes_to_tokens(bytes)
}

/// Geschätzte Tokens eines gebauten Requests außerhalb seiner Historie
/// (System-Prompt, Fragmente, Datenblock, Werkzeugschemata), mit derselben
/// Rechnung wie [`crate::compaction::CompactionBudget::with_request_overhead`].
pub(super) fn request_overhead_tokens(
    request: &ModelRequest,
    calibration: &crate::context_budget::TokenCalibration,
) -> u64 {
    crate::context_budget::estimate_request_tokens(request, calibration).saturating_sub(
        crate::compaction::estimate_history_tokens(&request.history, calibration),
    )
}

/// Fehler „Kontext erschöpft": der Request passt auch nach einer
/// Notfall-Verdichtung nicht in das Fenster des aktiven Modells.
///
/// # Description
/// Als [`crate::model::ModelError::ContextLength`] geformt (nicht
/// wiederholbar, dieselbe Kategorie wie eine Provider-Meldung), damit
/// Aufrufer und Beobachter ihn ohne neue Fehlervariante einordnen können.
pub(super) fn context_exhausted_error(
    estimated_tokens: u64,
    reserve_tokens: u64,
    window_tokens: u64,
) -> CoreError {
    CoreError::Model(crate::model::ModelError::ContextLength {
        message: format!(
            "Kontext erschöpft: die Anfrage umfasst geschätzt {estimated_tokens} Tokens, \
             mit {reserve_tokens} Tokens Antwort-Reserve passt sie auch nach einer \
             Notfall-Kompaktierung nicht in das Kontextfenster von {window_tokens} Tokens. \
             Bitte den Verlauf kürzen (/compact), einen neuen Verlauf beginnen oder ein \
             Modell mit größerem Fenster wählen."
        ),
    })
}

/// Harte Verdichtung am Beginn eines neuen Auftrags-Turns einer bestehenden
/// Orchestrator-Session (Addendum D).
///
/// # Description
/// No-op, wenn die Session keine Policy trägt oder
/// [`crate::auto_compact::AutoCompactPolicy::turn_start_target_tokens`]
/// `None` ist (der Default; nur Root-/Sub-Orchestrator-Sessions setzen ihn,
/// siehe `child_controller.rs`). Sonst wird die Verlaufs-Token-Zahl aus
/// [`crate::compaction::estimated_history_tokens`] geschätzt; überschreitet
/// sie das Ziel, läuft [`crate::compaction::compact_session`] mit einem
/// [`crate::compaction::CompactionPlan::for_target_tokens`]-Plan und
/// [`crate::auto_compact::CompactDecision::TurnStart`] als Grund, bevor die
/// erste Modellrunde dieses Turns beginnt. Das Ergebnis wird bei Erfolg über
/// `store.save_history` persistiert, wie bei [`maybe_compact`].
///
/// # Arguments
/// - `session` (`&mut AgentSession`): deren Historie ggf. ersetzt wird.
/// - `model` (`&dyn ModelProvider`): für den optionalen
///   Zusammenfassungs-Aufruf innerhalb von `compact_session`.
/// - `store` (`&dyn StateStore`): Ziel der Persistenz nach erfolgreichem
///   Compact.
///
/// # Concurrency
/// `async`; höchstens ein Modellaufruf und ein Store-Aufruf. Fehler beider
/// Seiten werden nur geloggt — ein Fehlschlag darf den Turn nie abbrechen.
/// Ein Abbruch des Turns beendet die Verdichtung ohne Änderung und ohne
/// Speichern; der Turn endet danach an seinem ersten Prüfpunkt.
pub(super) async fn maybe_hard_compact_at_turn_start(
    session: &mut AgentSession,
    model: &dyn ModelProvider,
    store: &dyn StateStore,
) {
    let Some(policy) = session.auto_compact().copied() else {
        return;
    };
    let Some(target_tokens) = policy.turn_start_target_tokens() else {
        return;
    };
    let estimated_tokens = crate::compaction::estimated_history_tokens(session.history());
    if estimated_tokens <= target_tokens {
        return;
    }

    let mut plan = crate::compaction::CompactionPlan::for_target_tokens(target_tokens);
    let (summary_provider, summary_model) = session.compaction_summary_model();
    plan.summary_provider = summary_provider.cloned();
    plan.summary_model = summary_model.cloned();
    plan.summary_window_tokens = Some(policy.context_window_tokens()).filter(|window| *window > 0);
    let cancel = active_cancel_token(session);
    match crate::compaction::or_cancelled(
        &cancel,
        crate::compaction::compact_session(
            session,
            model,
            &plan,
            Some(crate::auto_compact::CompactDecision::TurnStart),
        ),
    )
    .await
    {
        Ok(outcome) => {
            tracing::info!(
                bytes_before = outcome.bytes_before,
                bytes_after = outcome.bytes_after,
                items_dropped = outcome.items_dropped,
                summarized = outcome.summarized,
                "turn_loop.turn_start_hard_compact_applied",
            );
            if !outcome.no_op {
                reset_skill_injection_after_compaction(session);
            }
            if let Err(error) = store.save_history(session.id(), session.history()).await {
                tracing::warn!(%error, "turn_loop.turn_start_hard_compact_save_history_failed");
            }
        }
        Err(CoreError::Model(crate::model::ModelError::Cancelled)) => {
            tracing::debug!("turn_loop.turn_start_hard_compact_cancelled");
        }
        Err(error) => {
            tracing::warn!(%error, "turn_loop.turn_start_hard_compact_failed");
        }
    }
}

/// Prüft, ob der aktuelle Turn (alles ab der letzten `UserMessage`) einen
/// Plan-Schritt abgeschlossen hat.
///
/// # Description
/// Sucht rückwärts durch die Historie bis zur letzten `UserMessage` und
/// prüft jeden darin enthaltenen `ToolCall`, dessen `tool_name` mit `"plan"`
/// beginnt: gilt als „Plan-Schritt abgeschlossen", wenn die JSON-Argumente
/// (beliebig verschachtelt) ein Feld `"status"` mit dem Wert `"completed"`
/// oder `"done"` enthalten.
///
/// Zum Zeitpunkt dieser Implementierung existiert im Repository noch kein
/// konkretes Plan-Tool (`harw-plan`/`harw-plan-bridge` definieren bislang
/// keinen `ToolProvider`, siehe Bericht des Aufrufers) — Namenspräfix und
/// Argument-Form folgen daher wörtlich dem Vertrag, nicht einer bestehenden
/// Implementierung.
///
/// # Arguments
/// - `session` (`&AgentSession`): dessen Historie geprüft wird.
///
/// # Returns
/// `true`, wenn mindestens ein passender `ToolCall` im aktuellen Turn
/// gefunden wurde.
pub(super) fn turn_completed_a_plan_step(session: &AgentSession) -> bool {
    let items = session.history().items();
    let turn_start = items
        .iter()
        .rposition(|item| matches!(item, TurnItem::UserMessage(_)))
        .unwrap_or(0);
    items[turn_start..].iter().any(|item| {
        let TurnItem::ToolCall(call) = item else {
            return false;
        };
        if !call.tool_name.starts_with("plan") {
            return false;
        }
        json_contains_completed_status(&call.arguments)
    })
}

/// Sucht rekursiv in einem `serde_json::Value` nach einem Feld `"status"`
/// mit dem Wert `"completed"` oder `"done"`.
pub(super) fn json_contains_completed_status(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(key, nested)| {
            if key == "status"
                && let serde_json::Value::String(status) = nested
                && (status == "completed" || status == "done")
            {
                return true;
            }
            json_contains_completed_status(nested)
        }),
        serde_json::Value::Array(items) => items.iter().any(json_contains_completed_status),
        _ => false,
    }
}
