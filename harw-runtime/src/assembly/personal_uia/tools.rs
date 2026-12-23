//! Tools of one foreground reply. The session keeps no tools and rejects tool
//! calls, so the whole exchange stays inside the model decorator: the session
//! sees one text response, and the transcript keeps no tool items.

use std::{sync::Arc, time::Instant};

use harw_core::{ModelError, ModelFuture, ModelRequest, ModelResponse, model::StopReason};
use harw_protocol::ToolCallResult;
use harw_tools::{ToolCall, ToolSpec};

/// Requests to the model for one reply, the first one included.
pub(super) const MAX_ROUNDS: usize = 4;
/// Calls that reach the authority for one reply.
const MAX_CALLS: usize = 2;

const NOT_OFFERED: &str = "This tool is not available in this conversation.";
const TOO_MANY: &str = "No more tool calls are allowed for this message.";
const UNKNOWN: &str = "The outcome is unknown. Do not ask again.";

/// The only per-turn tool list of a personal conversation. An empty list
/// leaves the turn without tools.
pub trait PersonalToolAuthority: Send + Sync {
    /// The complete reply if the owner's message confirms a prepared action.
    /// Read before anything else of a foreground model request, and then no
    /// model is asked. Can block. Acts at most once.
    fn confirmed(&self) -> Option<String> {
        None
    }

    /// Read once per foreground model request. Can block.
    fn offered(&self) -> Vec<ToolSpec>;

    /// Can block. Decides again from the current state. The caller never
    /// repeats a call by itself.
    fn call(&self, call: &ToolCall) -> ToolCallResult;

    /// Checks of everything that the calls of this turn returned. None while
    /// nothing needs one.
    fn guard(&self) -> Option<PersonalToolGuard> {
        None
    }

    /// Text of the host that the stored reply must show first. Read after the
    /// last call. Can block.
    fn notice(&self) -> Option<String> {
        None
    }
}

/// Two blocking checks whether the results of a turn may still be used.
#[derive(Clone)]
pub struct PersonalToolGuard {
    /// Runs around each later model call. It can take shared locks.
    pub current: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Runs directly before the reply is stored. The writer already holds the
    /// sender with its exact grant then, so this reads files only and must not
    /// ask the grant store again.
    pub commit: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// Answer one foreground request. `send` carries every admission check of the
/// turn and runs again for each round.
pub(super) async fn answer<'a>(
    authority: Arc<dyn PersonalToolAuthority>,
    mut request: ModelRequest,
    send: impl Fn(ModelRequest) -> ModelFuture<'a>,
) -> Result<ModelResponse, ModelError> {
    let source = Arc::clone(&authority);
    // After a panic something may have happened, so no model answers then.
    let confirmed = tokio::task::spawn_blocking(move || source.confirmed())
        .await
        .map_err(|_| ModelError::EmptyResponse)?;
    if let Some(text) = confirmed {
        return Ok(ModelResponse::text(text));
    }
    let source = Arc::clone(&authority);
    let offered = tokio::task::spawn_blocking(move || source.offered())
        .await
        .unwrap_or_default();
    if offered.is_empty() {
        return send(request).await;
    }
    request.tools.clone_from(&offered);

    let mut response = send(request.clone()).await?;
    if response.tool_calls.is_empty() {
        return Ok(response);
    }
    let mut texts = Vec::new();
    let mut calls = 0;
    let mut usage = response.usage.clone();
    for _ in 1..MAX_ROUNDS {
        if response.tool_calls.is_empty() || !complete(&response.stop) {
            break;
        }
        if let Some(text) = spoken(response.message.take()) {
            request.history.push_assistant_text(text.clone(), None);
            texts.push(text);
        }
        for call in std::mem::take(&mut response.tool_calls) {
            request.history.push_tool_call(
                call.id.clone(),
                call.name.as_str(),
                call.arguments.clone(),
            );
            let id = call.id.clone();
            let started = Instant::now();
            let result = if !offered.iter().any(|spec| spec.name() == call.name.as_str()) {
                ToolCallResult::error(NOT_OFFERED)
            } else if calls == MAX_CALLS {
                ToolCallResult::error(TOO_MANY)
            } else {
                calls += 1;
                let authority = Arc::clone(&authority);
                tokio::task::spawn_blocking(move || authority.call(&call))
                    .await
                    .unwrap_or_else(|_| ToolCallResult::error(UNKNOWN))
            };
            let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            request.history.push_tool_result(id, result, elapsed);
        }
        response = send(request.clone()).await?;
        usage.add(&response.usage);
    }

    // Calls of a cut-off reply or beyond the last round are never executed.
    let dropped = !response.tool_calls.is_empty();
    response.tool_calls.clear();
    texts.extend(spoken(response.message.take()));
    let notice = tokio::task::spawn_blocking(move || authority.notice())
        .await
        .map_err(|_| ModelError::EmptyResponse)?;
    // First, so that no text of the model can hide or enclose it.
    if let Some(notice) = notice.filter(|text| !text.trim().is_empty()) {
        texts.insert(0, notice);
    }
    if dropped && texts.is_empty() {
        return Err(ModelError::EmptyResponse);
    }
    if dropped && response.stop == StopReason::ToolUse {
        response.stop = StopReason::EndTurn;
    }
    response.message = (!texts.is_empty()).then(|| texts.join("\n\n"));
    response.usage = usage;
    response.reasoning = None;
    Ok(response)
}

fn spoken(message: Option<String>) -> Option<String> {
    message.filter(|text| !text.trim().is_empty())
}

/// Arguments of a cut-off reply can be incomplete.
fn complete(stop: &StopReason) -> bool {
    !matches!(
        stop,
        StopReason::MaxTokens
            | StopReason::StreamInterrupted
            | StopReason::StreamTransportInterrupted
            | StopReason::IncompleteUnknown
            | StopReason::ContextWindowExceeded
            | StopReason::ContentFilter
            | StopReason::Refusal { .. }
    )
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{Mutex, PoisonError},
    };

    use harw_core::ConversationHistory;
    use harw_protocol::TurnItem;
    use harw_tools::{FunctionToolSpec, ToolName, schema_helpers::strict_object_schema};
    use harw_types::{TokenUsage, ToolCallId};
    use serde_json::json;

    use super::*;

    const OFFERED: &str = "peer_review_0123456789ab";

    #[derive(Default)]
    struct Fixture {
        empty: bool,
        confirmed: Option<&'static str>,
        notice: Option<&'static str>,
        called: Mutex<Vec<serde_json::Value>>,
    }

    /// An authority with nothing but the required methods.
    struct Plain;

    impl PersonalToolAuthority for Plain {
        fn offered(&self) -> Vec<ToolSpec> {
            Vec::new()
        }

        fn call(&self, _: &ToolCall) -> ToolCallResult {
            ToolCallResult::error(NOT_OFFERED)
        }
    }

    impl PersonalToolAuthority for Fixture {
        fn offered(&self) -> Vec<ToolSpec> {
            if self.empty {
                return Vec::new();
            }
            vec![ToolSpec::Function(FunctionToolSpec {
                name: ToolName::new(OFFERED),
                description: "Fixture".to_owned(),
                parameters: strict_object_schema(Default::default(), &[]),
                strict: true,
            })]
        }

        fn call(&self, call: &ToolCall) -> ToolCallResult {
            self.called
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(call.arguments.clone());
            ToolCallResult::success(json!({"state": "started"}))
        }

        fn confirmed(&self) -> Option<String> {
            self.confirmed.map(str::to_owned)
        }

        fn notice(&self) -> Option<String> {
            self.notice.map(str::to_owned)
        }
    }

    fn request() -> ModelRequest {
        let mut history = ConversationHistory::new();
        history.push_assistant_text("Earlier", None);
        ModelRequest::new(
            harw_extension_api::types::LoadedInstructions::default(),
            Vec::new(),
            history,
            Vec::new(),
        )
    }

    fn call(name: &str, number: u64) -> ToolCall {
        ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new(name),
            arguments: json!({"number": number}),
        }
    }

    fn reply(text: Option<&str>, tool_calls: Vec<ToolCall>) -> ModelResponse {
        ModelResponse {
            message: text.map(str::to_owned),
            stop: if tool_calls.is_empty() {
                StopReason::EndTurn
            } else {
                StopReason::ToolUse
            },
            tool_calls,
            usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 1,
                ..TokenUsage::default()
            },
            reasoning: None,
        }
    }

    async fn run(
        authority: &Arc<Fixture>,
        request: ModelRequest,
        replies: Vec<ModelResponse>,
    ) -> (Result<ModelResponse, ModelError>, Vec<ModelRequest>) {
        let replies = Mutex::new(VecDeque::from(replies));
        let sent = Mutex::new(Vec::new());
        let source: Arc<dyn PersonalToolAuthority> = authority.clone();
        let result = answer(source, request, |request| {
            sent.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request);
            let next = replies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
                .ok_or(ModelError::EmptyResponse);
            Box::pin(async move { next })
        })
        .await;
        (
            result,
            sent.into_inner().unwrap_or_else(PoisonError::into_inner),
        )
    }

    fn shown(request: &ModelRequest) -> String {
        format!("{:?}", request.history.items())
    }

    fn called(authority: &Fixture) -> usize {
        authority
            .called
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    #[tokio::test]
    async fn without_an_offer_the_request_is_sent_unchanged() -> Result<(), ModelError> {
        let authority = Arc::new(Fixture {
            empty: true,
            ..Fixture::default()
        });
        let request = request();
        let (result, sent) =
            run(&authority, request.clone(), vec![reply(Some("Hi"), vec![])]).await;
        assert_eq!(result?.message.as_deref(), Some("Hi"));
        assert_eq!(sent.len(), 1);
        assert!(sent[0].tools.is_empty());
        assert_eq!(shown(&sent[0]), shown(&request));
        assert_eq!(called(&authority), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_confirmation_is_the_whole_reply_and_asks_no_model() -> Result<(), ModelError> {
        for empty in [true, false] {
            let authority = Arc::new(Fixture {
                empty,
                confirmed: Some("Done."),
                notice: Some("Never shown"),
                ..Fixture::default()
            });
            let (result, sent) =
                run(&authority, request(), vec![reply(Some("Model"), vec![])]).await;
            let response = result?;
            assert_eq!(response.message.as_deref(), Some("Done."));
            assert_eq!(response.stop, StopReason::EndTurn);
            assert!(response.tool_calls.is_empty());
            assert_eq!((sent.len(), called(&authority)), (0, 0));
        }
        assert!(Plain.confirmed().is_none() && Plain.notice().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn the_text_of_the_host_comes_first() -> Result<(), ModelError> {
        let authority = Arc::new(Fixture {
            notice: Some("Answer exactly"),
            ..Fixture::default()
        });
        let replies = |last| {
            vec![
                reply(Some("I prepare. ```"), vec![call(OFFERED, 1)]),
                reply(last, vec![]),
            ]
        };
        let (result, _) = run(&authority, request(), replies(Some("Please look."))).await;
        assert_eq!(
            result?.message.as_deref(),
            Some("Answer exactly\n\nI prepare. ```\n\nPlease look.")
        );
        // Also if the model says nothing, or never stops to call.
        let silent = vec![reply(None, vec![call(OFFERED, 1)]), reply(None, vec![])];
        let (result, _) = run(&authority, request(), silent).await;
        assert_eq!(result?.message.as_deref(), Some("Answer exactly"));
        let endless = (0..10)
            .map(|number| reply(None, vec![call(OFFERED, number)]))
            .collect();
        let (result, _) = run(&authority, request(), endless).await;
        assert_eq!(result?.message.as_deref(), Some("Answer exactly"));

        // A reply that never comes leaves an error, as without the text.
        let (result, _) = run(
            &authority,
            request(),
            vec![reply(None, vec![call(OFFERED, 1)])],
        )
        .await;
        assert!(result.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn one_call_and_the_text_after_it_become_one_reply() -> Result<(), ModelError> {
        let authority = Arc::new(Fixture::default());
        let request = request();
        let (result, sent) = run(
            &authority,
            request.clone(),
            vec![
                reply(Some("I ask."), vec![call(OFFERED, 1)]),
                reply(Some("It runs."), vec![]),
            ],
        )
        .await;
        let response = result?;
        assert_eq!(response.message.as_deref(), Some("I ask.\n\nIt runs."));
        assert!(response.tool_calls.is_empty());
        assert_eq!(response.stop, StopReason::EndTurn);
        assert_eq!(
            (response.usage.input_tokens, response.usage.output_tokens),
            (20, 2)
        );
        assert_eq!(called(&authority), 1);
        assert_eq!(sent.len(), 2);
        assert!(sent.iter().all(|request| request.tools.len() == 1));
        // The tool items exist only in the second outgoing request.
        assert_eq!(shown(&sent[0]), shown(&request));
        assert_eq!(request.history.items().len(), 1);
        assert!(matches!(
            sent[1].history.items(),
            [_, TurnItem::AssistantMessage(_), TurnItem::ToolCall(_), TurnItem::ToolResult(result)]
                if result.result.is_success()
                    && result.trust == harw_protocol::items::ResultTrust::Untrusted
        ));
        Ok(())
    }

    #[tokio::test]
    async fn unknown_names_and_a_third_call_never_reach_the_authority() -> Result<(), ModelError> {
        let authority = Arc::new(Fixture::default());
        let (result, sent) = run(
            &authority,
            request(),
            vec![
                reply(
                    None,
                    vec![
                        call("shell.exec", 0),
                        call(OFFERED, 1),
                        call(OFFERED, 2),
                        call(OFFERED, 3),
                    ],
                ),
                reply(Some("Done"), vec![]),
            ],
        )
        .await;
        assert_eq!(result?.message.as_deref(), Some("Done"));
        assert_eq!(called(&authority), 2);
        let results: Vec<_> = sent[1]
            .history
            .items()
            .iter()
            .filter_map(|item| match item {
                TurnItem::ToolResult(result) => Some(result.result.is_success()),
                _ => None,
            })
            .collect();
        assert_eq!(results, [false, true, true, false]);
        Ok(())
    }

    #[tokio::test]
    async fn endless_calls_stop_at_the_last_round() -> Result<(), ModelError> {
        let authority = Arc::new(Fixture::default());
        let endless = |text| {
            (0..10)
                .map(|number| reply(text, vec![call(OFFERED, number)]))
                .collect()
        };
        let (result, sent) = run(&authority, request(), endless(None)).await;
        assert!(matches!(result, Err(ModelError::EmptyResponse)));
        assert_eq!((sent.len(), called(&authority)), (MAX_ROUNDS, MAX_CALLS));

        let (result, sent) = run(&authority, request(), endless(Some("More"))).await;
        let response = result?;
        assert_eq!(sent.len(), MAX_ROUNDS);
        assert!(response.tool_calls.is_empty());
        assert_eq!(response.stop, StopReason::EndTurn);
        assert_eq!(response.usage.output_tokens, 4);
        Ok(())
    }

    #[tokio::test]
    async fn a_cut_off_call_is_never_executed() -> Result<(), ModelError> {
        let authority = Arc::new(Fixture::default());
        let cut = ModelResponse {
            stop: StopReason::MaxTokens,
            ..reply(Some("Part"), vec![call(OFFERED, 1)])
        };
        let (result, sent) = run(&authority, request(), vec![cut]).await;
        let response = result?;
        assert_eq!(response.stop, StopReason::MaxTokens);
        assert!(response.tool_calls.is_empty());
        assert_eq!((sent.len(), called(&authority)), (1, 0));
        Ok(())
    }
}
