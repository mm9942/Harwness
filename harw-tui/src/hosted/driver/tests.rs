use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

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
    submits: Mutex<Vec<SubmitParams>>,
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
            Err(PortError::Transport("reply lost".into()))
        })
    }
    fn detach(&self, _: SessionId) -> PortFuture<'_, ()> {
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

struct ScriptSource(Arc<ScriptPort>);
impl HostedConnector for ScriptSource {
    fn alias(&self) -> &str {
        "fixture"
    }
    fn node(&self) -> &str {
        "fixture-node"
    }
    fn verify(&self) -> Result<(), PortError> {
        Ok(())
    }
    fn connect(&self) -> PortFuture<'_, Arc<dyn SessionPort>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn SessionPort>) })
    }
}

fn source() -> Arc<ScriptPort> {
    Arc::new(ScriptPort {
        row: SessionSummary {
            session_id: SessionId::new(),
            title: None,
            tenant: None,
            state: HostedState::Idle,
            attached: 0,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            model: None,
        },
        creates: AtomicUsize::new(0),
        attaches: AtomicUsize::new(0),
        submits: Mutex::new(Vec::new()),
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
async fn hosted_discovery_has_no_creation_or_attachment_effect() -> TestResult {
    let port = source();
    let mut driver = Driver::start(Arc::new(ScriptSource(port.clone())), None);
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
        Arc::new(ScriptSource(port.clone())),
        Some(port.row.session_id.as_str().to_owned()),
    );
    let prior = attached(&mut driver).await?;
    let head = prior
        .ready_head
        .ok_or(TestError::Missing("observed durable head"))?;
    driver
        .send(Action::Submit(
            prior.reference.clone(),
            head,
            "one explicit submission".into(),
        ))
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
        .send(Action::Submit(
            prior.reference,
            head,
            "old attachment".into(),
        ))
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
