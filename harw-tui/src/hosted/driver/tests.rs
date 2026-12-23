use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::hosted::HostedMutation;
use harw_protocol::PortFuture;
use harw_protocol::plan_status::{PlanStatusReply, PlanStatusRequest, PlanStatusV1};
use harw_protocol::session_wire::HistoryParams;

use crate::test_support::{TestError, TestResult, ctx};

use super::*;

struct OpenStream;
impl FrameSource for OpenStream {
    fn next(&mut self) -> PortFuture<'_, Option<FrameEnvelope>> {
        Box::pin(std::future::pending())
    }
}

struct ScriptPort {
    row: SessionSummary,
    creates: AtomicUsize,
    attaches: AtomicUsize,
    detaches: AtomicUsize,
    submits: Mutex<Vec<SubmitParams>>,
    /// Typed reply for the next submit; without one the reply is lost.
    submit_reply: Mutex<Option<SubmitResult>>,
    revoke_submit: AtomicBool,
    pending: Arc<Mutex<Option<String>>>,
    board: Board,
}

#[derive(Default)]
struct Board {
    local_grant: AtomicBool,
    ack: AtomicBool,
    revoked: AtomicBool,
    reads: AtomicUsize,
}

fn unused<T: Send + 'static>() -> PortFuture<'static, T> {
    Box::pin(async { Err(PortError::Protocol("wrong RPC in fixture".into())) })
}

impl SessionPort for ScriptPort {
    fn hello(&self, request: HelloParams) -> PortFuture<'_, HelloAck> {
        Box::pin(async move {
            let offered = request
                .features
                .iter()
                .any(|name| name == features::PLAN_STATUS_V1);
            assert_eq!(offered, self.board.local_grant.load(Ordering::SeqCst));
            Ok(HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                host_epoch: 7,
                granted: ClientCaps::OPERATE,
                features: if self.board.ack.load(Ordering::SeqCst) {
                    vec![features::PLAN_STATUS_V1.into()]
                } else {
                    Vec::new()
                },
            })
        })
    }
    fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        Box::pin(async { Ok(vec![self.row.clone()]) })
    }
    fn plan_status(&self, request: PlanStatusRequest) -> PortFuture<'_, PlanStatusReply> {
        Box::pin(async move {
            request.validate()?;
            let call = self.board.reads.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.session_id, self.row.session_id);
            assert_eq!(
                request.head,
                Cursor {
                    live: 7,
                    ..Cursor::start(0)
                }
            );
            let binding = "a".repeat(64);
            assert_eq!(
                request.expected_binding.as_ref(),
                (call == 1).then_some(&binding)
            );
            let now = jiff::Timestamp::now();
            Ok(PlanStatusReply {
                session_id: request.session_id,
                head: request.head,
                binding,
                checked_at: now,
                expires_at: now
                    .checked_add(jiff::SignedDuration::from_secs(30))
                    .map_err(|_| PortError::Revoked)?,
                goal: None,
                plan: (call == 1).then(|| PlanStatusV1 {
                    id: "c".repeat(16),
                    revision: 3,
                    total: 4,
                    completed: 2,
                    blocked: 1,
                }),
                kanban: None,
            })
        })
    }

    fn while_plan_status_current(
        &self,
        request: &PlanStatusRequest,
        reply: &PlanStatusReply,
        write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        reply.validate_for(request)?;
        if self.board.revoked.load(Ordering::SeqCst) {
            return Err(PortError::Revoked);
        }
        write()
    }
    fn create(&self, _: CreateParams) -> PortFuture<'_, SessionSummary> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        unused()
    }
    fn attach(&self, params: AttachParams) -> PortFuture<'_, (AttachAck, Box<dyn FrameSource>)> {
        self.attaches.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if params.session_id != self.row.session_id {
                return Err(PortError::NotFound);
            }
            Ok((
                AttachAck {
                    session: self.row.clone(),
                    granted: ClientCaps::OPERATE,
                    head: Cursor {
                        live: if self.board.ack.load(Ordering::SeqCst) {
                            7
                        } else {
                            0
                        },
                        ..Cursor::start(0)
                    },
                    replay_from: Cursor::start(0),
                    host_epoch: 7,
                },
                Box::new(OpenStream) as Box<dyn FrameSource>,
            ))
        })
    }
    fn submit(&self, params: SubmitParams) -> PortFuture<'_, SubmitResult> {
        Box::pin(async move {
            self.submits
                .lock()
                .map_err(|_| PortError::Protocol("test recorder poisoned".into()))?
                .push(params);
            let reply = self
                .submit_reply
                .lock()
                .map_err(|_| PortError::Protocol("test reply poisoned".into()))?
                .take();
            if let Some(reply) = reply {
                Ok(reply)
            } else if self.revoke_submit.load(Ordering::SeqCst) {
                Err(PortError::Revoked)
            } else {
                Err(PortError::Transport("reply lost".into()))
            }
        })
    }
    fn detach(&self, _: SessionId) -> PortFuture<'_, ()> {
        self.detaches.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
    fn history(&self, _: HistoryParams) -> PortFuture<'_, Vec<FrameEnvelope>> {
        unused()
    }
    fn interrupt(&self, _: InterruptParams) -> PortFuture<'_, ()> {
        unused()
    }
    fn resume(&self, _: SessionId) -> PortFuture<'_, ()> {
        unused()
    }
    fn close(&self, _: SessionId) -> PortFuture<'_, ()> {
        unused()
    }
    fn respond(&self, _: ApprovalRespondParams) -> PortFuture<'_, RespondResult> {
        unused()
    }
    fn set_model(&self, _: SetModelParams) -> PortFuture<'_, ()> {
        unused()
    }
    fn set_mode(&self, _: SetModeParams) -> PortFuture<'_, ()> {
        unused()
    }
    fn set_effort(&self, _: SetEffortParams) -> PortFuture<'_, ()> {
        unused()
    }
}

struct ScriptReceipt(Arc<Mutex<Option<String>>>);

impl HostedMutation for ScriptReceipt {
    fn settled(self: Box<Self>) -> Result<(), PortError> {
        *self
            .0
            .lock()
            .map_err(|_| PortError::Protocol("fixture pending poisoned".into()))? = None;
        Ok(())
    }
}

struct ScriptSource(Arc<ScriptPort>, &'static str);
impl HostedConnector for ScriptSource {
    fn alias(&self) -> &str {
        self.1
    }
    fn node(&self) -> &str {
        self.1
    }
    fn verify(&self) -> Result<(), PortError> {
        Ok(())
    }
    fn workers(&self) -> Result<Vec<Arc<dyn HostedConnector>>, PortError> {
        Ok(Vec::new())
    }
    fn verify_caller(&self) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn supports_plan_status(&self) -> bool {
        self.0.board.local_grant.load(Ordering::SeqCst)
    }
    fn begin_mutation(
        &self,
        id: &str,
        _: &str,
        _: Option<&str>,
    ) -> Result<Box<dyn HostedMutation>, PortError> {
        let mut pending = self
            .0
            .pending
            .lock()
            .map_err(|_| PortError::Protocol("fixture pending poisoned".into()))?;
        if pending.is_some() {
            return Err(PortError::Busy("review required".into()));
        }
        *pending = Some(id.to_owned());
        Ok(Box::new(ScriptReceipt(self.0.pending.clone())))
    }
    fn receipts(&self) -> Result<Vec<String>, PortError> {
        self.0
            .pending
            .lock()
            .map(|pending| pending.iter().cloned().collect())
            .map_err(|_| PortError::Protocol("fixture pending poisoned".into()))
    }
    fn review(&self, id: &str) -> Result<(), PortError> {
        let mut pending = self
            .0
            .pending
            .lock()
            .map_err(|_| PortError::Protocol("fixture pending poisoned".into()))?;
        if pending.as_deref() != Some(id) {
            return Err(PortError::NotFound);
        }
        *pending = None;
        Ok(())
    }
    fn connect(&self) -> PortFuture<'_, Arc<dyn SessionPort>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn SessionPort>) })
    }
}

fn source() -> Arc<ScriptPort> {
    source_with_id(SessionId::new())
}

fn source_with_id(session_id: SessionId) -> Arc<ScriptPort> {
    Arc::new(ScriptPort {
        row: SessionSummary {
            session_id,
            title: None,
            tenant: None,
            state: HostedState::Idle,
            attached: 0,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            model: None,
        },
        creates: AtomicUsize::new(0),
        attaches: AtomicUsize::new(0),
        detaches: AtomicUsize::new(0),
        submits: Mutex::new(Vec::new()),
        submit_reply: Mutex::new(None),
        revoke_submit: AtomicBool::new(false),
        pending: Arc::default(),
        board: Board::default(),
    })
}

async fn event(driver: &mut Driver) -> TestResult<DriverEvent> {
    tokio::time::timeout(Duration::from_secs(3), driver.events.recv())
        .await
        .map_err(ctx("hosted fixture deadline"))?
        .ok_or(TestError::Missing("hosted driver event"))
}

async fn attached(driver: &mut Driver) -> TestResult<Attached> {
    loop {
        if let DriverEvent::Attached(attachment) = event(driver).await? {
            return Ok(attachment);
        }
    }
}

#[tokio::test]
async fn plan_status_requires_local_opt_in_ack_live_dialog_and_exact_attachment() -> TestResult {
    for (enabled, ack) in [(false, true), (true, false), (true, true)] {
        let port = source();
        port.board.local_grant.store(enabled, Ordering::SeqCst);
        port.board.ack.store(ack, Ordering::SeqCst);
        let source: Arc<dyn HostedConnector> = Arc::new(ScriptSource(port.clone(), "local"));
        let (updates, mut events) = mpsc::channel(8);
        let mut ops = RemoteSessionOps::new(source.clone(), Visit::new(), updates);
        ops.connection = Some(connect(source).await.map_err(ctx("connect"))?);
        let session = ops.reference(port.row.session_id.clone());
        ops.open(session.clone(), false, None)
            .await
            .map_err(ctx("attach"))?;
        let Ok(DriverEvent::Attached(attached)) = events.try_recv() else {
            return Err(TestError::Missing("plan status attachment"));
        };
        assert_eq!(attached.ready_head, Some(Cursor::start(0)));
        let head = attached.status_head;
        let current = attached.reference;
        let stale = AttachmentRef::new(session);
        let dialog = Arc::new(());
        let ticket = Arc::downgrade(&dialog);
        assert!(ops.read_plan_status(&stale, head, &ticket).await.is_err());
        assert!(
            ops.read_plan_status(&current, Cursor::start(9), &ticket)
                .await
                .is_err()
        );
        assert!(
            ops.read_plan_status(&current, head, &std::sync::Weak::new())
                .await
                .is_err()
        );
        assert_eq!(port.board.reads.load(Ordering::SeqCst), 0);
        ops.on_action(Action::PlanStatus(current.clone(), head, ticket.clone()))
            .await;
        let Ok(DriverEvent::PlanStatus(returned, result)) = events.try_recv() else {
            return Err(TestError::Missing("plan status response"));
        };
        assert!(ticket.ptr_eq(&returned));
        if enabled && ack {
            let snapshot = result.ok_or(TestError::Missing("granted plan status"))?;
            assert!(snapshot.matches(&current.session.id, head));
            assert_eq!(
                snapshot.project(|reply, _| reply.plan.as_ref().map(|plan| plan.revision)),
                Some(Some(3))
            );
            port.board.revoked.store(true, Ordering::SeqCst);
            assert!(snapshot.project(|_, _| ()).is_none());
            assert_eq!(port.board.reads.load(Ordering::SeqCst), 2);
        } else {
            assert!(result.is_none());
            assert_eq!(port.board.reads.load(Ordering::SeqCst), 0);
        }
        assert!(port.pending.lock().map_err(ctx("receipt"))?.is_none());
        assert!(port.submits.lock().map_err(ctx("submits"))?.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn replay_keeps_exact_attachment_and_plan_cursor_before_submit_is_ready() -> TestResult {
    let port = source();
    let session_id = port.row.session_id.clone();
    let (updates, mut events) = mpsc::channel(8);
    let mut ops = RemoteSessionOps::new(
        Arc::new(ScriptSource(port, "worker")),
        Visit::new(),
        updates,
    );
    let target = AttachmentRef::new(ops.reference(session_id.clone()));
    let head = Cursor {
        generation: 3,
        durable: 10,
        live: 0,
    };
    ops.selected = Some(Selection {
        reference: target.clone(),
        replay: Replay::new(7, head, Cursor { durable: 8, ..head }),
        status_head: head,
        caps: ClientCaps::OBSERVE,
        state: HostedState::Idle,
        active: None,
        approvals: BTreeMap::new(),
        frames: Some(Box::new(OpenStream)),
    });
    let cursor = Cursor {
        generation: 3,
        durable: 9,
        live: 2,
    };
    let frame = FrameEnvelope {
        session_id,
        cursor,
        frame: SessionFrame::Turn(TurnEvent::PlanUpdated {
            plan_id: "release".into(),
            revision: 6,
            summary: "prepare".into(),
        }),
    };
    let mut stale = frame.clone();
    stale.cursor.generation = 2;
    ops.on_frame(stale).await;
    ops.on_frame(frame.clone()).await;
    ops.on_frame(frame).await;
    let Ok(DriverEvent::Frame(reference, envelope, ready)) = events.try_recv() else {
        return Err(TestError::Missing("accepted plan frame"));
    };
    assert!(reference.same(&target));
    assert_eq!(envelope.session_id, target.session.id);
    assert_eq!(envelope.cursor, cursor);
    assert_eq!(ready, None);
    assert!(matches!(
        envelope.frame,
        SessionFrame::Turn(TurnEvent::PlanUpdated { revision: 6, .. })
    ));
    assert!(matches!(
        events.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    Ok(())
}

#[tokio::test]
async fn hosted_discovery_has_no_creation_or_attachment_effect() -> TestResult {
    let port = source();
    let mut driver = Driver::start(Arc::new(ScriptSource(port.clone(), "initial")), None);
    let DriverEvent::Sources(rows) = event(&mut driver).await? else {
        return Err(TestError::Missing("read-only worker session listing"));
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(port.creates.load(Ordering::SeqCst), 0);
    assert_eq!(port.attaches.load(Ordering::SeqCst), 0);
    driver.finish().await;
    Ok(())
}

#[tokio::test]
async fn lost_submit_ack_redials_without_repeating_a_mutation() -> TestResult {
    let port = source();
    let mut driver = Driver::start(
        Arc::new(ScriptSource(port.clone(), "initial")),
        Some(port.row.session_id.as_str().to_owned()),
    );
    let prior = attached(&mut driver).await?;
    let head = prior
        .ready_head
        .ok_or(TestError::Missing("observed durable head"))?;
    driver
        .send(
            &driver.initial_visit,
            Action::Submit(
                prior.reference.clone(),
                head,
                "one explicit submission".into(),
            ),
        )
        .map_err(|_| TestError::Missing("hosted request queue"))?;
    let mut unknown = None;
    let current = loop {
        match event(&mut driver).await? {
            DriverEvent::Notice(message) if message.contains("Submit outcome unknown") => {
                unknown = Some(message)
            }
            DriverEvent::SubmitRefused(..) => {
                return Err(TestError::Unexpected(
                    "an uncertain submission was reported as refused".into(),
                ));
            }
            DriverEvent::Attached(attachment) => break attachment,
            _ => {}
        }
    };
    // An input captured before redial cannot use the new attachment's authority,
    // even when the pinned worker, durable head and session ID are unchanged.
    assert_eq!(prior.reference.session, current.reference.session);
    driver
        .send(
            &driver.initial_visit,
            Action::Submit(prior.reference, head, "old attachment".into()),
        )
        .map_err(|_| TestError::Missing("hosted request queue after redial"))?;
    let refused = refused_until(&mut driver, "selected session changed").await?;
    assert_eq!(refused, ["old attachment"]);
    driver.finish().await;
    let records = port
        .submits
        .lock()
        .map_err(ctx("submitted request recorder"))?;
    let [request] = records.as_slice() else {
        return Err(TestError::Missing("exactly one submit"));
    };
    assert_eq!(request.text, "one explicit submission");
    assert_eq!(request.expect_head, head);
    assert!(!request.force);
    assert!(unknown.is_some_and(|message| message.contains(&request.client_msg_id)));
    assert_eq!(port.attaches.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn revocation_after_submit_preserves_the_original_unknown_receipt() -> TestResult {
    let port = source();
    port.revoke_submit.store(true, Ordering::SeqCst);
    let mut driver = Driver::start(
        Arc::new(ScriptSource(port.clone(), "original")),
        Some(port.row.session_id.as_str().into()),
    );
    let observed = attached(&mut driver).await?;
    let head = observed
        .ready_head
        .ok_or(TestError::Missing("first durable head"))?;
    send(
        &driver,
        &driver.initial_visit,
        Action::Submit(observed.reference, head, "one mutation".into()),
    )?;
    loop {
        match event(&mut driver).await? {
            DriverEvent::Connection("access revoked") => break,
            DriverEvent::SubmitRefused(..) => {
                return Err(TestError::Unexpected(
                    "an uncertain submission was reported as refused".into(),
                ));
            }
            _ => {}
        }
    }
    {
        let submits = port.submits.lock().map_err(ctx("submit effects"))?;
        let [sent] = submits.as_slice() else {
            return Err(TestError::Missing("one applied submit"));
        };
        let pending = port
            .pending
            .lock()
            .map_err(ctx("pending recovery receipt"))?;
        assert_eq!(pending.as_deref(), Some(sent.client_msg_id.as_str()));
    }
    driver.finish().await;
    Ok(())
}

#[tokio::test]
async fn a_typed_refusal_returns_the_whole_draft_once_and_settles_the_receipt() -> TestResult {
    let draft = "first line\nsecond line";
    for reply in [
        SubmitResult::QueueFull,
        SubmitResult::Denied {
            reason: "steering is closed".into(),
        },
    ] {
        let port = source();
        *port.submit_reply.lock().map_err(ctx("scripted reply"))? = Some(reply);
        let mut driver = Driver::start(
            Arc::new(ScriptSource(port.clone(), "worker")),
            Some(port.row.session_id.as_str().into()),
        );
        let observed = attached(&mut driver).await?;
        let head = observed
            .ready_head
            .ok_or(TestError::Missing("observed durable head"))?;
        send(
            &driver,
            &driver.initial_visit,
            Action::Submit(observed.reference, head, draft.into()),
        )?;
        send(&driver, &driver.initial_visit, Action::Receipts)?;
        let refused = refused_until(&mut driver, "No pending hosted receipts.").await?;
        assert_eq!(refused, [draft]);
        assert!(port.pending.lock().map_err(ctx("receipt"))?.is_none());
        assert_eq!(port.submits.lock().map_err(ctx("submits"))?.len(), 1);
        assert_eq!(port.attaches.load(Ordering::SeqCst), 1);
        driver.finish().await;
    }
    Ok(())
}

#[tokio::test]
async fn an_accepted_submission_is_not_returned_as_a_draft() -> TestResult {
    let port = source();
    *port.submit_reply.lock().map_err(ctx("scripted reply"))? =
        Some(SubmitResult::Accepted { position: 0 });
    let mut driver = Driver::start(
        Arc::new(ScriptSource(port.clone(), "worker")),
        Some(port.row.session_id.as_str().into()),
    );
    let observed = attached(&mut driver).await?;
    let head = observed
        .ready_head
        .ok_or(TestError::Missing("observed durable head"))?;
    send(
        &driver,
        &driver.initial_visit,
        Action::Submit(observed.reference, head, "accepted".into()),
    )?;
    send(&driver, &driver.initial_visit, Action::Receipts)?;
    let refused = refused_until(&mut driver, "No pending hosted receipts.").await?;
    assert!(refused.is_empty());
    assert_eq!(port.submits.lock().map_err(ctx("submits"))?.len(), 1);
    driver.finish().await;
    Ok(())
}

#[tokio::test]
async fn a_stale_submit_returns_the_draft_and_resubscribes_without_resending() -> TestResult {
    let port = source();
    *port.submit_reply.lock().map_err(ctx("scripted reply"))? = Some(SubmitResult::Stale {
        head: Cursor {
            durable: 4,
            ..Cursor::start(0)
        },
    });
    let mut driver = Driver::start(
        Arc::new(ScriptSource(port.clone(), "worker")),
        Some(port.row.session_id.as_str().into()),
    );
    let prior = attached(&mut driver).await?;
    let head = prior
        .ready_head
        .ok_or(TestError::Missing("observed durable head"))?;
    send(
        &driver,
        &driver.initial_visit,
        Action::Submit(prior.reference.clone(), head, "stale draft".into()),
    )?;
    let current = attached(&mut driver).await?;
    assert_eq!(current.reference.session, prior.reference.session);
    assert!(!current.reference.same(&prior.reference));
    // The reported head was never delivered and must not become ready.
    assert_eq!(current.ready_head, Some(head));
    send(&driver, &driver.initial_visit, Action::Receipts)?;
    let refused = refused_until(&mut driver, "No pending hosted receipts.").await?;
    assert_eq!(refused, ["stale draft"]);
    assert_eq!(port.attaches.load(Ordering::SeqCst), 2);
    assert_eq!(port.submits.lock().map_err(ctx("submits"))?.len(), 1);
    driver.finish().await;
    Ok(())
}

#[tokio::test]
async fn a_submit_behind_the_ready_head_is_refused_before_any_effect() -> TestResult {
    let port = source();
    let source: Arc<dyn HostedConnector> = Arc::new(ScriptSource(port.clone(), "worker"));
    let (updates, mut events) = mpsc::channel(8);
    let mut ops = RemoteSessionOps::new(source.clone(), Visit::new(), updates);
    ops.connection = Some(connect(source).await.map_err(ctx("connect"))?);
    let target = AttachmentRef::new(ops.reference(port.row.session_id.clone()));
    let head = Cursor {
        generation: 3,
        durable: 10,
        live: 0,
    };
    ops.selected = Some(Selection {
        reference: target.clone(),
        replay: Replay::new(7, head, head),
        status_head: head,
        caps: ClientCaps::OPERATE,
        state: HostedState::Idle,
        active: None,
        approvals: BTreeMap::new(),
        frames: Some(Box::new(OpenStream)),
    });
    let older = Cursor { durable: 9, ..head };
    ops.on_action(Action::Submit(target.clone(), older, "early draft".into()))
        .await;
    let Ok(DriverEvent::SubmitRefused(reference, text)) = events.try_recv() else {
        return Err(TestError::Missing("refused draft"));
    };
    assert!(reference.same(&target));
    assert_eq!(text, "early draft");
    assert!(matches!(
        events.try_recv(),
        Ok(DriverEvent::Notice(message)) if message.contains("transcript advanced")
    ));
    assert!(events.try_recv().is_err());
    assert!(port.submits.lock().map_err(ctx("submits"))?.is_empty());
    assert!(port.pending.lock().map_err(ctx("receipt"))?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_submit_queued_behind_a_worker_switch_returns_its_draft() -> TestResult {
    let a = source();
    let b = source();
    let mut driver = Driver::start(
        Arc::new(ScriptSource(a.clone(), "first")),
        Some(a.row.session_id.as_str().into()),
    );
    let initial = driver.initial_visit.clone();
    let observed = attached(&mut driver).await?;
    let head = observed
        .ready_head
        .ok_or(TestError::Missing("observed durable head"))?;
    send(
        &driver,
        &initial,
        Action::Switch(Arc::new(ScriptSource(b.clone(), "second"))),
    )?;
    send(
        &driver,
        &initial,
        Action::Submit(observed.reference, head, "queued draft".into()),
    )?;
    let _ = switched(&mut driver).await?;
    let refused = refused_until(&mut driver, "The worker changed").await?;
    assert_eq!(refused, ["queued draft"]);
    assert!(a.submits.lock().map_err(ctx("first recorder"))?.is_empty());
    assert!(b.submits.lock().map_err(ctx("second recorder"))?.is_empty());
    driver.finish().await;
    Ok(())
}

#[tokio::test]
async fn switching_workers_rotates_the_visit_and_lists_only() -> TestResult {
    let a = source();
    let b = source_with_id(a.row.session_id.clone());
    let first: Arc<dyn HostedConnector> = Arc::new(ScriptSource(a.clone(), "first"));
    let other: Arc<dyn HostedConnector> = Arc::new(ScriptSource(b.clone(), "second"));
    let mut driver = Driver::start(first.clone(), Some(a.row.session_id.as_str().into()));
    let initial = driver.initial_visit.clone();
    let previous = attached(&mut driver).await?;
    let head = previous
        .ready_head
        .ok_or(TestError::Missing("first durable head"))?;
    send(
        &driver,
        &initial,
        Action::Submit(previous.reference.clone(), head, "explicit prompt".into()),
    )?;
    loop {
        if matches!(event(&mut driver).await?, DriverEvent::Notice(message) if message.contains("Submit outcome unknown"))
        {
            break;
        }
    }

    send(&driver, &initial, Action::Switch(other.clone()))?;
    send(&driver, &initial, Action::New(Some("old visit".into())))?;
    let second = switched(&mut driver).await?;
    let equal_id = listed(&mut driver).await?;
    assert_eq!(equal_id.id, previous.reference.session.id);
    assert_ne!(equal_id, previous.reference.session);
    assert_eq!(b.creates.load(Ordering::SeqCst), 0);
    assert_eq!(b.attaches.load(Ordering::SeqCst), 0);
    assert!(a.pending.lock().map_err(ctx("fixture pending"))?.is_some());

    send(
        &driver,
        &second,
        Action::Attach(previous.reference.session.clone()),
    )?;
    loop {
        if matches!(event(&mut driver).await?, DriverEvent::Notice(message) if message.contains("different source"))
        {
            break;
        }
    }
    assert_eq!(b.attaches.load(Ordering::SeqCst), 0);
    assert!(b.submits.lock().map_err(ctx("second recorder"))?.is_empty());

    send(&driver, &second, Action::Switch(first))?;
    let returned = switched(&mut driver).await?;
    let reopened = listed(&mut driver).await?;
    assert_ne!(reopened, previous.reference.session);
    send(&driver, &returned, Action::Attach(reopened))?;
    let current = attached(&mut driver).await?;
    send(
        &driver,
        &returned,
        Action::Submit(current.reference, head, "must review".into()),
    )?;
    loop {
        if matches!(event(&mut driver).await?, DriverEvent::Notice(message) if message.contains("review required"))
        {
            break;
        }
    }
    assert_eq!(a.submits.lock().map_err(ctx("first recorder"))?.len(), 1);
    send(&driver, &returned, Action::Switch(other))?;
    let _ = switched(&mut driver).await?;
    assert_eq!(a.detaches.load(Ordering::SeqCst), 1);
    assert_eq!(b.creates.load(Ordering::SeqCst), 0);
    driver.finish().await;
    Ok(())
}

fn send(driver: &Driver, visit: &Visit, action: Action) -> TestResult {
    driver
        .send(visit, action)
        .map_err(|_| TestError::Missing("hosted request queue"))
}

/// Drafts returned before the first notice containing `end`.
async fn refused_until(driver: &mut Driver, end: &str) -> TestResult<Vec<String>> {
    let mut refused = Vec::new();
    loop {
        match event(driver).await? {
            DriverEvent::SubmitRefused(_, text) => refused.push(text),
            DriverEvent::Notice(message) if message.contains(end) => return Ok(refused),
            _ => {}
        }
    }
}

async fn switched(driver: &mut Driver) -> TestResult<Visit> {
    loop {
        if let DriverEvent::Switched(visit, _) = event(driver).await? {
            return Ok(visit);
        }
    }
}

async fn listed(driver: &mut Driver) -> TestResult<SessionRef> {
    loop {
        if let DriverEvent::Sources(rows) = event(driver).await? {
            return rows
                .into_iter()
                .next()
                .map(|(reference, _)| reference)
                .ok_or(TestError::Missing("listed worker session"));
        }
    }
}
