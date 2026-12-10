use harw_protocol::items::BackgroundResultItem;
use harw_types::background_result::BackgroundResult;

use super::*;

const MAX_PENDING_RESULTS_PER_DELIVERY: usize = 16;

/// Commit each row before acknowledging its exact producer ID. A repeat of
/// a committed record is a read of the original evidence. Changed content
/// with an equal ID is refused and remains unacknowledged.
pub(super) async fn persist_background_results(
    session: &mut AgentSession,
    store: &dyn StateStore,
    supplied: Vec<BackgroundResult>,
) -> CoreResult<bool> {
    let spawner = session.registry().spawner().cloned();
    let pending = spawner.as_ref().map_or_else(Vec::new, |spawner| {
        spawner.pending_background_notices(session.id())
    });
    if pending.is_empty() && supplied.is_empty() {
        return Ok(false);
    }
    let turn = session.current_turn().cloned().ok_or_else(|| {
        CoreError::TurnRejected("background delivery requires an active turn".to_owned())
    })?;
    let mut delivered = false;
    // The spawner retains its undelivered rows for later polls. The caller
    // transfers the full supplied batch here and cannot recover skipped rows.
    for (result, from_spawner) in pending
        .into_iter()
        .take(MAX_PENDING_RESULTS_PER_DELIVERY)
        .map(|row| (row, true))
        .chain(supplied.into_iter().map(|row| (row, false)))
    {
        if !result.valid_for(session.id()) {
            continue;
        }
        let id = result.id().clone();
        if let Some(existing) = session.history().items().iter().find(|row| row.id() == &id) {
            if !matches!(existing, TurnItem::BackgroundResult(original) if original.result == result)
            {
                return Err(CoreError::TurnRejected(
                    "background result identity conflict".to_owned(),
                ));
            }
            if harw_protocol::e2ee::child_info::is_sealed_child_info_id(&id) {
                // Memory can retain an item observed after an ambiguous append.
                // Acknowledgment still requires durable recipient evidence.
                store
                    .save_background_result(session.id(), existing)
                    .await
                    .map_err(|error| state_store_error(error, "background result persistence"))?;
            }
        } else {
            let item = TurnItem::BackgroundResult(BackgroundResultItem {
                turn: turn.clone(),
                result,
            });
            match store.save_background_result(session.id(), &item).await {
                Ok(true) => {
                    session.history_mut().push(item.clone());
                    emit(
                        session,
                        TurnEvent::ItemAdded {
                            turn_id: turn.clone(),
                            item,
                        },
                    );
                    delivered = true;
                }
                Ok(false) => {}
                Err(error) => {
                    // A failed append can be an ambiguous acknowledgement. Keep
                    // the producer record pending and reconcile any verified
                    // exact row before a later admitted retry.
                    if let Ok(previous) = store.load_history(session.id()).await
                        && let Some(recorded) = previous.items().iter().find(|row| row.id() == &id)
                        && matches!((recorded, &item),
                            (TurnItem::BackgroundResult(original), TurnItem::BackgroundResult(attempt))
                                if original.result == attempt.result)
                    {
                        session.history_mut().push(recorded.clone());
                    }
                    return Err(state_store_error(error, "background result persistence"));
                }
            }
        }
        if from_spawner && let Some(spawner) = spawner.as_ref() {
            spawner.acknowledge_background_notices(session.id(), std::slice::from_ref(&id));
        }
    }
    Ok(delivered)
}

#[cfg(test)]
mod tests {
    use harw_authority::SandboxSpec;
    use harw_catalog::AgentSuggestions;
    use harw_extension_api::{AgentSpawner, ExtensionRegistryBuilder, SpawnFuture, SpawnInput};
    use harw_types::{AgentRole, ItemId, SessionId, background_result::BackgroundSource};

    use super::*;
    use crate::{TranscriptStateStore, model::EchoModelProvider};

    #[derive(Default)]
    struct PendingResults(Mutex<Vec<BackgroundResult>>);

    impl AgentSpawner for PendingResults {
        fn spawn_child<'a>(
            &'a self,
            _: &'a str,
            _: SpawnInput,
            _: SandboxSpec,
            _: Option<AgentSuggestions>,
        ) -> SpawnFuture<'a> {
            Box::pin(async { Err(harw_extension_api::AgentSpawnError::new("unused")) })
        }

        fn pending_background_notices(&self, parent: &SessionId) -> Vec<BackgroundResult> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|record| record.recipient() == parent)
                .cloned()
                .collect()
        }

        fn acknowledge_background_notices(&self, parent: &SessionId, ids: &[ItemId]) {
            self.0
                .lock()
                .unwrap()
                .retain(|record| record.recipient() != parent || !ids.contains(record.id()));
        }
    }

    #[tokio::test]
    async fn pending_results_cannot_displace_explicit_results_from_durable_history() {
        for supplied_count in [1, 17] {
            let spawner = Arc::new(PendingResults::default());
            let (send, _events) = tokio::sync::mpsc::unbounded_channel();
            let registry = ExtensionRegistryBuilder::default()
                .spawner(spawner.clone())
                .build();
            let mut session = AgentSession::new(AgentRole::Assistant, None, registry, send);
            let session_id = session.id().clone();

            let make_pending = |parent, body| {
                BackgroundResult::capture(
                    parent,
                    BackgroundSource::ChildCompletion {
                        child: SessionId::new(),
                        handoff: None,
                    },
                    body,
                )
                .unwrap()
            };
            let pending: Vec<_> = (0..16)
                .map(|index| make_pending(session_id.clone(), format!("pending {index}")))
                .collect();
            let foreign = make_pending(SessionId::new(), "other recipient".into());
            spawner.0.lock().unwrap().extend(pending.iter().cloned());
            spawner.0.lock().unwrap().push(foreign.clone());
            let supplied: Vec<_> = (0..supplied_count)
                .map(|index| {
                    let request = ItemId::new();
                    BackgroundResult::capture_with_id(
                        request.clone(),
                        session_id.clone(),
                        BackgroundSource::OperatorShell { request },
                        format!("explicit result {index}"),
                    )
                    .unwrap()
                })
                .collect();

            let temporary = tempfile::tempdir().unwrap();
            let open = || {
                TranscriptStateStore::new(
                    harw_session_store::TranscriptStore::new(temporary.path()),
                    |id| harw_types::ThreadRef::from_str(id.as_str()),
                )
            };
            let mut input = TurnInput::user("real prompt");
            input.background_results.clone_from(&supplied);
            let outcome = run_turn(&mut session, &EchoModelProvider::new("ok"), &open(), input)
                .await
                .unwrap();
            assert!(matches!(outcome, TurnOutcome::Completed));
            let durable = open().load_history(&session_id).await.unwrap();
            let actual: Vec<_> = durable
                .items()
                .iter()
                .filter_map(|row| match row {
                    TurnItem::BackgroundResult(item) => Some(item.result.clone()),
                    _ => None,
                })
                .collect();
            let expected: Vec<_> = pending.into_iter().chain(supplied).collect();
            assert_eq!(actual, expected, "explicit result count {supplied_count}");
            assert_eq!(*spawner.0.lock().unwrap(), vec![foreign]);
        }
    }

    #[tokio::test]
    async fn canonical_turn_persists_only_the_original_recipient_and_one_result_id() {
        let (send, _events) = tokio::sync::mpsc::unbounded_channel();
        let mut session = AgentSession::new(
            AgentRole::Assistant,
            None,
            ExtensionRegistryBuilder::default().build(),
            send,
        );
        let make = |recipient| {
            BackgroundResult::capture(
                recipient,
                BackgroundSource::ChildCompletion {
                    child: SessionId::new(),
                    handoff: None,
                },
                "untrusted child report".into(),
            )
            .unwrap()
        };
        let own = make(session.id().clone());
        let foreign = make(SessionId::new());
        let temporary = tempfile::tempdir().unwrap();
        let open = || {
            TranscriptStateStore::new(
                harw_session_store::TranscriptStore::new(temporary.path()),
                |id| harw_types::ThreadRef::from_str(id.as_str()),
            )
        };
        let store = open();
        let model = EchoModelProvider::new("ok");
        let mut input = TurnInput::user("[Nachricht von Nutzer] literal");
        input.background_results = vec![own.clone(), foreign];
        run_turn(&mut session, &model, &store, input).await.unwrap();

        let mut retry = TurnInput::default();
        retry.background_only = true;
        retry.background_results.push(own.clone());
        run_turn(&mut session, &model, &store, retry).await.unwrap();

        let durable = open().load_history(session.id()).await.unwrap();
        let rows: Vec<_> = durable
            .items()
            .iter()
            .filter_map(|row| match row {
                TurnItem::BackgroundResult(item) => Some(item),
                _ => None,
            })
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].result, own);
        assert!(durable.items().iter().any(|row| matches!(row, TurnItem::UserMessage(message)
            if matches!(message.content.as_slice(), [ContentPart::Text { text }] if text == "[Nachricht von Nutzer] literal")
        )));
    }
}

#[cfg(test)]
mod ambiguous_append {
    use std::sync::atomic::{AtomicBool, Ordering};

    use harw_extension_api::{ExtFuture, ExtensionRegistryBuilder};
    use harw_types::{AgentRole, SessionId, background_result::BackgroundSource};

    use super::*;
    use crate::state_store::StateStoreResult;
    use crate::{ConversationHistory, InMemoryStateStore, model::EchoModelProvider};

    struct LostAcknowledgement {
        store: InMemoryStateStore,
        lose_next_notice: AtomicBool,
    }

    impl StateStore for LostAcknowledgement {
        fn save_turn<'a>(
            &'a self,
            session: &'a SessionId,
            item: &'a TurnItem,
        ) -> ExtFuture<'a, StateStoreResult<()>> {
            Box::pin(async move {
                self.store.save_turn(session, item).await?;
                if matches!(item, TurnItem::BackgroundResult(_))
                    && self.lose_next_notice.swap(false, Ordering::SeqCst)
                {
                    return Err(StateStoreError::PoisonedMutex {
                        operation: "test lost result acknowledgement",
                    });
                }
                Ok(())
            })
        }

        fn load_history<'a>(
            &'a self,
            session: &'a SessionId,
        ) -> ExtFuture<'a, StateStoreResult<ConversationHistory>> {
            self.store.load_history(session)
        }
    }

    #[tokio::test]
    async fn expired_child_question_replays_exactly_after_lost_persistence_ack() {
        let (send, _events) = tokio::sync::mpsc::unbounded_channel();
        let spawner = Arc::new(crate::ManagedAgentSpawner::new(
            Arc::new(Mutex::new(crate::SessionManager::new(send.clone()))),
            crate::ChildLimits::conservative(),
        ));
        let registry = ExtensionRegistryBuilder::default()
            .spawner(spawner.clone())
            .build();
        let mut session = AgentSession::new(AgentRole::Assistant, None, registry, send);
        let parent = session.id().clone();
        let child = SessionId::new();
        let comms = spawner.child_comms();
        comms.open_journal(&child, &parent, "executor", None);
        let (question_id, reply) = comms
            .ask_parent(&child, &parent, "executor", "Original question?")
            .unwrap();
        let original = comms.pending_results(&parent).pop().unwrap();
        assert!(comms.has_pending_question(&child));

        let store = LostAcknowledgement {
            store: InMemoryStateStore::new(),
            lose_next_notice: AtomicBool::new(true),
        };
        let model = EchoModelProvider::new("an unexpected second model turn");
        assert!(
            run_turn(
                &mut session,
                &model,
                &store,
                TurnInput::user("only real prompt"),
            )
            .await
            .is_err()
        );
        assert_eq!(comms.pending_results(&parent), vec![original.clone()]);
        comms.drop_question(&child, question_id);
        comms.close_journal(&child);
        assert!(reply.await.is_err());
        assert!(!comms.has_pending_question(&child));
        assert!(comms.parent_message_is_stale(&comms.peek_parent_messages(&parent)[0]));

        session.recover().unwrap();
        let outcome = run_turn(
            &mut session,
            &model,
            &store,
            TurnInput {
                background_only: true,
                ..TurnInput::default()
            },
        )
        .await
        .unwrap();
        assert!(matches!(outcome, TurnOutcome::Completed));
        assert!(comms.pending_results(&parent).is_empty());
        assert!(!comms.has_pending_question(&child));
        let durable = store.load_history(&parent).await.unwrap();
        assert!(matches!(
            durable.items(),
            [TurnItem::UserMessage(_), TurnItem::BackgroundResult(item)] if item.result == original
        ));
    }

    #[tokio::test]
    async fn ambiguous_append_is_reconciled_without_a_second_result_or_model_turn() {
        let (send, _events) = tokio::sync::mpsc::unbounded_channel();
        let mut session = AgentSession::new(
            AgentRole::Assistant,
            None,
            ExtensionRegistryBuilder::default().build(),
            send,
        );
        let notice = BackgroundResult::capture(
            session.id().clone(),
            BackgroundSource::ChildCompletion {
                child: SessionId::new(),
                handoff: None,
            },
            "first result".to_owned(),
        )
        .unwrap();
        let store = LostAcknowledgement {
            store: InMemoryStateStore::new(),
            lose_next_notice: AtomicBool::new(true),
        };
        let model = EchoModelProvider::new("ok");
        let mut first = TurnInput::user("only real prompt");
        first.background_results = vec![notice.clone()];
        assert!(run_turn(&mut session, &model, &store, first).await.is_err());
        session.recover().unwrap();
        let retry = TurnInput {
            background_only: true,
            background_results: vec![notice],
            ..TurnInput::default()
        };
        run_turn(&mut session, &model, &store, retry).await.unwrap();
        let history = store.load_history(session.id()).await.unwrap();
        assert_eq!(history.len(), 2);
        assert!(matches!(
            history.items(),
            [TurnItem::UserMessage(_), TurnItem::BackgroundResult(_)]
        ));
    }
}
