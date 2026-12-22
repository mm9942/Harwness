use std::sync::mpsc;
use std::time::{Duration, Instant};

use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
use harw_protocol::agent_tools::{ToolScope, digest};
use harw_protocol::session_wire::ToolDescriptor;
use harw_protocol::{ToolApproval, ToolPlacement};

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct OfflineSigner;

impl InternalServiceSigner for OfflineSigner {
    fn sign_service<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> crate::BoxFuture<'a, Result<Vec<u8>, crate::SigningError>> {
        Box::pin(async { Err(crate::SigningError) })
    }
}

fn context(root: &std::path::Path) -> TestResult<AgentToolContext> {
    let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[1; 32]).map_err(|_| "fixture key")?;
    Ok(AgentToolContext::new(
        "caller",
        key.public_key().as_ref().to_vec(),
        OfflineSigner,
        root.join("state"),
        root.join("cache"),
    )?)
}

struct ConfirmingPort {
    catalog: ScopedTools,
    confirmations: mpsc::Sender<Instant>,
    pending_call: Option<PendingCall>,
    renewal: Arc<tokio::sync::Notify>,
}

struct PendingCall {
    started: tokio::sync::mpsc::Sender<ToolCallId>,
    cancelled: mpsc::Sender<ToolCallId>,
}

impl AgentToolPort for ConfirmingPort {
    fn require_current(&self) -> Result<(), PortError> {
        Ok(())
    }

    fn hello_agent_tools(&self, _: HelloParams) -> PortFuture<'_, HelloAck> {
        Box::pin(async { Err(PortError::Protocol("fixture already negotiated".into())) })
    }

    fn list_scoped_tools(&self) -> PortFuture<'_, ScopedTools> {
        Box::pin(async {
            let _ = self.confirmations.send(Instant::now());
            Ok(self.catalog.clone())
        })
    }

    fn call_bound_tool(&self, request: BoundToolCall) -> PortFuture<'_, ToolCallResultFrame> {
        Box::pin(async move {
            let Some(call) = &self.pending_call else {
                return Err(PortError::Protocol(
                    "fixture only confirms a catalog".into(),
                ));
            };
            let _ = call.started.send(request.call.call_id).await;
            std::future::pending().await
        })
    }

    fn cancel_bound_tool(&self, request: ToolCancelParams) -> PortFuture<'_, ()> {
        Box::pin(async move {
            if let Some(call) = &self.pending_call {
                let _ = call.cancelled.send(request.call_id);
            }
            Ok(())
        })
    }
}

impl RenewablePort for ConfirmingPort {
    fn wait_for_renewal(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.renewal.notified())
    }
}

fn confirming_port(
    context: &AgentToolContext,
    confirmations: mpsc::Sender<Instant>,
) -> TestResult<(ConfirmingPort, ScopedToolTarget)> {
    let node_key = ContentDigest::of(b"fixture destination key");
    let target = ScopedToolTarget {
        node: NodeId::try_from_str("destination")?,
        node_key: *node_key.as_bytes(),
        caller: context.0.node.node_id().clone(),
        caller_key: context.0.key,
        runtime: RuntimeBinding::StandaloneSession {
            instance: RuntimeInstanceId::new(),
        },
        tenant: TenantId::try_from_str("tenant")?,
        session: harw_types::SessionId::new(),
        workspace: WorkspaceId::try_from_str("docs")?,
        host_epoch: 7,
        publication: None,
    };
    let tools = vec![ToolDescriptor {
        name: "fs.read".into(),
        description: "Read a workspace file".into(),
        input_schema: json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
            "additionalProperties": false,
        }),
        approval: ToolApproval::Never,
        placement: ToolPlacement::Gateway {
            node: Some("destination".into()),
        },
        parallel_safe: true,
    }];
    let scope = ToolScope {
        node: target.node.clone(),
        node_key,
        caller: target.caller.clone(),
        caller_key: target.caller_key,
        agent: "agent:caller".into(),
        runtime: target.runtime.clone(),
        tenant: target.tenant.clone(),
        session: target.session.clone(),
        workspace: target.workspace.clone(),
        host_epoch: target.host_epoch,
        connection: 10,
        publication: None,
        policy: ContentDigest::of(b"fixture policy"),
        grant_revision: 3,
        descriptors: digest(&tools)?,
    };
    Ok((
        ConfirmingPort {
            catalog: ScopedTools { scope, tools },
            confirmations,
            pending_call: None,
            renewal: Arc::default(),
        },
        target,
    ))
}

#[tokio::test(flavor = "current_thread")]
async fn scoped_source_confirms_while_the_embedding_executor_is_blocked() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let owner = Arc::downgrade(&context.0);
    let (progress, confirmations) = mpsc::channel();
    let opened = confirming_port(&context, progress)?;
    let session = context.0.admit(Box::pin(async move { Ok(opened) })).await?;
    drop(context);

    // Keep the single executor worker occupied, as synchronous session
    // assembly can. Wait across the original confirmation deadline.
    let first = confirmations.recv_timeout(Duration::from_secs(5))?;
    let beyond_initial_deadline = first + Duration::from_secs(3);
    loop {
        let next = confirmations.recv_timeout(Duration::from_secs(5)).map_err(
            |_| "the scoped source stopped confirming while the embedding executor was blocked",
        )?;
        if next > beyond_initial_deadline {
            break;
        }
    }
    assert_eq!(session.catalog()?.len(), 1);
    assert!(owner.upgrade().is_some(), "the session owns the executor");

    // The test port is retained by the same scope as a real wire client.
    // Closing its progress channel proves the refresh task dropped it too.
    drop(session);
    tokio::time::timeout(Duration::from_secs(3), async {
        while owner.upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    while confirmations.try_recv().is_ok() {}
    assert!(matches!(
        confirmations.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn a_due_renewal_reaches_the_owner_and_leaves_the_session_usable() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    let (progress, _confirmations) = mpsc::channel();
    let (wire, target) = confirming_port(&context, progress)?;
    let due = wire.renewal.clone();
    let session = context
        .0
        .admit(Box::pin(async move { Ok((wire, target)) }))
        .await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(20), session.wait_for_renewal())
            .await
            .is_err(),
        "nothing is due yet"
    );
    due.notify_one();
    tokio::time::timeout(Duration::from_secs(3), session.wait_for_renewal()).await?;
    assert_eq!(session.catalog()?.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_a_scoped_connect_aborts_pending_admission() -> TestResult {
    let temp = tempfile::tempdir()?;
    let context = context(temp.path())?;
    assert!(context.0.executor.get().is_none());

    let (begin, began) = tokio::sync::oneshot::channel();
    let (mut keep_pending, closed) = tokio::sync::oneshot::channel::<()>();
    let mut connect = Box::pin(context.0.admit(Box::pin(async move {
        let _ = begin.send(());
        let _ = closed.await;
        Err::<(ConfirmingPort, ScopedToolTarget), _>(SdkError::invalid(
            "admission",
            "the pending fixture closed",
        ))
    })));
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            result = &mut connect => panic!("the pending fixture connected: {result:?}"),
            started = began => started,
        }
    })
    .await??;
    drop(connect);
    tokio::time::timeout(Duration::from_secs(3), keep_pending.closed()).await?;
    Ok(())
}

#[test]
fn dropping_a_call_after_the_embedder_stops_cancels_the_exact_connection() -> TestResult {
    let temp = tempfile::tempdir()?;
    let caller = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let context = context(temp.path())?;
    let (progress, _confirmations) = mpsc::channel();
    let (mut wire, target) = confirming_port(&context, progress)?;
    let (sent, mut began) = tokio::sync::mpsc::channel(1);
    let (cancel, cancelled) = mpsc::channel();
    wire.pending_call = Some(PendingCall {
        started: sent,
        cancelled: cancel,
    });
    let session = caller.block_on(context.0.admit(Box::pin(async move { Ok((wire, target)) })))?;
    let call = session.prepare(AgentTool::ReadFile, "file.txt")?;
    let mut execute = Box::pin(call.run());
    let started = caller
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(3), async {
                tokio::select! {
                    result = &mut execute => panic!("the pending fixture finished: {result:?}"),
                    id = began.recv() => id,
                }
            })
            .await
        })?
        .ok_or("the scoped call did not start")?;
    drop(caller);
    drop(execute);
    assert_eq!(cancelled.recv_timeout(Duration::from_secs(3))?, started);
    Ok(())
}
