use super::*;
use crate::stream::ModelStreamEvent;

struct Interrupt {
    reason: Option<CancelReason>,
    provider_returns: bool,
}

impl ModelProvider for Interrupt {
    fn respond<'a>(&'a self, request: ModelRequest) -> crate::model::ModelFuture<'a> {
        Box::pin(async move {
            if let Some(stream) = request.stream {
                stream.emit(ModelStreamEvent::ReasoningDelta("hidden trace".into()));
                stream.emit(ModelStreamEvent::TextDelta("visible ".into()));
                stream.emit(ModelStreamEvent::TextDelta("prefix".into()));
            }
            if let (Some(token), Some(reason)) = (request.cancel, self.reason) {
                token.cancel(reason);
            }
            if !self.provider_returns {
                std::future::pending::<()>().await;
            }
            Err(crate::model::ModelError::Cancelled)
        })
    }
}

#[tokio::test]
async fn explicit_stop_keeps_visible_text_before_the_notice_and_abort() -> TestResult {
    for provider_returns in [false, true] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut session = make_session(
            StubToolProvider::with_names(&[]),
            SessionActivation::new(ToolProfile::Full),
        )
        .with_turn_event_sink(tx);
        let store = crate::state_store::InMemoryStateStore::new();
        let model = Interrupt {
            reason: Some(CancelReason::User),
            provider_returns,
        };
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            run_turn(&mut session, &model, &store, TurnInput::user("first")),
        )
        .await
        .map_err(ctx("cancel in progress"))?
        .map_err(ctx("stop the model"))?;
        assert!(matches!(outcome, TurnOutcome::Cancelled { reason: CancelReason::User }));
        let mut saved = store.load_history(session.id()).await.map_err(ctx("reload"))?;
        let [.., TurnItem::AssistantMessage(partial), TurnItem::Error(notice)] = saved.items() else {
            return Err(TestError::Missing("partial answer and stop marker"));
        };
        assert_eq!(notice.message, crate::history::CANCELLED_TURN_NOTICE);
        let events = drain_turn_events(&mut rx);
        let published: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                TurnEvent::ItemAdded { item: TurnItem::AssistantMessage(item), .. }
                    if item.id == partial.id => Some("partial"),
                TurnEvent::ItemAdded { item: TurnItem::Error(item), .. }
                    if item.id == notice.id => Some("notice"),
                TurnEvent::TurnAborted { .. } => Some("abort"),
                _ => None,
            })
            .collect();
        assert_eq!(published, ["partial", "notice", "abort"]);
        saved.push_user_text("next");
        let messages = saved.to_model_messages();
        assert!(matches!(
            messages.as_slice(),
            [
                ..,
                crate::ModelMessage::Assistant { text },
                crate::ModelMessage::User { text: marker, .. },
                crate::ModelMessage::User { text: next, .. },
            ] if text == "visible prefix"
                && marker == crate::history::CANCELLED_TURN_MODEL_TEXT
                && next == "next"
        ));
        assert!(!saved.items().iter().any(|item| matches!(item, TurnItem::Reasoning(_))));
    }
    Ok(())
}

#[tokio::test]
async fn provider_or_budget_stop_is_not_user_consent_to_save_a_partial() -> TestResult {
    for reason in [None, Some(CancelReason::Budget)] {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut session = make_session(
            StubToolProvider::with_names(&[]),
            SessionActivation::new(ToolProfile::Full),
        )
        .with_turn_event_sink(tx);
        let store = crate::state_store::InMemoryStateStore::new();
        let model = Interrupt { reason, provider_returns: true };
        run_turn(&mut session, &model, &store, TurnInput::user("first"))
            .await
            .map_err(ctx("stop"))?;
        let saved = store.load_history(session.id()).await.map_err(ctx("reload"))?;
        assert!(!saved.items().iter().any(|item| match item {
            TurnItem::AssistantMessage(_) => true,
            TurnItem::Error(item) => item.message == crate::history::CANCELLED_TURN_NOTICE,
            _ => false,
        }));
    }
    Ok(())
}
