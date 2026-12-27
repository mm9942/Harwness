//! Provider-private, bounded replay of complete native Anthropic assistant rounds.
//!
//! Signatures and redacted thinking are opaque. Only native tool_use blocks are
//! executable calls; neither thinking text nor transcript summaries are parsed.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use harw_core::{
    ConversationHistory, ModelError, ModelMessage, ModelRequest, ModelResponse, RequestIdentity,
};
use harw_protocol::items::TurnItem;
use harw_types::ContentDigest;
use serde_json::Value;

const MAX_BYTES: usize = 16 * 1024 * 1024;

/// What the signed thinking of one reply depends on, as digests. The API
/// compares system, tools and earlier message content, and requires the
/// thinking blocks that are sent to form an unbroken run:
/// <https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks>
#[derive(Clone, Copy)]
struct ThinkingBinding {
    /// Content that was sent before this reply, without thinking blocks.
    prefix: ContentDigest,
    /// Last thinking block of the request that produced this reply.
    previous: Option<ContentDigest>,
    /// Last thinking block of this reply.
    last: ContentDigest,
}

struct Round {
    identity: RequestIdentity,
    provider: String,
    endpoint: String,
    model: String,
    prefix_len: usize,
    prefix_digest: ContentDigest,
    /// Set only for a round with thinking from a model that may check the
    /// prefix (see [`crate::anthropic_caps::binds_thinking_locally`]).
    binding: Option<ThinkingBinding>,
    expected: Vec<ModelMessage>,
    content: Value,
    bytes: usize,
}

#[derive(Default)]
pub(crate) struct AnthropicReplayCache {
    rounds: Mutex<VecDeque<Round>>,
}

const FAMILY: &str = "anthropic";

fn unavailable(detail: &str) -> ModelError {
    crate::replay_bounds::unavailable(FAMILY, detail)
}

/// Degradiert eine Anfrage mit verlorenen Runden: Steht der Verlauf mitten in
/// einer Tool-Schleife (letzte Nachricht ist ein Tool-Ergebnis) und ist die
/// letzte Assistant-Runde nicht nativ wiederhergestellt, verlangt die API
/// dort einen Thinking-Block. Diese eine Anfrage geht dann ohne Thinking.
fn degrade_thinking(body: &mut Value, historical: &[ModelMessage], covered: &[bool], model: &str) {
    if body.get("thinking").is_none()
        || !matches!(historical.last(), Some(ModelMessage::ToolResult { .. }))
    {
        return;
    }
    let last_assistant = historical.iter().rposition(|message| {
        matches!(
            message,
            ModelMessage::Assistant { .. } | ModelMessage::ToolCall { .. }
        )
    });
    if let Some(index) = last_assistant
        && !covered.get(index).copied().unwrap_or(false)
        && let Some(object) = body.as_object_mut()
    {
        object.remove("thinking");
        tracing::warn!(
            target: "harw.replay",
            code = "HARW-REPLAY-004",
            model,
            "thinking disabled for one request: the open tool round has no native thinking block"
        );
    }
}

fn digest(items: &[TurnItem]) -> Result<ContentDigest, ModelError> {
    serde_json::to_vec(items)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| unavailable("cannot bind transcript prefix"))
}

/// One request as it really goes out, for binding its reply. A per-call value
/// (calls may run concurrently) that holds digests only, never content.
pub(crate) struct SentRequest<'a> {
    request: &'a ModelRequest,
    /// `None` for models known to have no prefix check.
    prefix: Option<ContentDigest>,
    last_thinking: Option<ContentDigest>,
    /// The request carries signed thinking that the API will check, and the
    /// model is one that gets the binding controls.
    pub(crate) replayed_thinking: bool,
}

/// A native round about to replace its plain projection in `messages`.
struct Replacement {
    start: usize,
    end: usize,
    binding: Option<ThinkingBinding>,
    prefix_unchanged: bool,
    restored: Value,
}

fn is_thinking(block: &Value) -> bool {
    matches!(
        block.get("type").and_then(Value::as_str),
        Some("thinking" | "redacted_thinking")
    )
}

fn thinking_digest(block: &Value) -> Result<ContentDigest, ModelError> {
    serde_json::to_vec(block)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| unavailable("cannot bind signed thinking"))
}

/// Digest of `system` and `tools`; must run before cache markers are added,
/// because they turn `system` into an array.
fn system_and_tools_digest(body: &Value) -> Result<ContentDigest, ModelError> {
    serde_json::to_vec(&(body.get("system"), body.get("tools")))
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| unavailable("cannot bind system and tools"))
}

/// Extends the prefix digest by one message, block by block. A string counts
/// as one text block and message boundaries are not hashed, because the API
/// joins consecutive messages of one role. Thinking blocks are not content;
/// their order is checked through [`ThinkingBinding::previous`].
fn fold_message(prefix: ContentDigest, message: &Value) -> Result<ContentDigest, ModelError> {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let fold_block = |prefix: ContentDigest, block: &Value| -> Result<ContentDigest, ModelError> {
        let mut bytes = prefix.as_bytes().to_vec();
        bytes.extend_from_slice(role.as_bytes());
        bytes.push(0);
        serde_json::to_writer(&mut bytes, block)
            .map_err(|_| unavailable("cannot bind Messages API history"))?;
        Ok(ContentDigest::of(&bytes))
    };
    match message.get("content") {
        Some(Value::String(text)) => {
            fold_block(prefix, &serde_json::json!({"type": "text", "text": text}))
        }
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| !is_thinking(block))
            .try_fold(prefix, fold_block),
        _ => Err(unavailable("native message content is missing")),
    }
}

/// [`fold_message`] over several messages; without a prefix nothing is bound.
fn fold_messages(
    prefix: Option<ContentDigest>,
    messages: &[Value],
) -> Result<Option<ContentDigest>, ModelError> {
    prefix
        .map(|prefix| messages.iter().try_fold(prefix, fold_message))
        .transpose()
}

fn identity(request: &ModelRequest) -> Option<&RequestIdentity> {
    request
        .identity()
        .filter(|identity| !identity.session.is_empty() && !identity.agent.is_empty())
}

fn projected(items: &[TurnItem]) -> Vec<ModelMessage> {
    ConversationHistory::from_items(items.to_vec()).to_model_messages()
}

// Mirrors build_messages_body's grouping before native rounds are restored.
fn wire_count(messages: &[ModelMessage]) -> usize {
    let mut count = 0;
    let mut previous = None;
    for message in messages {
        let (role, array, merge) = match message {
            ModelMessage::User { images, .. } => ("user", !images.is_empty(), false),
            ModelMessage::BackgroundData { .. } => ("user", false, false),
            ModelMessage::Assistant { .. } => ("assistant", false, false),
            ModelMessage::ToolCall { .. } => ("assistant", true, true),
            ModelMessage::ToolResult { .. } => ("user", true, true),
        };
        if !merge || previous != Some((role, true)) {
            count += 1;
        }
        previous = Some((role, array));
    }
    count
}

impl AnthropicReplayCache {
    pub(crate) fn remember(
        &self,
        provider: &str,
        endpoint: &str,
        model: &str,
        sent: &SentRequest<'_>,
        response: &ModelResponse,
        body: &Value,
    ) -> Result<(), ModelError> {
        let request = sent.request;
        let Some(content) = body.get("content").and_then(Value::as_array) else {
            return Err(unavailable("native assistant content is missing"));
        };
        let last_thinking = content.iter().rfind(|block| is_thinking(block));
        let Some(identity) = identity(request) else {
            return if last_thinking.is_some() {
                Err(unavailable("request identity is missing or empty"))
            } else {
                Ok(())
            };
        };
        let native_calls = content
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
            .count();
        if native_calls != response.tool_calls.len() {
            return Err(unavailable("native assistant tool round is incomplete"));
        }
        let mut expected = Vec::new();
        if let Some(text) = &response.message {
            expected.push(ModelMessage::Assistant { text: text.clone() });
        }
        expected.extend(
            response
                .tool_calls
                .iter()
                .map(|call| ModelMessage::ToolCall {
                    call_id: call.id.clone(),
                    name: call.name.as_str().to_owned(),
                    arguments: call.arguments.clone(),
                }),
        );
        if expected.is_empty() {
            return Err(unavailable("assistant round has no complete output"));
        }
        let bytes = serde_json::to_vec(content)
            .map_err(|_| unavailable("cannot retain native content"))?
            .len();
        if bytes > MAX_BYTES {
            return Err(unavailable("native round exceeds the replay byte limit"));
        }
        let binding = match (sent.prefix, last_thinking) {
            (Some(prefix), Some(block)) => Some(ThinkingBinding {
                prefix,
                previous: sent.last_thinking,
                last: thinking_digest(block)?,
            }),
            _ => None,
        };
        let round = Round {
            identity: identity.clone(),
            provider: provider.to_owned(),
            endpoint: endpoint.to_owned(),
            model: model.to_owned(),
            prefix_len: request.history.len(),
            prefix_digest: digest(request.history.items())?,
            binding,
            expected,
            content: Value::Array(content.clone()),
            bytes,
        };
        let mut rounds = self.rounds.lock().unwrap_or_else(PoisonError::into_inner);
        rounds.retain(|old| {
            !(old.identity == round.identity
                && old.provider == round.provider
                && old.endpoint == round.endpoint
                && old.model == round.model
                && old.prefix_digest == round.prefix_digest)
        });
        crate::replay_bounds::evict_for(
            &mut rounds,
            |round| &round.identity,
            |round| round.bytes,
            &round.identity,
            bytes,
            MAX_BYTES,
        );
        rounds.push_back(round);
        Ok(())
    }

    /// Restore whole content arrays, never independently matched thinking/calls.
    /// Missing continuity (restart, eviction, model/provider switches,
    /// transcript compaction) is an explicit error under
    /// [`ReplayPolicy::Strict`](crate::replay_bounds::ReplayPolicy::Strict);
    /// by default the affected rounds are sent as plain content and, inside
    /// an open tool loop, this one request goes without thinking.
    ///
    /// Models with preserved thinking also bind each signature to the request
    /// that produced it. Unknown model names are treated the same way here,
    /// because they may stand for such a model. Where that content changed
    /// (temporary context, system text, tools), or an earlier thinking block is gone from the middle of
    /// the run, only the thinking blocks of the affected round are left out of
    /// this body. Text, calls and their order stay, and the cached round is
    /// kept for a request with the old prefix.
    ///
    /// Must run before cache markers are applied. The returned value belongs
    /// to [`Self::remember`] for the reply to exactly this request.
    pub(crate) fn apply<'a>(
        &self,
        provider: &str,
        endpoint: &str,
        model: &str,
        request: &'a ModelRequest,
        body: &mut Value,
        policy: crate::replay_bounds::ReplayPolicy,
    ) -> Result<SentRequest<'a>, ModelError> {
        if policy == crate::replay_bounds::ReplayPolicy::Strict
            && body.get("thinking").is_some()
            && identity(request).is_none()
        {
            return Err(unavailable("request identity is missing or empty"));
        }
        let mut sent = SentRequest {
            request,
            prefix: if crate::anthropic_caps::binds_thinking_locally(model) {
                Some(system_and_tools_digest(body)?)
            } else {
                None
            },
            last_thinking: None,
            replayed_thinking: false,
        };
        let history = request.history.items();
        let historical = request.history.to_model_messages();
        if !historical.iter().any(|message| {
            matches!(
                message,
                ModelMessage::Assistant { .. } | ModelMessage::ToolCall { .. }
            )
        }) {
            let messages = body
                .get("messages")
                .and_then(Value::as_array)
                .ok_or_else(|| unavailable("native messages are missing"))?;
            sent.prefix = fold_messages(sent.prefix, messages)?;
            return Ok(sent);
        }
        // Redacted-only thinking has no visible ReasoningItem. Historical calls
        // therefore also require original rounds, even if thinking was disabled
        // after that response. A restart must never silently omit its signature.
        let required = body.get("thinking").is_some()
            || history
                .iter()
                .any(|item| matches!(item, TurnItem::Reasoning(_)))
            || historical
                .iter()
                .any(|message| matches!(message, ModelMessage::ToolCall { .. }));
        let Some(identity) = identity(request) else {
            if required {
                crate::replay_bounds::on_missing(
                    policy,
                    FAMILY,
                    model,
                    "request identity is missing or empty",
                    historical.len(),
                )?;
                degrade_thinking(body, &historical, &vec![false; historical.len()], model);
            }
            // Without an identity `remember` keeps nothing, so nothing is bound.
            sent.prefix = None;
            return Ok(sent);
        };
        let messages = body
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| unavailable("native messages are missing"))?;
        let mut covered = vec![false; historical.len()];
        let mut replacements: Vec<Replacement> = Vec::new();
        let rounds = self.rounds.lock().unwrap_or_else(PoisonError::into_inner);
        // Newest first: if two rounds cover the same messages (their prefixes
        // may differ in reasoning items only), the latest one is restored.
        for round in rounds.iter().rev().filter(|round| {
            round.identity == *identity
                && round.provider == provider
                && round.endpoint == endpoint
                && round.model == model
        }) {
            if round.prefix_len >= history.len()
                || digest(&history[..round.prefix_len])? != round.prefix_digest
            {
                continue;
            }
            let prefix = projected(&history[..round.prefix_len]);
            let start = prefix.len();
            let end = start + round.expected.len();
            if historical.get(start..end) != Some(round.expected.as_slice())
                || (matches!(round.expected.last(), Some(ModelMessage::ToolCall { .. }))
                    && matches!(historical.get(end), Some(ModelMessage::ToolCall { .. })))
            {
                continue;
            }
            let wire_start = wire_count(&prefix);
            let wire_end = wire_start + wire_count(&round.expected);
            if messages.get(wire_start..wire_end).is_none() {
                return Err(unavailable("assistant projection changed"));
            }
            if replacements
                .iter()
                .any(|newer| wire_start < newer.end && newer.start < wire_end)
            {
                continue;
            }
            replacements.push(Replacement {
                start: wire_start,
                end: wire_end,
                binding: round.binding,
                prefix_unchanged: false,
                restored: serde_json::json!({
                    "role": "assistant", "content": round.content,
                }),
            });
            covered[start..end].fill(true);
        }
        drop(rounds);
        let uncovered = historical
            .iter()
            .zip(&covered)
            .filter(|(message, covered)| {
                !**covered
                    && matches!(
                        message,
                        ModelMessage::Assistant { .. } | ModelMessage::ToolCall { .. }
                    )
            })
            .count();
        if required && uncovered > 0 {
            crate::replay_bounds::on_missing(
                policy,
                FAMILY,
                model,
                "original full round was lost, changed, compacted or belongs to another provider/model/identity",
                uncovered,
            )?;
        }
        replacements.sort_by_key(|replacement| replacement.start);
        // Forward over the restored messages, still on projection indices:
        // which rounds stand behind the content they were signed for?
        let mut cursor = 0;
        for replacement in &mut replacements {
            let between = messages
                .get(cursor..replacement.start)
                .ok_or_else(|| unavailable("assistant projection changed"))?;
            sent.prefix = fold_messages(sent.prefix, between)?;
            replacement.prefix_unchanged = replacement
                .binding
                .is_some_and(|binding| sent.prefix == Some(binding.prefix));
            sent.prefix = fold_messages(sent.prefix, std::slice::from_ref(&replacement.restored))?;
            cursor = replacement.end;
        }
        let rest = messages
            .get(cursor..)
            .ok_or_else(|| unavailable("assistant projection changed"))?;
        sent.prefix = fold_messages(sent.prefix, rest)?;
        // Backward from the newest round: keep one unbroken run of thinking.
        let mut next_kept: Option<ThinkingBinding> = None;
        let mut stale = 0;
        for replacement in replacements.iter_mut().rev() {
            let Some(binding) = replacement.binding else {
                continue;
            };
            if replacement.prefix_unchanged
                && next_kept.is_none_or(|next| next.previous == Some(binding.last))
            {
                if next_kept.is_none() {
                    sent.last_thinking = Some(binding.last);
                    // Decides the beta header and `block_binding`: not for
                    // names that are only bound locally.
                    sent.replayed_thinking = crate::anthropic_caps::has_preserved_thinking(model);
                }
                next_kept = Some(binding);
            } else {
                stale += 1;
                if let Some(content) = replacement
                    .restored
                    .get_mut("content")
                    .and_then(Value::as_array_mut)
                {
                    content.retain(|block| !is_thinking(block));
                }
            }
        }
        if stale > 0 {
            crate::replay_bounds::on_missing(
                policy,
                FAMILY,
                model,
                "conversation prefix changed before signed thinking",
                stale,
            )?;
        }
        for replacement in replacements.into_iter().rev() {
            messages.splice(replacement.start..replacement.end, [replacement.restored]);
        }
        if uncovered > 0 {
            degrade_thinking(body, &historical, &covered, model);
        }
        Ok(sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::{
        AnthropicCredential, AnthropicMessagesProvider, build_messages_body,
        extract_anthropic_stop_reason, extract_anthropic_text, extract_anthropic_tool_calls,
        extract_anthropic_usage,
    };
    use crate::local_model_tests::{FakeServer, Observed, Script, fake_server, join_error, tool};
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_core::ModelProvider;
    use harw_protocol::items::{ReasoningItem, ToolCallResult};
    use harw_types::{ItemId, ReasoningEffort};
    use secrecy::SecretString;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    const STRICT: crate::replay_bounds::ReplayPolicy = crate::replay_bounds::ReplayPolicy::Strict;
    const DEGRADE: crate::replay_bounds::ReplayPolicy = crate::replay_bounds::ReplayPolicy::Degrade;
    const PROVIDER: &str = "anthropic";
    const ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
    /// Without prefix check: replays even when temporary context moves.
    const MODEL: &str = "claude-opus-5";
    /// With prefix check on signed thinking.
    const CHECKED_MODEL: &str = "claude-opus-5-6";

    fn request() -> ModelRequest {
        let mut history = ConversationHistory::new();
        history.push_user_text("Look up context");
        ModelRequest {
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: Some(ReasoningEffort::High),
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            stream: None,
            identity: Some(RequestIdentity {
                session: "session-a".into(),
                agent: "agent-a".into(),
                role: "worker".into(),
            }),
        }
    }

    fn native() -> Value {
        json!({"stop_reason":"tool_use", "content":[
            {"type":"thinking", "thinking":"  provider internal\ntext  ", "signature":"opaque-signature=="},
            {"type":"tool_use", "id":"one", "name":"lookup", "input":{"q":"first"}},
            {"type":"redacted_thinking", "data":"opaque-redacted=="},
            {"type":"text", "text":"Checking context"},
            {"type":"thinking", "thinking":"second opaque block", "signature":"signature-two=="},
            {"type":"tool_use", "id":"two", "name":"lookup", "input":{"q":"second"}}
        ]})
    }

    fn response(body: &Value) -> TestResult<ModelResponse> {
        Ok(ModelResponse {
            message: extract_anthropic_text(body),
            tool_calls: extract_anthropic_tool_calls(body).map_err(ctx("parse native calls"))?,
            usage: extract_anthropic_usage(body),
            stop: extract_anthropic_stop_reason(body),
            reasoning: None,
        })
    }

    fn append(request: &mut ModelRequest, response: &ModelResponse) {
        request.history.push(TurnItem::Reasoning(ReasoningItem {
            id: ItemId::new(),
            summary_text: vec!["surface summary must never be replayed".into()],
            raw_content: Vec::new(),
        }));
        if let Some(text) = &response.message {
            request.history.push_assistant_text(text.clone(), None);
        }
        for call in &response.tool_calls {
            request.history.push_tool_call(
                call.id.clone(),
                call.name.as_str(),
                call.arguments.clone(),
            );
        }
        for call in &response.tool_calls {
            request.history.push_tool_result(
                call.id.clone(),
                ToolCallResult::success(json!({"fact":"context"})),
                1,
            );
        }
    }

    /// The same prepare, send and remember sequence as the provider.
    fn remember(
        cache: &AnthropicReplayCache,
        model: &str,
        request: &ModelRequest,
        response: &ModelResponse,
        raw: &Value,
    ) -> Result<(), ModelError> {
        let mut wire = build_messages_body(model, 4096, request);
        let sent = cache.apply(PROVIDER, ENDPOINT, model, request, &mut wire, DEGRADE)?;
        cache.remember(PROVIDER, ENDPOINT, model, &sent, response, raw)
    }

    /// A native reply with one thinking block, text and optionally one call.
    fn reply(signature: &str, text: &str, call: Option<&str>) -> Value {
        let mut content = vec![
            json!({"type":"thinking", "thinking":"opaque", "signature":signature}),
            json!({"type":"text", "text":text}),
        ];
        if let Some(id) = call {
            content.push(json!({"type":"tool_use", "id":id, "name":"lookup", "input":{"path":id}}));
        }
        let stop = if call.is_some() {
            "tool_use"
        } else {
            "end_turn"
        };
        json!({"content":content, "stop_reason":stop})
    }

    /// Remembers `raw` as the reply to `request` and appends it to the history.
    fn play(cache: &AnthropicReplayCache, request: &mut ModelRequest, raw: &Value) -> TestResult {
        let parsed = response(raw)?;
        remember(cache, CHECKED_MODEL, request, &parsed, raw).map_err(ctx("remember reply"))?;
        append(request, &parsed);
        Ok(())
    }

    fn is_unavailable(result: Result<SentRequest<'_>, ModelError>) -> bool {
        matches!(result, Err(ModelError::ReplayUnavailable { .. }))
    }

    /// Signatures (or redacted data) of all thinking blocks in `body`.
    fn sent_thinking(body: &Value) -> Vec<String> {
        body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|message| message["content"].as_array())
            .flatten()
            .filter(|block| is_thinking(block))
            .map(|block| {
                block["signature"]
                    .as_str()
                    .or_else(|| block["data"].as_str())
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn changed_wire_prefix_drops_only_stale_thinking() -> TestResult {
        let cache = AnthropicReplayCache::default();
        let mut next = request();
        next.data_block = Some("temporary context".into());
        let raw = native();
        play(&cache, &mut next, &raw)?;

        // The transcript only grew, but the temporary user block now stands
        // behind the assistant round instead of in front of it.
        let mut wire = build_messages_body(CHECKED_MODEL, 4096, &next);
        let sent = cache
            .apply(PROVIDER, ENDPOINT, CHECKED_MODEL, &next, &mut wire, DEGRADE)
            .map_err(ctx("replay after context moved"))?;
        assert!(!sent.replayed_thinking);
        assert_eq!(
            wire["messages"][1]["content"],
            json!([raw["content"][1], raw["content"][3], raw["content"][5]])
        );
        assert_eq!(wire["messages"][2]["content"][0]["tool_use_id"], "one");
        assert_eq!(wire["messages"][2]["content"][1]["tool_use_id"], "two");
        assert_eq!(
            wire["messages"][2]["content"][2]["text"],
            "temporary context"
        );
        let mut strict = build_messages_body(CHECKED_MODEL, 4096, &next);
        assert!(is_unavailable(cache.apply(
            PROVIDER,
            ENDPOINT,
            CHECKED_MODEL,
            &next,
            &mut strict,
            STRICT
        )));
        Ok(())
    }

    #[test]
    fn bound_thinking_depends_on_system_tools_and_earlier_messages() -> TestResult {
        for raw in [
            native(),
            json!({"content":[
                {"type":"redacted_thinking", "data":"opaque"},
                {"type":"text", "text":"visible reply"}
            ]}),
        ] {
            let cache = AnthropicReplayCache::default();
            let mut next = request();
            next.system_prompt = "Original".into();
            play(&cache, &mut next, &raw)?;
            next.data_block = Some("new suffix after the reply".into());
            for field in ["system", "tools", "messages"] {
                let mut wire = build_messages_body(CHECKED_MODEL, 4096, &next);
                match field {
                    "system" => wire["system"] = json!("changed"),
                    "tools" => wire["tools"] = json!([{"name":"new_tool"}]),
                    _ => wire["messages"][0]["content"] = json!("updated input"),
                }
                let sent = cache
                    .apply(PROVIDER, ENDPOINT, CHECKED_MODEL, &next, &mut wire, DEGRADE)
                    .map_err(ctx("degrade changed input"))?;
                assert!(!sent.replayed_thinking, "{field}");
                assert!(sent_thinking(&wire).is_empty(), "{field}");
            }
            // The changed requests left the cached round alone, and request
            // parameters are not part of the prefix.
            let mut unchanged = build_messages_body(CHECKED_MODEL, 8192, &next);
            unchanged["stream"] = json!(true);
            let sent = cache
                .apply(
                    PROVIDER,
                    ENDPOINT,
                    CHECKED_MODEL,
                    &next,
                    &mut unchanged,
                    STRICT,
                )
                .map_err(ctx("unchanged prefix"))?;
            assert!(sent.replayed_thinking);
            assert_eq!(unchanged["messages"][1]["content"], raw["content"]);
        }
        Ok(())
    }

    #[test]
    fn keeps_valid_earlier_round_and_binds_new_reply_to_cleaned_history() -> TestResult {
        let cache = AnthropicReplayCache::default();
        let mut next = request();
        let first = native();
        play(&cache, &mut next, &first)?;
        next.data_block = Some("one-time context".into());
        let stale = json!({"content":[
            {"type":"redacted_thinking", "data":"opaque"},
            {"type":"text", "text":"visible reply"}
        ]});
        play(&cache, &mut next, &stale)?;
        next.data_block = None;
        next.history.push_user_text("Next question");
        // Produced by a request that carried the first round's thinking only.
        let third = reply("third", "new reply", None);
        play(&cache, &mut next, &third)?;
        next.history.push_user_text("Follow up");
        let mut wire = build_messages_body(CHECKED_MODEL, 4096, &next);
        let sent = cache
            .apply(PROVIDER, ENDPOINT, CHECKED_MODEL, &next, &mut wire, DEGRADE)
            .map_err(ctx("restore valid thinking only"))?;
        assert!(sent.replayed_thinking);
        assert_eq!(wire["messages"][1]["content"], first["content"]);
        assert_eq!(wire["messages"][3]["content"], json!([stale["content"][1]]));
        assert_eq!(wire["messages"][5]["content"], third["content"]);
        Ok(())
    }

    /// Three tool rounds without temporary context, then one is forgotten.
    fn sent_after_forgetting(index: usize) -> TestResult<Vec<String>> {
        let cache = AnthropicReplayCache::default();
        let mut next = request();
        for name in ["a", "b", "c"] {
            play(&cache, &mut next, &reply(name, name, Some(name)))?;
        }
        cache
            .rounds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(index);
        let mut wire = build_messages_body(CHECKED_MODEL, 4096, &next);
        cache
            .apply(PROVIDER, ENDPOINT, CHECKED_MODEL, &next, &mut wire, DEGRADE)
            .map_err(ctx("replay after a lost round"))?;
        Ok(sent_thinking(&wire))
    }

    #[test]
    fn a_lost_oldest_round_does_not_invalidate_later_thinking() -> TestResult {
        assert_eq!(sent_after_forgetting(0)?, ["b", "c"]);
        Ok(())
    }

    #[test]
    fn a_lost_middle_round_keeps_only_the_newest_unbroken_run() -> TestResult {
        assert_eq!(sent_after_forgetting(1)?, ["c"]);
        Ok(())
    }

    #[test]
    fn the_newest_of_two_rounds_for_the_same_messages_is_restored() -> TestResult {
        for model in [MODEL, CHECKED_MODEL] {
            let cache = AnthropicReplayCache::default();
            let first = request();
            let older = reply("older", "same text", None);
            let newer = reply("newer", "same text", None);
            let parsed = response(&older)?;
            remember(&cache, model, &first, &parsed, &older).map_err(ctx("older round"))?;
            // A reasoning item changes the stored history, not the messages.
            let mut second = first.clone();
            second.history.push(TurnItem::Reasoning(ReasoningItem {
                id: ItemId::new(),
                summary_text: vec!["summary".into()],
                raw_content: Vec::new(),
            }));
            remember(&cache, model, &second, &parsed, &newer).map_err(ctx("newer round"))?;
            append(&mut second, &parsed);
            second.history.push_user_text("Continue");
            let mut wire = build_messages_body(model, 4096, &second);
            cache
                .apply(PROVIDER, ENDPOINT, model, &second, &mut wire, STRICT)
                .map_err(ctx("replay one of both rounds"))?;
            assert_eq!(wire["messages"].as_array().map(Vec::len), Some(3));
            assert_eq!(wire["messages"][1]["content"], newer["content"]);
        }
        Ok(())
    }

    // ── Whole requests against the loopback server ─────────────────────────

    struct Turn {
        user: Option<&'static str>,
        data_block: Option<&'static str>,
        reply: Value,
    }

    struct Exchange {
        body: Value,
        reply: Value,
    }

    /// The SSE frames of one complete native reply.
    fn sse_frames(reply: &Value) -> String {
        let mut events = vec![json!({"type":"message_start", "message":{
            "role":"assistant", "content":[], "stop_reason":null, "usage":{"input_tokens":1}
        }})];
        for (index, block) in reply["content"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            events
                .push(json!({"type":"content_block_start", "index":index, "content_block":block}));
            events.push(json!({"type":"content_block_stop", "index":index}));
        }
        events.push(json!({"type":"message_delta",
            "delta":{"stop_reason":reply["stop_reason"]}, "usage":{"output_tokens":1}}));
        events.push(json!({"type":"message_stop"}));
        events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect()
    }

    /// Like `fake_server`, but answers each connection with an event stream.
    fn sse_server(replies: Vec<Value>) -> TestResult<FakeServer> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(ctx("bind SSE server"))?;
        let base_url = format!(
            "http://{}",
            listener.local_addr().map_err(ctx("SSE server address"))?
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || -> TestResult<()> {
            for reply in replies {
                let (stream, _) = listener.accept().map_err(ctx("accept SSE request"))?;
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).map_err(ctx("read SSE head"))? == 0 {
                        return Err(TestError::Unexpected(
                            "client closed connection before headers completed".to_owned(),
                        ));
                    }
                    if line == "\r\n" {
                        break;
                    }
                    head.push_str(&line.to_ascii_lowercase());
                }
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .ok_or(TestError::Missing("content length"))?;
                let mut bytes = vec![0_u8; length];
                reader
                    .read_exact(&mut bytes)
                    .map_err(ctx("read SSE body"))?;
                let body = serde_json::from_slice(&bytes).map_err(ctx("SSE request JSON"))?;
                sender
                    .send(Observed {
                        head,
                        body: Some(body),
                    })
                    .map_err(ctx("report SSE request"))?;
                let frames = sse_frames(&reply);
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{frames}",
                    frames.len()
                )
                .map_err(ctx("write SSE response"))?;
            }
            Ok(())
        });
        Ok((base_url, receiver, handle))
    }

    /// Sends every turn through the provider and returns what arrived.
    async fn converse(turns: Vec<Turn>) -> TestResult<Vec<Exchange>> {
        converse_with(CHECKED_MODEL, false, turns).await
    }

    /// [`converse`] for any model, as plain JSON or as an event stream.
    async fn converse_with(
        model: &str,
        streaming: bool,
        turns: Vec<Turn>,
    ) -> TestResult<Vec<Exchange>> {
        let (base_url, requests, server) = if streaming {
            sse_server(turns.iter().map(|turn| turn.reply.clone()).collect())?
        } else {
            fake_server(turns.iter().map(|turn| Script::json(&turn.reply)).collect())?
        };
        let provider = AnthropicMessagesProvider::new(
            format!("{base_url}/v1/messages"),
            model,
            AnthropicCredential::ApiKey(SecretString::new("test-key".into())),
        )
        .map_err(ctx("build provider"))?;
        let mut request = request();
        request.system_prompt = "You look things up.".into();
        request.tools = vec![tool("lookup")];
        request.stream = streaming.then(|| harw_core::StreamSink::new(|_| {}));
        let mut exchanges = Vec::new();
        for turn in turns {
            if let Some(text) = turn.user {
                request.history.push_user_text(text);
            }
            request.data_block = turn.data_block.map(Into::into);
            let stored =
                serde_json::to_value(&request.history).map_err(ctx("serialize history"))?;
            let response = provider
                .respond(request.clone())
                .await
                .map_err(ctx("respond"))?;
            assert_eq!(
                serde_json::to_value(&request.history).map_err(ctx("serialize history"))?,
                stored
            );
            append(&mut request, &response);
            let observed = requests.recv().map_err(ctx("observed request"))?;
            // A local server is not the official host: no beta header or field.
            assert!(!observed.head.contains("thinking-binding-controls"));
            let body = observed.body.ok_or(TestError::Missing("request body"))?;
            assert!(body["thinking"].get("block_binding").is_none());
            assert_eq!(body["model"], model);
            assert_eq!(body["stream"] == true, streaming);
            exchanges.push(Exchange {
                body,
                reply: turn.reply,
            });
        }
        server.join().map_err(join_error)??;
        assert!(requests.try_recv().is_err(), "one dispatch per turn");
        Ok(exchanges)
    }

    fn blocks(content: &Value) -> Vec<Value> {
        match content {
            Value::String(text) => vec![json!({"type":"text", "text":text})],
            Value::Array(blocks) => blocks.clone(),
            _ => Vec::new(),
        }
    }

    fn without_marker(mut block: Value) -> Value {
        if let Some(object) = block.as_object_mut() {
            object.remove("cache_control");
        }
        block
    }

    /// The request as one list of (role, block), thinking included.
    fn flat(body: &Value) -> Vec<(String, Value)> {
        let mut all = Vec::new();
        for block in blocks(&body["system"]) {
            all.push(("system".to_owned(), without_marker(block)));
        }
        for tool in blocks(&body["tools"]) {
            all.push(("tools".to_owned(), without_marker(tool)));
        }
        for message in body["messages"].as_array().into_iter().flatten() {
            let role = message["role"].as_str().unwrap_or_default();
            for block in blocks(&message["content"]) {
                if is_thinking(&block) {
                    assert!(block.get("cache_control").is_none());
                }
                all.push((role.to_owned(), without_marker(block)));
            }
        }
        all
    }

    fn content_only(all: &[(String, Value)]) -> Vec<&(String, Value)> {
        all.iter()
            .filter(|(_, block)| !is_thinking(block))
            .collect()
    }

    fn last_thinking(all: &[(String, Value)]) -> Option<&Value> {
        all.iter()
            .rev()
            .map(|(_, block)| block)
            .find(|block| is_thinking(block))
    }

    /// Checks every request like the API does, independently of the code
    /// under test: the content before each thinking block, and the thinking
    /// block before it, must be those from when it was produced.
    fn check_like_the_api(exchanges: &[Exchange]) -> TestResult {
        for (index, exchange) in exchanges.iter().enumerate() {
            let sent = flat(&exchange.body);
            for (position, (_, block)) in sent.iter().enumerate() {
                if !is_thinking(block) {
                    continue;
                }
                let (origin, offset) = exchanges[..index]
                    .iter()
                    .find_map(|earlier| {
                        blocks(&earlier.reply["content"])
                            .iter()
                            .position(|native| native == block)
                            .map(|offset| (earlier, offset))
                    })
                    .ok_or(TestError::Missing("reply that carried this signature"))?;
                let mut produced_after = flat(&origin.body);
                produced_after.extend(
                    blocks(&origin.reply["content"])
                        .into_iter()
                        .take(offset)
                        .map(|native| ("assistant".to_owned(), native)),
                );
                let before = &sent[..position];
                assert_eq!(
                    content_only(before),
                    content_only(&produced_after),
                    "request {index}"
                );
                if let Some(previous) = last_thinking(before) {
                    assert_eq!(
                        Some(previous),
                        last_thinking(&produced_after),
                        "request {index}"
                    );
                }
            }
        }
        Ok(())
    }

    fn tool_chat(contexts: [Option<&'static str>; 4]) -> Vec<Turn> {
        let [first, second, third, fourth] = contexts;
        vec![
            Turn {
                user: None,
                data_block: first,
                reply: reply("sig-1", "Looking", Some("one")),
            },
            Turn {
                user: None,
                data_block: second,
                reply: json!({"stop_reason":"tool_use", "content":[
                    {"type":"thinking", "thinking":"opaque", "signature":"sig-2"},
                    {"type":"tool_use", "id":"two", "name":"lookup", "input":{"path":"b"}}
                ]}),
            },
            Turn {
                user: None,
                data_block: third,
                reply: reply("sig-3", "Found it", None),
            },
            Turn {
                user: Some("And now?"),
                data_block: fourth,
                reply: json!({"stop_reason":"end_turn", "content":[
                    {"type":"text", "text":"Done"}
                ]}),
            },
        ]
    }

    #[tokio::test]
    async fn chat_with_changing_temporary_context_never_sends_stale_thinking() -> TestResult {
        let exchanges = converse(tool_chat([
            Some("context A"),
            Some("context B"),
            None,
            None,
        ]))
        .await?;
        assert_eq!(exchanges.len(), 4);
        check_like_the_api(&exchanges)?;
        let thinking: Vec<_> = exchanges
            .iter()
            .map(|exchange| sent_thinking(&exchange.body))
            .collect();
        assert!(thinking[..3].iter().all(Vec::is_empty));
        assert_eq!(thinking[3], ["sig-3"]);

        // Text, calls and results are complete, once and in order.
        let last = flat(&exchanges[3].body);
        let conversation: Vec<_> = content_only(&last)
            .into_iter()
            .filter(|(role, _)| role == "user" || role == "assistant")
            .map(|(_, block)| {
                ["text", "id", "tool_use_id"]
                    .iter()
                    .find_map(|key| block[*key].as_str())
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(
            conversation,
            [
                "Look up context",
                "Looking",
                "one",
                "one",
                "two",
                "two",
                "Found it",
                "And now?"
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn chat_without_temporary_context_replays_all_thinking_unchanged() -> TestResult {
        let exchanges = converse(tool_chat([None; 4])).await?;
        assert_eq!(exchanges.len(), 4);
        check_like_the_api(&exchanges)?;
        for (index, exchange) in exchanges.iter().enumerate() {
            let replayed: Vec<_> = exchange.body["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|message| message["role"] == "assistant")
                .map(|message| &message["content"])
                .collect();
            let received: Vec<_> = exchanges[..index]
                .iter()
                .map(|earlier| &earlier.reply["content"])
                .collect();
            assert_eq!(replayed, received, "request {index}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn unknown_and_dated_models_never_send_stale_thinking() -> TestResult {
        for model in ["my-claude-deployment", "claude-opus-5-6-20260801"] {
            for streaming in [false, true] {
                let changed = converse_with(
                    model,
                    streaming,
                    tool_chat([Some("context A"), Some("context B"), None, None]),
                )
                .await?;
                assert_eq!(changed.len(), 4);
                check_like_the_api(&changed)?;
                let thinking: Vec<_> = changed
                    .iter()
                    .map(|exchange| sent_thinking(&exchange.body))
                    .collect();
                assert!(thinking[..3].iter().all(Vec::is_empty), "{model}");
                assert_eq!(thinking[3], ["sig-3"], "{model}");

                let unchanged = converse_with(model, streaming, tool_chat([None; 4])).await?;
                assert_eq!(unchanged.len(), 4);
                check_like_the_api(&unchanged)?;
                assert_eq!(
                    sent_thinking(&unchanged[3].body),
                    ["sig-1", "sig-2", "sig-3"],
                    "{model}"
                );
                for exchange in changed.iter().chain(&unchanged) {
                    assert!(exchange.body.get("thinking").is_none(), "{model}");
                    assert!(exchange.body.get("output_config").is_none(), "{model}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn an_unknown_model_is_bound_locally_without_binding_controls() -> TestResult {
        const UNKNOWN: &str = "my-claude-deployment";
        for context in [None, Some("temporary context")] {
            let cache = AnthropicReplayCache::default();
            let mut next = request();
            next.data_block = context.map(Into::into);
            let raw = reply("sig", "answer", None);
            let parsed = response(&raw)?;
            remember(&cache, UNKNOWN, &next, &parsed, &raw).map_err(ctx("remember"))?;
            append(&mut next, &parsed);
            next.data_block = None;
            next.history.push_user_text("Continue");
            let mut wire = build_messages_body(UNKNOWN, 4096, &next);
            let sent = cache
                .apply(PROVIDER, ENDPOINT, UNKNOWN, &next, &mut wire, DEGRADE)
                .map_err(ctx("replay"))?;
            assert!(!sent.replayed_thinking);
            let mut strict_wire = build_messages_body(UNKNOWN, 4096, &next);
            let strict = cache.apply(PROVIDER, ENDPOINT, UNKNOWN, &next, &mut strict_wire, STRICT);
            if context.is_none() {
                assert_eq!(sent_thinking(&wire), ["sig"]);
                assert!(strict.is_ok());
            } else {
                assert!(sent_thinking(&wire).is_empty());
                assert!(is_unavailable(strict));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn output_limit_on_the_wire_never_exceeds_the_model_limit() -> TestResult {
        let reserve = harw_core::output_reserve_tokens(1_000_000, None, Some(128_000), true);
        let reserve = u32::try_from(reserve).map_err(ctx("reserve fits u32"))?;
        // (model of the request, requested, on the wire)
        let cases = [
            (None, reserve, 128_000_u64),
            (None, 136_192, 128_000),
            (None, 4_096, 4_096),
            (Some("anthropic/claude-opus-5-6"), 136_192, 128_000),
            (Some("us.anthropic.claude-opus-5-6-v1:0"), 136_192, 128_000),
            (Some("claude-opus-5-6-20260801"), 136_192, 128_000),
            (Some("claude-opus-4-1"), 65_536, 32_000),
            (Some("my-claude-deployment"), 136_192, 136_192),
        ];
        let answer = json!({"stop_reason":"end_turn", "content":[{"type":"text", "text":"ok"}]});
        let scripts = cases.iter().map(|_| Script::json(&answer)).collect();
        let (base_url, requests, server) = fake_server(scripts)?;
        let provider = AnthropicMessagesProvider::new(
            format!("{base_url}/v1/messages"),
            CHECKED_MODEL,
            AnthropicCredential::ApiKey(SecretString::new("test-key".into())),
        )
        .map_err(ctx("build provider"))?;
        for (model, requested, expected) in cases {
            let mut limited = request().with_max_output_tokens(Some(requested));
            limited.model_id = model.map(Into::into);
            provider.respond(limited).await.map_err(ctx("respond"))?;
            let observed = requests.recv().map_err(ctx("observed request"))?;
            let body = observed.body.ok_or(TestError::Missing("request body"))?;
            assert_eq!(body["max_tokens"], expected, "{model:?} {requested}");
            assert_eq!(body["model"], model.unwrap_or(CHECKED_MODEL));
        }
        server.join().map_err(join_error)??;
        Ok(())
    }

    #[test]
    fn signed_thinking_tool_use_and_results_replay_complete_native_rounds() -> TestResult {
        let cache = AnthropicReplayCache::default();
        let first = request();
        let raw = native();
        let parsed = response(&raw)?;
        remember(&cache, MODEL, &first, &parsed, &raw).map_err(ctx("remember first"))?;
        let mut second = first.clone();
        append(&mut second, &parsed);
        second.data_block = Some("new context".into());
        let mut wire = build_messages_body(MODEL, 4096, &second);
        cache
            .apply(PROVIDER, ENDPOINT, MODEL, &second, &mut wire, STRICT)
            .map_err(ctx("replay first"))?;
        assert_eq!(wire["messages"][1]["content"], raw["content"]);
        assert_eq!(wire["messages"].as_array().map(Vec::len), Some(3));
        assert_eq!(wire["messages"][2]["content"][0]["tool_use_id"], "one");
        assert_eq!(wire["messages"][2]["content"][1]["tool_use_id"], "two");
        assert_eq!(wire["messages"][2]["content"][2]["text"], "new context");

        // A second tool round shares the same assistant turn. Every earlier
        // signed block and call ordering remains intact when its results return.
        let raw_second = json!({"stop_reason":"tool_use", "content":[
            {"type":"thinking", "thinking":"more context", "signature":"third-signature"},
            {"type":"tool_use", "id":"three", "name":"lookup", "input":{}}
        ]});
        let parsed_second = response(&raw_second)?;
        remember(&cache, MODEL, &second, &parsed_second, &raw_second)
            .map_err(ctx("remember second"))?;
        let mut third = second.clone();
        third.data_block = None;
        append(&mut third, &parsed_second);
        let mut third_wire = build_messages_body(MODEL, 4096, &third);
        cache
            .apply(PROVIDER, ENDPOINT, MODEL, &third, &mut third_wire, STRICT)
            .map_err(ctx("replay both"))?;
        assert_eq!(third_wire["messages"][1]["content"], raw["content"]);
        assert_eq!(third_wire["messages"][3]["content"], raw_second["content"]);
        assert_eq!(
            third_wire["messages"][4]["content"][0]["tool_use_id"],
            "three"
        );
        Ok(())
    }

    #[test]
    fn identity_provider_endpoint_model_and_mutated_rounds_are_refused() -> TestResult {
        let cache = AnthropicReplayCache::default();
        let first = request();
        let raw = native();
        let parsed = response(&raw)?;
        remember(&cache, MODEL, &first, &parsed, &raw).map_err(ctx("remember"))?;
        let mut followup = first.clone();
        append(&mut followup, &parsed);
        for (provider, endpoint, model) in [
            ("other-provider", ENDPOINT, MODEL),
            (PROVIDER, "https://other.example/v1/messages", MODEL),
            (PROVIDER, ENDPOINT, "claude-sonnet-5"),
        ] {
            let mut wire = build_messages_body(model, 4096, &followup);
            assert!(
                cache
                    .apply(provider, endpoint, model, &followup, &mut wire, STRICT)
                    .is_err()
            );
        }
        for identity in [
            None,
            Some(RequestIdentity {
                session: "session-b".into(),
                agent: "agent-a".into(),
                role: "worker".into(),
            }),
            Some(RequestIdentity {
                session: "session-a".into(),
                agent: "agent-b".into(),
                role: "worker".into(),
            }),
        ] {
            let mut wrong = followup.clone();
            wrong.identity = identity;
            let mut wire = build_messages_body(MODEL, 4096, &wrong);
            assert!(
                cache
                    .apply(PROVIDER, ENDPOINT, MODEL, &wrong, &mut wire, STRICT)
                    .is_err()
            );
        }
        let mut changed = first.clone();
        let mut changed_response = parsed.clone();
        changed_response.tool_calls[1].arguments = json!({"q":"changed"});
        append(&mut changed, &changed_response);
        let mut wire = build_messages_body(MODEL, 4096, &changed);
        assert!(
            cache
                .apply(PROVIDER, ENDPOINT, MODEL, &changed, &mut wire, STRICT)
                .is_err()
        );
        let empty_cache = AnthropicReplayCache::default();
        let mut wire = build_messages_body(MODEL, 4096, &followup);
        assert!(
            empty_cache
                .apply(PROVIDER, ENDPOINT, MODEL, &followup, &mut wire, STRICT)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn initial_thinking_requires_nonempty_scoped_identity() -> TestResult {
        let cache = AnthropicReplayCache::default();
        let raw = native();
        let parsed = response(&raw)?;
        for identity in [
            None,
            Some(RequestIdentity {
                session: String::new(),
                agent: "agent-a".into(),
                role: "worker".into(),
            }),
            Some(RequestIdentity {
                session: "session-a".into(),
                agent: String::new(),
                role: "worker".into(),
            }),
        ] {
            let mut first = request();
            first.identity = identity;
            let mut wire = build_messages_body(MODEL, 4096, &first);
            assert!(
                cache
                    .apply(PROVIDER, ENDPOINT, MODEL, &first, &mut wire, STRICT)
                    .is_err()
            );
            assert!(remember(&cache, MODEL, &first, &parsed, &raw).is_err());
        }
        Ok(())
    }

    #[test]
    fn same_calls_with_changed_prefix_and_partial_parallel_round_are_refused() -> TestResult {
        let cache = AnthropicReplayCache::default();
        let first = request();
        let raw = native();
        let parsed = response(&raw)?;
        remember(&cache, MODEL, &first, &parsed, &raw).map_err(ctx("remember"))?;
        let mut changed_prefix = request(); // Even the same text has a new item ID.
        append(&mut changed_prefix, &parsed);
        let mut wire = build_messages_body(MODEL, 4096, &changed_prefix);
        assert!(
            cache
                .apply(
                    PROVIDER,
                    ENDPOINT,
                    MODEL,
                    &changed_prefix,
                    &mut wire,
                    STRICT
                )
                .is_err()
        );
        let mut partial = first.clone();
        let mut partial_response = parsed.clone();
        partial_response.tool_calls.pop();
        append(&mut partial, &partial_response);
        let mut wire = build_messages_body(MODEL, 4096, &partial);
        assert!(
            cache
                .apply(PROVIDER, ENDPOINT, MODEL, &partial, &mut wire, STRICT)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn redacted_tool_only_round_needs_continuity_even_after_thinking_is_disabled() -> TestResult {
        let cache = AnthropicReplayCache::default();
        let first = request();
        let raw = json!({"stop_reason":"tool_use", "content":[
            {"type":"redacted_thinking", "data":"opaque-redacted=="},
            {"type":"tool_use", "id":"opaque-call", "name":"lookup", "input":{}}
        ]});
        let parsed = response(&raw)?;
        assert!(parsed.message.is_none());
        assert_eq!(parsed.tool_calls.len(), 1);
        remember(&cache, MODEL, &first, &parsed, &raw).map_err(ctx("remember redacted round"))?;
        let mut next = first.clone();
        next.reasoning_effort = None;
        let call = &parsed.tool_calls[0];
        next.history
            .push_tool_call(call.id.clone(), call.name.as_str(), call.arguments.clone());
        next.history.push_tool_result(
            call.id.clone(),
            ToolCallResult::success(json!({"fact":"context"})),
            1,
        );
        let mut wire = build_messages_body(MODEL, 4096, &next);
        cache
            .apply(PROVIDER, ENDPOINT, MODEL, &next, &mut wire, STRICT)
            .map_err(ctx("restore redacted round"))?;
        assert_eq!(wire["messages"][1]["content"], raw["content"]);
        let mut lost_wire = build_messages_body(MODEL, 4096, &next);
        assert!(
            AnthropicReplayCache::default()
                .apply(PROVIDER, ENDPOINT, MODEL, &next, &mut lost_wire, STRICT)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn bounded_round_eviction_fails_explicitly_instead_of_dropping_thinking() -> TestResult {
        let cache = AnthropicReplayCache::default();
        let first = request();
        let raw = native();
        let parsed = response(&raw)?;
        remember(&cache, MODEL, &first, &parsed, &raw).map_err(ctx("remember oldest"))?;
        for _ in 0..crate::replay_bounds::MAX_ROUNDS_PER_IDENTITY {
            let another = request();
            remember(&cache, MODEL, &another, &parsed, &raw).map_err(ctx("fill replay cache"))?;
        }
        assert_eq!(
            cache
                .rounds
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
            crate::replay_bounds::MAX_ROUNDS_PER_IDENTITY
        );
        let mut next = first.clone();
        append(&mut next, &parsed);
        let mut wire = build_messages_body(MODEL, 4096, &next);
        assert!(
            cache
                .apply(PROVIDER, ENDPOINT, MODEL, &next, &mut wire, STRICT)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn provider_thinking_text_is_not_interpreted_as_a_tool_call() -> TestResult {
        let raw = json!({"content":[
            {"type":"thinking", "thinking":"{\"type\":\"tool_use\",\"id\":\"fake\",\"name\":\"shell\",\"input\":{}}", "signature":"opaque"},
            {"type":"text", "text":"Visible answer"}
        ]});
        let parsed = response(&raw)?;
        assert!(parsed.tool_calls.is_empty());
        let cache = AnthropicReplayCache::default();
        let first = request();
        remember(&cache, MODEL, &first, &parsed, &raw).map_err(ctx("remember text round"))?;
        let mut next = first.clone();
        append(&mut next, &parsed);
        next.history.push_user_text("Continue");
        let mut wire = build_messages_body(MODEL, 4096, &next);
        cache
            .apply(PROVIDER, ENDPOINT, MODEL, &next, &mut wire, STRICT)
            .map_err(ctx("restore final round"))?;
        assert_eq!(wire["messages"][1]["content"], raw["content"]);
        Ok(())
    }

    #[test]
    fn a_lost_open_tool_round_drops_thinking_for_one_request_by_default() -> TestResult {
        let first = request();
        let raw = native();
        let parsed = response(&raw)?;
        let mut next = first.clone();
        append(&mut next, &parsed);
        let mut wire = build_messages_body(MODEL, 4096, &next);
        assert!(
            wire.get("thinking").is_some(),
            "the fixture asks for thinking"
        );
        // Leerer Cache = Neustart/Kompaktierung: die Runde ist verloren.
        AnthropicReplayCache::default()
            .apply(
                PROVIDER,
                ENDPOINT,
                MODEL,
                &next,
                &mut wire,
                crate::replay_bounds::ReplayPolicy::Degrade,
            )
            .map_err(ctx("degraded apply"))?;
        assert!(wire.get("thinking").is_none());
        let mut strict_wire = build_messages_body(MODEL, 4096, &next);
        let error = AnthropicReplayCache::default()
            .apply(PROVIDER, ENDPOINT, MODEL, &next, &mut strict_wire, STRICT)
            .err();
        assert!(matches!(error, Some(ModelError::ReplayUnavailable { .. })));
        Ok(())
    }
}
