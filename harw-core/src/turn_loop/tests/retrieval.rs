use super::*;
use harw_context::{ContextBudgetSpec, ContextCeiling, SectionName, TrustClass};
use harw_context_ledger::{LedgerKind, MemoryLedger};
use harw_extension_api::contributors::{
    ContextOutput, ContextProvider, ContextRead, ContextReadRequest, ContextSourceRevision,
};
use harw_extension_api::{ContextFragment, ExtFuture};
use harw_types::{ContentDigest, ModelId, ProviderId};

const LABEL: &str = "test.pure_context";
const BODY: &str = "PURE_CONTEXT_PROJECTION_MARKER";

#[derive(Default)]
struct VersionedContext {
    reads: AtomicUsize,
    probes: AtomicUsize,
    revoked: AtomicBool,
    revoke_at_probe: AtomicUsize,
    cancel_at_probe: Mutex<Option<(usize, crate::cancel::CancelToken)>>,
    generation: AtomicUsize,
    /// Probe numbers at which the source changes to a new generation.
    change_at_probes: Vec<usize>,
    across_turns: bool,
    observe: bool,
    padding: usize,
    observations: Mutex<Vec<(ContentDigest, Vec<ContextOutput>)>>,
    starts: Mutex<Vec<(TurnId, harw_types::ItemId)>>,
    response_rounds: Mutex<Vec<harw_types::ItemId>>,
    block_read: AtomicBool,
    started: tokio::sync::Notify,
}

impl VersionedContext {
    fn revision(&self) -> ContextSourceRevision {
        if self.revoked.load(Ordering::SeqCst) {
            ContextSourceRevision::Unavailable
        } else {
            let generation = self.generation.load(Ordering::SeqCst);
            ContextSourceRevision::Current(ContentDigest::of(&generation.to_le_bytes()))
        }
    }
}

impl ContextProvider for VersionedContext {
    fn contribute<'a>(&'a self, _: &'a TurnInputContext) -> ExtFuture<'a, Vec<ContextFragment>> {
        Box::pin(async { Vec::new() })
    }

    fn context_outputs(&self) -> Option<&'static [ContextOutput]> {
        const OUTPUTS: &[ContextOutput] = &[ContextOutput::legacy(LABEL)];
        Some(OUTPUTS)
    }

    fn context_revision(&self, _: &ContextReadRequest<'_>) -> ContextSourceRevision {
        let probes = self.probes.fetch_add(1, Ordering::SeqCst) + 1;
        if probes == self.revoke_at_probe.load(Ordering::SeqCst) {
            self.revoked.store(true, Ordering::SeqCst);
        }
        if self.change_at_probes.contains(&probes) {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        {
            let cancel_at_probe = self
                .cancel_at_probe
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((at, token)) = cancel_at_probe.as_ref()
                && *at == probes
            {
                token.cancel(crate::cancel::CancelReason::User);
            }
        }
        self.revision()
    }

    fn context_reusable_across_turns(&self) -> bool {
        self.across_turns
    }

    fn observes_context_response(&self) -> bool {
        self.observe
    }

    fn begin_context_response(
        &self, _: &SessionId, turn: &TurnId, round: &harw_types::ItemId,
    ) {
        self.starts.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((turn.clone(), round.clone()));
    }

    fn observe_context_response(
        &self, _: &ContextReadRequest<'_>, round: &harw_types::ItemId, revision: ContentDigest,
        admitted: &[ContextOutput],
    ) {
        self.response_rounds.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(round.clone());
        self.observations.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((revision, admitted.to_vec()));
    }

    fn read_context<'a>(
        &'a self,
        request: &'a ContextReadRequest<'a>,
    ) -> ExtFuture<'a, ContextRead> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let revision = self.revision();
            if self.block_read.load(Ordering::SeqCst) {
                self.started.notify_one();
                std::future::pending::<()>().await;
            }
            let fragment = request.wants(LABEL).then(|| ContextFragment {
                label: LABEL.to_owned(),
                content: format!(
                    "{BODY} generation={}{}",
                    self.generation.load(Ordering::SeqCst), "x".repeat(self.padding)
                ),
            });
            ContextRead::from_v1(fragment, revision)
        })
    }
}

fn session_with_source(source: Arc<VersionedContext>, id: SessionId) -> TestResult<AgentSession> {
    let mut spawn = test_spawn_context()?;
    spawn.ceiling = Some(ContextCeiling {
        sections: [SectionName::try_new(
            harw_context::ceiling::LEGACY_V1_SECTION,
        )?]
        .into(),
        max_trust: TrustClass::Data,
        budget: ContextBudgetSpec {
            total: harw_lens_types::BudgetSpec { total: 1024 },
            per_section: Default::default(),
        },
    });
    let (events, _) = mpsc::unbounded_channel();
    let registry = ExtensionRegistryBuilder::default()
        .context_provider(source)
        .map_err(ctx("register versioned context"))?
        .build();
    Ok(
        AgentSession::new_with_id(id, AgentRole::Assistant, None, registry, events)
            .with_spawn_context(spawn)
            .with_context_cache_provenance(
                std::path::PathBuf::from("trusted-profile"),
                Some(ProviderId::from("fixture-provider")),
                Some(ModelId::from("fixture-model")),
            ),
    )
}

#[derive(Default)]
struct ContextWire(Mutex<Vec<Option<String>>>);

#[tokio::test]
async fn explorer_rechecks_the_model_context_after_an_approval_pause() -> TestResult {
    let source = Arc::new(VersionedContext::default());
    let template = session_with_source(source.clone(), SessionId::new())?;
    let spawn = template.spawn_context().cloned().ok_or(TestError::Missing("fixture scope"))?;
    let id = ToolCallId::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(CountingApproval::new(vec![(
        id.clone(), ApprovalDecision::AskUser(harw_types::ItemId::new()),
    )]));
    let registry = ExtensionRegistryBuilder::default()
        .tool_provider(StubParallelProvider::instant(&["explore.projects"], calls.clone()))
        .approval_handler(handler.clone())
        .context_provider(source.clone()).map_err(ctx("versioned Explorer source"))?
        .build();
    let (events, _) = mpsc::unbounded_channel();
    let mut session = AgentSession::new(AgentRole::Assistant, None, registry, events)
        .with_spawn_context(spawn)
        .with_tool_permission_check(|_, _| harw_tools::discovery::Gate::CheckAtDispatch)
        .with_explorer_check(super::explorer::projects);
    let store = crate::state_store::InMemoryStateStore::new();
    let model = ScriptedModel::new(vec![
        response_with(vec![ToolCall {
            id: id.clone(), name: ToolName::new("explore.projects"), arguments: serde_json::json!({}),
        }]),
        crate::model::ModelResponse::text("done"),
    ]);
    let outcome = run_turn(&mut session, &model, &store, TurnInput::user("projects"))
        .await.map_err(ctx("Explorer approval"))?;
    assert!(matches!(outcome, TurnOutcome::AwaitingApproval { .. }));
    source.generation.fetch_add(1, Ordering::SeqCst);
    let actor = ApprovalActor::Operator { id: "test-operator".to_owned() };
    resume_after_approval(&mut session, &model, &store, actor, ApprovalResolution::Approve)
        .await.map_err(ctx("stale Explorer source"))?;
    assert_eq!(handler.total_reviews(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(error_of(&error_results(&session), &id)
        .is_some_and(|message| message.contains(explorer_preflight::REFUSAL)));
    Ok(())
}

impl ModelProvider for ContextWire {
    fn respond<'a>(&'a self, request: ModelRequest) -> crate::model::ModelFuture<'a> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request.data_block);
        Box::pin(async { Ok(crate::model::ModelResponse::text("answer")) })
    }
}

#[tokio::test]
async fn response_round_starts_when_source_is_disabled_and_no_old_user_text_is_replayed() -> TestResult {
    #[derive(Default)]
    struct Texts(Mutex<Vec<(bool, String)>>);
    impl crate::capture::ToolOutcomeObserver for Texts {
        fn on_tool_outcome(&self, _: &SessionId, _: &crate::capture::ToolOutcome<'_>) {}
        fn on_user_message(&self, _: &SessionId, text: &str) {
            self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((true, text.into()));
        }
        fn on_assistant_message(&self, _: &SessionId, text: &str) {
            self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((false, text.into()));
        }
    }
    let source = Arc::new(VersionedContext { observe: true, ..Default::default() });
    let text = Arc::new(Texts::default());
    let mut session = session_with_source(source.clone(), SessionId::new())?
        .with_tool_outcome_observer(Some(text.clone()));
    let wire = ContextWire::default();
    let store = crate::state_store::InMemoryStateStore::new();
    assert!(matches!(run_turn(&mut session, &wire, &store, TurnInput::user("fresh input")).await?,
        TurnOutcome::Completed));
    session.activation_mut().disable_context(LABEL);
    // No fresh user item, but a normal model response is still possible.
    assert!(matches!(run_turn(&mut session, &wire, &store, TurnInput::default()).await?,
        TurnOutcome::Completed));
    let starts = source.starts.lock().map_err(ctx("starts"))?;
    let responses = source.response_rounds.lock().map_err(ctx("responses"))?;
    assert_eq!(starts.len(), 2);
    assert_ne!(starts[0].0, starts[1].0);
    assert_ne!(starts[0].1, starts[1].1);
    assert_eq!(responses.as_slice(), &[starts[0].1.clone()]);
    assert_eq!(text.0.lock().map_err(ctx("text observations"))?.as_slice(),
        &[(true, "fresh input".to_owned()), (false, "answer".to_owned()), (false, "answer".to_owned())]);
    Ok(())
}

#[tokio::test]
async fn response_observations_require_unique_selected_current_fragments() -> TestResult {
    let source = Arc::new(VersionedContext {
        across_turns: true, observe: true, ..Default::default()
    });
    let mut session = session_with_source(source.clone(), SessionId::new())?;
    // The response hook is independent of persistent ledger configuration.
    let wire = ContextWire::default();
    let store = crate::state_store::InMemoryStateStore::new();
    for query in ["first response", "cached response"] {
        assert!(matches!(run_turn(&mut session, &wire, &store, TurnInput::user(query)).await?,
            TurnOutcome::Completed));
    }
    assert_eq!(source.reads.load(Ordering::SeqCst), 1);
    {
        let observations = source.observations.lock().map_err(ctx("observations"))?;
        assert_eq!(observations.len(), 2);
        let ContextSourceRevision::Current(expected) = source.revision() else {
            return Err(TestError::Missing("fixture revision"));
        };
        assert!(observations.iter().all(|(revision, outputs)|
            *revision == expected && outputs.as_slice() == &[ContextOutput::legacy(LABEL)]));
    }

    struct Duplicate;
    impl ContextProvider for Duplicate {
        fn contribute<'a>(&'a self, _: &'a TurnInputContext) -> ExtFuture<'a, Vec<ContextFragment>> {
            Box::pin(async { vec![ContextFragment {
                label: LABEL.to_owned(), content: format!("{BODY} generation=0"),
            }] })
        }
    }
    let source = Arc::new(VersionedContext { observe: true, ..Default::default() });
    let template = session_with_source(source.clone(), SessionId::new())?;
    let spawn = template.spawn_context().cloned().ok_or(TestError::Missing("fixture scope"))?;
    let registry = ExtensionRegistryBuilder::default()
        .context_provider(source.clone()).map_err(ctx("versioned provider"))?
        .context_provider(Arc::new(Duplicate)).map_err(ctx("duplicate provider"))?
        .build();
    let (events, _) = mpsc::unbounded_channel();
    let mut session = AgentSession::new(AgentRole::Assistant, None, registry, events)
        .with_spawn_context(spawn);
    let wire = ContextWire::default();
    run_turn(&mut session, &wire, &store, TurnInput::user("ambiguous origin")).await?;
    assert!(source.observations.lock().map_err(ctx("ambiguous observations"))?
        .iter().all(|(_, outputs)| outputs.is_empty()));

    let oversized = Arc::new(VersionedContext {
        observe: true, padding: 10000, ..Default::default()
    });
    let mut session = session_with_source(oversized.clone(), SessionId::new())?;
    let wire = ContextWire::default();
    run_turn(&mut session, &wire, &store, TurnInput::user("omit oversized")).await?;
    assert!(wire.0.lock().map_err(ctx("wire"))?.iter()
        .all(|block| block.as_deref().is_none_or(|body| !body.contains(BODY))));
    assert!(oversized.observations.lock().map_err(ctx("omitted observations"))?
        .iter().all(|(_, outputs)| outputs.is_empty()));

    struct Changed(Arc<VersionedContext>);
    impl ModelProvider for Changed {
        fn respond<'a>(&'a self, _: ModelRequest) -> crate::model::ModelFuture<'a> {
            self.0.generation.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(crate::model::ModelResponse::text("answer")) })
        }
    }
    let source = Arc::new(VersionedContext { observe: true, ..Default::default() });
    let mut session = session_with_source(source.clone(), SessionId::new())?;
    run_turn(&mut session, &Changed(source.clone()), &store, TurnInput::user("stale return")).await?;
    assert!(source.observations.lock().map_err(ctx("stale observations"))?.is_empty());

    struct Refused;
    impl ModelProvider for Refused {
        fn respond<'a>(&'a self, _: ModelRequest) -> crate::model::ModelFuture<'a> {
            Box::pin(async { Err(crate::model::ModelError::Refusal { detail: None }) })
        }
    }
    let source = Arc::new(VersionedContext { observe: true, ..Default::default() });
    let mut session = session_with_source(source.clone(), SessionId::new())?;
    let _ = run_turn(&mut session, &Refused, &store, TurnInput::user("refused return")).await;
    assert!(source.observations.lock().map_err(ctx("refused observations"))?.is_empty());

    Ok(())
}

#[tokio::test]
async fn versioned_context_cache_hit_and_revision_replacement_at_model_boundary() -> TestResult {
    let source = Arc::new(VersionedContext {
        across_turns: true,
        ..Default::default()
    });
    let mut session = session_with_source(source.clone(), SessionId::new())?;
    let ledger = Arc::new(MemoryLedger::new());
    session = session.with_context_ledger(Some(ledger.clone()));
    let wire = ContextWire::default();
    let store = crate::state_store::InMemoryStateStore::new();

    for query in ["a first turn", "a changed query", "source revision changed"] {
        if query == "source revision changed" {
            source.generation.fetch_add(1, Ordering::SeqCst);
        }
        assert!(matches!(
            run_turn(&mut session, &wire, &store, TurnInput::user(query)).await?,
            TurnOutcome::Completed
        ));
    }
    assert_eq!(source.reads.load(Ordering::SeqCst), 2);
    assert_eq!(source.probes.load(Ordering::SeqCst), 9);
    let requests = wire.0.lock().map_err(ctx("read provider requests"))?;
    assert_eq!(requests.len(), 3);
    for request in requests.iter() {
        let block = request
            .as_deref()
            .ok_or(TestError::Missing("model data block"))?;
        assert_eq!(block.matches(BODY).count(), 1);
    }
    let entries = ledger.entries();
    assert_eq!(entries.len(), 3);
    assert!(
        entries
            .iter()
            .all(|entry| entry.label == LABEL && entry.kind == LedgerKind::Offered)
    );
    assert_ne!(entries[0].turn_id, entries[1].turn_id);
    Ok(())
}

#[tokio::test]
async fn cached_context_revoked_after_assembly_never_reaches_model_or_ledger() -> TestResult {
    let source = Arc::new(VersionedContext {
        across_turns: true,
        ..Default::default()
    });
    let mut session = session_with_source(source.clone(), SessionId::new())?;
    let ledger = Arc::new(MemoryLedger::new());
    session = session.with_context_ledger(Some(ledger.clone()));
    let wire = ContextWire::default();
    let store = crate::state_store::InMemoryStateStore::new();
    run_turn(&mut session, &wire, &store, TurnInput::user("seed cache")).await?;
    source.revoke_at_probe.store(6, Ordering::SeqCst);

    // The rebuilt request goes out without the revoked source.
    let outcome = run_turn(&mut session, &wire, &store, TurnInput::user("revoked")).await?;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    assert_eq!(source.reads.load(Ordering::SeqCst), 1);
    let requests = wire.0.lock().map_err(ctx("read sent requests"))?;
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .as_deref()
            .is_none_or(|block| !block.contains(BODY))
    );
    assert_eq!(ledger.entries().len(), 1);
    Ok(())
}

#[tokio::test]
async fn changed_context_is_rebuilt_and_only_the_sent_request_is_recorded() -> TestResult {
    for changes in [vec![3], vec![3, 6]] {
        let rebuilds = changes.len();
        let source = Arc::new(VersionedContext {
            change_at_probes: changes,
            ..Default::default()
        });
        let mut session = session_with_source(source.clone(), SessionId::new())?;
        let ledger = Arc::new(MemoryLedger::new());
        session = session.with_context_ledger(Some(ledger.clone()));
        let wire = ContextWire::default();
        let store = crate::state_store::InMemoryStateStore::new();

        let outcome = run_turn(&mut session, &wire, &store, TurnInput::user("changed")).await?;
        assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
        assert_eq!(source.reads.load(Ordering::SeqCst), rebuilds + 1);
        // Probes of one build: before the read, after the read, dispatch check.
        assert_eq!(source.probes.load(Ordering::SeqCst), 3 * (rebuilds + 1));
        let requests = wire.0.lock().map_err(ctx("read rebuilt request"))?;
        assert_eq!(requests.len(), 1);
        let block = requests[0]
            .as_deref()
            .ok_or(TestError::Missing("rebuilt data block"))?;
        assert_eq!(block.matches(BODY).count(), 1);
        assert!(block.contains(&format!("generation={rebuilds}")), "{block}");
        let entries = ledger.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, LedgerKind::Offered);
    }
    Ok(())
}

#[tokio::test]
async fn context_that_keeps_changing_rejects_the_turn_after_two_rebuilds() -> TestResult {
    let source = Arc::new(VersionedContext {
        change_at_probes: vec![3, 6, 9],
        ..Default::default()
    });
    let mut session = session_with_source(source.clone(), SessionId::new())?;
    let ledger = Arc::new(MemoryLedger::new());
    session = session.with_context_ledger(Some(ledger.clone()));
    let wire = ContextWire::default();
    let store = crate::state_store::InMemoryStateStore::new();

    let result = run_turn(&mut session, &wire, &store, TurnInput::user("unstable")).await;
    assert!(
        matches!(result, Err(CoreError::TurnRejected(message)) if message.contains("Context source changed"))
    );
    assert_eq!(source.reads.load(Ordering::SeqCst), 3);
    assert_eq!(source.probes.load(Ordering::SeqCst), 9);
    assert!(wire.0.lock().map_err(ctx("read requests"))?.is_empty());
    assert!(ledger.entries().is_empty());
    Ok(())
}

#[tokio::test]
async fn cancellation_wins_over_context_rebuild_and_final_rejection() -> TestResult {
    for (changes, cancel_at) in [(vec![3], 3), (vec![3, 6, 9], 9)] {
        let token = crate::cancel::CancelToken::new();
        let source = Arc::new(VersionedContext {
            change_at_probes: changes,
            cancel_at_probe: Mutex::new(Some((cancel_at, token.clone()))),
            ..Default::default()
        });
        let mut session = session_with_source(source.clone(), SessionId::new())?;
        let ledger = Arc::new(MemoryLedger::new());
        session = session.with_context_ledger(Some(ledger.clone()));
        let wire = ContextWire::default();
        let store = crate::state_store::InMemoryStateStore::new();

        let control = TurnControl::new().with_cancel(token);
        let outcome = run_turn(
            &mut session,
            &wire,
            &store,
            TurnInput::user("cancel while stale").with_control(control),
        )
        .await?;
        assert!(
            matches!(
                outcome,
                TurnOutcome::Cancelled {
                    reason: crate::cancel::CancelReason::User
                }
            ),
            "{outcome:?}"
        );
        assert_eq!(source.probes.load(Ordering::SeqCst), cancel_at);
        assert!(wire.0.lock().map_err(ctx("read requests"))?.is_empty());
        assert!(ledger.entries().is_empty());
    }
    Ok(())
}

/// Truncates its first answer, so the turn needs a second model round.
#[derive(Default)]
struct TwoRoundWire(Mutex<Vec<Option<String>>>);

impl ModelProvider for TwoRoundWire {
    fn respond<'a>(&'a self, request: ModelRequest) -> crate::model::ModelFuture<'a> {
        let mut requests = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        requests.push(request.data_block);
        let response = if requests.len() == 1 {
            truncated_text("part")
        } else {
            crate::model::ModelResponse::text("answer")
        };
        Box::pin(async move { Ok(response) })
    }
}

#[tokio::test]
async fn context_rebuild_limit_applies_to_each_model_round() -> TestResult {
    // Two rebuilds in each round: more than the limit for the turn as a whole.
    let source = Arc::new(VersionedContext {
        change_at_probes: vec![3, 6, 12, 15],
        ..Default::default()
    });
    let mut session = session_with_source(source.clone(), SessionId::new())?;
    let wire = TwoRoundWire::default();
    let store = crate::state_store::InMemoryStateStore::new();

    let outcome = run_turn(&mut session, &wire, &store, TurnInput::user("two rounds")).await?;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    assert_eq!(source.probes.load(Ordering::SeqCst), 18);
    let requests = wire.0.lock().map_err(ctx("read round requests"))?;
    assert_eq!(requests.len(), 2);
    for (request, generation) in requests.iter().zip([2, 4]) {
        let block = request
            .as_deref()
            .ok_or(TestError::Missing("round data block"))?;
        assert!(
            block.contains(&format!("generation={generation}")),
            "{block}"
        );
    }
    Ok(())
}

/// Answers turn requests but fails compaction summaries, the only requests
/// here without a data block.
#[derive(Default)]
struct FailingSummaryWire(Mutex<Vec<Option<String>>>);

impl ModelProvider for FailingSummaryWire {
    fn respond<'a>(&'a self, request: ModelRequest) -> crate::model::ModelFuture<'a> {
        let summary = request.data_block.is_none();
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request.data_block);
        Box::pin(async move {
            if summary {
                Err(crate::model::ModelError::RequestFailed(
                    "summary unavailable".to_owned(),
                ))
            } else {
                Ok(crate::model::ModelResponse::text("answer"))
            }
        })
    }
}

#[tokio::test]
async fn context_rebuild_does_not_repeat_an_ineffective_preflight_compaction() -> TestResult {
    // Probes 1-2 gather, 3-4 gather again after the compaction attempt, 5 is
    // the dispatch check of the first build.
    let source = Arc::new(VersionedContext {
        change_at_probes: vec![5],
        ..Default::default()
    });
    // The history of about 15,000 tokens passes the 90 % limit together with
    // the reserve, but still fits the window. Compaction therefore stays due
    // after the failed summary, while the request may be sent.
    let policy = crate::auto_compact::AutoCompactPolicy::for_context_window(100_000)
        .with_output_reserve(80_000);
    let mut session =
        session_with_source(source.clone(), SessionId::new())?.with_auto_compact(Some(policy));
    session.history_mut().push_user_text("older question");
    session
        .history_mut()
        .push_assistant_text("x".repeat(45_000), None);
    let wire = FailingSummaryWire::default();
    let store = crate::state_store::InMemoryStateStore::new();

    let outcome = run_turn(&mut session, &wire, &store, TurnInput::user("changed")).await?;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    // The rebuild adds one gather and one dispatch check, no second attempt.
    assert_eq!(source.probes.load(Ordering::SeqCst), 8);
    let requests = wire.0.lock().map_err(ctx("read compaction requests"))?;
    assert_eq!(
        requests.len(),
        2,
        "one summary attempt and one turn request"
    );
    assert!(requests[0].is_none());
    let block = requests[1]
        .as_deref()
        .ok_or(TestError::Missing("rebuilt data block"))?;
    assert!(block.contains("generation=1"), "{block}");
    Ok(())
}

#[tokio::test]
async fn cancellation_at_the_final_revision_check_writes_no_ledger_entry() -> TestResult {
    let token = crate::cancel::CancelToken::new();
    let source = Arc::new(VersionedContext::default());
    // Probes of one turn: before the read, after the read, dispatch check.
    *source
        .cancel_at_probe
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((3, token.clone()));
    let mut session = session_with_source(source.clone(), SessionId::new())?;
    let ledger = Arc::new(MemoryLedger::new());
    session = session.with_context_ledger(Some(ledger.clone()));
    let wire = ContextWire::default();
    let store = crate::state_store::InMemoryStateStore::new();

    let control = TurnControl::new().with_cancel(token);
    let outcome = run_turn(
        &mut session,
        &wire,
        &store,
        TurnInput::user("cancel at dispatch").with_control(control),
    )
    .await?;
    assert!(
        matches!(
            outcome,
            TurnOutcome::Cancelled {
                reason: crate::cancel::CancelReason::User
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(source.probes.load(Ordering::SeqCst), 3);
    assert_eq!(source.reads.load(Ordering::SeqCst), 1);
    assert!(wire.0.lock().map_err(ctx("read requests"))?.is_empty());
    assert!(ledger.entries().is_empty());
    Ok(())
}

#[tokio::test]
async fn context_reuse_is_scoped_by_turn_identity_mode_model_and_activation() -> TestResult {
    let source = Arc::new(VersionedContext::default());
    let id = SessionId::new();
    let mut session = session_with_source(source.clone(), id.clone())?;
    let input = |turn_id| TurnInputContext {
        session_id: id.clone(),
        turn_id,
        metadata: serde_json::Value::Null,
    };
    let first = input(TurnId::new());
    let second = input(TurnId::new());
    assert_eq!(gather_context(&session, &first).await.len(), 1);
    assert_eq!(gather_context(&session, &first).await.len(), 1);
    assert_eq!(source.reads.load(Ordering::SeqCst), 1);
    assert_eq!(gather_context(&session, &second).await.len(), 1);
    session.set_mode(crate::mode::InteractionMode::Plan);
    assert_eq!(gather_context(&session, &second).await.len(), 1);
    session.set_active_provider(Some(ProviderId::from("other-provider")));
    session.set_active_model(Some(ModelId::from("other-model")));
    assert_eq!(gather_context(&session, &second).await.len(), 1);
    session.activation_mut().disable_context(LABEL);
    assert!(gather_context(&session, &second).await.is_empty());
    assert_eq!(source.reads.load(Ordering::SeqCst), 4);

    // Rebuilding a session with the same storage ID cannot reuse the old cache.
    let rebuilt = session_with_source(source.clone(), id)?;
    assert_eq!(gather_context(&rebuilt, &second).await.len(), 1);
    assert_eq!(source.reads.load(Ordering::SeqCst), 5);
    Ok(())
}

#[tokio::test]
async fn dropped_projection_does_not_publish_partial_cache_entry() -> TestResult {
    let source = Arc::new(VersionedContext::default());
    let session = session_with_source(source.clone(), SessionId::new())?;
    let input = TurnInputContext {
        session_id: session.id().clone(),
        turn_id: TurnId::new(),
        metadata: serde_json::Value::Null,
    };
    source.block_read.store(true, Ordering::SeqCst);
    {
        let mut gather = std::pin::pin!(gather_context(&session, &input));
        tokio::select! {
            _ = source.started.notified() => {}
            _ = &mut gather => return Err(TestError::Unexpected("blocked read completed".to_owned())),
        }
    }
    source.block_read.store(false, Ordering::SeqCst);
    assert_eq!(gather_context(&session, &input).await.len(), 1);
    assert_eq!(gather_context(&session, &input).await.len(), 1);
    assert_eq!(source.reads.load(Ordering::SeqCst), 2);
    Ok(())
}

#[derive(Default)]
struct OffTaskModel(Mutex<Option<crate::model::ModelContextCheck>>);

impl ModelProvider for OffTaskModel {
    fn respond<'a>(&'a self, _: ModelRequest) -> crate::model::ModelFuture<'a> {
        Box::pin(async move {
            let check = crate::model::capture_model_context_check();
            let moved = check.clone();
            tokio::task::spawn_blocking(move || moved.check())
                .await
                .map_err(|error| crate::model::ModelError::RequestFailed(error.to_string()))??;
            *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(check);
            Ok(crate::model::ModelResponse::text("answer"))
        })
    }
}

#[tokio::test]
async fn dispatched_worker_check_expires_with_its_owning_model_future() -> TestResult {
    let source = Arc::new(VersionedContext::default());
    let mut session = session_with_source(source, SessionId::new())?;
    let wire = OffTaskModel::default();
    let store = crate::state_store::InMemoryStateStore::new();
    run_turn(
        &mut session,
        &wire,
        &store,
        TurnInput::user("off-task check"),
    )
    .await?;

    let check = wire
        .0
        .lock()
        .map_err(ctx("worker witness recorder"))?
        .take()
        .ok_or(TestError::Missing("captured required context check"))?;
    assert!(matches!(
        check.check(),
        Err(crate::model::ModelError::RequestFailed(message))
            if message.contains("Context source changed")
    ));
    assert!(crate::model::check_model_context_freshness().is_ok());
    Ok(())
}

#[derive(Default)]
struct ReadActivity {
    cancel_on_read: Option<crate::cancel::CancelToken>,
    active: AtomicUsize,
    peak: AtomicUsize,
    completed: AtomicUsize,
}

struct ParallelSource {
    name: &'static str,
    independent: bool,
    declared: bool,
    wrong_label: bool,
    activity: Arc<ReadActivity>,
}

impl ContextProvider for ParallelSource {
    fn namespace(&self) -> &'static str {
        self.name
    }

    fn independent_context_read(&self) -> bool {
        self.independent
    }

    fn context_outputs(&self) -> Option<&'static [ContextOutput]> {
        const OUTPUTS: &[ContextOutput] = &[ContextOutput::legacy(LABEL)];
        self.declared.then_some(OUTPUTS)
    }

    fn contribute<'a>(&'a self, _: &'a TurnInputContext) -> ExtFuture<'a, Vec<ContextFragment>> {
        Box::pin(async move {
            if let Some(cancel) = &self.activity.cancel_on_read {
                self.activity.completed.fetch_add(1, Ordering::SeqCst);
                cancel.cancel(crate::cancel::CancelReason::User);
                return Vec::new();
            }
            let count = self.activity.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.activity.peak.fetch_max(count, Ordering::SeqCst);
            tokio::task::yield_now().await;
            if self.name == "ctx.a" {
                // Force the right-hand projection to complete before the left.
                tokio::task::yield_now().await;
            }
            self.activity.active.fetch_sub(1, Ordering::SeqCst);
            self.activity.completed.fetch_add(1, Ordering::SeqCst);
            vec![ContextFragment {
                label: if self.wrong_label {
                    "undeclared.secret"
                } else {
                    LABEL
                }
                .to_owned(),
                content: self.name.to_owned(),
            }]
        })
    }
}

#[tokio::test]
async fn read_overlap_requires_two_consenting_complete_sources_and_is_bounded_and_ordered()
-> TestResult {
    for (independent, declared, expected_peak) in
        [(true, true, 2), (false, true, 1), (true, false, 1)]
    {
        let activity = Arc::new(ReadActivity::default());
        let mut registry = ExtensionRegistryBuilder::default();
        for (index, name) in ["ctx.a", "ctx.b", "ctx.c", "ctx.d"].into_iter().enumerate() {
            registry = registry
                .context_provider(Arc::new(ParallelSource {
                    name,
                    independent: index % 2 == 0 || independent,
                    declared: index % 2 == 0 || declared,
                    wrong_label: false,
                    activity: activity.clone(),
                }))
                .map_err(ctx("register independent context"))?;
        }
        let (events, _) = mpsc::unbounded_channel();
        let session = AgentSession::new_with_id(
            SessionId::new(),
            AgentRole::Assistant,
            None,
            registry.build(),
            events,
        );
        let input = TurnInputContext {
            session_id: session.id().clone(),
            turn_id: TurnId::new(),
            metadata: serde_json::Value::Null,
        };
        let rows = gather_context(&session, &input).await;
        assert_eq!(activity.completed.load(Ordering::SeqCst), 4);
        assert_eq!(activity.peak.load(Ordering::SeqCst), expected_peak);
        assert_eq!(
            rows.iter().map(|row| row.body.as_str()).collect::<Vec<_>>(),
            ["ctx.a", "ctx.b", "ctx.c", "ctx.d"]
        );
    }
    Ok(())
}

#[tokio::test]
async fn immediate_cancellation_skips_the_next_read_and_discards_the_projection() -> TestResult {
    for independent in [false, true] {
        let cancel = crate::cancel::CancelToken::new();
        let activity = Arc::new(ReadActivity {
            cancel_on_read: Some(cancel.clone()),
            ..Default::default()
        });
        let mut registry = ExtensionRegistryBuilder::default();
        for name in ["ctx.a", "ctx.b", "ctx.c"] {
            registry = registry
                .context_provider(Arc::new(ParallelSource {
                    name,
                    independent,
                    declared: true,
                    wrong_label: false,
                    activity: activity.clone(),
                }))
                .map_err(ctx("register immediately ready context"))?;
        }
        let (events, _) = mpsc::unbounded_channel();
        let session = AgentSession::new_with_id(
            SessionId::new(),
            AgentRole::Assistant,
            None,
            registry.build(),
            events,
        );
        let input = TurnInputContext {
            session_id: session.id().clone(),
            turn_id: TurnId::new(),
            metadata: serde_json::Value::Null,
        };
        let result = super::super::retrieval::gather(&session, &input, Some(&cancel)).await;
        assert!(result.is_none());
        assert_eq!(activity.completed.load(Ordering::SeqCst), 1);
    }
    Ok(())
}

#[tokio::test]
async fn complete_unversioned_declaration_cannot_emit_a_hidden_label() -> TestResult {
    let source = ParallelSource {
        name: "ctx.a",
        independent: true,
        declared: true,
        wrong_label: true,
        activity: Arc::new(ReadActivity::default()),
    };
    let registry = ExtensionRegistryBuilder::default()
        .context_provider(Arc::new(source))
        .map_err(ctx("register context with declared projection"))?
        .build();
    let (events, _) = mpsc::unbounded_channel();
    let session = AgentSession::new_with_id(
        SessionId::new(),
        AgentRole::Assistant,
        None,
        registry,
        events,
    );
    let input = TurnInputContext {
        session_id: session.id().clone(),
        turn_id: TurnId::new(),
        metadata: serde_json::Value::Null,
    };
    assert!(gather_context(&session, &input).await.is_empty());
    Ok(())
}

#[tokio::test]
async fn accepted_context_port_observes_real_response_without_blocking_primary_tool_round()->TestResult {
    use harw_context_ledger::LedgerSink;
    use crate::turn_loop::accepted_context::AcceptedContextPort;
    use std::time::Duration;
    let source=Arc::new(VersionedContext { observe:true,..Default::default() });
    let template=session_with_source(source.clone(),SessionId::new())?;
    let spawn=template.spawn_context().cloned().ok_or(TestError::Missing("fixture scope"))?;
    let executions=Arc::new(AtomicUsize::new(0));
    let provider=StubParallelProvider::joined(&["lookup"],Arc::clone(&executions),2);
    let barrier=provider.barrier.clone().ok_or(TestError::Missing("tool barrier"))?;
    let registry=ExtensionRegistryBuilder::default()
        .tool_provider(provider)
        .approval_handler(Arc::new(CountingApproval::allow_everything()))
        .context_provider(source.clone()).map_err(ctx("accepted round context"))?
        .build();
    let (events,_)=mpsc::unbounded_channel();
    let mut session=AgentSession::new(AgentRole::Assistant,None,registry,events)
        .with_spawn_context(spawn)
        .with_tool_permission_check(|_,_|harw_tools::discovery::Gate::CheckAtDispatch);
    let ledger:Arc<dyn LedgerSink>=Arc::new(harw_context_ledger::EphemeralRootLedger::new(session.id().as_str()));
    let alien:Arc<dyn LedgerSink>=Arc::new(harw_context_ledger::EphemeralRootLedger::new(session.id().as_str()));
    session=session.with_context_ledger(Some(Arc::clone(&ledger)));
    let (port,mut receiver)=AcceptedContextPort::new(session.id().clone(),Duration::from_secs(5),2)
        .ok_or(TestError::Missing("accepted context port"))?;
    let control=TurnControl::new().with_accepted_context_port(Arc::new(port));
    let model=ScriptedModel::new(vec![response_with(vec![call(&ToolCallId::new(),"lookup")]),
        crate::model::ModelResponse::text("done")]);
    let store=crate::state_store::InMemoryStateStore::new();
    let owner=async {
        let work=receiver.recv().await.ok_or(TestError::Missing("actual accepted round"))?;
        assert!(work.is_live());
        assert!(work.snapshot_for(&ledger).is_some());
        assert!(work.snapshot_for(&alien).is_none());
        assert_eq!(source.response_rounds.lock().map_err(ctx("response round"))?.as_slice(),
            &[work.round_id().clone()]);
        // The real tool has to reach this barrier without awaiting the
        // advisory receiver or its held ticket. Next dispatch retires it.
        barrier.wait().await;
        Ok::<_,TestError>(work)
    };
    let (outcome,work)=tokio::time::timeout(Duration::from_secs(6),async {
        tokio::join!(run_turn(&mut session,&model,&store,TurnInput::user("accepted context").with_control(control)),owner)
    }).await.map_err(ctx("actual port and foreground completed"))?;
    assert!(matches!(outcome?,TurnOutcome::Completed));
    let work=work?;
    assert!(!work.is_live());
    assert!(work.snapshot_for(&ledger).is_none());
    assert_eq!(executions.load(Ordering::SeqCst),1);
    // The old ticket was held throughout round two, so no replacement
    // worker ticket could have been allocated while it was draining.
    assert!(receiver.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn refused_response_produces_no_accepted_context_ticket()->TestResult {
    use crate::turn_loop::accepted_context::AcceptedContextPort;
    use std::time::Duration;
    struct Refused;
    impl ModelProvider for Refused {
        fn respond<'a>(&'a self,_:ModelRequest)->crate::model::ModelFuture<'a> {
            Box::pin(async { Err(crate::model::ModelError::Cancelled) })
        }
    }
    let source=Arc::new(VersionedContext { observe:true,..Default::default() });
    let mut session=session_with_source(source,SessionId::new())?;
    let ledger=Arc::new(harw_context_ledger::EphemeralRootLedger::new(session.id().as_str()));
    session=session.with_context_ledger(Some(ledger));
    let (port,mut receiver)=AcceptedContextPort::new(session.id().clone(),Duration::from_secs(1),1)
        .ok_or(TestError::Missing("accepted context port"))?;
    let control=TurnControl::new().with_accepted_context_port(Arc::new(port));
    let store=crate::state_store::InMemoryStateStore::new();
    let _=run_turn(&mut session,&Refused,&store,TurnInput::user("cancelled response").with_control(control)).await;
    assert!(receiver.try_recv().is_err());
    Ok(())
}
