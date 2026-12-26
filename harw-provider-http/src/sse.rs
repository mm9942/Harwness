//! Server-Sent-Events: generischer Zeilen-Decoder plus Akkumulatoren, die
//! einen gestreamten Anthropic-Messages- bzw. OpenAI-Chat-Stream in genau
//! den JSON-Body zurückbauen, den die nicht-gestreamte API geliefert hätte.
//!
//! Damit bleiben die bestehenden `extract_*`-Funktionen die einzige
//! Parse-Logik für die finale Antwort; das Streaming fügt nur Live-Deltas
//! über [`harw_core::StreamSink`] hinzu.

use harw_core::{ModelError, ModelStreamEvent, StreamSink};
use harw_types::TokenUsage;
use serde_json::{Map, Value};
use std::time::Duration;
use tokio::time::Instant;

/// Obergrenze eines einzelnen SSE-Events (Schutz gegen endlose Zeilen).
pub(crate) const MAX_EVENT_BYTES: usize = 16 * 1024 * 1024;

/// Ein dekodiertes SSE-Event (`event:`-Name optional, `data:` verbunden).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Inkrementeller SSE-Decoder: nimmt beliebig zerschnittene Byte-Chunks an
/// und liefert vollständige Frames.
#[derive(Debug, Default)]
pub(crate) struct SseDecoder {
    line: Vec<u8>,
    event: Option<String>,
    data: String,
    has_data: bool,
}

impl SseDecoder {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseFrame>, ModelError> {
        let mut frames = Vec::new();
        for &byte in bytes {
            if byte != b'\n' {
                if self.line.len() + self.data.len() >= MAX_EVENT_BYTES {
                    return Err(ModelError::RequestFailed(
                        "SSE event exceeds size limit".into(),
                    ));
                }
                self.line.push(byte);
                continue;
            }
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
            let line = String::from_utf8_lossy(&std::mem::take(&mut self.line)).into_owned();
            if line.is_empty() {
                if self.has_data || self.event.is_some() {
                    frames.push(SseFrame {
                        event: self.event.take(),
                        data: std::mem::take(&mut self.data),
                    });
                    self.has_data = false;
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
                None => (line.as_str(), ""),
            };
            match field {
                "event" => self.event = Some(value.to_owned()),
                "data" => {
                    if self.has_data {
                        self.data.push('\n');
                    }
                    self.data.push_str(value);
                    self.has_data = true;
                }
                _ => {}
            }
        }
        Ok(frames)
    }
}

/// Liest den Body eines `reqwest::Response` als SSE und reicht jeden Frame an
/// `on_frame` weiter; `on_frame` liefert `true`, sobald der Stream fertig ist.
///
/// # Arguments
/// - `response`: die Antwort mit SSE-Body.
/// - `idle_timeout`: Runde 7, Teil L4 — höchstens so lange darf zwischen
///   zwei empfangenen Chunks vergehen; `None` = unbegrenzt. Es gibt bewusst
///   kein Gesamt-Zeitlimit: ein stetig fließender Stream läuft beliebig lange.
/// - `on_frame`: Verarbeitung je Frame.
///
/// # Errors
/// [`ModelError::Timeout`], wenn `idle_timeout` ohne ein Byte verstreicht;
/// Transport-, Größen- und Frame-Fehler unverändert.
pub(crate) async fn read_sse(
    response: reqwest::Response,
    idle_timeout: Option<std::time::Duration>,
    mut on_frame: impl FnMut(SseFrame) -> Result<bool, ModelError>,
) -> Result<(), ModelError> {
    read_sse_controlled(response, idle_timeout.map(SseIdle::Chunk), |frame| {
        Ok(if on_frame(frame)? {
            SseControl::Finish
        } else {
            SseControl::Continue
        })
    })
    .await
}

pub(crate) async fn read_chat_stream(
    response: reqwest::Response,
    idle_timeout: Duration,
    accumulator: &mut ChatStreamAccumulator,
    sink: &StreamSink,
) -> Result<(), ModelError> {
    let idle = SseIdle::Chat {
        limit: idle_timeout,
        last_progress: Instant::now(),
    };
    read_sse_controlled(response, Some(idle), |frame| {
        accumulator.push_controlled(&frame, Some(sink))
    })
    .await
}

// Only Chat Completions uses decoded progress. Other SSE transports retain
// their existing per-chunk timeout, including the unlimited mode.
enum SseIdle {
    Chunk(Duration),
    Chat {
        limit: Duration,
        last_progress: Instant,
    },
}

impl SseIdle {
    fn remaining(&self, now: Instant) -> Result<Duration, ModelError> {
        match self {
            Self::Chunk(limit) => Ok(*limit),
            Self::Chat {
                limit,
                last_progress,
            } => limit
                .checked_sub(now.saturating_duration_since(*last_progress))
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| self.expired()),
        }
    }

    fn observe(&mut self, control: SseControl, now: Instant) {
        if let Self::Chat { last_progress, .. } = self
            && control == SseControl::Progress
        {
            *last_progress = now;
        }
    }

    fn expired(&self) -> ModelError {
        match self {
            Self::Chunk(limit) => ModelError::Timeout {
                message: format!(
                    "provider stream was idle for {} s (stream_idle_timeout_secs)",
                    limit.as_secs()
                ),
            },
            // The provider accepted the request. A retryable timeout could
            // submit it again. The caller retains any visible prefix instead.
            Self::Chat { limit, .. } => ModelError::Truncated {
                message: format!(
                    "chat stream made no progress for {} s (stream_idle_timeout_secs)",
                    limit.as_secs()
                ),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SseControl {
    Continue,
    Progress,
    Finish,
    /// The output is complete. Briefly allow final usage before closing.
    DrainUsage,
}

async fn read_sse_controlled(
    mut response: reqwest::Response,
    mut idle: Option<SseIdle>,
    mut on_frame: impl FnMut(SseFrame) -> Result<SseControl, ModelError>,
) -> Result<(), ModelError> {
    use tokio::time::{timeout, timeout_at};

    const TRAILING_USAGE_GRACE: Duration = Duration::from_secs(1);

    let mut decoder = SseDecoder::default();
    let mut drain_deadline = None;
    loop {
        let next = if let Some(deadline) = drain_deadline {
            // Comments and other chunks must never extend the drain window.
            if Instant::now() >= deadline {
                return Ok(());
            }
            match timeout_at(deadline, response.chunk()).await {
                Ok(next) => next,
                Err(_) => return Ok(()),
            }
        } else if let Some(idle) = &idle {
            // Tokio may return an immediately ready chunk even when the clock
            // has expired. Check the budget on each pass through a busy stream.
            let wait = idle.remaining(Instant::now())?;
            let next = timeout(wait, response.chunk())
                .await
                .map_err(|_| idle.expired())?;
            let _ = idle.remaining(Instant::now())?;
            next
        } else {
            response.chunk().await
        };
        let Some(chunk) =
            next.map_err(|error| crate::error::model_error_for_transport(error, true))?
        else {
            break;
        };
        for frame in decoder.push(&chunk)? {
            let control = on_frame(frame)?;
            if let Some(idle) = &mut idle {
                idle.observe(control, Instant::now());
            }
            match control {
                SseControl::Continue | SseControl::Progress => {}
                SseControl::Finish => return Ok(()),
                SseControl::DrainUsage => {
                    drain_deadline.get_or_insert_with(|| Instant::now() + TRAILING_USAGE_GRACE);
                }
            }
        }
    }
    // Ein letzter, nicht durch Leerzeile abgeschlossener Frame.
    for frame in decoder.push(b"\n\n")? {
        if matches!(on_frame(frame)?, SseControl::Finish) {
            break;
        }
    }
    Ok(())
}

/// Entscheidet pro Modell, ob Token-Streaming (SSE) genutzt wird.
///
/// Rangfolge: `ModelToml::stream` (per ID **und** Alias) → `ProviderToml::stream`
/// → `true` (alle nativen Anthropic-/OpenAI-Transporte unterstützen SSE).
/// `false` erzwingt den Pro-Runde-Fallback.
#[derive(Debug, Clone)]
pub(crate) struct StreamPolicy {
    default: bool,
    overrides: std::collections::HashMap<String, bool>,
}

impl Default for StreamPolicy {
    fn default() -> Self {
        Self {
            default: true,
            overrides: std::collections::HashMap::new(),
        }
    }
}

impl StreamPolicy {
    pub(crate) fn from_config(
        provider_name: &str,
        provider: &harw_config::ProviderToml,
        config: &harw_config::ResolvedConfig,
    ) -> Self {
        let mut overrides = std::collections::HashMap::new();
        for model in config
            .models
            .values()
            .filter(|m| m.provider == provider_name)
        {
            if let Some(stream) = model.stream {
                overrides.insert(model.id.clone(), stream);
                for alias in &model.aliases {
                    overrides.insert(alias.clone(), stream);
                }
            }
        }
        Self {
            default: provider.stream.unwrap_or(true),
            overrides,
        }
    }

    /// `true`, wenn für `model` gestreamt werden soll.
    pub(crate) fn enabled(&self, model: &str) -> bool {
        self.overrides.get(model).copied().unwrap_or(self.default)
    }
}

fn emit(sink: Option<&StreamSink>, event: ModelStreamEvent) {
    if let Some(sink) = sink {
        sink.emit(event);
    }
}

// ---------------------------------------------------------------------------
// Anthropic Messages
// ---------------------------------------------------------------------------

/// Baut aus Anthropic-Messages-Stream-Events den nicht-gestreamten Body.
#[derive(Debug, Default)]
pub(crate) struct AnthropicStreamAccumulator {
    message: Map<String, Value>,
    blocks: Vec<Value>,
    block_stopped: Vec<bool>,
    partial_json: Vec<String>,
    usage: Map<String, Value>,
    reported_stop: bool,
    stream_failure: Option<harw_core::model::StopReason>,
    done: bool,
}

impl AnthropicStreamAccumulator {
    /// Verarbeitet einen Frame; `Ok(true)` nach `message_stop`.
    pub(crate) fn push(
        &mut self,
        frame: &SseFrame,
        sink: Option<&StreamSink>,
    ) -> Result<bool, ModelError> {
        if frame.data.is_empty() {
            return Ok(false);
        }
        let event: Value = serde_json::from_str(&frame.data)?;
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .or(frame.event.as_deref())
            .unwrap_or_default();
        match kind {
            "message_start" => {
                if let Some(Value::Object(message)) = event.get("message") {
                    self.message = message.clone();
                    if let Some(Value::Object(usage)) = message.get("usage") {
                        self.usage = usage.clone();
                    }
                }
                emit(sink, ModelStreamEvent::Usage(self.usage()));
            }
            "content_block_start" => {
                let index = block_index(&event);
                let block = event.get("content_block").cloned().unwrap_or(Value::Null);
                self.ensure(index);
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    emit(
                        sink,
                        ModelStreamEvent::ToolCallDelta {
                            index,
                            id: block.get("id").and_then(Value::as_str).map(str::to_owned),
                            name: block.get("name").and_then(Value::as_str).map(str::to_owned),
                            arguments_fragment: String::new(),
                        },
                    );
                }
                self.blocks[index] = block;
                self.block_stopped[index] = false;
            }
            "content_block_delta" => {
                let index = block_index(&event);
                self.ensure(index);
                let delta = event.get("delta").cloned().unwrap_or(Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let text = delta.get("text").and_then(Value::as_str).unwrap_or("");
                        append_str(&mut self.blocks[index], "text", text);
                        emit(sink, ModelStreamEvent::TextDelta(text.to_owned()));
                    }
                    Some("thinking_delta") => {
                        let text = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                        append_str(&mut self.blocks[index], "thinking", text);
                        emit(sink, ModelStreamEvent::ReasoningDelta(text.to_owned()));
                    }
                    Some("signature_delta") => {
                        let sig = delta.get("signature").and_then(Value::as_str).unwrap_or("");
                        append_str(&mut self.blocks[index], "signature", sig);
                    }
                    Some("input_json_delta") => {
                        let part = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        self.partial_json[index].push_str(part);
                        emit(
                            sink,
                            ModelStreamEvent::ToolCallDelta {
                                index,
                                id: None,
                                name: None,
                                arguments_fragment: part.to_owned(),
                            },
                        );
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = block_index(&event);
                self.ensure(index);
                self.finish_block(index)?;
                self.block_stopped[index] = true;
            }
            "message_delta" => {
                if let Some(Value::Object(delta)) = event.get("delta") {
                    if let Some(reason) = delta.get("stop_reason") {
                        self.reported_stop = reason
                            .as_str()
                            .is_some_and(|reason| !reason.trim().is_empty());
                    }
                    for (key, value) in delta {
                        self.message.insert(key.clone(), value.clone());
                    }
                }
                if let Some(Value::Object(usage)) = event.get("usage") {
                    for (key, value) in usage {
                        if !value.is_null() {
                            self.usage.insert(key.clone(), value.clone());
                        }
                    }
                }
                emit(sink, ModelStreamEvent::Usage(self.usage()));
            }
            "message_stop" => {
                self.done = true;
                return Ok(true);
            }
            "error" => {
                use harw_core::model::StopReason;
                let error_type = event
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .and_then(crate::bounded_reason);
                if self.has_text() {
                    self.stream_failure = Some(match error_type {
                        Some("content_filter") => StopReason::ContentFilter,
                        Some(code) => StopReason::Other(code.to_owned()),
                        None => StopReason::IncompleteUnknown,
                    });
                    return Ok(true);
                }
                let message = format!(
                    "Anthropic stream error: {}",
                    error_type.unwrap_or("unknown")
                );
                return Err(match error_type {
                    Some("overloaded_error") => ModelError::Transient {
                        status: None,
                        retry_after_secs: None,
                        message,
                    },
                    _ => ModelError::RequestFailed(message),
                });
            }
            _ => {}
        }
        Ok(false)
    }

    fn ensure(&mut self, index: usize) {
        while self.blocks.len() <= index {
            self.blocks.push(Value::Null);
            self.block_stopped.push(false);
            self.partial_json.push(String::new());
        }
    }

    fn finish_block(&mut self, index: usize) -> Result<(), ModelError> {
        let block = &mut self.blocks[index];
        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
            let raw = std::mem::take(&mut self.partial_json[index]);
            let input = if raw.trim().is_empty() {
                block
                    .get("input")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()))
            } else {
                serde_json::from_str(&raw)?
            };
            if let Some(object) = block.as_object_mut() {
                object.insert("input".into(), input);
            }
        }
        Ok(())
    }

    fn usage(&self) -> TokenUsage {
        crate::anthropic::extract_anthropic_usage(
            &serde_json::json!({ "usage": Value::Object(self.usage.clone()) }),
        )
    }

    fn has_text(&self) -> bool {
        self.blocks.iter().any(|block| {
            block.get("type").and_then(Value::as_str) == Some("text")
                && block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
        })
    }

    pub(crate) fn has_confirmed_end_or_text(&self) -> bool {
        self.done || self.reported_stop || self.has_text()
    }

    /// Preserve an explicit provider stop reason, or only the visible answer
    /// prefix and usage if the transport failed before any terminal signal.
    pub(crate) fn finish_after_transport_error(self) -> Result<NativeStreamOutcome, ModelError> {
        if self.done || self.reported_stop {
            self.finish()
        } else {
            Ok(self.interrupted(harw_core::model::StopReason::StreamTransportInterrupted))
        }
    }

    fn interrupted(self, stop: harw_core::model::StopReason) -> NativeStreamOutcome {
        let usage = self.usage();
        let mut text = String::new();
        for block in self.blocks {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(fragment) = block.get("text").and_then(Value::as_str)
            {
                text.push_str(fragment);
            }
        }
        NativeStreamOutcome::Interrupted(harw_core::ModelResponse {
            message: (!text.is_empty()).then_some(text),
            usage,
            stop,
            ..Default::default()
        })
    }

    /// Reconstruct a confirmed response, or retain the visible prefix with
    /// an interruption status. HTTP EOF itself is not a provider stop reason.
    pub(crate) fn finish(mut self) -> Result<NativeStreamOutcome, ModelError> {
        if let Some(stop) = self.stream_failure.take() {
            return Ok(self.interrupted(stop));
        }
        if !self.done && !self.reported_stop {
            return Ok(self.interrupted(harw_core::model::StopReason::StreamInterrupted));
        }
        let refused = self.message.get("stop_reason").and_then(Value::as_str) == Some("refusal");
        if !refused && self.done {
            for index in 0..self.blocks.len() {
                if !self.partial_json[index].is_empty() {
                    self.finish_block(index)?;
                }
            }
        }
        let done = self.done;
        let blocks = self
            .blocks
            .into_iter()
            .zip(self.block_stopped)
            .filter_map(|(block, stopped)| {
                let text = block.get("type").and_then(Value::as_str) == Some("text");
                let preserve = if refused {
                    text
                } else {
                    !block.is_null() && (done || stopped || text)
                };
                preserve.then_some(block)
            })
            .collect();
        self.message.insert("content".into(), Value::Array(blocks));
        self.message
            .insert("usage".into(), Value::Object(self.usage));
        Ok(NativeStreamOutcome::Completed(Value::Object(self.message)))
    }
}

fn block_index(event: &Value) -> usize {
    event
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|i| usize::try_from(i).ok())
        .unwrap_or(0)
        .min(1024)
}

fn append_str(block: &mut Value, key: &str, text: &str) {
    if let Some(object) = block.as_object_mut() {
        let entry = object
            .entry(key.to_owned())
            .or_insert_with(|| Value::String(String::new()));
        if let Value::String(existing) = entry {
            existing.push_str(text);
        } else {
            *entry = Value::String(text.to_owned());
        }
    }
}

// ---------------------------------------------------------------------------
// OpenAI Chat Completions
// ---------------------------------------------------------------------------

/// Öffnender Denk-Marker lokaler Reasoning-Modelle (Qwen3, DeepSeek-R1, …).
const THINK_OPEN: &str = "<think>";
/// Schließender Denk-Marker.
const THINK_CLOSE: &str = "</think>";
/// Marker, ab denen der restliche Text Tool-Call-Syntax ist und nicht mehr
/// live angezeigt wird (Hermes/Qwen, Mistral, Llama).
const TOOL_CALL_MARKERS: [&str; 3] = ["<tool_call>", "[TOOL_CALLS]", "<|python_tag|>"];

/// Ein Stück live weiterzugebender Ausgabe (siehe [`LiveTextFilter`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum LiveOut {
    /// Sichtbarer Antworttext.
    Text(String),
    /// Denktext aus einem `<think>`-Block.
    Reasoning(String),
}

/// Runde 7, Teil L7: Filtert den **Live**-Textstrom eines Chat-Streams.
///
/// # Description
/// - `<think>…</think>` wird als Reasoning statt als Antworttext gemeldet;
///   ein verwaistes `</think>` wird verschluckt.
/// - Ab `<tool_call>`, `[TOOL_CALLS]` oder `<|python_tag|>` wird nichts mehr
///   live angezeigt — das ist Tool-Call-Syntax, die erst am Ende
///   (`interpret_chat`) geparst wird.
/// - Ein Textende, das der Anfang eines Markers sein könnte (z. B. `<th`),
///   wird bis zum nächsten Chunk zurückgehalten, damit über Chunk-Grenzen
///   zerschnittene Marker nie sichtbar werden.
///
/// Der akkumulierte Rohtext (für die finale Antwort) bleibt unberührt.
#[derive(Debug, Default)]
struct LiveTextFilter {
    pending: String,
    in_think: bool,
    suppressed: bool,
}

impl LiveTextFilter {
    /// Nimmt ein Text-Delta auf und liefert das, was jetzt sicher live
    /// weitergegeben werden kann.
    fn push(&mut self, text: &str) -> Vec<LiveOut> {
        let mut out = Vec::new();
        if self.suppressed {
            return out;
        }
        self.pending.push_str(text);
        loop {
            if self.suppressed {
                self.pending.clear();
                break;
            }
            if self.in_think {
                if let Some(index) = self.pending.find(THINK_CLOSE) {
                    push_out(
                        &mut out,
                        LiveOut::Reasoning(self.pending[..index].to_owned()),
                    );
                    self.pending.drain(..index + THINK_CLOSE.len());
                    self.in_think = false;
                    continue;
                }
                let keep = held_back_len(&self.pending, &[THINK_CLOSE]);
                let emit_len = self.pending.len() - keep;
                push_out(
                    &mut out,
                    LiveOut::Reasoning(self.pending[..emit_len].to_owned()),
                );
                self.pending.drain(..emit_len);
                break;
            }
            let earliest = [THINK_OPEN, THINK_CLOSE]
                .iter()
                .chain(TOOL_CALL_MARKERS.iter())
                .filter_map(|marker| self.pending.find(marker).map(|index| (index, *marker)))
                .min_by_key(|(index, _)| *index);
            if let Some((index, marker)) = earliest {
                push_out(&mut out, LiveOut::Text(self.pending[..index].to_owned()));
                self.pending.drain(..index + marker.len());
                if marker == THINK_OPEN {
                    self.in_think = true;
                } else if marker != THINK_CLOSE {
                    self.suppressed = true;
                }
                continue;
            }
            let mut markers = vec![THINK_OPEN, THINK_CLOSE];
            markers.extend(TOOL_CALL_MARKERS);
            let keep = held_back_len(&self.pending, &markers);
            let emit_len = self.pending.len() - keep;
            push_out(&mut out, LiveOut::Text(self.pending[..emit_len].to_owned()));
            self.pending.drain(..emit_len);
            break;
        }
        out
    }

    /// Gibt am Stream-Ende zurückgehaltenen Text frei.
    fn flush(&mut self) -> Vec<LiveOut> {
        let pending = std::mem::take(&mut self.pending);
        let mut out = Vec::new();
        if self.suppressed {
            return out;
        }
        if self.in_think {
            push_out(&mut out, LiveOut::Reasoning(pending));
        } else {
            push_out(&mut out, LiveOut::Text(pending));
        }
        out
    }
}

/// Hängt `item` an, sofern es nicht leer ist.
fn push_out(out: &mut Vec<LiveOut>, item: LiveOut) {
    let empty = match &item {
        LiveOut::Text(text) | LiveOut::Reasoning(text) => text.is_empty(),
    };
    if !empty {
        out.push(item);
    }
}

/// Länge des längsten Suffixes von `text`, das ein echter Präfix eines der
/// `markers` ist (muss bis zum nächsten Chunk zurückgehalten werden).
fn held_back_len(text: &str, markers: &[&str]) -> usize {
    let longest = markers.iter().map(|marker| marker.len()).max().unwrap_or(0);
    let upper = longest.saturating_sub(1).min(text.len());
    (1..=upper)
        .rev()
        .find(|&len| {
            let start = text.len() - len;
            text.is_char_boundary(start)
                && markers
                    .iter()
                    .any(|marker| marker.len() > len && marker.starts_with(&text[start..]))
        })
        .unwrap_or(0)
}

/// Gibt die Ausgaben des [`LiveTextFilter`] an den Sink weiter.
fn emit_live(sink: Option<&StreamSink>, outputs: Vec<LiveOut>) {
    for output in outputs {
        match output {
            LiveOut::Text(text) => emit(sink, ModelStreamEvent::TextDelta(text)),
            LiveOut::Reasoning(text) => emit(sink, ModelStreamEvent::ReasoningDelta(text)),
        }
    }
}

/// The result of a native SSE reader. A clean HTTP EOF is not a provider
/// finish reason and must never be inserted into the reconstructed JSON.
pub(crate) enum NativeStreamOutcome {
    Completed(Value),
    Interrupted(harw_core::ModelResponse),
}

/// Baut aus `chat.completion.chunk`-Events einen `chat.completion`-Body.
#[derive(Debug, Default)]
pub(crate) struct ChatStreamAccumulator {
    id: Option<Value>,
    model: Option<Value>,
    content: String,
    reasoning: String,
    refusal: String,
    has_content: bool,
    tool_calls: Vec<Map<String, Value>>,
    finish_reason: Option<Value>,
    stream_failure: Option<harw_core::model::StopReason>,
    usage: Option<Value>,
    usage_high_water: [u64; 6],
    done: bool,
    /// Runde 7, Teil L7: Live-Filter für `<think>`/Tool-Call-Marker.
    live: LiveTextFilter,
}

impl ChatStreamAccumulator {
    #[cfg(test)]
    fn push(&mut self, frame: &SseFrame, sink: Option<&StreamSink>) -> Result<bool, ModelError> {
        Ok(self.push_controlled(frame, sink)? == SseControl::Finish)
    }

    fn push_controlled(
        &mut self,
        frame: &SseFrame,
        sink: Option<&StreamSink>,
    ) -> Result<SseControl, ModelError> {
        let data = frame.data.trim();
        if data.is_empty() || data.eq_ignore_ascii_case("ping") || data.eq_ignore_ascii_case("pong")
        {
            return Ok(SseControl::Continue);
        }
        if data == "[DONE]" {
            self.done = true;
            emit_live(sink, self.live.flush());
            return Ok(SseControl::Finish);
        }
        let chunk: Value = serde_json::from_str(data)?;
        if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
            use harw_core::model::StopReason;
            let code = error
                .get("code")
                .and_then(Value::as_str)
                .and_then(crate::bounded_reason);
            self.stream_failure = Some(match code {
                Some("content_filter") => StopReason::ContentFilter,
                Some("context_length_exceeded") => StopReason::ContextWindowExceeded,
                Some(code) => StopReason::Other(code.to_owned()),
                None => StopReason::IncompleteUnknown,
            });
            return Ok(SseControl::Finish);
        }
        if self.id.is_none() {
            self.id = chunk.get("id").cloned();
            self.model = chunk.get("model").cloned();
        }
        let mut progress = false;
        if let Some(usage) = chunk.get("usage").filter(|u| !u.is_null()) {
            self.usage = Some(usage.clone());
            let tokens = crate::extract_openai_usage(&chunk, crate::Transport::Chat);
            // Empty, repeated and out-of-order counters are not new work.
            let counts = [
                tokens.input_tokens,
                tokens.output_tokens,
                tokens.reasoning_tokens.unwrap_or(0),
                tokens.cached_tokens.unwrap_or(0),
                tokens.cache_write_tokens.unwrap_or(0),
                usage
                    .get("total_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            ];
            for (high, count) in self.usage_high_water.iter_mut().zip(counts) {
                if count > *high {
                    *high = count;
                    progress = true;
                }
            }
            emit(sink, ModelStreamEvent::Usage(tokens));
        }
        if self.finish_reason.is_some() {
            // Only usage and stream controls are processed after completion.
            return Ok(SseControl::DrainUsage);
        }
        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            return Ok(if progress {
                SseControl::Progress
            } else {
                SseControl::Continue
            });
        };
        let finished = choice.get("finish_reason").filter(|reason| {
            reason
                .as_str()
                .is_some_and(|reason| !reason.trim().is_empty())
        });
        if let Some(reason) = finished {
            self.finish_reason = Some(reason.clone());
        }
        let delta = &choice["delta"];
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            progress |= !text.trim().is_empty();
            self.has_content = true;
            self.content.push_str(text);
            emit_live(sink, self.live.push(text));
        }
        if finished.is_some() {
            if let Some(text) = choice.pointer("/message/content").and_then(Value::as_str)
                && let Some(suffix) = text.strip_prefix(self.content.as_str())
                && !suffix.is_empty()
            {
                self.has_content = true;
                self.content.push_str(suffix);
                emit_live(sink, self.live.push(suffix));
            }
            emit_live(sink, self.live.flush());
        }
        if let Some(fragment) = delta.get("refusal").and_then(Value::as_str) {
            let remaining =
                crate::error::MAX_REFUSAL_DETAIL_CHARS.saturating_sub(self.refusal.chars().count());
            progress |= remaining > 0 && !fragment.trim().is_empty();
            self.refusal.extend(fragment.chars().take(remaining));
        }
        for key in ["reasoning_content", "reasoning"] {
            if let Some(text) = delta.get(key).and_then(Value::as_str) {
                progress |= !text.trim().is_empty();
                self.reasoning.push_str(text);
                emit(sink, ModelStreamEvent::ReasoningDelta(text.to_owned()));
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                progress |= self.append_tool_call_delta(call, sink);
            }
        }
        Ok(if finished.is_some() {
            SseControl::DrainUsage
        } else if progress {
            SseControl::Progress
        } else {
            SseControl::Continue
        })
    }

    fn append_tool_call_delta(&mut self, call: &Value, sink: Option<&StreamSink>) -> bool {
        let index = call
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|i| usize::try_from(i).ok())
            .unwrap_or(0)
            .min(1024);
        while self.tool_calls.len() <= index {
            let mut entry = Map::new();
            entry.insert("type".into(), Value::String("function".into()));
            let mut function = Map::new();
            function.insert("name".into(), Value::String(String::new()));
            function.insert("arguments".into(), Value::String(String::new()));
            entry.insert("function".into(), Value::Object(function));
            self.tool_calls.push(entry);
        }
        let entry = &mut self.tool_calls[index];
        let id = call.get("id").and_then(Value::as_str);
        let first_id = !entry.contains_key("id") && id.is_some_and(|id| !id.trim().is_empty());
        if let Some(id) = id {
            entry.insert("id".into(), Value::String(id.to_owned()));
        }
        let function = call.get("function");
        let name = function.and_then(|f| f.get("name")).and_then(Value::as_str);
        let args = function
            .and_then(|f| f.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(Value::Object(target)) = entry.get_mut("function") {
            if let Some(name) = name {
                append_str_map(target, "name", name);
            }
            append_str_map(target, "arguments", args);
        }
        emit(
            sink,
            ModelStreamEvent::ToolCallDelta {
                index,
                id: id.map(str::to_owned),
                name: name.map(str::to_owned),
                arguments_fragment: args.to_owned(),
            },
        );
        first_id || name.is_some_and(|name| !name.trim().is_empty()) || !args.trim().is_empty()
    }

    fn visible_prefix(&self) -> String {
        LiveTextFilter::default()
            .push(&self.content)
            .into_iter()
            .filter_map(|output| match output {
                LiveOut::Text(text) => Some(text),
                LiveOut::Reasoning(_) => None,
            })
            .collect()
    }

    fn interrupted(&self, stop: harw_core::model::StopReason) -> NativeStreamOutcome {
        let text = self.visible_prefix();
        NativeStreamOutcome::Interrupted(harw_core::ModelResponse {
            message: (!text.is_empty()).then_some(text),
            stop,
            usage: crate::extract_openai_usage(
                &serde_json::json!({ "usage": self.usage }),
                crate::Transport::Chat,
            ),
            ..Default::default()
        })
    }

    pub(crate) fn finish_after_transport_error(self) -> Option<NativeStreamOutcome> {
        if self.finish_reason.is_some() || self.stream_failure.is_some() {
            return Some(self.finish());
        }
        (!self.visible_prefix().trim().is_empty())
            .then(|| self.interrupted(harw_core::model::StopReason::StreamTransportInterrupted))
    }

    /// A bare EOF or an explicit stream error does not authorize tool
    /// execution. A compatibility [DONE] without a finish reason can only
    /// complete plain text, never structured or inferred text tool calls.
    pub(crate) fn finish(self) -> NativeStreamOutcome {
        use harw_core::model::StopReason;
        if let Some(stop) = self.stream_failure.clone() {
            return self.interrupted(stop);
        }
        let without_finish_reason = self.finish_reason.is_none();
        if !self.done && without_finish_reason {
            return self.interrupted(StopReason::StreamInterrupted);
        }
        if without_finish_reason && !self.tool_calls.is_empty() {
            return self.interrupted(StopReason::IncompleteUnknown);
        }
        let mut message = Map::new();
        message.insert("role".into(), Value::String("assistant".into()));
        message.insert(
            "content".into(),
            if self.has_content {
                Value::String(self.content)
            } else {
                Value::Null
            },
        );
        if !self.reasoning.is_empty() {
            message.insert("reasoning_content".into(), Value::String(self.reasoning));
        }
        if !self.refusal.trim().is_empty() {
            message.insert("refusal".into(), Value::String(self.refusal));
        }
        if !self.tool_calls.is_empty() {
            message.insert(
                "tool_calls".into(),
                Value::Array(self.tool_calls.into_iter().map(Value::Object).collect()),
            );
        }
        let mut choice = Map::new();
        choice.insert("index".into(), Value::from(0));
        choice.insert("message".into(), Value::Object(message));
        choice.insert(
            "finish_reason".into(),
            self.finish_reason
                .unwrap_or_else(|| Value::String("stop".into())),
        );
        let mut body = Map::new();
        body.insert("object".into(), Value::String("chat.completion".into()));
        if without_finish_reason {
            // This marker is set only by the local stream assembler.
            body.insert("_harw_no_explicit_finish".into(), Value::Bool(true));
        }
        if let Some(id) = self.id {
            body.insert("id".into(), id);
        }
        if let Some(model) = self.model {
            body.insert("model".into(), model);
        }
        body.insert("choices".into(), Value::Array(vec![Value::Object(choice)]));
        if let Some(usage) = self.usage {
            body.insert("usage".into(), usage);
        }
        NativeStreamOutcome::Completed(Value::Object(body))
    }
}

fn append_str_map(object: &mut Map<String, Value>, key: &str, text: &str) {
    match object.get_mut(key) {
        Some(Value::String(existing)) => existing.push_str(text),
        _ => {
            object.insert(key.to_owned(), Value::String(text.to_owned()));
        }
    }
}

// ---------------------------------------------------------------------------
// OpenAI Responses (Deltas; das Terminal-Event trägt den vollständigen Body)
// ---------------------------------------------------------------------------

/// Bounded fallback for the exact visible channel, only when the authoritative
/// terminal body is unavailable. Never capture tool arguments or reasoning.
#[derive(Default)]
pub(crate) struct ResponsesPartialText {
    text: String,
    clipped: bool,
}

impl ResponsesPartialText {
    const MAX_BYTES: usize = 1024 * 1024;

    pub(crate) fn observe(&mut self, event: &Value) {
        if self.clipped
            || event.get("type").and_then(Value::as_str) != Some("response.output_text.delta")
        {
            return;
        }
        if let Some(delta) = event.get("delta").and_then(Value::as_str) {
            let remaining = Self::MAX_BYTES.saturating_sub(self.text.len());
            if delta.len() > remaining {
                self.text
                    .push_str(&delta[..delta.floor_char_boundary(remaining)]);
                self.clipped = true;
            } else {
                self.text.push_str(delta);
            }
        }
    }

    pub(crate) fn has_text(&self) -> bool {
        !self.text.is_empty()
    }

    pub(crate) fn into_interrupted(self, transport_error: bool) -> NativeStreamOutcome {
        use harw_core::model::StopReason;
        NativeStreamOutcome::Interrupted(harw_core::ModelResponse {
            message: (!self.text.is_empty()).then_some(self.text),
            stop: if transport_error {
                StopReason::StreamTransportInterrupted
            } else {
                StopReason::StreamInterrupted
            },
            ..Default::default()
        })
    }
}

/// Leitet Deltas eines Responses-API-Events an den Sink weiter und liefert
/// den finalen `response`-Body, sobald `response.completed`/`.incomplete`
/// eintrifft.
pub(crate) fn responses_event(
    event: &Value,
    sink: Option<&StreamSink>,
) -> Result<Option<Value>, ModelError> {
    match event.get("type").and_then(Value::as_str) {
        Some("response.output_text.delta") => {
            if let Some(text) = event.get("delta").and_then(Value::as_str) {
                emit(sink, ModelStreamEvent::TextDelta(text.to_owned()));
            }
        }
        Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
            if let Some(text) = event.get("delta").and_then(Value::as_str) {
                emit(sink, ModelStreamEvent::ReasoningDelta(text.to_owned()));
            }
        }
        Some("response.function_call_arguments.delta") => {
            let index = event
                .get("output_index")
                .and_then(Value::as_u64)
                .and_then(|i| usize::try_from(i).ok())
                .unwrap_or(0);
            emit(
                sink,
                ModelStreamEvent::ToolCallDelta {
                    index,
                    id: event
                        .get("item_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    name: None,
                    arguments_fragment: event
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                },
            );
        }
        Some("response.completed" | "response.incomplete") => {
            let mut response = event
                .get("response")
                .filter(|value| value.is_object())
                .cloned()
                .ok_or_else(|| ModelError::RequestFailed("missing terminal response".into()))?;
            if event["type"] == "response.incomplete" {
                response["status"] = Value::String("incomplete".into());
            }
            emit(
                sink,
                ModelStreamEvent::Usage(crate::extract_openai_usage(
                    &response,
                    crate::Transport::Responses,
                )),
            );
            return Ok(Some(response));
        }
        Some("response.failed" | "response.cancelled") => {
            let mut response = event
                .get("response")
                .filter(|value| value.is_object())
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            // The terminal event, not a conflicting/missing status in its
            // embedded body, determines whether tools may execute.
            response["status"] = Value::String(
                if event["type"] == "response.cancelled" {
                    "cancelled"
                } else {
                    "failed"
                }
                .into(),
            );
            emit(
                sink,
                ModelStreamEvent::Usage(crate::extract_openai_usage(
                    &response,
                    crate::Transport::Responses,
                )),
            );
            return Ok(Some(response));
        }
        Some("error") => {
            let code = responses_error_code(event).unwrap_or("unknown");
            let message = format!("stream error: {code}");
            return Err(if crate::error::is_image_limit_code(code) {
                ModelError::ImageLimit { message }
            } else {
                ModelError::RequestFailed(message)
            });
        }
        _ => {}
    }
    Ok(None)
}

/// A stream error may be top-level or wrapped by a compatible gateway. Do not
/// forward the provider's free-text message to client diagnostics.
fn responses_error_code(event: &Value) -> Option<&str> {
    [event.get("code"), event.pointer("/error/code")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find_map(crate::bounded_reason)
}

impl ResponsesPartialText {
    /// An explicit top-level stop can follow already displayed deltas. It is
    /// not a completed round and must never replay or execute function items.
    pub(crate) fn terminal_error(&self, event: &Value) -> Option<Value> {
        if event["type"] != "error" {
            return None;
        }
        let code = responses_error_code(event);
        if !self.has_text() && !matches!(code, Some("content_filter" | "context_length_exceeded")) {
            return None;
        }
        Some(serde_json::json!({
            "status": "failed",
            "error": { "code": code.unwrap_or("unknown") },
        }))
    }

    pub(crate) fn retain_visible_text(self, mut body: Value) -> Value {
        if matches!(
            body.get("status").and_then(Value::as_str),
            Some("failed" | "cancelled" | "incomplete")
        ) && self.has_text()
            && crate::extract_assistant_text(&body).is_none()
        {
            let message = serde_json::json!({
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": self.text }],
            });
            match body.get_mut("output").and_then(Value::as_array_mut) {
                Some(output) => output.push(message),
                None => body["output"] = Value::Array(vec![message]),
            }
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn recording_sink() -> (StreamSink, Arc<Mutex<Vec<ModelStreamEvent>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let inner = Arc::clone(&seen);
        let sink = StreamSink::new(move |event| {
            if let Ok(mut guard) = inner.lock() {
                guard.push(event);
            }
        });
        (sink, seen)
    }

    fn completed_anthropic_body(
        acc: AnthropicStreamAccumulator,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        match acc.finish()? {
            NativeStreamOutcome::Completed(body) => Ok(body),
            NativeStreamOutcome::Interrupted(_) => Err("unexpected stream interruption".into()),
        }
    }

    fn completed_chat_body(
        acc: ChatStreamAccumulator,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        match acc.finish() {
            NativeStreamOutcome::Completed(body) => Ok(body),
            NativeStreamOutcome::Interrupted(_) => Err("unexpected stream interruption".into()),
        }
    }

    fn decode_all(raw: &str) -> Result<Vec<SseFrame>, ModelError> {
        let mut decoder = SseDecoder::default();
        let mut frames = Vec::new();
        // In kleine Stücke zerschneiden, um Chunk-Grenzen zu testen.
        for chunk in raw.as_bytes().chunks(7) {
            frames.extend(decoder.push(chunk)?);
        }
        frames.extend(decoder.push(b"\n\n")?);
        Ok(frames)
    }

    #[test]
    fn stream_policy_defaults_on_and_honours_overrides() {
        let mut policy = StreamPolicy::default();
        assert!(policy.enabled("any"));
        policy.overrides.insert("slow".into(), false);
        assert!(!policy.enabled("slow"));
        policy.default = false;
        assert!(!policy.enabled("any"));
    }

    #[test]
    fn decoder_joins_multiline_data_and_ignores_comments() -> TestResult {
        let frames = decode_all(": ping\nevent: a\ndata: x\ndata: y\n\ndata: z\r\n\r\n")?;
        assert_eq!(
            frames,
            vec![
                SseFrame {
                    event: Some("a".into()),
                    data: "x\ny".into()
                },
                SseFrame {
                    event: None,
                    data: "z".into()
                }
            ]
        );
        Ok(())
    }

    const ANTHROPIC_STREAM: &str = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":90,\"cache_creation_input_tokens\":5,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hal\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"fs_read\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.rs\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":42}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    #[test]
    fn anthropic_stream_rebuilds_non_streamed_body() -> TestResult {
        let (sink, seen) = recording_sink();
        let mut acc = AnthropicStreamAccumulator::default();
        let mut stopped = false;
        for frame in decode_all(ANTHROPIC_STREAM)? {
            stopped |= acc.push(&frame, Some(&sink))?;
        }
        assert!(stopped);
        let body = completed_anthropic_body(acc)?;
        assert_eq!(
            crate::anthropic::extract_anthropic_text(&body).as_deref(),
            Some("Hallo")
        );
        let calls =
            crate::anthropic::extract_anthropic_tool_calls(&body).map_err(|_| "tool calls")?;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments, serde_json::json!({"path": "a.rs"}));
        let usage = crate::anthropic::extract_anthropic_usage(&body);
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 42);
        assert_eq!(usage.cached_tokens, Some(90));
        assert_eq!(usage.cache_write_tokens, Some(5));
        assert_eq!(body["stop_reason"], "tool_use");

        let events = seen.lock().map(|g| g.clone()).unwrap_or_default();
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                ModelStreamEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hallo");
        assert!(events.iter().any(|e| matches!(
            e,
            ModelStreamEvent::Usage(u) if u.output_tokens == 42
        )));
        Ok(())
    }

    #[test]
    fn anthropic_clean_eof_never_fabricates_max_tokens_or_end_turn() -> TestResult {
        use harw_core::model::StopReason;
        for message in [
            serde_json::json!({"usage":{"input_tokens":7}}),
            serde_json::json!({"usage":{"input_tokens":7},"stop_reason":null}),
        ] {
            for explicit_limit in [false, true] {
                let mut acc = AnthropicStreamAccumulator::default();
                let mut events = vec![
                    serde_json::json!({"type":"message_start","message":message}),
                    serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Visible prefix"}}),
                    serde_json::json!({"type":"content_block_stop","index":0}),
                    serde_json::json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"unconfirmed"}}),
                    serde_json::json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"tool_1","name":"lookup","input":{}}}),
                    serde_json::json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{"}}),
                ];
                if explicit_limit {
                    events.push(serde_json::json!({
                        "type":"message_delta",
                        "delta":{"stop_reason":"max_tokens"},
                        "usage":{"output_tokens":8}
                    }));
                }
                for event in events {
                    assert!(!acc.push(
                        &SseFrame {
                            event: None,
                            data: event.to_string()
                        },
                        None
                    )?);
                }
                match acc.finish()? {
                    NativeStreamOutcome::Completed(body) if explicit_limit => {
                        assert_eq!(
                            crate::anthropic::extract_anthropic_stop_reason(&body),
                            StopReason::MaxTokens
                        );
                        assert_eq!(
                            crate::anthropic::extract_anthropic_text(&body).as_deref(),
                            Some("Visible prefix")
                        );
                        assert!(crate::anthropic::extract_anthropic_tool_calls(&body)?.is_empty());
                        assert!(
                            crate::anthropic::extract_anthropic_reasoning(&body, "fixture")
                                .is_none()
                        );
                        assert_eq!(
                            crate::anthropic::extract_anthropic_usage(&body).output_tokens,
                            8
                        );
                    }
                    NativeStreamOutcome::Interrupted(partial) if !explicit_limit => {
                        assert_eq!(partial.stop, StopReason::StreamInterrupted);
                        assert_eq!(partial.message.as_deref(), Some("Visible prefix"));
                        assert_eq!(partial.usage.input_tokens, 7);
                        assert!(partial.tool_calls.is_empty());
                        assert!(partial.reasoning.is_none());
                    }
                    _ => return Err("unexpected Anthropic EOF classification".into()),
                }
            }
        }
        Ok(())
    }

    #[test]
    fn anthropic_stream_error_event_maps_overloaded_to_transient() -> TestResult {
        let mut acc = AnthropicStreamAccumulator::default();
        let frames = decode_all(
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n",
        )?;
        let result = acc.push(&frames[0], None);
        assert!(matches!(result, Err(ModelError::Transient { .. })));
        Ok(())
    }

    #[test]
    fn chat_stream_rebuilds_completion_with_tool_calls_and_usage() -> TestResult {
        let raw = concat!(
            "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"}}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"fs_read\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"th\\\":1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"total_tokens\":10}}\n\n",
            "data: [DONE]\n\n",
        );
        let (sink, seen) = recording_sink();
        let mut acc = ChatStreamAccumulator::default();
        let mut stopped = false;
        for frame in decode_all(raw)? {
            stopped |= acc.push(&frame, Some(&sink))?;
        }
        assert!(stopped);
        let body = completed_chat_body(acc)?;
        let message = &body["choices"][0]["message"];
        assert_eq!(message["content"], "Hi");
        assert_eq!(message["tool_calls"][0]["id"], "call_1");
        assert_eq!(message["tool_calls"][0]["function"]["name"], "fs_read");
        assert_eq!(
            message["tool_calls"][0]["function"]["arguments"],
            "{\"path\":1}"
        );
        assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(body["usage"]["prompt_tokens"], 7);
        let events = seen.lock().map(|g| g.clone()).unwrap_or_default();
        assert!(events.contains(&ModelStreamEvent::TextDelta("Hi".into())));
        Ok(())
    }

    #[test]
    fn terminal_chat_message_appends_only_the_unseen_text() -> TestResult {
        let frames = decode_all(concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hallo\"}}]}\n\n",
            "data: {\"choices\":[{\"message\":{\"content\":\"Hallo Welt\"},\"finish_reason\":\"stop\"}]}\n\n",
        ))?;
        let mut acc = ChatStreamAccumulator::default();
        for frame in &frames {
            assert!(!acc.push(frame, None)?);
        }
        let body = completed_chat_body(acc)?;
        assert_eq!(body["choices"][0]["message"]["content"], "Hallo Welt");
        Ok(())
    }

    #[test]
    fn chat_stream_keeps_explicit_finish_reason_without_done_sentinel() -> TestResult {
        for (reason, expected) in [
            ("length", harw_core::model::StopReason::MaxTokens),
            (
                "content_filter",
                harw_core::model::StopReason::ContentFilter,
            ),
        ] {
            let raw = format!(
                r#"data: {{"id":"c1","choices":[{{"delta":{{"content":"partial"}},"finish_reason":"{reason}"}}]}}"#,
            );
            let mut acc = ChatStreamAccumulator::default();
            for frame in decode_all(&format!("{raw}\n\n"))? {
                assert!(!acc.push(&frame, None)?);
            }
            let body = completed_chat_body(acc)?;
            assert_eq!(body["choices"][0]["finish_reason"], reason);
            assert_eq!(
                crate::interpret_chat(&body, "fixture", "m", &[])?.stop,
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn chat_refusal_deltas_survive_partial_text_without_accepting_tools() -> TestResult {
        use harw_core::model::StopReason;
        for (reason, expected) in [
            (
                "stop",
                StopReason::Refusal {
                    detail: Some("Not available.".into()),
                },
            ),
            ("length", StopReason::MaxTokens),
            ("content_filter", StopReason::ContentFilter),
        ] {
            let events = [
                serde_json::json!({"choices":[{"delta":{"content":"An initial sentence. "}}]}),
                serde_json::json!({"choices":[{"delta":{
                    "refusal":"Not ",
                    "tool_calls":[{"index":0,"id":"call_1","function":{"name":"lookup","arguments":"{"}}],
                }}]}),
                serde_json::json!({"choices":[{"delta":{"refusal":"available."},"finish_reason":reason}]}),
            ];
            let mut acc = ChatStreamAccumulator::default();
            for event in events {
                assert!(!acc.push(
                    &SseFrame {
                        event: None,
                        data: event.to_string()
                    },
                    None
                )?);
            }
            let body = completed_chat_body(acc)?;
            let response = crate::interpret_chat(&body, "fixture", "m", &["lookup"])?;
            assert_eq!(response.message.as_deref(), Some("An initial sentence. "));
            assert_eq!(response.stop, expected);
            assert!(response.tool_calls.is_empty());
        }
        Ok(())
    }

    #[test]
    fn anthropic_stream_keeps_refusal_detail_with_partial_text() -> TestResult {
        use harw_core::model::StopReason;
        let events = [
            serde_json::json!({"type":"message_start","message":{"content":[],"stop_reason":null}}),
            serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"An initial sentence."}}),
            serde_json::json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}}),
            serde_json::json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{"}}),
            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{
                "type":"refusal","explanation":"Policy reason."
            }}}),
            serde_json::json!({"type":"message_stop"}),
        ];
        let mut acc = AnthropicStreamAccumulator::default();
        for event in events {
            acc.push(
                &SseFrame {
                    event: None,
                    data: event.to_string(),
                },
                None,
            )?;
        }
        let body = completed_anthropic_body(acc)?;
        assert_eq!(
            crate::anthropic::extract_anthropic_stop_reason(&body),
            StopReason::Refusal {
                detail: Some("Policy reason.".into())
            },
        );
        assert_eq!(body["content"][0]["text"], "An initial sentence.");
        Ok(())
    }

    #[test]
    fn chat_stream_distinguishes_bare_eof_from_done_without_reason() -> TestResult {
        let raw = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
        let frames = decode_all(raw)?;
        let mut acc = ChatStreamAccumulator::default();
        for frame in &frames {
            assert!(!acc.push(frame, None)?);
        }
        let NativeStreamOutcome::Interrupted(partial) = acc.finish() else {
            return Err("missing terminal event is an interruption".into());
        };
        assert_eq!(
            partial.stop,
            harw_core::model::StopReason::StreamInterrupted
        );
        assert_eq!(partial.message.as_deref(), Some("partial"));

        let mut acc = ChatStreamAccumulator::default();
        for frame in &frames {
            assert!(!acc.push(frame, None)?);
        }
        for frame in decode_all("data: [DONE]\n\n")? {
            assert!(acc.push(&frame, None)?);
        }
        let body = completed_chat_body(acc)?;
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
        Ok(())
    }

    #[test]
    fn chat_heartbeats_and_empty_frames_cannot_extend_the_idle_deadline() -> TestResult {
        let start = Instant::now();
        let limit = Duration::from_secs(10);
        let mut idle = SseIdle::Chat {
            limit,
            last_progress: start,
        };
        let mut acc = ChatStreamAccumulator::default();
        let mut decoder = SseDecoder::default();
        let noise = concat!(
            ": heartbeat\n\nevent: ping\n\ndata: ping\n\ndata:\n\n",
            "data: {\"type\":\"ping\"}\n\n",
            "data: {\"choices\":[],\"usage\":{}}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" \",\"reasoning\":\"\",\"tool_calls\":[]}}]}\n\n",
        );
        for second in 1..10 {
            let now = start + Duration::from_secs(second);
            for chunk in noise.as_bytes().chunks(7) {
                for frame in decoder.push(chunk)? {
                    let control = acc.push_controlled(&frame, None)?;
                    assert_eq!(control, SseControl::Continue);
                    idle.observe(control, now);
                }
            }
            assert_eq!(idle.remaining(now)?, Duration::from_secs(10 - second));
        }
        let error = idle
            .remaining(start + limit)
            .err()
            .ok_or("chat stayed open")?;
        assert!(!error.is_retryable());
        assert!(matches!(error, ModelError::Truncated { .. }));
        assert!(acc.finish_after_transport_error().is_none());
        assert_eq!(SseIdle::Chunk(limit).remaining(start + limit)?, limit);
        Ok(())
    }

    #[test]
    fn chat_progress_can_outlive_the_request_without_counting_duplicate_metadata() -> TestResult {
        use SseControl::{Continue, DrainUsage, Finish, Progress};
        use serde_json::json;

        let limit = Duration::from_secs(10);
        let mut now = Instant::now();
        let mut idle = SseIdle::Chat {
            limit,
            last_progress: now,
        };
        let mut acc = ChatStreamAccumulator::default();
        let delta = |value: Value| json!({"choices":[{"delta":value}]});
        let tool = |call: Value| delta(json!({"tool_calls":[call]}));
        for (value, expected) in [
            (delta(json!({"reasoning_content":"thinking"})), Progress),
            (delta(json!({"reasoning":"more"})), Progress),
            (delta(json!({"content":"answer"})), Progress),
            (tool(json!({"index":0,"id":"call"})), Progress),
            (tool(json!({"index":0,"id":"call"})), Continue),
            (
                tool(json!({"index":0,"function":{"name":"read"}})),
                Progress,
            ),
            (
                tool(json!({"index":0,"function":{"arguments":"{}"}})),
                Progress,
            ),
            (json!({"usage":{"completion_tokens":3}}), Progress),
            (json!({"usage":{"completion_tokens":1}}), Continue),
            (json!({"usage":{"completion_tokens":3}}), Continue),
            (
                json!({"usage":{"completion_tokens_details":{"reasoning_tokens":2}}}),
                Progress,
            ),
            (
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
                DrainUsage,
            ),
            (json!({"usage":{"completion_tokens":8}}), DrainUsage),
        ] {
            now += Duration::from_secs(3);
            let remaining = idle.remaining(now)?;
            let frame = SseFrame {
                event: None,
                data: value.to_string(),
            };
            let control = acc.push_controlled(&frame, None)?;
            assert_eq!(control, expected);
            idle.observe(control, now);
            let expected_wait = if expected == Progress {
                limit
            } else {
                remaining
            };
            assert_eq!(idle.remaining(now)?, expected_wait);
        }
        let done = SseFrame {
            event: None,
            data: "[DONE]".into(),
        };
        assert_eq!(acc.push_controlled(&done, None)?, Finish);
        let body = completed_chat_body(acc)?;
        assert_eq!(body["choices"][0]["message"]["content"], "answer");
        assert_eq!(body["usage"]["completion_tokens"], 8);
        Ok(())
    }

    #[test]
    fn chat_done_without_usable_content_fails_the_turn() -> TestResult {
        let cases = [
            "",
            concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":",
                "{\"reasoning_content\":\"Still thinking\"},\"finish_reason\":null}]}\n\n",
            ),
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n",
            concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":",
                "{\"content\":\" \\n\\t\"},\"finish_reason\":\"stop\"}]}\n\n",
            ),
        ];
        for events in cases {
            let raw = format!("{events}data: [DONE]\n\n");
            let mut accumulator = ChatStreamAccumulator::default();
            for frame in decode_all(&raw)? {
                if accumulator.push(&frame, None)? {
                    break;
                }
            }
            let body = completed_chat_body(accumulator)?;
            assert!(
                matches!(
                    crate::interpret_chat(&body, "xai", "grok-4.6", &[]),
                    Err(ModelError::EmptyResponse)
                ),
                "empty completion reported success for SSE events: {events}"
            );
        }
        Ok(())
    }

    #[test]
    fn empty_chat_stream_has_an_interruption_without_fabricated_content() -> TestResult {
        let NativeStreamOutcome::Interrupted(partial) = ChatStreamAccumulator::default().finish()
        else {
            return Err("empty stream had no terminal event".into());
        };
        assert_eq!(
            partial.stop,
            harw_core::model::StopReason::StreamInterrupted
        );
        assert!(partial.message.is_none());
        assert!(partial.tool_calls.is_empty());
        Ok(())
    }

    /// Runde 7, Teil L7: `<think>` und Tool-Call-Syntax erscheinen nicht im
    /// Live-Stream, auch wenn die Marker über Chunk-Grenzen zerschnitten sind;
    /// der finale Body behält den Rohtext.
    #[test]
    fn chat_stream_filters_think_and_tool_call_markers_live() -> TestResult {
        let deltas = [
            "<thi",
            "nk>überlege",
            " kurz</th",
            "ink>Hallo ",
            "Welt<to",
            "ol_call>",
            "fs.read{\"path\":\"a\"}",
        ];
        let mut raw = String::from(
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
        );
        for delta in deltas {
            let chunk = serde_json::json!({
                "id": "c1",
                "choices": [{"index": 0, "delta": {"content": delta}}]
            });
            raw.push_str(&format!("data: {chunk}\n\n"));
        }
        raw.push_str("data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
        raw.push_str("data: [DONE]\n\n");
        let (sink, seen) = recording_sink();
        let mut acc = ChatStreamAccumulator::default();
        for frame in decode_all(&raw)? {
            acc.push(&frame, Some(&sink))?;
        }
        let body = completed_chat_body(acc)?;
        let events = seen.lock().map(|g| g.clone()).unwrap_or_default();
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                ModelStreamEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let reasoning: String = events
            .iter()
            .filter_map(|e| match e {
                ModelStreamEvent::ReasoningDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hallo Welt");
        assert_eq!(reasoning, "überlege kurz");
        assert!(!text.contains("<"));
        let content = body["choices"][0]["message"]["content"]
            .as_str()
            .ok_or("content")?;
        assert!(content.contains("<tool_call>fs.read"));
        Ok(())
    }

    #[test]
    fn live_filter_releases_held_back_text_and_drops_orphan_close() {
        let mut filter = LiveTextFilter::default();
        assert_eq!(filter.push("a < b"), vec![LiveOut::Text("a < b".into())]);
        assert_eq!(filter.push(" und <"), vec![LiveOut::Text(" und ".into())]);
        assert_eq!(filter.flush(), vec![LiveOut::Text("<".into())]);
        let mut filter = LiveTextFilter::default();
        assert_eq!(
            filter.push("denken</think>Antwort"),
            vec![
                LiveOut::Text("denken".into()),
                LiveOut::Text("Antwort".into())
            ]
        );
    }

    #[test]
    fn responses_event_forwards_deltas_and_returns_terminal_body() -> TestResult {
        let (sink, seen) = recording_sink();
        let delta = serde_json::json!({"type":"response.output_text.delta","delta":"x"});
        assert!(responses_event(&delta, Some(&sink))?.is_none());
        let done = serde_json::json!({
            "type":"response.completed",
            "response":{"id":"r","output":[],"usage":{"input_tokens":3,"output_tokens":4}}
        });
        let body = responses_event(&done, Some(&sink))?.ok_or("terminal")?;
        assert_eq!(body["id"], "r");
        let events = seen.lock().map(|g| g.clone()).unwrap_or_default();
        assert_eq!(events[0], ModelStreamEvent::TextDelta("x".into()));
        Ok(())
    }

    #[test]
    fn responses_error_event_types_a_picture_limit_by_its_code_only() {
        let limit = serde_json::json!({
            "type":"error", "code":"image_too_large", "message":"private detail"
        });
        assert!(matches!(
            responses_event(&limit, None),
            Err(ModelError::ImageLimit { message }) if message == "stream error: image_too_large"
        ));
        let other = serde_json::json!({
            "type":"error", "code":"invalid_prompt", "message":"too many images"
        });
        assert!(matches!(
            responses_event(&other, None),
            Err(ModelError::RequestFailed(message)) if message == "stream error: invalid_prompt"
        ));
    }

    #[test]
    fn native_thinking_stream_keeps_exact_reasoning_with_fragmented_retrieval_call() -> TestResult {
        let chunks = [
            serde_json::json!({"id":"thinking","choices":[{"delta":{"reasoning_content":"  Need "}}]}),
            serde_json::json!({"id":"thinking","choices":[{"delta":{"reasoning_content":"context\n"}}]}),
            serde_json::json!({"id":"thinking","choices":[{"delta":{"tool_calls":[{"index":0,"id":"context-1","type":"function","function":{"name":"lookup","arguments":"{\"query\":"}}]}}]}),
            serde_json::json!({"id":"thinking","choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"reference\"}"}}]},"finish_reason":"tool_calls"}]}),
        ];
        let (sink, seen) = recording_sink();
        let mut acc = ChatStreamAccumulator::default();
        for chunk in chunks {
            acc.push(
                &SseFrame {
                    event: None,
                    data: chunk.to_string(),
                },
                Some(&sink),
            )?;
        }
        acc.push(
            &SseFrame {
                event: None,
                data: "[DONE]".into(),
            },
            Some(&sink),
        )?;
        let body = completed_chat_body(acc)?;
        assert!(body["choices"][0]["message"]["content"].is_null());
        assert_eq!(
            body["choices"][0]["message"]["reasoning_content"],
            "  Need context\n"
        );
        let parsed = crate::interpret_chat(&body, "thinking-provider", "thinking-model", &[])?;
        assert!(parsed.message.is_none());
        assert_eq!(parsed.tool_calls.len(), 1);
        assert_eq!(
            parsed.tool_calls[0].arguments,
            serde_json::json!({"query":"reference"})
        );
        let events = seen.lock().map(|events| events.clone()).unwrap_or_default();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ModelStreamEvent::ReasoningDelta(_)))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ModelStreamEvent::ToolCallDelta { .. }))
        );
        Ok(())
    }
}
