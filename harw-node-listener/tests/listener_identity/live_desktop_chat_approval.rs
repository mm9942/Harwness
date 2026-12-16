//! A synthetic ask_user turn parked by the real Session host during Client rollover.

use super::*;
use harw_protocol::session_wire::{
    ApprovalRespondParams, AttachAck, RespondResult, SubmitParams, SubmitResult,
};
use harw_protocol::{ApprovalKind, ApprovalRequest, HostedState};
use harw_session_host::HostError;
use harw_session_host::driver::{DriverEvent, ExecutionAdmission};
use harw_session_store::{ApprovalRecord, ApprovalStore};
use harw_types::{
    ApprovalId, Clock, ReviewDecision, RiskLevel, SystemClock, ThreadId, ToolCallId, TurnId, WorkId,
};
use tokio::time::timeout;

pub(super) struct QuestionTurn {
    store: Arc<ApprovalStore>,
    actor: ApprovalActor,
    tenant: TenantId,
    turn: TurnId,
}

impl QuestionTurn {
    pub(super) fn new(root: &Path, member: &VerifiedUserMembership) -> Self {
        Self {
            store: Arc::new(ApprovalStore::new(root)),
            actor: ApprovalActor::Operator {
                id: format!("device:{}", member.device.as_str()),
            },
            tenant: member.tenant.clone(),
            turn: TurnId::new(),
        }
    }

    pub(super) async fn park(
        &self,
        old: &RemotePort,
        first: &AttachAck,
        frames: &mut dyn FrameSource,
    ) -> TestResult<Pending> {
        check_hello(old, first);
        let id = &first.session.session_id;
        let submitted = timeout(
            RPC,
            old.submit(SubmitParams {
                session_id: id.clone(),
                text: "Ask which report to prepare".into(),
                expect_head: first.head,
                client_msg_id: "before-signed-rotation".into(),
                force: false,
                images: Vec::new(),
                files: Vec::new(),
                rewind_before: None,
            }),
        )
        .await??;
        assert!(
            matches!(submitted, SubmitResult::Accepted { .. }),
            "{submitted:?}"
        );
        let wire = question(frames, id, false).await?;
        assert_eq!(wire.kind.turn_id(), &self.turn);
        let item = ItemId::try_from_str(wire.id.as_str())?;
        let bound = self.store.pending(id, &item)?;
        assert_eq!(bound.actor, self.actor);
        assert_eq!(bound.tenant.as_ref(), Some(&self.tenant));
        assert_eq!(&bound.session, id);
        assert_eq!(bound.request, item);
        assert!(self.store.is_hosted_turn(id, &item)?);
        assert!(self.store.resolution(id, &item)?.is_none());
        Ok(Pending {
            store: self.store.clone(),
            wire,
            bound,
        })
    }
}

impl TurnDriver for QuestionTurn {
    fn prepare_execution(
        &self,
        _: &SessionId,
        admission: ExecutionAdmission,
    ) -> DriverFuture<'_, ()> {
        Box::pin(async move {
            if admission.approval_actor() != &self.actor {
                return Err(HostError::Denied(
                    "unexpected creator approval actor".into(),
                ));
            }
            Ok(())
        })
    }

    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn run_turn(
        &self,
        input: TurnInput,
        _: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async move {
            sink.emit(DriverEvent::Turn(TurnEvent::TurnStarted {
                turn_id: self.turn.clone(),
                thread_id: ThreadId::new(),
            }));
            let record = ApprovalRecord {
                request: ItemId::new(),
                session: input.session_id,
                call_id: ToolCallId::new(),
                actor: input.actor,
                tenant: Some(self.tenant.clone()),
                issued_at: SystemClock.now(),
            };
            let wire = ApprovalRequest {
                id: ApprovalId::from_str(record.request.as_str()),
                work_id: WorkId::new(),
                kind: ApprovalKind::DynamicTool {
                    turn_id: self.turn.clone(),
                    tool_name: "ask_user".into(),
                    arguments: serde_json::json!({"questions": [{
                        "question": "Which report?",
                        "options": [{"label": "Daily"}, {"label": "Weekly"}]
                    }]}),
                },
                summary: "Choose a report".into(),
                risk: RiskLevel::Low,
                requested_at: record.issued_at,
                // Both the commit and the successor dial have a real Tor budget.
                timeout_at: record
                    .issued_at
                    .checked_add(self.store.ttl())
                    .map_err(|error| HostError::Driver(error.to_string()))?,
                decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
            };
            let payload = serde_json::to_value(&wire)
                .map_err(|error| HostError::Driver(error.to_string()))?;
            self.store.issue(&record)?;
            self.store
                .mark_hosted_turn(&record.session, &record.request)?;
            self.store
                .bind_pending_payload(&record.session, &record.request, &payload)?;
            sink.emit(DriverEvent::ApprovalRequested(wire));
            Ok(TurnOutcome::AwaitingApproval)
        })
    }

    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async move {
            sink.emit(DriverEvent::Turn(TurnEvent::TurnCompleted {
                turn_id: self.turn.clone(),
                usage: None,
            }));
            Ok(TurnOutcome::Completed)
        })
    }

    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

fn check_hello(port: &RemotePort, ack: &AttachAck) {
    let hello = port.connection().hello_ack();
    assert!(hello.granted.steer && hello.granted.approve);
    assert_eq!(ack.host_epoch, hello.host_epoch);
    assert_eq!(ack.granted, hello.granted);
}

async fn question(
    frames: &mut dyn FrameSource,
    session: &SessionId,
    replay: bool,
) -> TestResult<ApprovalRequest> {
    timeout(RPC, async {
        let mut pending = None;
        loop {
            let frame = frames.next().await?.ok_or("missing parked question")?;
            assert_eq!(&frame.session_id, session);
            match frame.frame {
                SessionFrame::ApprovalRequested(request) if !replay => {
                    return TestResult::<ApprovalRequest>::Ok(request);
                }
                SessionFrame::ApprovalRequested(request) => {
                    assert!(pending.replace(request).is_none(), "duplicated question");
                }
                SessionFrame::Presence { .. } if replay => {
                    return pending.ok_or_else(|| "successor omitted the pending question".into());
                }
                SessionFrame::Presence { .. }
                | SessionFrame::Heartbeat
                | SessionFrame::Snapshot { .. }
                | SessionFrame::Turn(TurnEvent::TurnStarted { .. }) => {}
                _ => return Err("unexpected frame before parked question".into()),
            }
        }
    })
    .await?
}

pub(super) struct Pending {
    store: Arc<ApprovalStore>,
    wire: ApprovalRequest,
    bound: ApprovalRecord,
}

impl Pending {
    pub(super) fn reply(&self) -> ApprovalRespondParams {
        ApprovalRespondParams {
            request_id: self.wire.id.clone(),
            decision: ReviewDecision::Approved,
            reason: Some(
                serde_json::json!({
                    "answers": [{"question": "Which report?", "selected": ["Weekly"]}]
                })
                .to_string(),
            ),
        }
    }

    pub(super) async fn finish(
        self,
        new: &RemotePort,
        resumed: &AttachAck,
        frames: &mut dyn FrameSource,
    ) -> TestResult {
        check_hello(new, resumed);
        assert_eq!(resumed.session.state, HostedState::WaitingForApproval);
        let id = &self.bound.session;
        let item = &self.bound.request;
        let replay = question(frames, id, true).await?;
        assert_eq!(
            serde_json::to_value(&replay)?,
            serde_json::to_value(&self.wire)?
        );
        assert_eq!(self.store.pending(id, item)?, self.bound);
        assert!(self.store.is_hosted_turn(id, item)?);
        assert!(self.store.resolution(id, item)?.is_none());

        let reply = self.reply();
        assert_eq!(
            timeout(RPC, new.respond(reply.clone())).await??,
            RespondResult::Resolved
        );
        let saved = self
            .store
            .resolution(id, item)?
            .ok_or("missing successor decision")?;
        assert_eq!(saved.actor, self.bound.actor);
        assert_eq!(saved.tenant, self.bound.tenant);
        assert_eq!(saved.call_id, self.bound.call_id);
        assert_eq!(saved.decision, reply.decision);
        assert_eq!(saved.comment, reply.reason);
        let by = harw_session_host::identity::actor_label(&self.bound.actor);
        timeout(RPC, async {
            let mut resolved = false;
            loop {
                let frame = frames
                    .next()
                    .await?
                    .ok_or("successor lost the parked turn")?;
                assert_eq!(&frame.session_id, id);
                match frame.frame {
                    SessionFrame::ApprovalResolved {
                        request_id,
                        decision,
                        by: actor,
                    } => {
                        assert!(!resolved);
                        assert_eq!(request_id, self.wire.id);
                        assert_eq!(decision, reply.decision);
                        assert_eq!(actor, by);
                        resolved = true;
                    }
                    SessionFrame::Turn(TurnEvent::TurnCompleted { turn_id, .. }) => {
                        assert!(resolved);
                        assert_eq!(&turn_id, self.wire.kind.turn_id());
                        return TestResult::Ok(());
                    }
                    SessionFrame::Presence { .. } | SessionFrame::Heartbeat => {}
                    _ => return Err("unexpected frame after replayed question".into()),
                }
            }
        })
        .await??;
        assert_eq!(
            timeout(RPC, new.respond(reply)).await??,
            RespondResult::AlreadyResolved { by }
        );
        assert_eq!(self.store.resolution(id, item)?, Some(saved));
        assert_eq!(self.store.pending(id, item)?, self.bound);
        Ok(())
    }
}
