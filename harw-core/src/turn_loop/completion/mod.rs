//! Terminal outcomes for cancelled, truncated, and refused turns.

use super::{TurnOutcome, cancel_owned_background_children, emit, notify_turn_stop, persist_last};
use crate::cancel::CancelReason;
use crate::error::CoreResult;
use crate::session::{AgentSession, TurnHandle};
use crate::state_store::StateStore;
use harw_extension_api::TurnStopInput;
use harw_protocol::{events::TurnEvent, items::ToolCallResult};
use harw_tools::ToolCall;

/// Beendet einen Turn nach einem [`TurnControl`](super::TurnControl)-Prüfpunkt-Treffer (Abbruch
/// oder Budget), bevor ein Modellaufruf gestartet wurde: keine offenen
/// Tool-Calls, deshalb kein Verlaufs-Nacharbeiten nötig.
///
/// # Beschreibung
/// Spiegelt den regulären Abschluss-Pfad am Ende von [`drive_turn`](super::drive_turn)
/// (`TurnAborted` statt `TurnCompleted`, sonst identisch): Observer werden
/// benachrichtigt und die Session kehrt über `AgentSession::complete_turn`
/// nach `Idle` zurück — ein Abbruch ist kein stiller Ausstieg, sondern ein
/// regulär abgeschlossener Turn mit `CancelReason` statt Erfolg.
///
/// # Errors
/// Reicht einen Fehler von `AgentSession::complete_turn` durch (z. B. wenn
/// `handle` nicht mehr der aktive Turn der Session ist).
pub(super) async fn cancel_turn(
    session: &mut AgentSession,
    handle: TurnHandle,
    total_usage: harw_types::TokenUsage,
    reason: CancelReason,
) -> CoreResult<TurnOutcome> {
    cancel_owned_background_children(session, reason);
    emit(
        session,
        TurnEvent::TurnAborted {
            turn_id: handle.turn_id.clone(),
        },
    );
    notify_turn_stop(
        session,
        &TurnStopInput {
            session_id: handle.session_id.clone(),
            turn_id: handle.turn_id.clone(),
            token_usage: total_usage.clone(),
        },
    );
    session.complete_turn(handle, total_usage)?;
    Ok(TurnOutcome::Cancelled { reason })
}

pub(super) enum ModelStopOutcome {
    OutputLimit,
    ContextLimit,
    IncompleteUnknown,
    ProviderStopCode(String),
    StreamInterrupted,
    StreamTransportInterrupted,
    ContentFiltered,
    Refused { detail: Option<String> },
}

/// Beendet einen Turn nach einem Provider-Stop-Grund, der kein reguläres
/// Turn-Ende ist ([`StopReason::MaxTokens`](crate::model::StopReason::MaxTokens) nach ausgeschöpften
/// Auto-Continuations, [`StopReason::ContextWindowExceeded`](crate::model::StopReason::ContextWindowExceeded),
/// [`StopReason::StreamInterrupted`](crate::model::StopReason::StreamInterrupted), [`StopReason::IncompleteUnknown`](crate::model::StopReason::IncompleteUnknown), [`StopReason::Refusal`](crate::model::StopReason::Refusal),
/// [`StopReason::ContentFilter`](crate::model::StopReason::ContentFilter)).
///
/// # Beschreibung
/// Spiegelt den regulären Abschluss-Pfad am Ende von [`drive_turn`](super::drive_turn)
/// (Guard-Hinweis, Observer, `complete_turn`), endet aber mit
/// dem ehrlichen [`TurnOutcome::Truncated`]- bzw. [`TurnOutcome::Refused`]-Ausgang
/// statt `Completed`. Die bereits erhaltene Assistant-Antwort (inklusive
/// abgeschnittener Teiltext) ist zu diesem Zeitpunkt bereits persistiert; das
/// `complete_turn` hier sorgt dafür, dass die Session nach `Idle` zurückkehrt
/// und der nächste Turn sauber starten kann.
///
/// # Errors
/// Reicht einen Fehler von `AgentSession::complete_turn` durch (z. B. wenn
/// `handle` nicht mehr der aktive Turn der Session ist).
pub(super) async fn finish_model_stop(
    session: &mut AgentSession,
    store: &dyn StateStore,
    handle: TurnHandle,
    total_usage: harw_types::TokenUsage,
    pending_guard_hint: Option<String>,
    stop: ModelStopOutcome,
) -> CoreResult<TurnOutcome> {
    let (outcome, incomplete) = match stop {
        ModelStopOutcome::OutputLimit => (
            TurnOutcome::Truncated,
            Some((
                "Antwort unvollständig: Das Ausgabelimit des Anbieters wurde erreicht.".to_owned(),
                true,
            )),
        ),
        ModelStopOutcome::ContextLimit => (
            TurnOutcome::Truncated,
            Some((
                "Antwort unvollständig: Das Kontextfenster des Modells wurde überschritten.".to_owned(),
                true,
            )),
        ),
        ModelStopOutcome::IncompleteUnknown => (
            TurnOutcome::Truncated,
            Some((
                "Antwort unvollständig: Der Anbieter meldete ein unvollständiges Ergebnis. Die Ursache ist unbekannt.".to_owned(),
                false,
            )),
        ),
        ModelStopOutcome::ProviderStopCode(code) => {
            let code = code.trim();
            let valid = !code.is_empty() && code.len() <= 64
                && code.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
            let message = if valid {
                format!("Antwort unvollständig: Der Anbieter hat die Antwort mit dem Statuscode {code} beendet.")
            } else {
                "Antwort unvollständig: Der Anbieter hat die Antwort beendet, aber keinen verständlichen Grund übermittelt.".to_owned()
            };
            (TurnOutcome::Truncated, Some((message, false)))
        }
        ModelStopOutcome::StreamInterrupted => (
            TurnOutcome::Truncated,
            Some((
                "Antwort unvollständig: Der Antwortstream endete vor der Abschlussmeldung. Die Ursache ist unbekannt.".to_owned(),
                false,
            )),
        ),
        ModelStopOutcome::StreamTransportInterrupted => (
            TurnOutcome::Truncated,
            Some((
                "Antwort unvollständig: Die Übertragung der Anbieterantwort wurde unterbrochen oder hat zu lange keine Daten geliefert.".to_owned(),
                false,
            )),
        ),
        ModelStopOutcome::ContentFiltered => (
            TurnOutcome::Refused { detail: None },
            Some((
                "Antwort unvollständig: Der Inhaltsfilter des Anbieters hat die Ausgabe gestoppt. Kein genauerer Grund wurde übermittelt.".to_owned(),
                false,
            )),
        ),
        ModelStopOutcome::Refused { detail } => {
            let display_detail = detail
                .as_deref()
                .unwrap_or_default()
                .chars()
                .filter(|c| !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
                .take(240)
                .collect::<String>();
            let display_detail = display_detail.trim();
            let message = if display_detail.is_empty() {
                "Antwort unvollständig: Das Modell hat die Antwort abgelehnt. Kein genauerer Grund wurde übermittelt.".to_owned()
            } else {
                format!("Antwort unvollständig: Das Modell hat die Antwort abgelehnt. Grund laut Anbieter: {display_detail}")
            };
            (TurnOutcome::Refused { detail }, Some((message, false)))
        }
    };
    // Welle FANIN-K: ein Hinweis, der am Ende der letzten Runde entstand,
    // aber keinem Tool-Ergebnis mehr zugeordnet werden konnte, geht auch an
    // dieser Endgrenze nicht verloren — er wird ans letzte Verlaufs-Item
    // angehängt (identisch zum regulären Abschluss-Pfad).
    if let Some(hint) = pending_guard_hint {
        session.history_mut().append_hint_to_last(&hint);
    }
    if let Some((message, retryable)) = incomplete {
        // Persist before the terminal event: a client can reattach as soon as
        // it sees that event, missing any subsequent transient host notice.
        session.history_mut().push_error(message.clone(), retryable);
        persist_last(session, store).await?;
        if let Some(item) = session.history().last().cloned() {
            emit(
                session,
                TurnEvent::ItemAdded {
                    turn_id: handle.turn_id.clone(),
                    item,
                },
            );
        }
        emit(
            session,
            TurnEvent::TurnFailed {
                turn_id: handle.turn_id.clone(),
                reason: message,
                retryable,
            },
        );
    } else {
        emit(
            session,
            TurnEvent::TurnCompleted {
                turn_id: handle.turn_id.clone(),
                usage: Some(total_usage.clone()),
            },
        );
    }
    notify_turn_stop(
        session,
        &TurnStopInput {
            session_id: handle.session_id.clone(),
            turn_id: handle.turn_id.clone(),
            token_usage: total_usage.clone(),
        },
    );
    // Kein Auto-Compact an dieser Grenze: ein abgeschnittener oder
    // abgelehnter Turn ist keine sichere Kompaktionsgrenze; die Policy greift
    // spätestens am regulär abgeschlossenen Folge-Turn.
    if !super::personal_turn_active(session)
        && let Some(observer) = session.tool_outcome_observer()
    {
        observer.on_turn_finished(session.id());
    }
    session.complete_turn(handle, total_usage)?;
    Ok(outcome)
}

/// Ergebnis eines Aufrufs, der wegen eines Abbruchs nie begonnen hat.
pub(super) fn cancelled_before_execution(reason: CancelReason) -> ToolCallResult {
    ToolCallResult::error(format!("turn cancelled before execution ({reason:?})"))
}

/// Wie [`cancel_turn`], aber für einen Treffer am Werkzeug-Prüfpunkt: `calls`
/// sind die noch nicht ausgeführten Tool-Calls der aktuellen Modellantwort.
///
/// # Beschreibung
/// Jeder Call bekommt zuerst seinen Aufruf-Eintrag (der Verlauf muss zeigen,
/// dass das Modell ihn angefordert hat) und dann ein synthetisches
/// Fehlerergebnis im Verlauf — ohne diese Paarung wäre der Verlauf beim
/// nächsten Modellaufruf nicht provider-gültig (ein `tool_call` ohne
/// zugehöriges `tool_result`). Anschließend endet der Turn wie [`cancel_turn`].
///
/// # Errors
/// Reicht Persistenzfehler (`persist_last`) und Fehler von [`cancel_turn`]
/// durch.
pub(super) async fn cancel_turn_with_pending_calls(
    session: &mut AgentSession,
    store: &dyn StateStore,
    handle: TurnHandle,
    total_usage: harw_types::TokenUsage,
    reason: CancelReason,
    calls: Vec<ToolCall>,
) -> CoreResult<TurnOutcome> {
    for call in calls {
        session.history_mut().push_tool_call(
            call.id.clone(),
            call.name.to_string(),
            call.arguments.clone(),
        );
        persist_last(session, store).await?;
        session
            .history_mut()
            .push_tool_result(call.id, cancelled_before_execution(reason), 0);
        persist_last(session, store).await?;
    }
    cancel_turn(session, handle, total_usage, reason).await
}

/// Beantwortet Werkzeugaufrufe über dem Werkzeug-Budget, ohne sie
/// auszuführen, und beendet den Turn mit `CancelReason::Budget` (siehe
/// [`TurnControl::with_tool_call_budget`](super::TurnControl::with_tool_call_budget)). Jeder `tool_call` bekommt sein
/// `tool_result`, der Verlauf bleibt provider-gültig.
pub(super) async fn skip_calls_over_tool_budget(
    session: &mut AgentSession,
    store: &dyn StateStore,
    handle: TurnHandle,
    total_usage: harw_types::TokenUsage,
    calls: Vec<ToolCall>,
    message: &str,
) -> CoreResult<TurnOutcome> {
    for call in calls {
        session.history_mut().push_tool_call(
            call.id.clone(),
            call.name.to_string(),
            call.arguments.clone(),
        );
        persist_last(session, store).await?;
        session.history_mut().push_tool_result(
            call.id,
            ToolCallResult::error(message.to_owned()),
            0,
        );
        persist_last(session, store).await?;
    }
    cancel_turn(session, handle, total_usage, CancelReason::Budget).await
}
