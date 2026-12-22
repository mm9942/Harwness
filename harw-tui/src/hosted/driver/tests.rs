use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::hosted::HostedMutation;
use harw_protocol::PortFuture;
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
    revoke_submit: AtomicBool,
    pending: Arc<Mutex<Option<String>>>,
}

fn unused<T: Send + 'static>() -> PortFuture<'static, T> {
    Box::pin(async { Err(PortError::Protocol("wrong RPC in fixture".into())) })
}

impl SessionPort for ScriptPort {
    fn hello(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
        Box::pin(async {
            Ok(HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                host_epoch: 7,
                granted: ClientCaps::OPERATE,
                features: Vec::new(),
            })
        })
    }
    fn list(&self) -> PortFuture<'_, Vec<SessionSummary>> {
        Box::pin(async { Ok(vec![self.row.clone()]) })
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
                    head: Cursor::start(0),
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
            if self.revoke_submit.load(Ordering::SeqCst) {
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
        revoke_submit: AtomicBool::new(false),
        pending: Arc::default(),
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
    loop {
        if matches!(event(&mut driver).await?, DriverEvent::Notice(message) if message.contains("selected session changed"))
        {
            break;
        }
    }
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
        if matches!(
            event(&mut driver).await?,
            DriverEvent::Connection("access revoked")
        ) {
            break;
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
