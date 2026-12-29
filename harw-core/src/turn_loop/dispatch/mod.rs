//! Tool admission and dispatch for eligible parallel batches.

use super::{
    AGENTS_CATALOG_TOOL, AGENTS_DELEGATE_TOOL, PreparedApprovals, TOOL_CALL_REFUSED_PREFIX,
    TurnControl, apply_tool_guard, cancel_owned_background_children, check_approval, emit,
    emit_unexecuted_completion, find_parallel_executor, handoff_role, message_resume_handoff,
    missing_tool_execution_context_result, notify_tool_outcome, notify_tool_progress,
    output_to_result, persist_last, session_guard_applies, tool_execution_context, wire_placement,
};
use crate::cancel::{CancelReason, CancelToken};
use crate::error::{CoreError, CoreResult};
use crate::guard::TurnGuard;
use crate::session::AgentSession;
use crate::state_store::StateStore;
use crate::tool_call_meter::ToolCallPermit;
use harw_extension_api::{ApprovalDecision, TurnInputContext};
use harw_protocol::{
    events::TurnEvent,
    items::{ToolCallResult, ToolPlacement},
};
use harw_tools::{ToolCall, ToolsError, TracedToolExecutor};
use harw_types::ToolCallId;
use std::collections::HashSet;
use std::time::Duration;
use tracing::Instrument as _;

/// Ergebnis-Slot für einen parallelen Tool-Call: (ID, Ergebnis, Wandzeit ms).
// Vorletztes Feld: `true`, wenn dieser Call mit `ToolsError::Cancelled`
// endete (siehe `try_execute_parallel_calls`s Ergebnis-Auslieferung).
// Letztes Feld: die Platzierung aus den Ausführer-Metadaten (R18 D-D).
type ParallelCallSlot = Option<(
    ToolCallId,
    ToolCallResult,
    u64,
    String,
    serde_json::Value,
    bool,
    Option<ToolPlacement>,
)>;

/// Frist, in der ein bereits gestarteter Aufruf nach einem Nutzer-Stop noch
/// sein eigenes Ergebnis liefern darf. Länger als 1 s, weil `process.kill` die
/// Wirkung schon gesendeter Signale nach dem Stop bis zu 1 s lang beobachtet.
const CANCEL_REPORT_GRACE: Duration = Duration::from_millis(1500);

/// Nachlauffrist für den Abbruchgrund `reason`. Nur ein Nutzer-Stop bekommt
/// eine; `Shutdown`, `LeaseLost`, `Budget` und `Parent` beenden sofort.
fn cancel_report_grace(reason: CancelReason) -> Option<Duration> {
    (reason == CancelReason::User).then_some(CANCEL_REPORT_GRACE)
}

/// Führt einen Werkzeugaufruf aus, bis er fertig ist oder der Turn endet.
///
/// # Beschreibung
/// Trifft ein Nutzer-Stop einen bereits gestarteten Aufruf, darf dieser noch
/// höchstens [`CANCEL_REPORT_GRACE`] lang sein eigenes Ergebnis liefern, damit
/// schon eingetretene Wirkungen im Verlauf stehen. `on_grace` läuft einmal zu
/// Beginn dieser Frist. Ein beim Abbruch noch nicht gestarteter Aufruf wird
/// nie angestoßen. Alles läuft im Future des Aufrufers: lässt er es fallen,
/// endet auch die Frist.
///
/// # Returns
/// `(output, stopped)`. `output` ist `None`, wenn der Aufruf nie startete oder
/// kein Ergebnis rechtzeitig vorlag; `stopped` ist `true`, wenn der Abbruch
/// vor dem Ergebnis kam — der Turn endet dann auch bei `Some(output)`.
pub(super) async fn run_call_until_stop<F: Future>(
    cancel: &CancelToken,
    call: F,
    on_grace: impl FnOnce(CancelReason),
) -> (Option<F::Output>, bool) {
    let mut call = std::pin::pin!(call);
    // Bleibt `false`, wenn der Abbruch schon vor dem ersten Poll feststand.
    let mut started = false;
    let finished = tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        output = async {
            started = true;
            call.as_mut().await
        } => Some(output),
    };
    if let Some(output) = finished {
        return (Some(output), false);
    }
    let reason = if started { cancel.reason() } else { None };
    let Some((reason, grace)) =
        reason.and_then(|reason| cancel_report_grace(reason).map(|grace| (reason, grace)))
    else {
        return (None, true);
    };
    on_grace(reason);
    (tokio::time::timeout(grace, call).await.ok(), true)
}

/// Bucht einen genehmigten Werkzeugaufruf beim [`ToolCallMeter`](crate::tool_call_meter::ToolCallMeter) des
/// Steuerblocks, bevor irgendetwas davon ausgeführt wird.
///
/// # Beschreibung
/// Ohne registrierten Meter ein No-op ([`ToolCallPermit::unguarded`]). Weist
/// der Meter den Aufruf ab, wird der Grund als Stop-Grund des Turns vermerkt
/// ([`TurnControl::stop_detail`]) und als Fehlerergebnis mit
/// [`TOOL_CALL_REFUSED_PREFIX`] zurückgegeben. Der Aufrufer führt den Aufruf
/// dann **nicht** aus, beantwortet ihn mit diesem Ergebnis und beendet den
/// Turn mit `CancelReason::Budget`.
///
/// # Returns
/// `Ok(permit)`, wenn der Aufruf laufen darf: der Aufrufer hält `permit`,
/// bis das Ergebnis dieses Aufrufs feststeht (Lease-Zaun, siehe
/// [`crate::tool_call_meter`]); `Err(result)`, wenn er abgewiesen wurde.
pub(super) async fn admit_tool_call(
    control: &TurnControl,
    tool: &str,
) -> Result<ToolCallPermit, ToolCallResult> {
    let Some(meter) = control.tool_call_meter() else {
        return Ok(ToolCallPermit::unguarded());
    };
    match meter.admit_tool_call(tool).await {
        Ok(permit) => Ok(permit),
        Err(reason) => {
            tracing::warn!(target: "harw_core::turn_loop", tool = %tool, reason = %reason, "turn_loop.tool_call_refused");
            control.note_stop_detail(format!("Werkzeugaufruf abgewiesen: {reason}"));
            Err(ToolCallResult::error(format!(
                "{TOOL_CALL_REFUSED_PREFIX}: {reason}"
            )))
        }
    }
}

/// Execute a complete model response concurrently only when every call is an
/// explicitly parallel-safe ordinary tool and every guardrail allows it. Any
/// ambiguity falls back to the sequential path below; handoffs and approvals
/// are never raced.
///
/// # Beschreibung
/// Die Bedingungen werden in dieser Reihenfolge geprüft, und die Reihenfolge ist
/// Absicht:
/// 1. Mindestens zwei Calls, kein Handoff darunter.
/// 2. Für **jeden** Call ein `parallel_safe` markierter Executor
///    ([`find_parallel_executor`]).
/// 3. Ein aufgelöster Sandbox-Kontext.
/// 4. Erst danach die Approval-Vorprüfung über [`check_approval`].
///
/// Die Guardrail-Prüfung steht bewusst zuletzt: sie ist der einzige Schritt mit
/// Außenwirkung (Nutzer-Interaktion, Audit-Eintrag, vergebene `ItemId`). Würde
/// sie vor einer Bedingung stehen, die den Parallel-Pfad noch verwirft, hätte
/// ein Handler umsonst gefragt.
///
/// Früher genügte ein einziger registrierter `ApprovalHandler`, um die
/// Parallelisierung komplett abzuschalten. Da `harw-registry-defaults`
/// produktiv immer eine Policy registriert, war der `JoinSet`-Pfad damit nie
/// aktiv. Statt des Pauschalausschlusses prüft die Vorprüfung nun Call für
/// Call: nur wenn **alle** `Allow` liefern, wird parallel ausgeführt.
///
/// # Invariante (kein doppelter Handler-Aufruf)
/// Im Parallel-Pfad läuft [`check_approval`] genau einmal je Call und danach
/// nicht mehr — der sequenzielle Loop wird gar nicht erst betreten. Liefert ein
/// Call `Deny` oder `AskUser`, bricht die Vorprüfung ab und legt die bereits
/// eingeholten Entscheidungen in `prepared` ab; der sequenzielle Pfad verbraucht
/// sie dort, statt dieselben Handler ein zweites Mal zu fragen. In beiden
/// Fällen gilt: höchstens ein Handler-Aufruf pro Call und Modellantwort.
///
/// # Arguments
/// - `prepared` (`&mut PreparedApprovals`): Ausgabekanal für die Entscheidungen
///   der Vorprüfung. Wird nur beschrieben, wenn Schritt 4 erreicht wurde.
/// - `control` (`&TurnControl`): liefert den `CancelToken`, der an den
///   gemeinsamen `ToolExecutionContext` aller Jobs dieser Antwort angehängt
///   wird (siehe `tool_execution_context`). Ein Job, der daraufhin
///   `ToolsError::Cancelled` meldet, geht in der Ergebnis-Auslieferung
///   denselben `Aborted`-Weg wie ein `TurnGuard`-Abbruch, statt als normaler
///   Tool-Fehler ans Modell zurückgespielt zu werden.
///
/// # Returns
/// `true`, wenn die Antwort vollständig parallel ausgeführt und persistiert
/// wurde; `false`, wenn der Aufrufer den sequenziellen Pfad nehmen muss.
/// Ergebnis von [`try_execute_parallel_calls`] für die Turn-Wächter-Anbindung
/// (Addendum F+G): der Aufrufer (`drive_turn`) kennt `handle`/`total_usage`
/// und beendet einen `Aborted`-Turn deshalb selbst über [`cancel_turn`](super::cancel_turn).
pub(super) enum ParallelOutcome {
    /// Der Parallel-Pfad war nicht anwendbar — der Aufrufer muss den
    /// sequenziellen Pfad nehmen.
    NotApplicable,
    /// Alle Calls wurden parallel ausgeführt und persistiert.
    Executed,
    /// Ein `TurnGuard`-`Abort` ist mitten in der Ergebnisauslieferung
    /// aufgetreten; alle Ergebnisse sind bereits (ggf. synthetisch) im
    /// Verlauf gepaart.
    Aborted(CancelReason),
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn try_execute_parallel_calls(
    session: &mut AgentSession,
    store: &dyn StateStore,
    ctx: &TurnInputContext,
    calls: &[ToolCall],
    prepared: &mut PreparedApprovals,
    mut guard: Option<&mut TurnGuard>,
    seen_success_signatures: &mut HashSet<String>,
    pending_hint: &mut Option<String>,
    round_progressed: &mut bool,
    control: &TurnControl,
) -> CoreResult<ParallelOutcome> {
    if session.assigned_read.is_some() || calls.len() < 2
        || calls.iter().any(|call| {
            // Explorer admission must run on the owning session before
            // approval and once more after metering, never in a detached job.
            super::explorer_preflight::applies(session, &call.name)
                || handoff_role(&call.name).is_some()
                || call.name.as_str() == AGENTS_DELEGATE_TOOL
                || call.name.as_str() == AGENTS_CATALOG_TOOL
                || call.name.as_str() == harw_tools::discovery::TOOL_DISCOVER_NAME
                || call.name.as_str() == harw_tools::spec::TOOL_DESCRIBE_NAME
                || message_resume_handoff(session, call).is_some()
        })
    {
        return Ok(ParallelOutcome::NotApplicable);
    }
    // Runde 7, Teile A2/A5: Lesebudget und Polling-Erkennung zählen je
    // Aufruf in Reihenfolge — solche Antworten laufen sequenziell.
    if calls
        .iter()
        .any(|call| session_guard_applies(session, call.name.as_str()))
    {
        return Ok(ParallelOutcome::NotApplicable);
    }
    let mut jobs = Vec::with_capacity(calls.len());
    for call in calls {
        let Some(executor) = find_parallel_executor(session, &call.name) else {
            return Ok(ParallelOutcome::NotApplicable);
        };
        jobs.push((call.clone(), executor));
    }
    let execution_context = match tool_execution_context(session, ctx, control.cancel_token()) {
        Ok(context) => context,
        Err(error) => {
            missing_tool_execution_context_result(error)?;
            return Ok(ParallelOutcome::NotApplicable);
        }
    };
    if !preflight_approvals(session, calls, prepared).await {
        return Ok(ParallelOutcome::NotApplicable);
    }

    for (call, _) in &jobs {
        session.history_mut().push_tool_call(
            call.id.clone(),
            call.name.to_string(),
            call.arguments.clone(),
        );
        persist_last(session, store).await?;
        emit(
            session,
            TurnEvent::ToolCallRequested {
                turn_id: ctx.turn_id.clone(),
                call_id: call.id.clone(),
                tool_name: call.name.to_string(),
                arguments: call.arguments.clone(),
            },
        );
    }

    // Fix C (Moduldoku „Siebter Nachtrag"): Metadaten je Position VOR dem
    // Spawn-Loop mitschneiden, der `jobs` konsumiert — der spätere
    // Cancel-Fill-in unten braucht `call_id`/`tool_name`/`arguments` je
    // Slot, kann sie nach `jobs.into_iter()` aber nicht mehr aus `jobs`
    // lesen.
    let call_meta: Vec<(ToolCallId, String, serde_json::Value)> = jobs
        .iter()
        .map(|(call, _executor)| {
            (
                call.id.clone(),
                call.name.to_string(),
                call.arguments.clone(),
            )
        })
        .collect();
    let mut results: Vec<ParallelCallSlot> = vec![None; calls.len()];
    // Zulassung beim `ToolCallMeter` (falls registriert), Call für Call in
    // Antwort-Reihenfolge und unmittelbar vor dem Start des jeweiligen
    // Jobs: jeder Aufruf ist gebucht, bevor er läuft. Die davor zugelassenen
    // Jobs laufen weiter; der erste abgewiesene und alle folgenden werden
    // nicht gestartet, sondern bekommen das Abweisungsergebnis. Ein Meter
    // wird nach der ersten Abweisung nicht erneut befragt. Jeder gestartete
    // Job bekommt seinen eigenen Permit (Lease-Zaun, siehe
    // `crate::tool_call_meter`) als Wert und lässt ihn nach seiner
    // Ausführung fallen; ein Abbruch (`abort_all`) lässt ihn mit dem Job
    // fallen.
    let mut refusal: Option<ToolCallResult> = None;
    // Slots mit einer Abweisung statt eines eigenen Job-Ergebnisses: endet die
    // Auslieferung vorzeitig, zählen sie im Rest-Durchlauf als nicht ausgeliefert.
    let mut refused_calls: HashSet<ToolCallId> = HashSet::new();
    let mut joins = tokio::task::JoinSet::new();
    for (position, (call, executor)) in jobs.into_iter().enumerate() {
        let mut permit = None;
        if refusal.is_none() {
            match admit_tool_call(control, call.name.as_str()).await {
                Ok(admitted) => permit = Some(admitted),
                Err(refused) => refusal = Some(refused),
            }
        }
        // Ohne Permit startet kein Job: dieser oder ein früherer Aufruf wurde
        // abgewiesen. Fehlte `refusal` dennoch, bliebe der Slot leer und die
        // Auslieferung unten scheiterte geschlossen.
        let Some(permit) = permit else {
            if let (Some(refused), Some(slot)) = (&refusal, results.get_mut(position)) {
                *slot = Some((
                    call.id.clone(),
                    refused.clone(),
                    0,
                    call.name.to_string(),
                    call.arguments.clone(),
                    false,
                    None,
                ));
                refused_calls.insert(call.id.clone());
            }
            continue;
        };
        let execution_context = execution_context
            .clone()
            .with_lifetime_guard(permit.lifetime_guard());
        let tool_name = call.name.to_string();
        let tool_span = tracing::info_span!(target: "harw_core::turn_loop", "tool.call", tool_name = %tool_name);
        let arguments_for_capture = call.arguments.clone();
        let tool_name_for_capture = tool_name.clone();
        let cancel = control.cancel_token().clone();
        joins.spawn(
            async move {
                // Nach einem Stop startet nichts mehr, auch nicht während der
                // Nachlauffrist: der Slot bleibt leer und wird unten befüllt.
                if cancel.is_cancelled() {
                    return None;
                }
                let started = std::time::Instant::now();
                let placed = executor
                    .traced_execute_placed(&execution_context, &call)
                    .await;
                // Seiteneffekt-Grenze dieses Jobs: das Werkzeug ist gelaufen.
                drop(permit);
                let placement = wire_placement(placed.placement);
                let output = placed.output;
                let cancelled = matches!(output, Err(ToolsError::Cancelled));
                let result = output
                    .map(output_to_result)
                    .unwrap_or_else(|error| ToolCallResult::error(error.to_string()));
                let duration_ms = started.elapsed().as_millis() as u64;
                tracing::info!(
                    target: "harw_core::turn_loop",
                    duration_ms = duration_ms,
                    status = if result.is_success() { "ok" } else { "err" },
                    "tool.execute",
                );
                Some((
                    position,
                    call.id,
                    result,
                    duration_ms,
                    tool_name_for_capture,
                    arguments_for_capture,
                    cancelled,
                    placement,
                ))
            }
            .instrument(tool_span),
        );
    }
    // Fix C (Moduldoku „Siebter Nachtrag"): dieser Join-Loop wartete bisher
    // ungeraced auf **alle** Aufrufe, bevor überhaupt auf Cancel reagiert
    // wurde — ein Ausführer, der `ctx.cancel()` selbst nie abfragt, blockierte
    // die gesamte Antwort bis zu seinem eigenen Ende. Jetzt racet die
    // Reaper-Schleife selbst gegen `control`s `CancelToken`: ein Treffer
    // bricht alle noch laufenden Jobs über `joins.abort_all()` ab, statt
    // weiter auf sie zu warten. Nach einem Nutzer-Stop geschieht das erst am
    // Ende der Nachlauffrist ([`CANCEL_REPORT_GRACE`]), damit gestartete Jobs
    // ihr eigenes Ergebnis noch melden können.
    let mut cancel_hit = false;
    let mut grace_end: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            biased;
            () = control.cancel_token().cancelled(), if !cancel_hit => {
                cancel_hit = true;
                let grace = control
                    .cancel_token()
                    .reason()
                    .and_then(|reason| cancel_report_grace(reason).map(|grace| (reason, grace)));
                match grace {
                    Some((reason, grace)) => {
                        cancel_owned_background_children(session, reason);
                        grace_end = Some(tokio::time::Instant::now() + grace);
                    }
                    None => joins.abort_all(),
                }
            }
            joined = joins.join_next() => {
                match joined {
                    Some(Ok(Some((position, call_id, result, duration_ms, tool_name, arguments, cancelled, placement)))) => {
                        results[position] = Some((
                            call_id,
                            result,
                            duration_ms,
                            tool_name,
                            arguments,
                            cancelled,
                            placement,
                        ));
                    }
                    // Beim Abbruch noch nicht gestartet: der Slot bleibt leer.
                    Some(Ok(None)) => {}
                    Some(Err(error)) => {
                        // `abort_all()` selbst kann noch laufende Jobs als
                        // `Err(JoinError)` zurückliefern — erwartet, sobald
                        // `cancel_hit` bereits `true` ist: ihr `None`-Slot
                        // wird gleich unten synthetisch befüllt, das Ergebnis
                        // hier wird verworfen. Ohne vorherigen Cancel-Treffer
                        // ist ein `JoinError` (z. B. ein echter Panic) weiterhin
                        // ein echter Fehler dieser Funktion.
                        if !cancel_hit {
                            return Err(CoreError::ToolFailed(error.to_string()));
                        }
                    }
                    None => break,
                }
            }
            () = async {
                match grace_end {
                    Some(end) => tokio::time::sleep_until(end).await,
                    None => std::future::pending().await,
                }
            }, if grace_end.is_some() => {
                grace_end = None;
                joins.abort_all();
            }
        }
    }
    if cancel_hit {
        for (position, slot) in results.iter_mut().enumerate() {
            if slot.is_none() {
                let (call_id, tool_name, arguments) = call_meta[position].clone();
                *slot = Some((
                    call_id,
                    ToolCallResult::error(format!(
                        "turn cancelled before delivery ({:?})",
                        control
                            .cancel_token()
                            .reason()
                            .unwrap_or(CancelReason::User)
                    )),
                    0,
                    tool_name,
                    arguments,
                    true, // cancelled
                    None, // nie ausgeliefert: Platzierung unbekannt
                ));
            }
        }
    }
    // `while let` über den Positions-Iterator statt `for`: bei einem
    // `TurnGuard`-`Abort` mitten in der Auslieferung (Addendum F+G) brauchen
    // die noch nicht ausgelieferten, aber bereits abgeschlossenen Ergebnisse
    // weiterhin ein synthetisches `tool_result` — ihr `tool_call` steht schon
    // im Verlauf (oben, vor dem Start der parallelen Ausführung). Nach einem
    // Cancel-Treffer (`cancel_hit`) endet diese Schleife immer beim ersten
    // Ergebnis; der Rest-Durchlauf liefert die übrigen.
    let mut results_iter = results.into_iter();
    let mut aborted: Option<CancelReason> = None;
    for result in results_iter.by_ref() {
        let (call_id, mut value, duration_ms, tool_name, arguments, cancelled, placement) = result
            .ok_or_else(|| {
                CoreError::ToolFailed("parallel tool scheduler lost a completed call".to_owned())
            })?;
        // `ToolsError::Cancelled` (der `ToolExecutionContext` trägt `control`s
        // `CancelToken`, siehe der Konstruktion oben) geht denselben Weg wie
        // ein `TurnGuard`-`Abort`: kein normaler Tool-Fehler ans Modell,
        // sondern derselbe Prüfpunkt-Treffer-Pfad — die Wächter-Beratung
        // (`apply_tool_guard`) wird für diesen Call übersprungen, sein bereits
        // korrekt geformtes Cancel-Ergebnis (`value`) wird unverändert
        // ausgeliefert. Dasselbe gilt nach `cancel_hit` für jedes Ergebnis:
        // auch ein in der Nachlauffrist gelungener Aufruf beendet den Turn.
        let abort_reason = if cancelled || cancel_hit {
            Some(
                control
                    .cancel_token()
                    .reason()
                    .unwrap_or(CancelReason::User),
            )
        } else {
            apply_tool_guard(
                session,
                store,
                guard.as_deref_mut(),
                seen_success_signatures,
                pending_hint,
                round_progressed,
                &tool_name,
                &arguments,
                &mut value,
            )
            .await
        };
        emit(
            session,
            TurnEvent::ToolCallCompleted {
                turn_id: ctx.turn_id.clone(),
                call_id: call_id.clone(),
                result: value.clone(),
                duration_ms,
                placement,
            },
        );
        notify_tool_outcome(session, &tool_name, &arguments, &value);
        notify_tool_progress(session);
        session
            .history_mut()
            .push_tool_result(call_id, value, duration_ms);
        persist_last(session, store).await?;
        if let Some(reason) = abort_reason {
            aborted = Some(reason);
            break;
        }
    }
    if let Some(reason) = aborted {
        for result in results_iter {
            let (call_id, value, duration_ms, tool_name, arguments, cancelled, placement) = result
                .ok_or_else(|| {
                    CoreError::ToolFailed(
                        "parallel tool scheduler lost a completed call".to_owned(),
                    )
                })?;
            // Der Turn wurde abgebrochen, dieser Job lieferte aber noch sein
            // eigenes Ergebnis: es wird wie oben genau einmal ausgeliefert.
            if cancel_hit && !cancelled && !refused_calls.contains(&call_id) {
                emit(
                    session,
                    TurnEvent::ToolCallCompleted {
                        turn_id: ctx.turn_id.clone(),
                        call_id: call_id.clone(),
                        result: value.clone(),
                        duration_ms,
                        placement,
                    },
                );
                notify_tool_outcome(session, &tool_name, &arguments, &value);
                notify_tool_progress(session);
                session
                    .history_mut()
                    .push_tool_result(call_id, value, duration_ms);
                persist_last(session, store).await?;
                continue;
            }
            let undelivered =
                ToolCallResult::error(format!("turn cancelled before delivery ({reason:?})"));
            session
                .history_mut()
                .push_tool_result(call_id.clone(), undelivered.clone(), 0);
            persist_last(session, store).await?;
            // Jeder Aufruf wurde oben angekündigt: auch dieser wird genau einmal
            // abgeschlossen, mit demselben Ergebnis wie im Verlauf.
            emit_unexecuted_completion(session, &ctx.turn_id, call_id, undelivered);
        }
        return Ok(ParallelOutcome::Aborted(reason));
    }
    // Der Meter hat Aufrufe abgewiesen: alle Ergebnisse sind gepaart, der Turn
    // endet wie bei einem Treffer des Werkzeug-Budgets.
    if refusal.is_some() {
        return Ok(ParallelOutcome::Aborted(CancelReason::Budget));
    }
    Ok(ParallelOutcome::Executed)
}

/// Holt für jeden Call die Guardrail-Entscheidung ein, bis eine davon nicht
/// `Allow` ist.
///
/// # Beschreibung
/// Die Entscheidung je Call stammt aus [`check_approval`] und ist damit
/// dieselbe Aggregation über **alle** Handler (`Deny` > `AskUser` > `Allow`)
/// wie im sequenziellen Pfad — ein später registriertes `Deny` kann auch hier
/// nicht von einem früheren `AskUser` verdeckt werden.
///
/// Jede eingeholte Entscheidung — auch die abschlägige — wird in `prepared`
/// hinterlegt, damit der sequenzielle Fallback sie verbrauchen kann statt
/// denselben Handler erneut zu fragen. Ohne registrierten `ApprovalHandler`
/// liefert [`check_approval`] `Allow`, ohne dass irgendetwas aufgerufen wird
/// — außer der DoD-Taint-Fallback greift (siehe Abschnitt DoD-Taint an
/// [`check_approval`]); sonst ist die Vorprüfung dann ein reiner Durchlauf.
///
/// # Arguments
/// - `calls` (`&[ToolCall]`): die Calls der Modellantwort in Originalreihenfolge.
/// - `prepared` (`&mut PreparedApprovals`): wird überschrieben.
///
/// # Returns
/// `true`, wenn **alle** Calls `Allow` bekommen haben.
async fn preflight_approvals(
    session: &AgentSession,
    calls: &[ToolCall],
    prepared: &mut PreparedApprovals,
) -> bool {
    prepared.decisions = Vec::with_capacity(calls.len());
    // PL-100 Phase 4 (B22): ein `dod.*`-Aufruf taintet erst nach seiner
    // Abfertigung. Mischt die Antwort ihn mit einem taint-pflichtigen
    // Aufruf, läuft sie sequenziell (keine Entscheidung vorab), damit der
    // spätere Aufruf den Taint sieht.
    if crate::dod_taint::batch_mixes_dod_and_gated(calls) {
        return false;
    }
    for call in calls {
        let decision = check_approval(session, call).await;
        let allowed = matches!(decision, ApprovalDecision::Allow);
        prepared.decisions.push(Some(decision));
        if !allowed {
            return false;
        }
    }
    true
}
