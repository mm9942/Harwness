use super::*;
use crate::StateStore;
use crate::training_capture::TrainingCapture;
use harw_protocol::{
    ToolCallItem, ToolCallResult, ToolPlacement, ToolResultItem, TurnEvent, TurnItem, UserMessageItem,
    training::{GoalRevision, PlanRevision, SessionRevision},
};
use harw_session_store::TranscriptStore;
use harw_types::{ItemId, SessionId, TenantId, ThreadRef, TurnId, WorkspaceId};
use std::collections::BTreeMap;
use std::time::Duration;

struct Sink {
    review: ReviewedTurn,
    saved: Option<Trajectory>,
}

impl TrajectoryStore for Sink {
    fn insert_reviewed(
        &mut self,
        _: &ConsentBinding,
        _: &TrajectorySelection,
        deadline: Instant,
        project: impl FnOnce(&ReviewedTurn) -> Result<Trajectory, GatherError>,
    ) -> Result<(), GatherError> {
        let value = project(&self.review)?;
        if self.saved.is_some() || Instant::now() >= deadline.min(self.review.expires) {
            return Err(GatherError::Storage);
        }
        self.saved = Some(value);
        Ok(())
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    ledger: ConsentLedger,
    binding: ConsentBinding,
    capture: TrainingCapture,
    closed: ClosedCapture,
    journal: TranscriptStateStore,
    selected: TrajectorySelection,
    sink: Sink,
}

impl Fixture {
    fn gather(&mut self) -> Result<(), GatherError> {
        self.ledger.gather_trajectory(
            &self.binding,
            &self.closed,
            &self.journal,
            &self.selected,
            &mut self.sink,
        )
    }
}

async fn fixture() -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let journal = TranscriptStateStore::new(TranscriptStore::new(directory.path()), |_| {
        ThreadRef::from_str("fixture-thread")
    });
    let session = SessionId::from_str("fixture-session");
    let turn = TurnId::from_str("fixture-turn");
    let binding = ConsentBinding {
        tenant: TenantId::from_str("fixture-tenant"),
        workspace: WorkspaceId::from_str("fixture-workspace"),
        subject: [1; 32],
        session: session.clone(),
        dataset: [2; 32],
        generation: 3,
        source_revision: 4,
        registry: [5; 32],
        recipient: [6; 32],
        review_receipt: [7; 32],
    };
    let mut ledger = ConsentLedger::default();
    ledger
        .register(
            binding.clone(),
            BTreeMap::from([("fixture.lookup".into(), ToolClass::Search)]),
            Duration::from_secs(60),
            |_, _, _| true,
        )
        .unwrap();
    let (tap, mut capture) = ledger.mount(&binding, 16).unwrap();
    tap.record_start(&turn);
    let user = TurnItem::UserMessage(UserMessageItem {
        id: ItemId::new(),
        files: vec![],
        file_context: String::new(),
        content: vec![],
    });
    journal.save_turn(&session, &user).await.unwrap();
    tap.record_user_committed(&turn, user.id(), &journal);
    let mut tools = Vec::new();
    for (index, disposition) in [
        ToolDisposition::Succeeded,
        ToolDisposition::Failed,
        ToolDisposition::Refused,
    ]
    .into_iter()
    .enumerate()
    {
        let call = ToolCallId::from_str(format!("fixture-call-{index}"));
        let request = ToolCallItem {
            id: ItemId::new(),
            call_id: call.clone(),
            tool_name: "fixture.lookup".into(),
            arguments: serde_json::json!({"query":"fixture-argument"}),
        };
        tap.observe(&TurnEvent::ToolCallRequested {
            turn_id: turn.clone(),
            call_id: call.clone(),
            tool_name: request.tool_name.clone(),
            arguments: request.arguments.clone(),
        });
        journal
            .save_turn(&session, &TurnItem::ToolCall(request))
            .await
            .unwrap();
        let receipt = ContentDigest::of(&[index as u8]);
        tools.push((
            ToolReceipt {
                call,
                tool: ContentDigest::of(b"fixture.lookup"),
                disposition,
                placement: if disposition == ToolDisposition::Refused {
                    Placement::Unknown
                } else {
                    Placement::Sandbox
                },
                receipt,
            },
            Assessment {
                evidence: receipt,
                receipt: ContentDigest::of(&[index as u8, 1]),
                judgment: Judgment::Unhelpful,
                correction: Correction::Prefer(ToolClass::Read),
            },
        ));
    }
    // Simulate concurrent calls completing in reverse request order.
    for (tool, _) in tools.iter().rev() {
        let result = match tool.disposition {
            ToolDisposition::Succeeded => ToolCallResult::success(serde_json::json!("fixture-value")),
            _ => ToolCallResult::error("fixture-diagnostic"),
        };
        tap.observe(&TurnEvent::ToolCallCompleted {
            turn_id: turn.clone(),
            call_id: tool.call.clone(),
            result: result.clone(),
            duration_ms: 0,
            placement: (tool.placement == Placement::Sandbox).then_some(ToolPlacement::Sandbox),
        });
        let item = TurnItem::ToolResult(ToolResultItem {
            id: ItemId::new(),
            call_id: tool.call.clone(),
            result,
            duration_ms: 0,
            trust: Default::default(),
        });
        journal.save_turn(&session, &item).await.unwrap();
    }
    tap.record_source_end(&turn, &journal);
    tap.observe(&TurnEvent::TurnCompleted {
        turn_id: turn.clone(),
        usage: None,
    });
    let closed = ledger
        .next_closed_turn(&binding, &mut capture)
        .unwrap()
        .unwrap();
    let selected = TrajectorySelection {
        session: SessionRevision {
            session: session.clone(),
            committed_end: journal
                .committed_fork_head(&session)
                .unwrap()
                .unwrap()
                .try_into()
                .unwrap(),
        },
        turn,
        plan: Some(PlanRevision {
            plan: ContentDigest::of(b"fixture-plan"),
            revision: 2,
        }),
        goal: Some(GoalRevision {
            goal: ContentDigest::of(b"fixture-goal"),
            revision: 3,
        }),
        source: ContentDigest::of(b"fixture-source"),
    };
    let review = ReviewedTurn {
        schema: SCHEMA,
        consent: binding.clone(),
        selection: selected.clone(),
        reviewer: [8; 32],
        expires: Instant::now() + Duration::from_secs(60),
        tools,
    };
    Fixture {
        _directory: directory,
        ledger,
        binding,
        capture,
        closed,
        journal,
        selected,
        sink: Sink { review, saved: None },
    }
}

#[tokio::test]
async fn preserves_request_order_and_separates_judgment_from_outcome() {
    let mut f = fixture().await;
    f.gather().unwrap();
    let saved = f.sink.saved.as_ref().unwrap();
    let labels = saved.labels();
    assert_eq!(labels.len(), 3);
    assert_eq!(labels[0].disposition, ToolDisposition::Succeeded);
    assert_eq!(labels[0].judgment, Judgment::Unhelpful);
    assert_eq!(labels[0].correction, Correction::Prefer(ToolClass::Read));
    assert_eq!(labels[1].disposition, ToolDisposition::Failed);
    assert_eq!(labels[2].disposition, ToolDisposition::Refused);
    let encoded = serde_json::to_string(saved).unwrap();
    assert!(encoded.contains(SCHEMA));
    assert!(!encoded.contains("fixture"));
    assert_eq!(f.gather(), Err(GatherError::Storage));
}

#[tokio::test]
async fn rejects_stale_revisions_and_foreign_provenance() {
    let mut f = fixture().await;
    let original = f.selected.clone();
    f.selected.plan.as_mut().unwrap().revision += 1;
    assert_eq!(f.gather(), Err(GatherError::Source));
    f.selected = original.clone();
    f.selected.goal.as_mut().unwrap().revision += 1;
    assert_eq!(f.gather(), Err(GatherError::Source));
    f.selected = original.clone();
    f.selected.session.committed_end = 99u64.try_into().unwrap();
    f.sink.review.selection = f.selected.clone();
    assert_eq!(f.gather(), Err(GatherError::Source));
    f.selected = original.clone();
    f.sink.review.selection = original;
    f.sink.review.selection.source = ContentDigest::of(b"other");
    assert_eq!(f.gather(), Err(GatherError::Source));
    f.sink.review.selection = f.selected.clone();
    f.sink.review.schema = "unknown";
    assert_eq!(f.gather(), Err(GatherError::Source));
    assert!(f.sink.saved.is_none());
}

#[tokio::test]
async fn receipt_identity_classification_and_coverage_are_exact() {
    let mut f = fixture().await;
    let tools = f.sink.review.tools.clone();
    f.sink.review.tools.swap(0, 1);
    assert_eq!(f.gather(), Err(GatherError::Evidence));
    f.sink.review.tools = tools.clone();
    f.sink.review.tools[0].0.disposition = ToolDisposition::Failed;
    assert_eq!(f.gather(), Err(GatherError::Evidence));
    f.sink.review.tools = tools.clone();
    f.sink.review.tools[2].0.disposition = ToolDisposition::Failed;
    assert_eq!(f.gather(), Err(GatherError::Evidence));
    f.sink.review.tools = tools.clone();
    f.sink.review.tools[0].0.tool = ContentDigest::of(b"same-class-substitution");
    assert_eq!(f.gather(), Err(GatherError::Evidence));
    f.sink.review.tools = tools;
    f.sink.review.tools.pop();
    assert_eq!(f.gather(), Err(GatherError::Evidence));
    assert!(f.sink.saved.is_none());
}

#[tokio::test]
async fn requires_an_independent_current_assessment_for_each_receipt() {
    let mut f = fixture().await;
    f.sink.review.reviewer = f.binding.subject;
    assert_eq!(f.gather(), Err(GatherError::Review));
    f.sink.review.reviewer = [8; 32];
    let original = f.sink.review.tools[0].1.clone();
    f.sink.review.tools[0].1.evidence = f.sink.review.tools[1].0.receipt;
    assert_eq!(f.gather(), Err(GatherError::Review));
    f.sink.review.tools[0].1 = original.clone();
    f.sink.review.tools[0].1.receipt = f.sink.review.tools[1].1.receipt;
    assert_eq!(f.gather(), Err(GatherError::Review));
    f.sink.review.tools[0].1 = original;
    f.sink.review.tools[0].1.correction = Correction::Prefer(ToolClass::Search);
    assert_eq!(f.gather(), Err(GatherError::Review));
    f.sink.review.tools[0].1.correction = Correction::Abstain;
    f.sink.review.expires = Instant::now();
    assert_eq!(f.gather(), Err(GatherError::Review));
    assert!(f.sink.saved.is_none());
}

#[tokio::test]
async fn revocation_and_expiry_fence_already_closed_turns() {
    let mut f = fixture().await;
    f.sink.review.consent.generation += 1;
    assert_eq!(f.gather(), Err(GatherError::Consent));
    f.sink.review.consent = f.binding.clone();
    f.capture.revoke();
    assert_eq!(f.gather(), Err(GatherError::Consent));
    let mut expired = fixture().await;
    expired.ledger.entries.get_mut(&expired.binding.session).unwrap().deadline = Instant::now();
    assert_eq!(expired.gather(), Err(GatherError::Consent));
    assert!(f.sink.saved.is_none() && expired.sink.saved.is_none());
}
