//! A single harmless turn waits for the controller's authenticated receipt.
//! The Client sends one submit. Its original attachment and JobStore lease
//! remain live throughout the independently managed Internal handover.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use harw_node_listener::{DeviceRecord, DeviceRegistry, NodeListener, RegistryIdentityMapper};
use harw_node_transport::{ClientOptions, NodeTransportServer, PinnedPeers, ServerOptions};
use harw_protocol::{
    SessionFrame, SessionPort,
    channel::CLIENT_ONION_SERVICE,
    session_wire::{
        AttachAck, AttachParams, CreateParams, HostedState, SubmitParams, SubmitResult,
    },
};
use harw_session_host::{
    HostConfig, SessionHost,
    approvals::MemoryApprovals,
    driver::{
        CancelSignal, DriverEvent, DriverFuture, EventSink, Setting, TurnDriver, TurnInput,
        TurnOutcome,
    },
    replay::MemoryTranscripts,
};
use harw_session_remote::{ConnectOptions, RemotePort};
use harw_session_store::{
    ClaimRequest, CompleteRequest, JobEventSink, JobLifecycleEvent, JobStore,
};
use harw_session_ws::WsLimits;
use harw_types::{DeviceId, PermissionTier, SessionId, TenantId, WorkId};

use super::*;

const JOB_LEASE: Duration = Duration::from_secs(30 * 60);

pub(super) struct Client {
    pub(super) listener: NodeListener,
    pub(super) gateway: NodeIdentity,
    host: Arc<SessionHost>,
    phone: LocalNode,
    worker: Arc<ReceiptWorker>,
}

impl Client {
    pub(super) fn provision(root: &Path) -> TestResult<(Self, OnionServiceSpec)> {
        let (gateway, signer) = fixture::identity("fixture-gateway")?;
        let (device, phone_signer) = fixture::identity("fixture-phone")?;
        let mut pins = PinnedPeers::new();
        pins.pin_identity(&device)?;
        DeviceRegistry::new(root).enroll(&DeviceRecord {
            node_id: device.node_id.clone(),
            device: DeviceId::try_from_str("device")?,
            tenant: TenantId::try_from_str("acme")?,
            tier: PermissionTier::Operator,
            revoked: false,
            label: "fixture".into(),
            approve_optin: false,
        })?;
        let worker = Arc::new(ReceiptWorker {
            root: root.to_owned(),
            work_id: WorkId::new(),
            starts: AtomicUsize::new(0),
            release: tokio::sync::Notify::new(),
        });
        let host = Arc::new(SessionHost::open(
            HostConfig::new(root.join("host")),
            worker.clone(),
            Arc::new(MemoryTranscripts::new()),
            Arc::new(MemoryApprovals::new()),
        )?);
        let listener = NodeListener::new(
            NodeTransportServer::new(
                LocalNode::new(gateway.clone(), signer),
                Arc::new(pins),
                ServerOptions::default(),
            )?,
            host.clone(),
            Arc::new(RegistryIdentityMapper::new(root)),
            WsLimits::default(),
        );
        let spec = fixture::spec(
            root,
            "client-chat",
            CLIENT_ONION_SERVICE,
            OnionPlane::Client,
            1,
            40,
        )?;
        Ok((
            Self {
                listener,
                gateway,
                host,
                phone: LocalNode::new(device, phone_signer),
                worker,
            },
            spec,
        ))
    }

    pub(super) async fn observe(
        &self,
        dial: &OnionClient,
        publication: &OnionPublication,
        transition: impl std::future::Future<Output = TestResult<CommittedAck>>,
    ) -> TestResult<CommittedAck> {
        let io = dial.dial_with_retry(publication.locator(), DIAL).await?;
        let mut pins = PinnedPeers::new();
        pins.pin_identity(&self.gateway)?;
        let chat = RemotePort::new(
            harw_session_remote::conn::connect_node_over(
                io,
                &self.gateway.node_id,
                &self.phone,
                &pins,
                ConnectOptions::new("held Client cursor"),
                &ClientOptions::default(),
            )
            .await?,
        );
        let session = timeout(RPC, chat.create(CreateParams::default()))
            .await??
            .session_id;
        let (attached, mut frames) = timeout(
            RPC,
            chat.attach(AttachParams {
                session_id: session.clone(),
                from: None,
                profile: Default::default(),
                tail_items: 1,
            }),
        )
        .await??;
        assert_eq!(attached.session.session_id, session);
        assert_eq!(attached.host_epoch, self.host.epoch());
        let first = timeout(RPC, frames.next())
            .await??
            .ok_or("missing initial presence")?;
        assert_eq!(first.session_id, session);
        assert_eq!(first.cursor, attached.head);
        assert!(matches!(first.frame, SessionFrame::Presence { .. }));
        let submit = SubmitParams {
            session_id: session.clone(),
            text: "Read the Internal receipt".into(),
            client_msg_id: "read-internal-confirmation".into(),
            expect_head: attached.head,
            force: false,
            images: Vec::new(),
            files: Vec::new(),
            rewind_before: None,
        };
        assert!(matches!(
            timeout(RPC, chat.submit(submit)).await??,
            SubmitResult::Accepted { position: 0 }
        ));
        let worker = &self.worker;
        let read = || {
            let job = Arc::clone(worker);
            tokio::task::spawn_blocking(move || JobStore::new(&job.root).get(&job.work_id))
        };
        expect_job(&mut *frames, &attached, &worker.work_id, "running").await?;
        let running = read().await??;
        assert_eq!(running.job.id, worker.work_id);
        assert_eq!(running.input["session"], serde_json::to_value(&session)?);
        assert_eq!(
            (running.lease_epoch, running.revision, running.job.attempts),
            (1, 1, 0)
        );
        assert!(running.lease.is_some() && running.completion.is_none());
        let ack = transition.await?;
        let held = read().await??;
        assert!(held.lease == running.lease && held.cancellation.is_none());
        assert_eq!(held.revision, running.revision);
        assert_eq!(worker.starts.load(Ordering::SeqCst), 1);
        assert!(publication.is_live() && !chat.connection().peer_revoked());
        let list = timeout(RPC, chat.list()).await??;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].session_id, session);
        assert_eq!(list[0].state, HostedState::Running);
        assert_eq!(list[0].attached, 1);
        assert_eq!(self.host.epoch(), attached.host_epoch);
        self.host.heartbeat();
        let beat = timeout(RPC, frames.next())
            .await??
            .ok_or("lost Client observer")?;
        assert_eq!(beat.session_id, session);
        assert_eq!(beat.cursor, attached.head);
        assert!(matches!(beat.frame, SessionFrame::Heartbeat));
        worker.release.notify_one();
        expect_job(&mut *frames, &attached, &worker.work_id, "completed").await?;
        let completed = read().await??;
        assert_eq!(completed.job.id, worker.work_id);
        assert_eq!(
            (
                completed.lease_epoch,
                completed.revision,
                completed.job.attempts
            ),
            (1, 2, 0)
        );
        assert!(completed.lease.is_none() && completed.cancellation.is_none());
        assert_eq!(worker.starts.load(Ordering::SeqCst), 1);
        let result = completed.completion.ok_or("missing durable completion")?;
        assert_eq!(
            serde_json::to_value(result.outcome)?,
            serde_json::json!({"kind": "succeeded", "detail": {"result": ack.commitment()?}})
        );
        Ok(ack)
    }
}

async fn expect_job(
    frames: &mut dyn harw_protocol::FrameSource,
    attached: &AttachAck,
    id: &WorkId,
    expected: &str,
) -> TestResult {
    timeout(RPC, async {
        loop {
            let next = frames
                .next()
                .await?
                .ok_or("Client Chat attachment closed")?;
            assert_eq!(next.session_id, attached.session.session_id);
            assert_eq!(next.cursor, attached.head);
            match next.frame {
                SessionFrame::Holder { .. } => continue,
                SessionFrame::Job {
                    work_id,
                    kind,
                    state,
                    summary,
                } => {
                    assert!(summary.is_none());
                    assert_eq!(work_id, id.as_str());
                    assert_eq!(kind, "worker");
                    assert_eq!(state, expected);
                    return Ok(());
                }
                other => {
                    return Err(
                        format!("expected job {expected}, received {}", other.kind()).into(),
                    );
                }
            }
        }
    })
    .await?
}

struct ReceiptWorker {
    root: PathBuf,
    work_id: WorkId,
    starts: AtomicUsize,
    release: tokio::sync::Notify,
}

struct JobFrames(Arc<dyn EventSink>);

impl JobEventSink for JobFrames {
    fn publish(&self, event: JobLifecycleEvent) {
        let Ok(serde_json::Value::String(state)) = serde_json::to_value(event.state) else {
            return;
        };
        self.0.emit(DriverEvent::Job {
            work_id: event.work_id.to_string(),
            kind: "worker".into(),
            state,
            summary: None,
        });
    }
}

impl ReceiptWorker {
    async fn run(
        &self,
        input: TurnInput,
        mut cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> TestResult {
        if input.client_msg_id != "read-internal-confirmation" {
            return Err("unexpected fixture request".into());
        }
        if self.starts.fetch_add(1, Ordering::SeqCst) != 0 {
            return Err("the Client started the receipt worker twice".into());
        }
        // Start the wait budget before claiming. Reserve a step for the
        // receipt read and durable completion under the original lease.
        let release_by = tokio::time::Instant::now() + (JOB_LEASE - RPC);
        let root = self.root.clone();
        let id = self.work_id.clone();
        let (store, claim) = tokio::task::spawn_blocking(move || {
            let store = JobStore::new_with_event_sink(&root, Arc::new(JobFrames(sink)));
            let request = ClaimRequest {
                worker_id: "internal-cutover-reader".into(),
                now: SystemTime::now().try_into()?,
                lease_ttl: JOB_LEASE.try_into()?,
            };
            // Use the store's serialized admission schema. The store itself
            // creates the lease, fencing epoch and lifecycle notifications.
            let record = serde_json::from_value(serde_json::json!({
                "job": {
                    "id": id, "kind": "worker", "state": "ready", "attempts": 0,
                    "budget": {"max_tokens": 0, "max_wall": request.lease_ttl, "max_tool_calls": 0},
                    "usage": {"tokens": 0, "wall": "0s", "tool_calls": 0},
                    "retry": {"max_attempts": 1, "base_delay": "1s", "factor": 2.0, "max_delay": "1s"},
                    "created_at": request.now, "updated_at": request.now
                },
                "scope": {"tenant": "acme", "workspace": "fixture", "submitter": input.actor},
                "input": {"session": input.session_id, "operation": "read-commit-receipt"},
                "submitted_at": request.now, "not_before": request.now,
                "lease_epoch": 0, "revision": 0
            }))?;
            store.admit(&record)?;
            let claim = store.claim_exact(&record, &request)?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((store, claim))
        })
        .await??;

        tokio::select! {
            biased;
            _ = cancel.wait_for(|cancelled| *cancelled) => return Err("Client turn cancelled during Internal cutover".into()),
            result = tokio::time::timeout_at(release_by, self.release.notified()) => result?,
        }
        let receipt = self.root.join("peer-confirmed.json");
        tokio::task::spawn_blocking(move || {
            let record = store.get(&claim.job.id)?;
            if record.lease.as_ref() != Some(&claim.lease) || record.job.attempts != 0 {
                return Err("the Internal rotation changed the running job lease".into());
            }
            let ack = CommittedAck::from_wire(&std::fs::read(receipt)?)?;
            let request = CompleteRequest {
                token: claim.token,
                completed_at: SystemTime::now().try_into()?,
                outcome: serde_json::from_value(serde_json::json!({
                    "kind": "succeeded", "detail": {"result": ack.commitment()?}
                }))?,
            };
            store.complete(&claim.job.id, &request)?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
        .await?
    }
}

impl TurnDriver for ReceiptWorker {
    fn prepare_execution(
        &self,
        _: &SessionId,
        _: harw_session_host::driver::ExecutionAdmission,
    ) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn run_turn(
        &self,
        input: TurnInput,
        cancel: CancelSignal,
        sink: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async move {
            Ok(match self.run(input, cancel, sink).await {
                Ok(()) => TurnOutcome::Completed,
                Err(error) => TurnOutcome::Failed(error.to_string()),
            })
        })
    }

    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async { Ok(TurnOutcome::Failed("unexpected approval".into())) })
    }

    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}
