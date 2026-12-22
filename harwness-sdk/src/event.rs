//! Stabile Live-Ereignisse einer Sitzung (`SdkEvent`, `EventStream`).
//!
//! # Beschreibung
//! Intern veröffentlicht jede Sitzung (Wurzel und alle Kind-Agenten) ihre
//! Turn-Ereignisse über einen agenten-übergreifenden Bus. Diese Datei
//! übersetzt sie in eine kleine, stabile Ereignisfläche: nur die Fälle, die
//! ein Einbettender braucht, mit SDK-eigenen Typen statt der internen
//! Protokolltypen. Interne Ereignisse ohne Gegenstück (Moduswechsel,
//! Verdichtung, Orchestrierungs-Rohdaten) werden verworfen.
//!
//! # Nebenläufigkeit
//! [`EventStream`] ist ein eigener Empfänger: beliebig viele Streams können
//! parallel zu [`crate::Session::send`] gelesen werden. Wer zu langsam liest,
//! bekommt [`SdkEvent::Lagged`] statt zu blockieren.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use harw_core::{AgentEvent, AgentEventKind};
use harw_protocol::session_projection::{PlanUpdateV1 as PlanFrame, displayable_id};
use harw_protocol::{ToolCallResult, TurnEvent, TurnItem};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use crate::ids::SessionId;

/// Token-Nutzung eines Modellaufrufs oder Turns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Usage {
    /// Eingabe-Tokens in Provider-Semantik, bei gemischten Zählern inklusive Cache.
    pub input_tokens: u64,
    /// Ausgabe-Tokens.
    pub output_tokens: u64,
    /// Reasoning-Tokens, falls der Provider sie meldet.
    pub reasoning_tokens: Option<u64>,
    /// Aus dem Prompt-Cache gelesene Tokens, falls gemeldet.
    pub cached_tokens: Option<u64>,
    /// Beim Schreiben eines Prompt-Cache-Eintrags angefallene Tokens.
    pub cache_write_tokens: Option<u64>,
    /// Bei `true` meldet der Provider Cache-Reads und -Writes zusätzlich zu
    /// `input_tokens`. Für Vergleiche über Provider hinweg dient [`Self::prompt_tokens`].
    pub cache_separate: bool,
}

impl Usage {
    /// Gesamter Prompt einschließlich der gemeldeten Cache-Anteile.
    #[must_use]
    pub fn prompt_tokens(&self) -> u64 {
        harw_types::TokenUsage {
            input_tokens: self.input_tokens,
            cached_tokens: self.cached_tokens,
            cache_write_tokens: self.cache_write_tokens,
            cache_separate: self.cache_separate,
            ..Default::default()
        }
        .prompt_tokens()
    }

    /// Summe aus vollständigem Prompt und Ausgabe wie in der TUI.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.prompt_tokens().saturating_add(self.output_tokens)
    }

    /// Übernimmt die interne Nutzung.
    pub(crate) fn from_core(usage: &harw_types::TokenUsage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            cached_tokens: usage.cached_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            cache_separate: usage.cache_separate,
        }
    }

    /// Differenz `after - before` zweier kumulierter Stände (gesättigt).
    pub(crate) fn delta(before: &harw_types::TokenUsage, after: &harw_types::TokenUsage) -> Self {
        fn optional(before: Option<u64>, after: Option<u64>) -> Option<u64> {
            // Ohne Abschlussereignis belegt ein unveränderter Sitzungszähler
            // keine gemeldete Null. Der Übergang von None zu Some(0) dagegen schon.
            after
                .filter(|value| Some(*value) != before)
                .map(|value| value.saturating_sub(before.unwrap_or(0)))
        }
        // Beim ersten Providerwechsel können die bisherigen Cache-Anteile
        // in die Eingabesumme wechseln. Beide Stände auf derselben Basis lesen.
        let same_basis = before.cache_separate == after.cache_separate
            || *before == harw_types::TokenUsage::default();
        let input_tokens = if same_basis {
            after.input_tokens.saturating_sub(before.input_tokens)
        } else {
            after.prompt_tokens().saturating_sub(before.prompt_tokens())
        };
        Self {
            input_tokens,
            output_tokens: after.output_tokens.saturating_sub(before.output_tokens),
            reasoning_tokens: optional(before.reasoning_tokens, after.reasoning_tokens),
            cached_tokens: optional(before.cached_tokens, after.cached_tokens),
            cache_write_tokens: optional(before.cache_write_tokens, after.cache_write_tokens),
            cache_separate: same_basis && after.cache_separate,
        }
    }
}

/// Absender eines Ereignisses: die Wurzelsitzung oder ein Kind-Agent.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EventSource {
    /// Sitzung, die das Ereignis erzeugt hat.
    pub session_id: SessionId,
    /// Eltern-Sitzung, falls der Absender ein Kind-Agent ist.
    pub parent: Option<SessionId>,
    /// Anzeigename der Rolle (z. B. `assistant`, `explorer`).
    pub role: String,
    #[cfg(feature = "remote")]
    pub(crate) remote_source: Option<crate::RemoteSource>,
}

impl EventSource {
    /// Source scope of the connection that delivered the event, if remote.
    #[cfg(feature = "remote")]
    #[must_use]
    pub fn remote_source(&self) -> Option<&crate::RemoteSource> {
        self.remote_source.as_ref()
    }

    /// `true` für die Wurzelsitzung (kein Elternteil).
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.parent.is_none()
    }
}

/// Ergebnis eines Werkzeugaufrufs.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ToolOutput {
    /// Das Werkzeug lieferte strukturierte Daten.
    Success {
        /// Die Nutzdaten.
        value: serde_json::Value,
    },
    /// Das Werkzeug lehnte ab oder scheiterte.
    Error {
        /// Nutzersichere Meldung.
        message: String,
    },
}

impl ToolOutput {
    /// `true` bei [`ToolOutput::Success`].
    #[must_use]
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Success { .. })
    }
}

/// Wie ein Turn aus Sicht des Ereignisstroms endete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FinishStatus {
    /// Regulär abgeschlossen.
    Completed,
    /// Durch Abbruch beendet.
    Aborted,
}

/// Origin of a background result delivered by the session owner.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackgroundResultOrigin {
    /// An admitted child completed.
    ChildCompletion {
        /// Producing child session.
        child: SessionId,
    },
    /// A message from an admitted child.
    ChildMessage {
        /// Producing child session.
        child: SessionId,
        /// Whether the original question was still pending at delivery.
        question: bool,
    },
    /// An existing managed job reported progress or completion.
    Job {
        /// Session that started the job.
        owner: SessionId,
        /// Identity of the managed job.
        job_id: String,
    },
    /// Output from a local operator command.
    OperatorShell {
        /// Identity of the operator request.
        request: String,
    },
}

/// Original stream position of a remote session observation.
/// Compare positions only within the same source, root and generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SessionCursorV1 {
    /// Transcript generation, changed by replacement or retention.
    pub generation: u32,
    /// Sequence of the next unseen durable record.
    pub durable: u64,
    /// Position within the live ring of the current turn.
    pub live: u32,
}

/// Read-only plan metadata. Graph contents, goals, Kanban cards and update
/// time are unknown here. A summary is never evidence of their contents.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlanUpdateV1 {
    /// Stream root. Local child events provide only their immediate parent.
    pub root_session: Option<SessionId>,
    /// Original position for a remote stream. Local bus events have none.
    pub cursor: Option<SessionCursorV1>,
    /// Plan identity within the source session and emitting agent.
    pub plan_id: String,
    /// Nonzero revision reported by the producer.
    pub revision: u64,
    /// Bounded, untrusted action label for plain text display.
    pub summary: String,
}

/// Ein stabiles Live-Ereignis.
///
/// # Stabilität
/// `#[non_exhaustive]`: neue Varianten sind kein Major-Sprung.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SdkEvent {
    /// Ein Turn hat begonnen.
    TurnStarted {
        /// Absender.
        source: EventSource,
        /// Kennung des Turns.
        turn_id: String,
    },
    /// Live-Textdelta (nur streamende Provider).
    TextDelta {
        /// Absender.
        source: EventSource,
        /// Neuer Textteil.
        text: String,
    },
    /// Live-Reasoning-Delta (nur streamende Provider).
    ReasoningDelta {
        /// Absender.
        source: EventSource,
        /// Neuer Reasoning-Teil.
        text: String,
    },
    /// Eine vollständige Assistenten-Nachricht (auch ohne Streaming).
    Message {
        /// Absender.
        source: EventSource,
        /// Der Nachrichtentext.
        text: String,
        /// `true`, wenn dies die abschließende Antwort des Turns ist.
        final_answer: bool,
    },
    /// Background result recorded in this session's transcript.
    BackgroundResult {
        /// Session that received the record.
        source: EventSource,
        /// Turn in which this result was committed.
        turn_id: String,
        /// Stable transcript item ID.
        item_id: String,
        /// Digest of the immutable result and its source binding.
        digest: String,
        /// Original result producer.
        origin: BackgroundResultOrigin,
        /// Untrusted result body.
        text: String,
    },
    /// Das Modell fordert einen Werkzeugaufruf an.
    ToolCall {
        /// Absender.
        source: EventSource,
        /// Kennung des Aufrufs.
        call_id: String,
        /// Werkzeugname.
        tool: String,
        /// Argumente als JSON.
        arguments: serde_json::Value,
    },
    /// Ein Werkzeugergebnis ging an das Modell zurück.
    ToolResult {
        /// Absender.
        source: EventSource,
        /// Kennung des Aufrufs.
        call_id: String,
        /// Ergebnis.
        output: ToolOutput,
        /// Laufzeit des Werkzeugs.
        duration: Duration,
    },
    /// Ein Kind-Agent wurde zugelassen.
    ChildSpawned {
        /// Absender (der Elternteil).
        source: EventSource,
        /// Kennung des Kindes.
        child: SessionId,
        /// Rolle des Kindes.
        role: String,
        /// Auftrag des Kindes, falls bekannt.
        task: Option<String>,
    },
    /// Ein Kind-Agent ist terminiert.
    ChildCompleted {
        /// Absender (der Elternteil).
        source: EventSource,
        /// Kennung des Kindes.
        child: SessionId,
        /// Kurzform des Ausgangs (`completed`, `cancelled`, `failed`, …).
        outcome: String,
        /// Laufzeit des Kindes.
        duration: Duration,
    },
    /// A concrete plan revision observed during this turn.
    PlanUpdated {
        /// Identity of the emitting root or child agent.
        source: EventSource,
        /// Observed plan metadata with its original stream position.
        update: PlanUpdateV1,
    },
    /// Live-Tokenstand.
    Usage {
        /// Absender.
        source: EventSource,
        /// Stand der aktuellen Modell-Runde.
        round: Usage,
        /// Summe des Turns einschließlich `round`.
        turn_total: Usage,
        /// `true`, sobald die Runde abgeschlossen ist.
        final_round: bool,
    },
    /// Kontextfenster-Auslastung nach einer Modell-Runde.
    Context {
        /// Absender.
        source: EventSource,
        /// Belegte Prompt-Tokens.
        used_tokens: u64,
        /// Effektives Kontextfenster des aktiven Modells.
        window_tokens: u64,
    },
    /// Der Turn schlug fehl.
    Error {
        /// Absender.
        source: EventSource,
        /// Nutzersichere Meldung.
        message: String,
        /// Ob ein erneuter Versuch sinnvoll ist.
        retryable: bool,
    },
    /// Der Turn ist beendet.
    Finished {
        /// Absender.
        source: EventSource,
        /// Ausgang.
        status: FinishStatus,
        /// Aggregierte Nutzung des Turns, falls gemeldet.
        usage: Option<Usage>,
    },
    /// Der Leser war zu langsam; `skipped` Ereignisse gingen verloren.
    Lagged {
        /// Anzahl verlorener Ereignisse.
        skipped: u64,
    },
}

impl SdkEvent {
    /// Der Absender, falls das Ereignis einen hat ([`SdkEvent::Lagged`] nicht).
    #[must_use]
    pub fn source(&self) -> Option<&EventSource> {
        match self {
            Self::TurnStarted { source, .. }
            | Self::TextDelta { source, .. }
            | Self::ReasoningDelta { source, .. }
            | Self::Message { source, .. }
            | Self::BackgroundResult { source, .. }
            | Self::ToolCall { source, .. }
            | Self::ToolResult { source, .. }
            | Self::ChildSpawned { source, .. }
            | Self::ChildCompleted { source, .. }
            | Self::PlanUpdated { source, .. }
            | Self::Usage { source, .. }
            | Self::Context { source, .. }
            | Self::Error { source, .. }
            | Self::Finished { source, .. } => Some(source),
            Self::Lagged { .. } => None,
        }
    }

    /// `true`, wenn dies das Ende eines Turns der **Wurzelsitzung** ist.
    ///
    /// # Beschreibung
    /// Bequemer Abbruchpunkt für eine Leseschleife, die genau einen
    /// [`crate::Session::send`] begleitet.
    #[must_use]
    pub fn is_root_finish(&self) -> bool {
        match self {
            Self::Finished { source, .. } | Self::Error { source, .. } => source.is_root(),
            _ => false,
        }
    }
}

/// Übersetzt ein Bus-Ereignis; `None` für Ereignisse ohne SDK-Gegenstück.
pub(crate) fn map_agent_event(event: AgentEvent) -> Option<SdkEvent> {
    let AgentEvent {
        agent,
        parent,
        role,
        kind,
    } = event;
    let source = EventSource {
        session_id: SessionId::from_core(&agent),
        parent: parent.as_ref().map(SessionId::from_core),
        role,
        #[cfg(feature = "remote")]
        remote_source: None,
    };
    match kind {
        AgentEventKind::Turn(turn) => map_turn_event(source, turn),
        _ => None,
    }
}

/// Preserve remote cursor semantics only after the attachment's tracker
/// accepted this event. A rejected projection must not fall through to the
/// local mapping, which does not have an attachment to check.
#[cfg(feature = "remote")]
pub(crate) fn map_stream_event(
    source: EventSource,
    event: TurnEvent,
    plan: Option<PlanFrame>,
) -> Option<SdkEvent> {
    if !matches!(event, TurnEvent::PlanUpdated { .. }) {
        return map_turn_event(source, event);
    }
    let plan = plan?;
    let cursor = plan.cursor;
    Some(SdkEvent::PlanUpdated {
        source,
        update: PlanUpdateV1 {
            root_session: Some(SessionId::from_core(&plan.session_id)),
            cursor: Some(SessionCursorV1 {
                generation: cursor.generation,
                durable: cursor.durable,
                live: cursor.live,
            }),
            plan_id: plan.plan_id,
            revision: plan.revision,
            summary: plan.summary,
        },
    })
}

/// Übersetzt ein Turn-Ereignis eines bekannten Absenders.
pub(crate) fn map_turn_event(source: EventSource, event: TurnEvent) -> Option<SdkEvent> {
    match event {
        TurnEvent::PlanUpdated {
            plan_id,
            revision,
            summary,
        } if displayable_id(source.session_id.as_str())
            && source.parent.as_ref().is_none_or(|parent| {
                parent != &source.session_id && displayable_id(parent.as_str())
            })
            && PlanFrame::valid_change(&plan_id, revision, &summary) =>
        {
            Some(SdkEvent::PlanUpdated {
                update: PlanUpdateV1 {
                    root_session: source.is_root().then(|| source.session_id.clone()),
                    cursor: None,
                    plan_id,
                    revision,
                    summary,
                },
                source,
            })
        }
        TurnEvent::TurnStarted { turn_id, .. } => Some(SdkEvent::TurnStarted {
            source,
            turn_id: turn_id.as_str().to_owned(),
        }),
        TurnEvent::AssistantDelta { text, .. } => Some(SdkEvent::TextDelta { source, text }),
        TurnEvent::ReasoningDelta { text, .. } => Some(SdkEvent::ReasoningDelta { source, text }),
        TurnEvent::ItemAdded {
            item: TurnItem::AssistantMessage(message),
            ..
        } => Some(SdkEvent::Message {
            source,
            text: assistant_text(&message),
            final_answer: matches!(message.phase, Some(harw_types::MessagePhase::FinalAnswer)),
        }),
        TurnEvent::ItemAdded {
            turn_id,
            item: TurnItem::BackgroundResult(item),
        } if item.turn == turn_id
            && item.result.recipient().as_str() == source.session_id.as_str()
            && item.result.is_valid() =>
        {
            use harw_types::background_result::BackgroundSource;
            let origin = match item.result.source() {
                BackgroundSource::ChildCompletion { child, .. } => {
                    BackgroundResultOrigin::ChildCompletion {
                        child: SessionId::from_core(child),
                    }
                }
                BackgroundSource::ChildMessage { child, question } => {
                    BackgroundResultOrigin::ChildMessage {
                        child: SessionId::from_core(child),
                        question: *question,
                    }
                }
                BackgroundSource::Job { owner, job_id } => BackgroundResultOrigin::Job {
                    owner: SessionId::from_core(owner),
                    job_id: job_id.clone(),
                },
                BackgroundSource::OperatorShell { request } => {
                    BackgroundResultOrigin::OperatorShell {
                        request: request.as_str().to_owned(),
                    }
                }
            };
            Some(SdkEvent::BackgroundResult {
                source,
                turn_id: item.turn.as_str().to_owned(),
                item_id: item.result.id().as_str().to_owned(),
                digest: item.result.digest().to_string(),
                origin,
                text: item.result.body().to_owned(),
            })
        }
        TurnEvent::ToolCallRequested {
            call_id,
            tool_name,
            arguments,
            ..
        } => Some(SdkEvent::ToolCall {
            source,
            call_id: call_id.as_str().to_owned(),
            tool: tool_name,
            arguments,
        }),
        TurnEvent::ToolCallCompleted {
            call_id,
            result,
            duration_ms,
            ..
        } => Some(SdkEvent::ToolResult {
            source,
            call_id: call_id.as_str().to_owned(),
            output: tool_output(result),
            duration: Duration::from_millis(duration_ms),
        }),
        TurnEvent::ChildSpawned {
            child,
            role,
            question,
            ..
        } => Some(SdkEvent::ChildSpawned {
            source,
            child: SessionId::from_core(&child),
            role,
            task: question,
        }),
        TurnEvent::ChildCompleted {
            child,
            outcome,
            duration_ms,
            ..
        } => Some(SdkEvent::ChildCompleted {
            source,
            child: SessionId::from_core(&child),
            outcome,
            duration: Duration::from_millis(duration_ms),
        }),
        TurnEvent::UsageUpdated {
            round,
            turn_total,
            final_round,
            ..
        } => Some(SdkEvent::Usage {
            source,
            round: Usage::from_core(&round),
            turn_total: Usage::from_core(&turn_total),
            final_round,
        }),
        TurnEvent::ContextUpdated {
            used_tokens,
            window_tokens,
            ..
        } => Some(SdkEvent::Context {
            source,
            used_tokens,
            window_tokens,
        }),
        TurnEvent::TurnFailed {
            reason, retryable, ..
        } => Some(SdkEvent::Error {
            source,
            message: reason,
            retryable,
        }),
        TurnEvent::TurnCompleted { usage, .. } => Some(SdkEvent::Finished {
            source,
            status: FinishStatus::Completed,
            usage: usage.as_ref().map(Usage::from_core),
        }),
        TurnEvent::TurnAborted { .. } => Some(SdkEvent::Finished {
            source,
            status: FinishStatus::Aborted,
            usage: None,
        }),
        // Ohne SDK-Gegenstück: übrige Items, Kind-Fortschritt,
        // Moduswechsel, Verdichtung und künftige interne Varianten.
        _ => None,
    }
}

/// Verbindet die Textteile einer Assistenten-Nachricht (Bilder entfallen);
/// die Regel steht einmal in `harw-session-client`.
pub(crate) fn assistant_text(message: &harw_protocol::AssistantMessageItem) -> String {
    harw_session_client::message_text(message)
}

/// Übersetzt ein internes Werkzeugergebnis.
fn tool_output(result: ToolCallResult) -> ToolOutput {
    match result {
        ToolCallResult::Success { value } => ToolOutput::Success { value },
        ToolCallResult::Error { message } => ToolOutput::Error { message },
    }
}

/// Live-Ereignisse einer Sitzung als [`Stream`].
///
/// # Beschreibung
/// Entsteht über [`crate::Session::events`] und sieht nur Ereignisse ab
/// seiner Erzeugung. Er endet (`None`), wenn die Sitzung und alle ihre
/// Kind-Agenten verworfen sind. Ohne Stream-Kombinatoren genügt
/// [`EventStream::next`].
pub struct EventStream {
    inner: Pin<Box<BroadcastStream<AgentEvent>>>,
}

impl EventStream {
    /// Umhüllt einen Empfänger des internen Busses.
    pub(crate) fn new(receiver: tokio::sync::broadcast::Receiver<AgentEvent>) -> Self {
        Self {
            inner: Box::pin(BroadcastStream::new(receiver)),
        }
    }

    /// Wartet auf das nächste Ereignis; `None`, wenn der Strom endet.
    pub async fn next(&mut self) -> Option<SdkEvent> {
        std::future::poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }
}

impl std::fmt::Debug for EventStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventStream").finish_non_exhaustive()
    }
}

impl Stream for EventStream {
    type Item = SdkEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<SdkEvent>> {
        loop {
            match self.inner.as_mut().poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Ready(Some(Ok(event))) => {
                    if let Some(mapped) = map_agent_event(event) {
                        return Poll::Ready(Some(mapped));
                    }
                }
                Poll::Ready(Some(Err(BroadcastStreamRecvError::Lagged(skipped)))) => {
                    return Poll::Ready(Some(SdkEvent::Lagged { skipped }));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::{AssistantMessageItem, ContentPart};
    use harw_types::{ItemId, ThreadId, TokenUsage, ToolCallId, TurnId};
    use serde_json::json;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn root() -> EventSource {
        EventSource {
            session_id: SessionId::from_core(&harw_types::SessionId::from_str("root")),
            parent: None,
            role: "assistant".into(),
            #[cfg(feature = "remote")]
            remote_source: None,
        }
    }

    fn usage(input: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            ..TokenUsage::default()
        }
    }

    #[test]
    fn deltas_map_to_text_and_reasoning() -> TestResult {
        let text = map_turn_event(
            root(),
            TurnEvent::AssistantDelta {
                turn_id: TurnId::new(),
                text: "Hal".into(),
            },
        );
        let Some(SdkEvent::TextDelta { text, source }) = text else {
            return Err("AssistantDelta must map to TextDelta".into());
        };
        assert_eq!(text, "Hal");
        assert!(source.is_root());

        let reasoning = map_turn_event(
            root(),
            TurnEvent::ReasoningDelta {
                turn_id: TurnId::new(),
                text: "denke".into(),
            },
        );
        assert!(matches!(
            reasoning,
            Some(SdkEvent::ReasoningDelta { ref text, .. }) if text == "denke"
        ));
        Ok(())
    }

    #[test]
    fn tool_call_and_result_keep_the_call_id() -> TestResult {
        let call_id = ToolCallId::from_str("call-7");
        let requested = map_turn_event(
            root(),
            TurnEvent::ToolCallRequested {
                turn_id: TurnId::new(),
                call_id: call_id.clone(),
                tool_name: "fs.read".into(),
                arguments: json!({"path": "a"}),
            },
        );
        let Some(SdkEvent::ToolCall {
            call_id: requested_id,
            tool,
            arguments,
            ..
        }) = requested
        else {
            return Err("ToolCallRequested must map to ToolCall".into());
        };
        assert_eq!(requested_id, "call-7");
        assert_eq!(tool, "fs.read");
        assert_eq!(arguments, json!({"path": "a"}));

        let completed = map_turn_event(
            root(),
            TurnEvent::ToolCallCompleted {
                turn_id: TurnId::new(),
                call_id,
                result: ToolCallResult::error("nope"),
                duration_ms: 12,
                placement: None,
            },
        );
        let Some(SdkEvent::ToolResult {
            call_id,
            output,
            duration,
            ..
        }) = completed
        else {
            return Err("ToolCallCompleted must map to ToolResult".into());
        };
        assert_eq!(call_id, "call-7");
        assert_eq!(
            output,
            ToolOutput::Error {
                message: "nope".into()
            }
        );
        assert!(!output.is_success());
        assert_eq!(duration, Duration::from_millis(12));
        Ok(())
    }

    #[test]
    fn children_are_reported_with_their_ids() -> TestResult {
        let child = harw_types::SessionId::from_str("child-1");
        let spawned = map_turn_event(
            root(),
            TurnEvent::ChildSpawned {
                turn_id: TurnId::new(),
                child: child.clone(),
                role: "explorer".into(),
                question: Some("Wo?".into()),
            },
        );
        let Some(SdkEvent::ChildSpawned {
            child: spawned_child,
            role,
            task,
            ..
        }) = spawned
        else {
            return Err("ChildSpawned must map".into());
        };
        assert_eq!(spawned_child.as_str(), "child-1");
        assert_eq!(role, "explorer");
        assert_eq!(task.as_deref(), Some("Wo?"));

        let completed = map_turn_event(
            root(),
            TurnEvent::ChildCompleted {
                turn_id: TurnId::new(),
                child,
                outcome: "completed".into(),
                duration_ms: 5,
            },
        );
        assert!(matches!(
            completed,
            Some(SdkEvent::ChildCompleted { ref outcome, .. }) if outcome == "completed"
        ));
        Ok(())
    }

    #[test]
    fn usage_context_and_finish_map() -> TestResult {
        let updated = map_turn_event(
            root(),
            TurnEvent::UsageUpdated {
                turn_id: TurnId::new(),
                round: usage(3, 4),
                turn_total: usage(10, 20),
                final_round: true,
            },
        );
        let Some(SdkEvent::Usage {
            round,
            turn_total,
            final_round,
            ..
        }) = updated
        else {
            return Err("UsageUpdated must map to Usage".into());
        };
        assert_eq!(round.total(), 7);
        assert_eq!(turn_total.total(), 30);
        assert!(final_round);

        // Über die Wire-Form gebaut: optionale Felder (`serde(default)`)
        // dürfen hinzukommen, ohne dass dieser Test angepasst werden muss.
        let context_event: TurnEvent = serde_json::from_value(json!({
            "type": "context_updated",
            "turn_id": "turn-1",
            "used_tokens": 100,
            "window_tokens": 1000,
            "history_items_dropped": 0,
        }))?;
        let context = map_turn_event(root(), context_event);
        assert!(matches!(
            context,
            Some(SdkEvent::Context {
                used_tokens: 100,
                window_tokens: 1000,
                ..
            })
        ));

        let finished = map_turn_event(
            root(),
            TurnEvent::TurnCompleted {
                turn_id: TurnId::new(),
                usage: Some(usage(1, 2)),
            },
        );
        let Some(event) = finished else {
            return Err("TurnCompleted must map".into());
        };
        assert!(event.is_root_finish());
        assert!(matches!(
            event,
            SdkEvent::Finished {
                status: FinishStatus::Completed,
                usage: Some(Usage {
                    input_tokens: 1,
                    output_tokens: 2,
                    ..
                }),
                ..
            }
        ));

        let aborted = map_turn_event(
            root(),
            TurnEvent::TurnAborted {
                turn_id: TurnId::new(),
            },
        );
        assert!(matches!(
            aborted,
            Some(SdkEvent::Finished {
                status: FinishStatus::Aborted,
                ..
            })
        ));

        let failed = map_turn_event(
            root(),
            TurnEvent::TurnFailed {
                turn_id: TurnId::new(),
                reason: "kaputt".into(),
                retryable: true,
            },
        );
        assert!(matches!(
            failed,
            Some(SdkEvent::Error { retryable: true, ref message, .. }) if message == "kaputt"
        ));
        Ok(())
    }

    #[test]
    fn assistant_items_become_messages_and_other_items_are_dropped() -> TestResult {
        let message = map_turn_event(
            root(),
            TurnEvent::ItemAdded {
                turn_id: TurnId::new(),
                item: TurnItem::AssistantMessage(AssistantMessageItem {
                    id: ItemId::new(),
                    content: vec![
                        ContentPart::Text { text: "a".into() },
                        ContentPart::ImageUrl {
                            url: "data:".into(),
                            detail: None,
                        },
                        ContentPart::Text { text: "b".into() },
                    ],
                    phase: Some(harw_types::MessagePhase::FinalAnswer),
                }),
            },
        );
        let Some(SdkEvent::Message {
            text, final_answer, ..
        }) = message
        else {
            return Err("assistant items must map to Message".into());
        };
        assert_eq!(text, "ab");
        assert!(final_answer);

        let started = map_turn_event(
            root(),
            TurnEvent::TurnStarted {
                turn_id: TurnId::from_str("t-1"),
                thread_id: ThreadId::new(),
            },
        );
        assert!(matches!(
            started,
            Some(SdkEvent::TurnStarted { ref turn_id, .. }) if turn_id == "t-1"
        ));

        let mode = map_turn_event(
            root(),
            TurnEvent::ModeChanged {
                mode: "plan".into(),
            },
        );
        assert!(mode.is_none(), "internal-only events must be dropped");
        Ok(())
    }

    #[test]
    fn plan_updates_keep_the_local_origin_without_inventing_a_stream_position() -> TestResult {
        let event = |revision| TurnEvent::PlanUpdated {
            plan_id: "plan-a".into(),
            revision,
            summary: "step".into(),
        };
        assert!(map_turn_event(root(), event(0)).is_none());
        let Some(SdkEvent::PlanUpdated { source, update }) = map_turn_event(root(), event(3))
        else {
            return Err("missing plan observation".into());
        };
        assert_eq!(update.root_session.as_ref(), Some(&source.session_id));
        assert!(update.cursor.is_none());
        assert_eq!(update.revision, 3);
        let mapped = map_agent_event(AgentEvent {
            agent: harw_types::SessionId::from_str("leaf"),
            parent: Some(harw_types::SessionId::from_str("parent")),
            role: "worker".into(),
            kind: AgentEventKind::Turn(event(4)),
        });
        assert!(
            matches!(mapped, Some(SdkEvent::PlanUpdated { source, update })
            if source.session_id.as_str() == "leaf" && update.root_session.is_none() && update.cursor.is_none())
        );
        Ok(())
    }

    #[test]
    fn bus_events_carry_parent_and_role() -> TestResult {
        let event = AgentEvent {
            agent: harw_types::SessionId::from_str("child-2"),
            parent: Some(harw_types::SessionId::from_str("root")),
            role: "reviewer".into(),
            kind: AgentEventKind::Turn(TurnEvent::AssistantDelta {
                turn_id: TurnId::new(),
                text: "x".into(),
            }),
        };
        let Some(mapped) = map_agent_event(event) else {
            return Err("turn events on the bus must map".into());
        };
        let Some(source) = mapped.source() else {
            return Err("mapped turn events carry a source".into());
        };
        assert!(!source.is_root());
        assert_eq!(source.role, "reviewer");
        assert_eq!(source.parent.as_ref().map(SessionId::as_str), Some("root"));
        assert!(!mapped.is_root_finish());

        let internal = AgentEvent {
            agent: harw_types::SessionId::from_str("root"),
            parent: None,
            role: "assistant".into(),
            kind: AgentEventKind::InternalUsage {
                purpose: "title".into(),
                usage: usage(1, 1),
            },
        };
        assert!(map_agent_event(internal).is_none());
        Ok(())
    }

    #[test]
    fn sdk_round_and_turn_usage_match_the_request_inspector() -> TestResult {
        let separate = TokenUsage {
            input_tokens: 10,
            output_tokens: 7,
            cached_tokens: Some(90),
            cache_write_tokens: Some(5),
            reasoning_tokens: Some(0),
            cache_separate: true,
        };
        let inclusive = TokenUsage {
            input_tokens: 100,
            output_tokens: 3,
            cached_tokens: Some(90),
            ..TokenUsage::default()
        };
        for (first, last) in [(&inclusive, &separate), (&separate, &inclusive)] {
            let mut mixed = first.clone();
            mixed.add(last);
            let Some(SdkEvent::Usage {
                round, turn_total, ..
            }) = map_turn_event(
                root(),
                TurnEvent::UsageUpdated {
                    turn_id: TurnId::new(),
                    round: last.clone(),
                    turn_total: mixed.clone(),
                    final_round: true,
                },
            )
            else {
                return Err("UsageUpdated must map to Usage".into());
            };
            assert_eq!(round.input_tokens, last.input_tokens);
            assert_eq!(round.cache_separate, last.cache_separate);
            assert_eq!(round.prompt_tokens(), last.prompt_tokens());
            assert_eq!(round.reasoning_tokens, last.reasoning_tokens);
            assert_eq!(round.cache_write_tokens, last.cache_write_tokens);
            assert_eq!(turn_total.prompt_tokens(), 205);
            assert_eq!(turn_total.total(), 215);
            assert_eq!(Usage::from_core(first).total() + round.total(), 215);
            assert_eq!(Usage::delta(first, &mixed).total(), round.total());
        }
        Ok(())
    }

    #[test]
    fn usage_delta_excludes_prior_cache_when_aggregation_changes_basis() {
        let separate = TokenUsage {
            input_tokens: 10,
            cached_tokens: Some(90),
            cache_write_tokens: Some(5),
            cache_separate: true,
            ..TokenUsage::default()
        };
        let inclusive = TokenUsage {
            input_tokens: 100,
            cached_tokens: Some(90),
            ..TokenUsage::default()
        };
        let mut mixed = separate.clone();
        mixed.add(&inclusive);
        assert_eq!(Usage::delta(&separate, &mixed).input_tokens, 100);
        assert_eq!(Usage::delta(&inclusive, &mixed).input_tokens, 105);
        let first = Usage::delta(&TokenUsage::default(), &separate);
        assert_eq!(first.input_tokens, 10);
        assert_eq!(first.prompt_tokens(), 105);
        let mut repeated = separate.clone();
        repeated.add(&separate);
        assert_eq!(Usage::delta(&separate, &repeated), first);

        // On overflow the core keeps cache components separate. The delta
        // already spans two normalized prompts and must not add them again.
        let almost_full = usage(u64::MAX - 1, 0);
        let mut full = almost_full.clone();
        full.add(&separate);
        assert!(full.cache_separate);
        assert_eq!(Usage::from_core(&full).total(), u64::MAX);
        assert_eq!(Usage::delta(&almost_full, &full).prompt_tokens(), 1);
    }

    #[test]
    fn usage_delta_saturates_and_keeps_optional_fields() {
        let before = TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            cached_tokens: Some(2),
            ..TokenUsage::default()
        };
        let after = TokenUsage {
            input_tokens: 15,
            output_tokens: 4,
            cached_tokens: Some(7),
            reasoning_tokens: Some(3),
            ..TokenUsage::default()
        };
        let delta = Usage::delta(&before, &after);
        assert_eq!(delta.input_tokens, 5);
        assert_eq!(delta.output_tokens, 0);
        assert_eq!(delta.cached_tokens, Some(5));
        assert_eq!(delta.reasoning_tokens, Some(3));
        assert_eq!(delta.cache_write_tokens, None);
        assert_eq!(Usage::delta(&before, &before).cached_tokens, None);
        let reported_zero = TokenUsage {
            cached_tokens: Some(0),
            ..TokenUsage::default()
        };
        assert_eq!(
            Usage::delta(&TokenUsage::default(), &reported_zero).cached_tokens,
            Some(0)
        );
    }

    #[tokio::test]
    async fn stream_maps_and_reports_lag() -> TestResult {
        let hub = harw_core::AgentEventHub::new(1);
        let mut stream = EventStream::new(hub.subscribe());
        for text in ["a", "b"] {
            hub.publish(AgentEvent {
                agent: harw_types::SessionId::from_str("root"),
                parent: None,
                role: "assistant".into(),
                kind: AgentEventKind::Turn(TurnEvent::AssistantDelta {
                    turn_id: TurnId::new(),
                    text: text.into(),
                }),
            });
        }
        // Kapazität 1: das erste Ereignis ist verloren.
        assert!(matches!(
            stream.next().await,
            Some(SdkEvent::Lagged { skipped: 1 })
        ));
        assert!(matches!(
            stream.next().await,
            Some(SdkEvent::TextDelta { ref text, .. }) if text == "b"
        ));
        drop(hub);
        assert!(stream.next().await.is_none());
        Ok(())
    }
}
